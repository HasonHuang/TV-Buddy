//! 错误到响应的映射。
//!
//! 面板面统一返回 JSON `{"error": "..."}`。

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug)]
pub enum ApiError {
    /// 未登录或会话失效。
    Unauthorized(Value),
    Forbidden(String),
    BadRequest(String),
    /// 带结构化字段的 400。
    BadRequestJson(Value),
    /// M1 起使用（订阅与频道接口）。
    #[allow(dead_code)]
    NotFound(String),
    /// 资源冲突，如分组 id 重复。
    Conflict(String),
    /// 带 `code` 的资源冲突。前端按 `code` 分流。
    ConflictBody(Value),
    /// 上游失败，如订阅源抓取失败。
    BadGateway(String),
    /// 请求过多，如登录失败锁。
    TooMany(Value),
    Internal(String),
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    pub fn bad_request_json(body: Value) -> Self {
        Self::BadRequestJson(body)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// 冲突，响应体为 `{"error": ..., "code": ...}`。
    pub fn conflict_code(code: &str, message: impl Into<String>) -> Self {
        Self::ConflictBody(json!({ "error": message.into(), "code": code }))
    }

    /// 冲突，使用给定响应体。
    pub fn conflict_body(body: Value) -> Self {
        Self::ConflictBody(body)
    }

    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::BadGateway(message.into())
    }

    pub fn too_many(body: Value) -> Self {
        Self::TooMany(body)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// 未登录（默认文案）。
    pub fn need_login() -> Self {
        Self::Unauthorized(json!({ "error": "未登录或登录已失效" }))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            ApiError::Unauthorized(body) => (StatusCode::UNAUTHORIZED, body),
            ApiError::Forbidden(message) => (StatusCode::FORBIDDEN, json!({ "error": message })),
            ApiError::BadRequest(message) => (StatusCode::BAD_REQUEST, json!({ "error": message })),
            ApiError::BadRequestJson(body) => (StatusCode::BAD_REQUEST, body),
            ApiError::NotFound(message) => (StatusCode::NOT_FOUND, json!({ "error": message })),
            ApiError::Conflict(message) => (StatusCode::CONFLICT, json!({ "error": message })),
            ApiError::ConflictBody(body) => (StatusCode::CONFLICT, body),
            ApiError::BadGateway(message) => (StatusCode::BAD_GATEWAY, json!({ "error": message })),
            ApiError::TooMany(body) => (StatusCode::TOO_MANY_REQUESTS, body),
            ApiError::Internal(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": message }),
            ),
        };
        (status, Json(body)).into_response()
    }
}
