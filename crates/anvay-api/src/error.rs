use anvay_recall::RecallError;
use anvay_storage::StoreError;
use axum::Json;
use axum::http::StatusCode;
use axum::http::header::WWW_AUTHENTICATE;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// A response body with a stable `error_code`. Messages never name tenants,
/// scopes or stored content.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    details: Value,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), details: json!({}) }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "INVALID_REQUEST", message)
    }

    pub fn too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", "request body is too large")
    }

    pub fn not_json() -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "UNSUPPORTED_MEDIA_TYPE",
            "Content-Type must be application/json",
        )
    }

    pub fn body_timeout() -> Self {
        Self::new(
            StatusCode::REQUEST_TIMEOUT,
            "REQUEST_TIMEOUT",
            "the body took too long to arrive",
        )
    }

    /// Nothing was read or stored, so any request can be sent again.
    pub fn busy() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "SERVER_BUSY", "too many requests; retry later")
    }

    pub fn unauthenticated() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "UNAUTHENTICATED", "valid credentials are required")
    }

    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "FORBIDDEN", "access denied")
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "NOT_FOUND", "not found")
    }

    /// The operator has to turn this on.
    pub fn suggestions_off() -> Self {
        Self::new(
            StatusCode::NOT_IMPLEMENTED,
            "SUGGESTIONS_OFF",
            "this server has no model that suggests reviews",
        )
    }

    pub fn nothing_to_suggest() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "NOTHING_TO_SUGGEST",
            "only feedback in plain words can be turned into reviews",
        )
    }

    /// Never an empty list, which would look like the text judged nothing.
    pub fn model_failed() -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "MODEL_FAILED", "the model gave no usable answer")
    }

    /// Never an empty success, which would look like nothing was remembered.
    pub fn index_rebuilding() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_REBUILDING",
            "the search index is being rebuilt; captures and lookups still work",
        )
    }

    pub fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "STORAGE_UNAVAILABLE",
            "storage is unavailable; retry with the same idempotency key",
        )
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Invalid(invalid) => Self::invalid(invalid.to_string()),
            StoreError::Denied => Self::forbidden(),
            StoreError::PayloadMismatch { existing_event_id } => Self {
                details: json!({ "existing_event_id": existing_event_id }),
                ..Self::new(StatusCode::CONFLICT, "PAYLOAD_MISMATCH", error.to_string())
            },
            StoreError::KeyTaken => {
                Self::new(StatusCode::CONFLICT, "IDEMPOTENCY_KEY_TAKEN", error.to_string())
            }
            StoreError::FactConflict { revision } => Self {
                details: json!({ "revision": revision }),
                ..Self::new(StatusCode::CONFLICT, "FACT_CONFLICT", error.to_string())
            },
            StoreError::FactChanged { revision } => Self {
                details: json!({ "revision": revision }),
                ..Self::new(StatusCode::CONFLICT, "FACT_CHANGED", error.to_string())
            },
            StoreError::FactKeyReused => {
                Self::new(StatusCode::CONFLICT, "PAYLOAD_MISMATCH", error.to_string())
            }
            StoreError::Erased => Self::new(StatusCode::CONFLICT, "ERASED", error.to_string()),
            StoreError::NoMajority => {
                Self::new(StatusCode::CONFLICT, "NO_MAJORITY", error.to_string())
            }
            StoreError::JobNotFailed => {
                Self::new(StatusCode::CONFLICT, "JOB_NOT_FAILED", error.to_string())
            }
            other => {
                tracing::error!(error = ?other, "storage call failed");
                Self::unavailable()
            }
        }
    }
}

impl From<RecallError> for ApiError {
    fn from(error: RecallError) -> Self {
        match error {
            RecallError::Store(error) => error.into(),
            RecallError::Unavailable(_) => Self::index_rebuilding(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "error_code": self.code,
            "message": self.message,
            "details": self.details,
        });
        let response = (self.status, Json(body));
        if self.status == StatusCode::UNAUTHORIZED {
            // HTTP requires every 401 to name the scheme that would work.
            return ([(WWW_AUTHENTICATE, "Bearer")], response).into_response();
        }
        response.into_response()
    }
}
