use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use raidman_core::RaidError;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ApiErrorBody {
    pub error: ApiErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ApiErrorDetail {
    pub code: String,
    pub message: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "BAD_REQUEST", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", message)
    }
}

impl From<RaidError> for ApiError {
    fn from(error: RaidError) -> Self {
        match error {
            RaidError::Validation(message) => Self::bad_request(message),
            RaidError::Usage(message) => Self::bad_request(message),
            RaidError::DeviceNotFound(message) => {
                Self::new(StatusCode::NOT_FOUND, "DEVICE_NOT_FOUND", message)
            }
            RaidError::NotBlockDevice(message) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "NOT_BLOCK_DEVICE",
                message,
            ),
            RaidError::PermissionDenied(message) => {
                Self::new(StatusCode::FORBIDDEN, "PERMISSION_DENIED", message)
            }
            RaidError::ArrayActive(message) => {
                Self::new(StatusCode::CONFLICT, "ARRAY_ACTIVE", message)
            }
            RaidError::InvalidSuperblock(message) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "INVALID_SUPERBLOCK",
                message,
            ),
            RaidError::Unsupported(message) => {
                Self::new(StatusCode::UNPROCESSABLE_ENTITY, "UNSUPPORTED", message)
            }
            RaidError::NotFound(message) => Self::new(StatusCode::NOT_FOUND, "NOT_FOUND", message),
            RaidError::Command { code, stderr } => Self::new(
                StatusCode::BAD_GATEWAY,
                "COMMAND_FAILED",
                format!("raidman-mdadm 退出码 {code}: {stderr}"),
            ),
            RaidError::Spawn { program, source } => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "BACKEND_UNAVAILABLE",
                format!("无法启动 {program}: {source}"),
            ),
            RaidError::Io(error) => Self::internal(format!("I/O 错误: {error}")),
            RaidError::Serialization(error) => Self::bad_request(format!("JSON 错误: {error}")),
            RaidError::Backend(message) => {
                Self::new(StatusCode::SERVICE_UNAVAILABLE, "BACKEND_ERROR", message)
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ApiErrorBody {
                error: ApiErrorDetail {
                    code: self.code.to_string(),
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn validation(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

pub fn not_found(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "NOT_FOUND", message)
}
