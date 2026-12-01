//! API error bodies, the Java service's (and so the backend's) shapes: `{"message": ...}`,
//! one-message-per-field validation maps, `{"error": ...}` for parameters that do not convert, and
//! Spring Boot's default body for an unexpected failure.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

#[derive(Debug)]
pub enum ApiError {
    /// `{"message": ...}` with the given status.
    Message(StatusCode, String),
    /// 400 with `{"<field>": "<message>", ...}` (also `{"error": ...}` for a parameter).
    Fields(Vec<(String, String)>),
    /// 500 with Spring Boot's default error attributes.
    Internal(String),
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Message(status, message.into())
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// `{"error": ...}`: a path or query parameter that does not convert.
    pub fn parameter(message: impl Into<String>) -> Self {
        Self::Fields(vec![("error".into(), message.into())])
    }

    pub fn access_denied() -> Self {
        Self::forbidden("Access denied")
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        // A unique constraint the service did not check first (two concurrent creates) is a
        // conflict, as Spring's DataIntegrityViolationException handler answered.
        if let sqlx::Error::Database(db) = &error
            && db.code().is_some_and(|code| code.starts_with("23"))
        {
            return Self::conflict("Operation conflicts with existing data");
        }
        Self::Internal(error.to_string())
    }
}

/// Spring's `application/json` (the controller advice wrote no charset).
pub fn json_response(status: StatusCode, body: &Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Message(status, message) => json_response(status, &json!({ "message": message })),
            Self::Fields(fields) => {
                let mut body = Map::new();
                for (field, message) in fields {
                    body.entry(field).or_insert(Value::String(message));
                }
                json_response(StatusCode::BAD_REQUEST, &Value::Object(body))
            }
            Self::Internal(cause) => {
                tracing::error!("Request failed: {cause}");
                let mut response = json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "timestamp": crate::json::instant(&chrono::Utc::now()),
                        "status": 500,
                        "error": "Internal Server Error",
                    }),
                );
                response.extensions_mut().insert(InternalError);
                response
            }
        }
    }
}

/// Marks a 500 so the router can add the request path to Spring's error body.
#[derive(Clone, Copy)]
pub struct InternalError;

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    async fn body(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn messages_keep_their_status() {
        for (error, status) in [
            (ApiError::bad_request("b"), StatusCode::BAD_REQUEST),
            (ApiError::not_found("b"), StatusCode::NOT_FOUND),
            (ApiError::forbidden("b"), StatusCode::FORBIDDEN),
            (ApiError::conflict("b"), StatusCode::CONFLICT),
            (
                ApiError::new(StatusCode::TOO_MANY_REQUESTS, "b"),
                StatusCode::TOO_MANY_REQUESTS,
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), status);
            assert_eq!(body(response).await, json!({"message": "b"}));
        }
    }

    #[tokio::test]
    async fn access_denied_is_a_403_message() {
        let response = ApiError::access_denied().into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body(response).await, json!({"message": "Access denied"}));
    }

    #[tokio::test]
    async fn responses_are_json_without_charset() {
        let response = ApiError::bad_request("x").into_response();
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let response = json_response(StatusCode::OK, &json!([1, "ü"]));
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(body(response).await, json!([1, "ü"]));
    }

    #[tokio::test]
    async fn parameters_answer_400_with_an_error_field() {
        let response = ApiError::parameter("Invalid id").into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body(response).await, json!({"error": "Invalid id"}));
    }

    #[tokio::test]
    async fn field_maps_keep_order_and_the_first_message_per_field() {
        let response = ApiError::Fields(vec![
            ("url".into(), "URL is required".into()),
            ("events".into(), "first".into()),
            ("url".into(), "second".into()),
        ])
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            r#"{"url":"URL is required","events":"first"}"#
        );
    }

    #[tokio::test]
    async fn internal_errors_hide_the_cause_and_are_marked() {
        let response = ApiError::Internal("password=secret".into()).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.extensions().get::<InternalError>().is_some());
        let body = body(response).await;
        assert_eq!(body["status"], 500);
        assert_eq!(body["error"], "Internal Server Error");
        let timestamp = body["timestamp"].as_str().unwrap();
        assert!(
            crate::json::parse_instant(timestamp).is_some(),
            "{timestamp}"
        );
        assert!(!body.to_string().contains("secret"));
        assert_eq!(body.as_object().unwrap().len(), 3);
    }

    #[derive(Debug)]
    struct FakeDbError(Option<&'static str>);

    impl std::fmt::Display for FakeDbError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("fake database error")
        }
    }

    impl std::error::Error for FakeDbError {}

    impl sqlx::error::DatabaseError for FakeDbError {
        fn message(&self) -> &'static str {
            "fake database error"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            self.0.map(Cow::Borrowed)
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    fn db_error(code: Option<&'static str>) -> ApiError {
        ApiError::from(sqlx::Error::Database(Box::new(FakeDbError(code))))
    }

    #[test]
    fn integrity_violations_are_conflicts() {
        for code in ["23505", "23503", "23502", "23514"] {
            assert!(
                matches!(db_error(Some(code)), ApiError::Message(StatusCode::CONFLICT, ref m)
                    if m == "Operation conflicts with existing data"),
                "{code}"
            );
        }
    }

    #[test]
    fn other_database_failures_are_internal() {
        assert!(matches!(db_error(Some("42P01")), ApiError::Internal(_)));
        assert!(matches!(db_error(None), ApiError::Internal(_)));
        assert!(matches!(
            ApiError::from(sqlx::Error::RowNotFound),
            ApiError::Internal(_)
        ));
        assert!(matches!(
            ApiError::from(sqlx::Error::PoolTimedOut),
            ApiError::Internal(_)
        ));
    }
}
