pub mod defaults;
pub mod failures;
pub mod plan;
pub mod scenario;

use self::defaults::{build_default_chat_plan, build_default_response_plan};
use self::failures::{ExecutionOutcome, SuccessOutcome, TransportOptions};
use self::plan::ResponsePlan;
use self::scenario::{RequestContext, Scenario};
use crate::openai::models::{
    lenient_chat_text, lenient_responses_text, ChatCompletionsRequest, OpenAiError,
    ResponsesRequest, ToolChoiceMode,
};
use crate::state::{AppState, NamespaceKey};
use serde_json::Value;

/// Answers with a script that carries its own response, when the first
/// matching scenario has one. Such an answer does not need the request to
/// pass the twin's validation, so a test can script an answer to any request
/// that the real API, or a gateway with its own extensions, accepts.
pub(crate) fn execute_fixed_response(
    state: &AppState,
    namespace: &NamespaceKey,
    endpoint: &str,
    body: &[u8],
    request_hash: Option<String>,
) -> Option<ExecutionOutcome> {
    let request: Value = serde_json::from_slice(body).ok()?;
    let (input_text, instructions_text) = if endpoint == "responses" {
        lenient_responses_text(&request)
    } else {
        lenient_chat_text(&request)
    };
    let context = RequestContext {
        endpoint: endpoint.to_owned(),
        model: request["model"].as_str().unwrap_or_default().to_owned(),
        stream: request["stream"] == true,
        metadata: if endpoint == "responses" {
            request["metadata"].as_object().cloned().unwrap_or_default()
        } else {
            serde_json::Map::new()
        },
        input_text,
        instructions_text,
        request_hash,
    };
    let scenario =
        state.take_matching_scenario_if(namespace, &context, Scenario::has_fixed_response)?;
    state.log_request(namespace, context, scenario.scenario_id.clone());
    // Every scripted answer uses up an ID, so later generated IDs stay stable.
    state.next_response_id(namespace);
    Some(scenario.execute_for_evaluation())
}

pub fn execute_responses_request(
    state: &AppState,
    namespace: &NamespaceKey,
    request: &ResponsesRequest,
    request_hash: Option<String>,
) -> Result<ExecutionOutcome, OpenAiError> {
    request.validate()?;
    let context = responses_context("responses", request, request_hash);
    let scenario = state.take_matching_scenario(namespace, &context);
    let unmatched_error = (scenario.is_none() && state.requires_scenario())
        .then(|| OpenAiError::scenario_not_found(&context.endpoint, &context.model));
    state.log_request(
        namespace,
        context,
        scenario
            .as_ref()
            .and_then(|scenario| scenario.scenario_id.clone()),
    );
    if let Some(error) = unmatched_error {
        return Err(error);
    }

    if let Some(scenario) = scenario {
        return match scenario.execute_for_responses(state.next_response_id(namespace), request) {
            ExecutionOutcome::Success(success) => Ok(ExecutionOutcome::Success(
                enforce_tool_choice(request.tool_choice_mode(), success)?,
            )),
            outcome => Ok(outcome),
        };
    }

    Ok(ExecutionOutcome::Success(enforce_tool_choice(
        request.tool_choice_mode(),
        SuccessOutcome {
            plan: build_default_response_plan(state.next_response_id(namespace), request),
            transport: TransportOptions::default(),
        },
    )?))
}

/// Executes a scenario for the Responses input-token endpoint when one matches.
///
/// Without a scenario, the caller can use the deterministic token-count
/// fallback. Scripted utility calls do not advance the generation response ID.
pub fn execute_input_tokens_request(
    state: &AppState,
    namespace: &NamespaceKey,
    request: &ResponsesRequest,
    request_hash: Option<String>,
) -> Result<Option<ExecutionOutcome>, OpenAiError> {
    request.validate()?;
    let context = responses_context("responses.input_tokens", request, request_hash);
    let scenario = state.take_matching_scenario(namespace, &context);
    if scenario.is_some() {
        state.log_request(
            namespace,
            context,
            scenario
                .as_ref()
                .and_then(|scenario| scenario.scenario_id.clone()),
        );
    }

    Ok(scenario.map(|scenario| scenario.execute_for_responses(0, request)))
}

pub fn execute_chat_request(
    state: &AppState,
    namespace: &NamespaceKey,
    request: &ChatCompletionsRequest,
    request_hash: Option<String>,
) -> Result<ExecutionOutcome, OpenAiError> {
    request.validate()?;
    let context = RequestContext {
        endpoint: "chat.completions".to_owned(),
        model: request.model.clone(),
        stream: request.stream,
        metadata: serde_json::Map::new(),
        input_text: request.extract_scenario_text(),
        instructions_text: request.extract_instruction_text(),
        request_hash,
    };
    let scenario = state.take_matching_scenario(namespace, &context);
    let unmatched_error = (scenario.is_none() && state.requires_scenario())
        .then(|| OpenAiError::scenario_not_found(&context.endpoint, &context.model));
    state.log_request(
        namespace,
        context,
        scenario
            .as_ref()
            .and_then(|scenario| scenario.scenario_id.clone()),
    );
    if let Some(error) = unmatched_error {
        return Err(error);
    }

    if let Some(scenario) = scenario {
        return match scenario.execute_for_chat(state.next_response_id(namespace), request) {
            ExecutionOutcome::Success(success) => Ok(ExecutionOutcome::Success(
                enforce_tool_choice(request.tool_choice_mode(), success)?,
            )),
            outcome => Ok(outcome),
        };
    }

    Ok(ExecutionOutcome::Success(enforce_tool_choice(
        request.tool_choice_mode(),
        SuccessOutcome {
            plan: build_default_chat_plan(
                state.next_response_id(namespace),
                request.model.clone(),
                &request.extract_user_text(),
                request.response_format(),
                request.reasoning_requested(),
            ),
            transport: TransportOptions::default(),
        },
    )?))
}

/// Replays a recorded evaluation exchange: the Vercel AI Gateway's
/// `evaluation` endpoint or TypeSafe's `systemone`.
///
/// The request body is opaque to the engine: neither endpoint has a
/// canonical plan or a deterministic fallback, so an unmatched request is
/// always `scenario_not_found`. The caller names the scenario `endpoint`,
/// supplies `model` from wherever its protocol carries it, and chooses the
/// `input_text` that `input_contains` matches and the request log records.
pub fn execute_evaluation_request(
    state: &AppState,
    namespace: &NamespaceKey,
    endpoint: &str,
    model: &str,
    input_text: String,
    request_hash: Option<String>,
) -> Result<ExecutionOutcome, OpenAiError> {
    let context = RequestContext {
        endpoint: endpoint.to_owned(),
        model: model.to_owned(),
        stream: false,
        metadata: serde_json::Map::new(),
        input_text,
        instructions_text: String::new(),
        request_hash,
    };
    let scenario = state.take_matching_scenario(namespace, &context);
    let unmatched_error = OpenAiError::scenario_not_found(&context.endpoint, &context.model);
    state.log_request(
        namespace,
        context,
        scenario
            .as_ref()
            .and_then(|scenario| scenario.scenario_id.clone()),
    );
    scenario
        .map(|scenario| scenario.execute_for_evaluation())
        .ok_or(unmatched_error)
}

fn responses_context(
    endpoint: &str,
    request: &ResponsesRequest,
    request_hash: Option<String>,
) -> RequestContext {
    RequestContext {
        endpoint: endpoint.to_owned(),
        model: request.model.clone(),
        stream: request.stream,
        metadata: request.metadata.clone(),
        input_text: request.extract_user_text(),
        instructions_text: request.extract_instruction_text(),
        request_hash,
    }
}

fn enforce_tool_choice(
    tool_choice: Option<ToolChoiceMode>,
    success: SuccessOutcome,
) -> Result<SuccessOutcome, OpenAiError> {
    validate_tool_choice_against_plan(tool_choice, &success.plan)?;
    Ok(success)
}

fn validate_tool_choice_against_plan(
    tool_choice: Option<ToolChoiceMode>,
    plan: &ResponsePlan,
) -> Result<(), OpenAiError> {
    match tool_choice {
        None | Some(ToolChoiceMode::Auto) => Ok(()),
        Some(ToolChoiceMode::NoTool) if plan.tool_calls.is_empty() => Ok(()),
        Some(ToolChoiceMode::NoTool) => Err(OpenAiError::invalid_request(
            "tool_choice",
            "tool_choice forbids tool calls for this request",
        )),
        Some(ToolChoiceMode::Required) if !plan.tool_calls.is_empty() => Ok(()),
        Some(ToolChoiceMode::Required) => Err(OpenAiError::invalid_request(
            "tool_choice",
            "tool_choice required a tool call but none was planned",
        )),
        Some(ToolChoiceMode::Function(name))
            if plan
                .tool_calls
                .iter()
                .any(|tool_call| tool_call.name == name) =>
        {
            Ok(())
        }
        Some(ToolChoiceMode::Function(name)) => Err(OpenAiError::invalid_request(
            "tool_choice",
            &format!("tool_choice requested function `{name}` but it was not planned"),
        )),
    }
}
