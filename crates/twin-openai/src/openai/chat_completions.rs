use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::Json;
use tokio::time::{sleep, Duration};

use super::models::ChatCompletionsRequest;
use super::responses::fixed_response;
use crate::engine::failures::ExecutionOutcome;
use crate::engine::{execute_chat_request, execute_fixed_response};
use crate::openai::auth;
use crate::sse::chat_sse_response;
use crate::state::AppState;

pub async fn create_chat_completion(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let namespace = match auth::openai_request_namespace(&headers, state.config.require_auth) {
        Ok(namespace) => namespace,
        Err(response) => return response,
    };

    let request_hash = crate::record::request_hash(&body);
    if let Some(outcome) = execute_fixed_response(
        &state,
        &namespace,
        "chat.completions",
        &body,
        request_hash.clone(),
    ) {
        return fixed_response(outcome).await;
    }

    // The raw bytes are parsed twice on purpose: `Json::from_bytes` keeps
    // the exact rejection semantics, and the hash of the canonicalized body
    // is what transcript scenarios match on.
    let request = match Json::<ChatCompletionsRequest>::from_bytes(&body) {
        Ok(Json(request)) => request,
        Err(rejection) => {
            return super::models::OpenAiError::from_json_rejection(&rejection)
                .into_response()
                .into_response();
        }
    };

    match execute_chat_request(&state, &namespace, &request, request_hash) {
        Ok(ExecutionOutcome::Success(success)) => {
            if success.transport.delay_before_headers_ms > 0 {
                sleep(Duration::from_millis(
                    success.transport.delay_before_headers_ms,
                ))
                .await;
            }

            if request.stream {
                chat_sse_response(
                    &success.plan,
                    request.include_stream_usage(),
                    success.transport,
                )
                .into_response()
            } else {
                Json(success.plan.chat_completions_json()).into_response()
            }
        }
        Ok(outcome) => fixed_response(outcome).await,
        Err(error) => error.into_response().into_response(),
    }
}
