use axum::{
    extract::{FromRequest, Request},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Machine reason within `code`, for clients wording their own messages.
    pub reason: Option<&'static str>,
    /// The bulkier body fields, boxed so `Result<T, ApiError>` stays small.
    pub details: Box<ErrorDetails>,
}

#[derive(Debug, Default)]
pub struct ErrorDetails {
    pub current: Option<Value>,
    pub conflicts: Option<Value>,
    /// Extra top-level fields for the body.
    pub extra: Option<Value>,
    /// Values referenced in `message` (item index, space id, output key...).
    pub params: serde_json::Map<String, Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            reason: None,
            details: Box::default(),
        }
    }
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Your sign-in is missing or has expired. Sign in again, or pair the screen again.",
        )
    }
    pub fn forbidden() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "You don't have permission to do that. Ask an organization admin for access.",
        )
    }
    /// The caller lost the access this request began with.
    pub fn access_changed() -> Self {
        Self::forbidden().because("access_changed")
    }
    /// A 404 naming what is missing. Hidden and absent objects must share one message.
    pub fn missing(message: &'static str) -> Self {
        Self {
            message: message.into(),
            ..Self::not_found()
        }
    }
    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "That item doesn't exist or was deleted. Refresh and try again.",
        )
    }
    pub fn organization_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "organization_not_found",
            "This server doesn't have that organization. Check the server address and organization, then sign in again.",
        )
    }
    pub fn not_supported(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "not_supported", msg)
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", msg)
    }
    pub fn unprocessable(code: &'static str, msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, msg)
    }
    pub fn conflict(code: &'static str, msg: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, msg)
    }
    /// A 409 carrying the object as it is now, so the caller can redo the change on it.
    pub fn version_conflict(
        message: &str,
        reason: &'static str,
        current: &impl serde::Serialize,
    ) -> Self {
        let mut e = Self::conflict("version_conflict", message).because(reason);
        e.details.current = serde_json::to_value(current).ok();
        e
    }
    pub fn because(mut self, reason: &'static str) -> Self {
        if let Some(message) = wording(self.code, reason) {
            self.message = message.into();
        }
        self.reason = Some(reason);
        self
    }
    pub fn with(mut self, key: &str, value: impl serde::Serialize) -> Self {
        self.details.params.insert(
            key.to_string(),
            serde_json::to_value(value).unwrap_or(Value::Null),
        );
        self
    }
    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!("internal error: {err}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong on the server. Try again, and tell your admin if it keeps happening.",
        )
    }
}

/// Messages for the access codes, whose cause is only known by `reason`.
fn wording(code: &str, reason: &str) -> Option<&'static str> {
    Some(match (code, reason) {
        ("not_found", "space_not_visible") => missing::SPACE,
        ("not_found", "group_not_visible") => missing::GROUP,
        ("not_found", "playlist_not_visible") => missing::PLAYLIST,
        ("not_found", "soundtrack_not_visible") => missing::SOUNDTRACK,
        ("not_found", "folder_unknown") => missing::FOLDER,
        ("forbidden", "access_changed") => {
            "Your access changed while this was running. Refresh and try again."
        }
        ("forbidden", "admin_required") => "Only an admin can do this. Ask an admin for help.",
        ("forbidden", "space_admin_required") => {
            "You need the admin role in this space. Ask a space admin."
        }
        ("forbidden", "space_editor_required") => {
            "You need the editor role in this space. Ask a space admin."
        }
        ("forbidden", "space_operator_required") => {
            "You need the operator role in this space. Ask a space admin."
        }
        ("forbidden", "screen_editor_required") => {
            "You need the editor role on this screen. Ask a space admin."
        }
        ("forbidden", "screen_operator_required") => {
            "You need the operator role on this screen. Ask a space admin."
        }
        ("forbidden", "group_operator_required") => {
            "You need the operator role for this group. Ask a space admin."
        }
        ("forbidden", "group_editor_required") => {
            "You need the editor role for this group. Ask a space admin."
        }
        ("forbidden", "group_manage_required") => {
            "You can't change this group. Ask an admin of its spaces."
        }
        ("forbidden", "playlist_edit_required") => {
            "You can view this playlist but not change it. Ask a space admin for the editor role."
        }
        ("forbidden", "soundtrack_edit_required") => {
            "You can view this soundtrack but not change it. Ask a space admin for the editor role."
        }
        ("forbidden", "folder_edit_required") => {
            "You can't change this folder. Ask a space admin for the editor role."
        }
        ("forbidden", "node_manage_required") => {
            "You can't manage this device. Ask an admin of its spaces."
        }
        ("forbidden", "screen_not_yours") => {
            "You don't manage that screen. Ask an admin of its space."
        }
        ("forbidden", "screen_not_controlled") => {
            "This device doesn't control that screen. Change its jobs in Studio."
        }
        ("forbidden", "person_required") => {
            "An API key can't do this. Sign in as a person and try again."
        }
        ("forbidden", "service_only") => {
            "Only the sign-in service can do this. Change it in your sign-in provider."
        }
        ("forbidden", "guest_not_allowed") => "A guest remote can't do this. Sign in to do it.",
        ("forbidden", "rights_lost") => {
            "You no longer have the access this key needs. Create a new key."
        }
        ("unauthorized", "device_unpaired") => {
            "This screen was disconnected from the server. Pair it again."
        }
        ("unauthorized", "guest_remote_disabled") => {
            "Guest remote is turned off for this screen. Ask an admin to turn it on."
        }
        ("unauthorized", "screen_not_controlled") => {
            "The device that made this link no longer controls that screen. Scan a new code."
        }
        ("unauthorized", "guest_link_too_old") => {
            "This remote link has reached its time limit. Scan the code again."
        }
        _ => return None,
    })
}

/// What a 404 says, per kind of object.
pub mod missing {
    pub const ADDRESS: &str =
        "There's nothing at that address. Check the server URL or update the app.";
    pub const SCREEN: &str = "That screen doesn't exist or was deleted. Refresh and pick another.";
    pub const DEVICE: &str = "That device doesn't exist or was removed. Refresh and pick another.";
    pub const SPACE: &str = "That space doesn't exist or was deleted. Refresh and pick another.";
    pub const GROUP: &str = "That group doesn't exist or was deleted. Refresh and pick another.";
    pub const PLAYLIST: &str =
        "That playlist doesn't exist or was deleted. Refresh and pick another.";
    pub const SOUNDTRACK: &str =
        "That soundtrack doesn't exist or was deleted. Refresh and pick another.";
    pub const FOLDER: &str = "That folder doesn't exist or was deleted. Refresh and pick another.";
    pub const FILE: &str = "That file doesn't exist or was deleted. Refresh and pick another.";
    pub const DELETED: &str = "That item isn't in Recently Deleted any more. Refresh the list.";
    pub const UPLOAD: &str = "That upload was cancelled or has expired. Upload the file again.";
    pub const ENTRY: &str =
        "That schedule entry doesn't exist or was deleted. Refresh the schedule.";
    pub const FLOOR_PLAN: &str =
        "That floor plan doesn't exist or was deleted. Refresh and pick another.";
    pub const PROFILE: &str =
        "That quality profile doesn't exist or was deleted. Refresh and pick another.";
    pub const KEY: &str = "That API key doesn't exist or was revoked. Refresh the list.";
    pub const LINK: &str = "There's no remote link to remove. Refresh and try again.";
    pub const NOTICE: &str = "That notice was already dismissed. Refresh the list.";
    pub const INVITE: &str = "That invite doesn't exist or was removed. Send a new one.";
    pub const MEMBER: &str = "That person isn't in this space. Refresh the list.";
    pub const PAIRING: &str = "That pairing request has expired. Start pairing again.";
    pub const LOGO: &str = "No logo has been uploaded. Add one in settings.";
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let ErrorDetails {
            current,
            conflicts,
            extra,
            params,
        } = *self.details;
        let retry_after = params.get("retry_after_secs").and_then(Value::as_u64);
        let mut body = json!({ "code": self.code, "message": self.message });
        if let Some(reason) = self.reason {
            body["reason"] = json!(reason);
        }
        if !params.is_empty() {
            body["params"] = Value::Object(params);
        }
        if let Some(cur) = current {
            body["current"] = cur;
        }
        if let Some(c) = conflicts {
            body["conflicts"] = c;
        }
        if let Some(Value::Object(extra)) = extra {
            for (k, v) in extra {
                body[k] = v;
            }
        }
        let mut response = (self.status, Json(body)).into_response();
        if let Some(secs) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, secs.into());
        }
        response
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::internal(e)
    }
}
impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        Self::internal(e)
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        Self::internal(e)
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub struct ApiJson<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        // Check raw-byte limits before parsing JSON.
        let json = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|m| {
                let essence = m
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                essence == "application/json" || essence.ends_with("+json")
            });
        if !json {
            return Err(ApiError::bad_request(
                "The server expected JSON. Send the request with Content-Type: application/json.",
            )
            .because("invalid_body"));
        }
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|e| {
                let text = format!(
                    "The server couldn't read the request. Try again. {}",
                    e.body_text()
                );
                ApiError::bad_request(text).because("invalid_body")
            })?;
        crate::limits::check_json(&bytes)?;
        serde_json::from_slice::<T>(&bytes).map(Self).map_err(|e| {
            ApiError::bad_request(format!(
                "The server didn't understand the request. Update the app and try again. ({e})"
            ))
            .because("invalid_body")
        })
    }
}

/// `Query` with JSON error bodies.
pub struct ApiQuery<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> axum::extract::FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, ApiError> {
        match axum::extract::Query::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Query(v)) => Ok(Self(v)),
            Err(e) => {
                let text = format!(
                    "The server didn't understand the address. Check it and try again. {}",
                    e.body_text()
                );
                Err(ApiError::bad_request(text).because("invalid_query"))
            }
        }
    }
}
