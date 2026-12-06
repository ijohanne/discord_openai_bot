use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{config::Result, discord, workflow::App};

pub(super) async fn servers(State(app): State<Arc<App>>) -> Response {
    directory_response(discord::servers(&app).await)
}

pub(super) async fn channels(State(app): State<Arc<App>>, Path(guild): Path<u64>) -> Response {
    directory_response(discord::channels(&app, guild).await)
}

#[derive(Deserialize)]
pub(super) struct MemberSearch {
    query: String,
}

pub(super) async fn members(
    State(app): State<Arc<App>>,
    Path(guild): Path<u64>,
    Query(search): Query<MemberSearch>,
) -> Response {
    let query = search.query.trim();
    if query.is_empty() || query.chars().count() > 32 || query.chars().any(char::is_control) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Enter a name of up to 32 characters."})),
        )
            .into_response();
    }
    directory_response(discord::members(&app, guild, query).await)
}

pub(super) async fn member_name(State(app): State<Arc<App>>, Path(id): Path<u64>) -> Response {
    directory_response(discord::member_name(&app, id).await)
}

fn directory_response(result: Result<impl Serialize>) -> Response {
    match result {
        Ok(entries) => Json(entries).into_response(),
        Err(reason) => (StatusCode::BAD_GATEWAY, Json(json!({"error": reason}))).into_response(),
    }
}
