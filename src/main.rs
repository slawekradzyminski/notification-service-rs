//! `notification-service-rs [healthcheck]`. Any other argument is ignored, so Compose files that
//! still pass JVM flags such as `-Xmx64m` keep working.

use std::process::ExitCode;
use std::time::Duration;

use notification_service_rs::app::{App, Options};
use notification_service_rs::config::Config;
use notification_service_rs::{bugs, db, logging, telemetry};

fn main() -> ExitCode {
    #[expect(
        deprecated,
        reason = "ring stays the TLS provider; moving to aws-lc-rs (post-quantum key exchange) is a separate change"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck();
    }
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("notification-service: invalid configuration: {error}");
            return ExitCode::FAILURE;
        }
    };
    logging::init(config.log_format);
    logging::install_panic_hook();
    bugs::init(config.bug_mode);
    if config.bug_mode {
        tracing::warn!("Bug mode is ON: planted defects are active (training only)");
    }
    // The OTLP exporter's blocking HTTP client must be built outside the async runtime.
    let telemetry = match telemetry::Telemetry::init(&config.tracing) {
        Ok(telemetry) => telemetry,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!("cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(config, telemetry.spans.clone()));
    telemetry.shutdown();
    code
}

async fn run(config: Config, spans: telemetry::Spans) -> ExitCode {
    if let Err(error) = db::migrate(&config.database).await {
        tracing::error!("{error}");
        return ExitCode::FAILURE;
    }
    let port = config.port;
    let app = match App::build(config, Options::default(), spans) {
        Ok(app) => app,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("cannot listen on port {port}: {error}");
            return ExitCode::FAILURE;
        }
    };
    app.start_background();
    tracing::info!("notification-service listening on port {port}");
    let served = axum::serve(listener, app.router())
        .with_graceful_shutdown(shutdown_signal())
        .await;
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("server failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {},
        () = terminate => {},
    }
}

/// `GET /actuator/health` on the local port; exit 0 on 200. The distroless image has no shell, so
/// Compose healthchecks run `["CMD", "/notification-service-rs", "healthcheck"]`.
fn healthcheck() -> ExitCode {
    use std::io::{Read, Write};
    let port = std::env::var("SERVER_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(4005);
    let attempt = || -> std::io::Result<bool> {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
        stream.set_read_timeout(Some(Duration::from_secs(4)))?;
        stream.write_all(b"GET /actuator/health HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut head = [0u8; 12];
        stream.read_exact(&mut head)?;
        Ok(head.starts_with(b"HTTP/1.1 200") || head.starts_with(b"HTTP/1.0 200"))
    };
    match attempt() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
