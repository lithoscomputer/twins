//! Scripts that carry their own response answer any matching request.

mod common;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use twin_openai::state::AppState;

fn raw_scenario(endpoint: &str, input_contains: &str) -> Value {
    json!({
        "scenarios": [{
            "matcher": { "endpoint": endpoint, "input_contains": input_contains },
            "script": { "kind": "raw", "status": 200, "chunks": [{ "kind": "text", "text": "scripted" }] }
        }]
    })
}

#[tokio::test]
async fn a_raw_script_answers_a_chat_request_that_a_generated_answer_rejects() {
    let server = common::spawn_server().await.expect("server should start");
    let request = json!({
        "model": "gpt-test",
        "messages": [
            { "role": "assistant", "content": null, "vendor_field": 1, "tool_calls": [
                { "id": "call_1", "type": "function", "function": { "name": "lookup", "arguments": "" } }
            ]},
            { "role": "tool", "tool_call_id": "call_1", "content": [{ "type": "text", "text": "tool  result" }] },
            { "role": "user", "name": "sam", "content": "marker" }
        ],
        "response_format": { "type": "json_schema", "json_schema": { "name": "x", "schema": { "type": "array" } } }
    });

    let rejected = server.post_chat(request.clone()).await;
    assert_eq!(rejected.status(), 400);

    server
        .enqueue_scenarios(raw_scenario("chat.completions", "tool result marker"))
        .await;
    let answered = server.post_chat(request).await;
    assert_eq!(answered.status(), 200);
    assert_eq!(answered.text().await.expect("body"), "scripted");
}

#[tokio::test]
async fn a_raw_script_answers_a_responses_request_that_a_generated_answer_rejects() {
    let server = common::spawn_server().await.expect("server should start");
    let request = json!({
        "model": "gpt-test",
        "input": [
            { "type": "function_call_output", "call_id": "unknown", "output": "tool result" },
            { "role": "assistant", "content": [{ "type": "output_text", "text": "not input" }] },
            { "role": "user", "content": [{ "type": "input_text", "text": "marker", "vendor_field": 1 }] }
        ]
    });

    let rejected = server.post_responses(request.clone()).await;
    assert_eq!(rejected.status(), 400);

    server
        .enqueue_scenarios(raw_scenario("responses", "tool result marker"))
        .await;
    let answered = server.post_responses(request).await;
    assert_eq!(answered.status(), 200);
    assert_eq!(answered.text().await.expect("body"), "scripted");
}

#[tokio::test]
async fn a_success_script_still_requires_a_valid_request_and_is_not_spent_by_an_invalid_one() {
    let server = common::spawn_server().await.expect("server should start");
    server
        .enqueue_scenarios(json!({
            "scenarios": [{
                "matcher": { "endpoint": "chat.completions" },
                "script": { "kind": "success", "response_text": "generated" }
            }]
        }))
        .await;

    let invalid = server
        .post_chat(json!({ "model": "gpt-test", "messages": [] }))
        .await;
    assert_eq!(invalid.status(), 400);
    let valid = server
        .post_chat(
            json!({ "model": "gpt-test", "messages": [{ "role": "user", "content": "hi" }] }),
        )
        .await;
    let body = valid.json::<Value>().await.expect("json");
    assert_eq!(body["choices"][0]["message"]["content"], "generated");
}

async fn stream_items(chunks: Value) -> reqwest::Result<Vec<reqwest::Result<Vec<u8>>>> {
    let server = common::spawn_server().await.expect("server should start");
    server
        .enqueue_scenarios(json!({
            "scenarios": [{
                "matcher": { "endpoint": "chat.completions" },
                "script": { "kind": "raw", "status": 200, "chunks": chunks }
            }]
        }))
        .await;
    let response = server
        .auth_client
        .post(format!("{}/v1/chat/completions", server.base_url))
        .json(&json!({ "model": "gpt-test", "messages": [{ "role": "user", "content": "hi" }] }))
        .send()
        .await?;
    Ok(response
        .bytes_stream()
        .map(|item| item.map(|bytes| bytes.to_vec()))
        .collect()
        .await)
}

#[tokio::test]
async fn a_dropped_connection_delivers_every_earlier_chunk() {
    // Without a flush the loss depends on scheduling, so try many times.
    for _ in 0..50 {
        let mut items = stream_items(json!([
            { "kind": "text", "text": "first " },
            { "kind": "text", "text": "second" },
            { "kind": "error", "message": "dropped" }
        ]))
        .await
        .expect("the response should start");

        assert!(items.pop().expect("an item").is_err());
        let received: Vec<u8> = items
            .into_iter()
            .flat_map(|item| item.expect("chunk"))
            .collect();
        assert_eq!(received, b"first second");
    }
}

#[tokio::test]
async fn a_drop_as_the_first_action_sends_no_response() {
    let error = stream_items(json!([{ "kind": "error", "message": "dropped" }]))
        .await
        .expect_err("there should be no response");
    assert!(error.is_request(), "unexpected error: {error:?}");
}

#[tokio::test]
async fn in_memory_scenarios_are_a_startup_template() {
    let scenarios: twin_openai::engine::scenario::ScenarioEnvelope =
        serde_json::from_value(raw_scenario("chat.completions", "marker")).expect("scenarios");
    let state = AppState::with_scenarios(common::test_config(), scenarios.scenarios)
        .expect("state should build");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let origin = format!("http://{}", listener.local_addr().expect("address"));
    let app = twin_openai::app::router(state).expect("router");
    tokio::spawn(async move { axum::serve(listener, app).await });

    let client = common::test_http_client().expect("client");
    let ask = || async {
        client
            .post(format!("{origin}/v1/chat/completions"))
            .bearer_auth("key")
            .json(&json!({ "model": "gpt-test", "messages": [{ "role": "user", "content": "marker" }] }))
            .send()
            .await
            .expect("response")
            .status()
            .as_u16()
    };
    assert_eq!(ask().await, 200);
    assert_ne!(ask().await, 200, "the template should be strict once spent");
    client
        .post(format!("{origin}/__admin/reset"))
        .bearer_auth("key")
        .send()
        .await
        .expect("reset");
    assert_eq!(ask().await, 200);
}
