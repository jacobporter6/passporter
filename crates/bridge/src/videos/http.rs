//! The video endpoints (design §5), over [`Videos`](super::Videos):
//!
//! - `POST /v1/videos` with a JSON [`NewVideo`] declares one: `201` and its
//!   [`VideoStatus`](protocol::VideoStatus), or `200` if this device
//!   declared it before (carry on from its `offset`; one whose processing
//!   failed is tried again). `413` over the size cap, `409` when the id is
//!   another video's, `429` with `Retry-After` for too many, `507` when no
//!   more fit, `503` while an earlier one of that id is being deleted.
//! - `PATCH /v1/videos/:id` with `Upload-Offset: <n>` and raw bytes appends
//!   a chunk at `n`: `200` and the status. At any other offset it is a
//!   `409` with the status, whose `offset` is where to resume. This route
//!   has its own body limit and timeout.
//! - `GET /v1/videos/:id` is the status.
//! - `DELETE /v1/videos/:id` deletes it, unless a prompt has carried it:
//!   `204` either way.
//!
//! To every device but its own a video is a `404`.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Extension, Json, Router};
use protocol::{AttachmentId, NewVideo};
use tower_http::timeout::TimeoutLayer;

use super::VideoError;
use crate::actions::{Budget, retry_after_secs};
use crate::server::{AppState, ClientAddr, Principal, UPLOAD_OFFSET};

/// The routes, each with its timeout; the caller adds auth.
pub(crate) fn router(state: &AppState) -> Router<AppState> {
    let settings = state.videos.settings();
    let timeout = |after| TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, after);
    let chunks = Router::new()
        .route(
            "/videos/{id}",
            patch(append).layer(DefaultBodyLimit::max(settings.max_chunk_bytes)),
        )
        .layer(timeout(settings.chunk_timeout));
    Router::new()
        .route("/videos", post(declare))
        .route("/videos/{id}", get(status).delete(discard))
        .layer(timeout(state.settings.request_timeout))
        .merge(chunks)
}

/// `POST /v1/videos`.
async fn declare(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    body: Bytes,
) -> Response {
    let Ok(new) = serde_json::from_slice::<NewVideo>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let budget = Budget::of(&principal, client);
    match state.videos.declare(&principal.device, &budget, &new).await {
        Ok((status, true)) => (StatusCode::CREATED, Json(status)).into_response(),
        Ok((status, false)) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `GET /v1/videos/:id`.
async fn status(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(raw): Path<String>,
) -> Response {
    let Ok(id) = AttachmentId::new(raw) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state.videos.status(&principal.device, &id) {
        Ok(status) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `PATCH /v1/videos/:id`.
async fn append(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(id) = AttachmentId::new(raw) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let offset = headers
        .get(UPLOAD_OFFSET)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let Some(offset) = offset else {
        return (
            StatusCode::BAD_REQUEST,
            "missing or malformed Upload-Offset",
        )
            .into_response();
    };
    match state
        .videos
        .append(&principal.device, &id, offset, body)
        .await
    {
        Ok(status) => Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `DELETE /v1/videos/:id`.
async fn discard(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(raw): Path<String>,
) -> Response {
    let Ok(id) = AttachmentId::new(raw) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state.videos.discard(&principal.device, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

impl IntoResponse for VideoError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        let status = match self {
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Full => StatusCode::INSUFFICIENT_STORAGE,
            Self::RateLimited(wait) => {
                let wait = HeaderValue::from(retry_after_secs(wait));
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, wait)],
                    message,
                )
                    .into_response();
            }
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
            Self::Conflict => StatusCode::CONFLICT,
            Self::OffsetMismatch(status) => {
                return (StatusCode::CONFLICT, Json(*status)).into_response();
            }
            Self::PastEnd => StatusCode::BAD_REQUEST,
            Self::Io(error) => {
                tracing::error!(%error, "video storage failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        (status, message).into_response()
    }
}
