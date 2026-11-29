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
