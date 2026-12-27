use anyhow::Result;
use axum::extract::DefaultBodyLimit;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::config::Mode;
use crate::state::AppState;
use crate::{admin, debug_ui, evaluation, openai, proxy};

pub fn router(state: AppState) -> Result<Router> {
    if state.config.mode == Mode::ProxyRecord {
        return proxy::router(&state.config);
    }

    let mut router = Router::new()
        .route("/healthz", get(healthz))
        .route("/codex/responses", post(openai::responses::create_response))
        .route(
            evaluation::EVALUATION_PATH,
            post(evaluation::create_evaluation),
        )
        .nest("/v1", openai::router(state.config.require_auth));

    if state.config.enable_admin {
        router = router.merge(admin::router()).merge(debug_ui::router());
    }

    Ok(router
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(state))
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}
