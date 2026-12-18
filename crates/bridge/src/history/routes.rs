//! `GET /v1/history`, `GET /v1/history/{kind}/{id}/thread` and
//! `GET /v1/history/{kind}/{id}/find`. All answer 404 while history is off.

use std::sync::Arc;

use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use protocol::{FindQuery, FindWords, HistoryQuery, SessionRef};

use super::{History, SearchError};
use crate::server::{AppState, query, thread_query};

/// The history routes, for the `/v1` router (behind its auth check).
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/history", get(search))
        .route("/history/{kind}/{id}/thread", get(thread))
        .route("/history/{kind}/{id}/find", get(find))
}

/// The history service, or 404 while it is off.
fn history(state: &AppState) -> Result<Arc<History>, StatusCode> {
    state.history.clone().ok_or(StatusCode::NOT_FOUND)
}

/// `?q=&kind=&limit=` as a strict [`HistoryQuery`]: `q` is required, any
/// other key, a repeated key or a malformed value is a 400. Values are
/// percent-decoded (`+` is a space).
fn search_query(raw: Option<&str>) -> Result<HistoryQuery, StatusCode> {
    query::strict(raw, &["limit"])
}

/// The past sessions matching the query, ranked as
/// [`protocol::HistoryHits::hits`] says, one hit each.
/// Answers 503 for a search that a newer one replaced or that ran out of
/// time.
async fn search(State(state): State<AppState>, RawQuery(raw): RawQuery) -> Response {
    let history = match history(&state) {
        Ok(history) => history,
        Err(status) => return status.into_response(),
    };
    let query = match search_query(raw.as_deref()) {
        Ok(query) => query,
        Err(status) => return status.into_response(),
    };
    match history.search(query).await {
        Ok(hits) => Json(hits).into_response(),
        Err(SearchError::Superseded) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(error @ SearchError::TimedOut) => {
            tracing::info!(%error, "history search stopped");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(error @ (SearchError::Index(_) | SearchError::Task(_))) => {
            tracing::warn!(%error, "history search failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A page of a past session's thread, read-only. 400 for a malformed kind
/// or id, 404 for one that is not indexed (or whose transcript its adapter
/// does not own).
async fn thread(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let history = match history(&state) {
        Ok(history) => history,
        Err(status) => return status.into_response(),
    };
    let Ok(session) = SessionRef::from_segments(&kind, &id) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (since, limit) = match thread_query(raw.as_deref()) {
        Ok(parsed) => parsed,
        Err(status) => return status.into_response(),
    };
    match tokio::task::spawn_blocking(move || history.page(&session, since, limit)).await {
        Ok(Some(page)) => Json(page).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "history read task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The items of a past session's thread that hold the query's words,
/// as [`protocol::ThreadMatches`] (the find in the read-only view). 400
/// for a malformed kind, id or query, 404 for a session that is not
/// indexed (or whose transcript its adapter does not own).
async fn find(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let history = match history(&state) {
        Ok(history) => history,
        Err(status) => return status.into_response(),
    };
    let Ok(session) = SessionRef::from_segments(&kind, &id) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let words = match query::strict::<FindQuery>(raw.as_deref(), &[]) {
        Ok(query) => FindWords::new(query.q.as_str()),
        Err(status) => return status.into_response(),
    };
    match tokio::task::spawn_blocking(move || history.find(&session, &words)).await {
        Ok(Some(matches)) => Json(matches).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "history read task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::SpawnKind;

    use super::*;

    #[test]
    fn search_queries_are_strict() {
        let parsed = search_query(Some("q=flaky%20test+now&kind=codex&limit=5")).expect("ok");
        assert_eq!(parsed.q.as_str(), "flaky test now");
        assert_eq!(parsed.kind, Some(SpawnKind::Codex));
        assert_eq!(parsed.limit, Some(5));
        assert_eq!(
            search_query(Some("q=c%2B%2B")).expect("ok").q.as_str(),
            "c++"
        );
        for bad in [
            None,
            Some("kind=claude"),
            Some("q="),
            Some("q=x&q=y"),
            Some("q=x&limit=0"),
            Some("q=x&limit=51"),
            Some("q=x&limit=-1"),
            Some("q=x&kind=pi"),
            Some("q=x&path=/etc"),
            Some("q=%FF"),
            Some("q=a%0Ab"),
            Some("q"),
        ] {
            assert_eq!(
                search_query(bad).err(),
                Some(StatusCode::BAD_REQUEST),
                "{bad:?}"
            );
        }
    }
}
