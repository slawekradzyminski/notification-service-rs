//! The PostgreSQL pool and the schema migration.
//!
//! The migration is the Java service's Flyway script (`migrations/V1__notification_schema.sql`,
//! byte for byte), applied with Flyway's own bookkeeping: the `flyway_schema_history` table, the
//! same row and the same CRC32 checksum. A database migrated by the Java service is used as it is,
//! and the Java service starts on a database this service migrated, so the two images can replace
//! each other in both directions.

use std::str::FromStr;
use std::time::{Duration, Instant};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgPool, Row};

use crate::config::DatabaseConfig;

pub struct Migration {
    pub version: &'static str,
    pub description: &'static str,
    pub script: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[Migration {
    version: "1",
    description: "notification schema",
    script: "V1__notification_schema.sql",
    sql: include_str!("../migrations/V1__notification_schema.sql"),
}];

const HISTORY: &str = "flyway_schema_history";
/// Serialises migrations of concurrent instances (Flyway takes an advisory lock too).
const LOCK_KEY: i64 = 0x6e6f_7469_6669_6361;

pub fn connect_options(config: &DatabaseConfig) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .database(&config.database)
        .username(&config.username)
        .password(&config.password)
        .application_name("notification-service")
        .options([("search_path", config.schema.as_str())])
}

/// A small pool (the backend's PostgreSQL is shared and memory-capped), like the Java
/// service's Hikari settings: 3 connections, 1 idle, 2 minutes idle timeout.
pub fn pool(config: &DatabaseConfig) -> PgPool {
    PgPoolOptions::new()
        .max_connections(config.max_connections)
        .min_connections(1)
        .idle_timeout(Duration::from_secs(120))
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy_with(connect_options(config))
}

/// Flyway's checksum: CRC32 over the UTF-8 bytes of every line without its line break (a leading
/// byte order mark is dropped), as a signed 32-bit integer.
pub fn flyway_checksum(sql: &str) -> i32 {
    let mut crc = crc32fast::Hasher::new();
    let text = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(['\n', '\r']).unwrap_or(rest.len());
        crc.update(&rest.as_bytes()[..end]);
        let mut next = end;
        if rest[next..].starts_with("\r\n") {
            next += 2;
        } else if next < rest.len() {
            next += 1;
        }
        rest = &rest[next..];
    }
    i32::from_ne_bytes(crc.finalize().to_ne_bytes())
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Why the schema could not be migrated.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("cannot connect to PostgreSQL: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("cannot take the migration lock: {0}")]
    Lock(#[source] sqlx::Error),
    #[error("schema migration failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("migration {version} failed earlier; repair flyway_schema_history first")]
    FailedEarlier { version: String },
    #[error(
        "migration checksum mismatch for version {version}: applied {applied:?}, local {local}"
    )]
    ChecksumMismatch {
        version: String,
        applied: Option<i32>,
        local: i32,
    },
}

/// Creates the schema if needed and applies every migration not recorded yet, failing (like
/// Flyway's validate) when a recorded migration's checksum differs from the script.
pub async fn migrate(config: &DatabaseConfig) -> Result<(), MigrationError> {
    let options = connect_options(config);
    let mut conn = sqlx::PgConnection::connect_with(&options)
        .await
        .map_err(MigrationError::Connect)?;
    let schema = quote(&config.schema);
    let history = format!("{schema}.{}", quote(HISTORY));
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut conn)
        .await
        .map_err(MigrationError::Lock)?;
    let result = migrate_locked(&mut conn, config, &schema, &history).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(LOCK_KEY)
        .execute(&mut conn)
        .await;
    let _ = conn.close().await;
    result
}

async fn migrate_locked(
    conn: &mut sqlx::PgConnection,
    config: &DatabaseConfig,
    schema: &str,
    history: &str,
) -> Result<(), MigrationError> {
    let schema_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_namespace WHERE nspname = $1)")
            .bind(&config.schema)
            .fetch_one(&mut *conn)
            .await?;
    if !schema_exists {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&mut *conn)
            .await?;
    }
    let history_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_tables WHERE schemaname = $1 AND tablename = $2)",
    )
    .bind(&config.schema)
    .bind(HISTORY)
    .fetch_one(&mut *conn)
    .await?;
    if !history_exists {
        create_history(conn, config, schema_exists, history).await?;
    }
    let applied = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT version, checksum, success FROM {history} WHERE type = 'SQL' ORDER BY installed_rank"
    )))
    .fetch_all(&mut *conn)
    .await
    ?;
    for row in &applied {
        let version: Option<String> = row.get("version");
        let success: bool = row.get("success");
        let checksum: Option<i32> = row.get("checksum");
        let Some(version) = version else { continue };
        if !success {
            return Err(MigrationError::FailedEarlier { version });
        }
        match MIGRATIONS.iter().find(|m| m.version == version) {
            Some(migration) if checksum != Some(flyway_checksum(migration.sql)) => {
                return Err(MigrationError::ChecksumMismatch {
                    version,
                    applied: checksum,
                    local: flyway_checksum(migration.sql),
                });
            }
            Some(_) => {}
            None => tracing::warn!(
                "Schema \"{}\" has a newer migration {version} than this service knows; continuing",
                config.schema
            ),
        }
    }
    for migration in MIGRATIONS {
        let done = applied.iter().any(|row| {
            row.get::<Option<String>, _>("version").as_deref() == Some(migration.version)
        });
        if done {
            continue;
        }
        let started = Instant::now();
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(migration.sql).execute(&mut *tx).await?;
        let rank: i32 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(installed_rank), 0) + 1 FROM {history}"
        )))
        .fetch_one(&mut *tx)
        .await?;
        let elapsed = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {history} (installed_rank, version, description, type, script, checksum, \
             installed_by, execution_time, success) VALUES ($1, $2, $3, 'SQL', $4, $5, current_user, $6, true)"
        )))
        .bind(rank)
        .bind(migration.version)
        .bind(migration.description)
        .bind(migration.script)
        .bind(flyway_checksum(migration.sql))
        .bind(elapsed)
        .execute(&mut *tx)
        .await
        ?;
        tx.commit().await?;
        tracing::info!(
            "Migrated schema \"{}\" to version {} - {}",
            config.schema,
            migration.version,
            migration.description
        );
    }
    Ok(())
}

/// Flyway's history table, with the schema-creation marker row when the schema was created here.
async fn create_history(
    conn: &mut sqlx::PgConnection,
    config: &DatabaseConfig,
    schema_exists: bool,
    history: &str,
) -> Result<(), MigrationError> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {history} (\n\
         \"installed_rank\" INT NOT NULL,\n\
         \"version\" VARCHAR(50),\n\
         \"description\" VARCHAR(200) NOT NULL,\n\
         \"type\" VARCHAR(20) NOT NULL,\n\
         \"script\" VARCHAR(1000) NOT NULL,\n\
         \"checksum\" INT,\n\
         \"installed_by\" VARCHAR(100) NOT NULL,\n\
         \"installed_on\" TIMESTAMP NOT NULL DEFAULT now(),\n\
         \"execution_time\" INT NOT NULL,\n\
         \"success\" BOOLEAN NOT NULL\n\
         );\n\
         ALTER TABLE {history} ADD CONSTRAINT \"{HISTORY}_pk\" PRIMARY KEY (\"installed_rank\");\n\
         CREATE INDEX \"{HISTORY}_s_idx\" ON {history} (\"success\");"
    )))
    .execute(&mut *conn)
    .await?;
    if !schema_exists {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {history} (installed_rank, version, description, type, script, checksum, \
             installed_by, execution_time, success) \
             VALUES (0, NULL, '<< Flyway Schema Creation >>', 'SCHEMA', $1, NULL, current_user, 0, true)"
        )))
        .bind(quote(&config.schema))
        .execute(&mut *conn)
        .await
        ?;
    }
    Ok(())
}

/// Whether a database error is about the data itself (SQLSTATE class 22 data exception or 23
/// integrity constraint violation): Spring's `DataIntegrityViolationException`.
pub fn is_data_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db)
        if db.code().is_some_and(|code| code.starts_with("22") || code.starts_with("23")))
}

/// Parses `value` as a UUID column value.
pub fn uuid(value: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::from_str(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_of_v1_is_the_one_flyway_recorded() {
        // flyway_schema_history of a database migrated by the Java service 1.1.1.
        assert_eq!(flyway_checksum(MIGRATIONS[0].sql), 1_835_388_372);
    }

    #[test]
    fn the_checksum_ignores_line_break_styles_and_a_bom() {
        let unix = "CREATE TABLE a (id int);\nSELECT 1;\n";
        assert_eq!(
            flyway_checksum(unix),
            flyway_checksum("CREATE TABLE a (id int);\r\nSELECT 1;")
        );
        assert_eq!(
            flyway_checksum(unix),
            flyway_checksum("\u{feff}CREATE TABLE a (id int);\rSELECT 1;\n")
        );
        assert_ne!(
            flyway_checksum(unix),
            flyway_checksum("CREATE TABLE a (id int);\nSELECT 2;\n")
        );
    }
}
