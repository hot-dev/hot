//! The MCP Tasks extension (`io.modelcontextprotocol/tasks`): a client that
//! supports it can get a task instead of a tool's result, and asks for the
//! result later, also after it lost its connection.
//!
//! The runs of the call say how a task is doing. When the tool asks for the
//! client's input, its next call is another event of the same task.

use axum::response::{IntoResponse, Response};
use axum::{Json, http::StatusCode};
use chrono::{DateTime, SecondsFormat, Utc};
use hot::db::mcp_task::McpTask;
use hot::db::run::{Run, RunStatus};
use serde_json::{Map, Value as JsonValue, json};
use uuid::Uuid;

use super::mcp::{
    CallContext, CallError, INTERNAL_ERROR, INVALID_PARAMS, JsonRpcResponse, McpContext, Outcome,
    ProtocolContext, ProtocolEra, TASKS_EXTENSION, ToolAccess, ToolsCallParams,
    UNSUPPORTED_CLIENT_CAPABILITY, call_result, find_tool, json_rpc_http_response,
    mcp_service_caller, modern_result_meta, start_tool_call,
};
use super::mcp_oauth;
use crate::auth::AuthContext;
use crate::oauth::issuer::AccessToken;

/// How often to try a change that another request got ahead of.
const ATTEMPTS: usize = 5;

pub(super) fn is_method(method: &str) -> bool {
    matches!(method, "tasks/get" | "tasks/update" | "tasks/cancel")
}

/// The error for a client that did not say it supports tasks.
pub(super) fn missing_capability(id: Option<JsonValue>) -> Response {
    let required = json!({"requiredCapabilities": {"extensions": {(TASKS_EXTENSION): {}}}});
    json_rpc_http_response(
        StatusCode::BAD_REQUEST,
        id,
        UNSUPPORTED_CLIENT_CAPABILITY,
        "Missing required client capability",
        Some(required),
    )
}

/// The task for a call, to store if the call becomes one.
pub(super) fn new_task(
    call: &CallContext<'_>,
    access: &ToolAccess,
    params: &ToolsCallParams,
    event_id: Uuid,
) -> McpTask {
    McpTask::new(
        call.ctx.env.env_id,
        &call.ctx.service,
        caller(call.ctx, access.token.as_ref()),
        json!({
            "name": params.name,
            "arguments": params.arguments,
            "clientCapabilities": call.protocol.client_capabilities,
        }),
        event_id,
    )
}

/// Who a task belongs to. `None` for a caller without a credential.
fn caller(ctx: &McpContext, token: Option<&AccessToken>) -> Option<String> {
    if let Some(token) = token {
        return Some(json!([token.issuer, token.client_id, token.subject]).to_string());
    }
    let (auth, _) = ctx.auth.as_ref()?;
    Some(match auth {
        AuthContext::ApiKey(key) => format!("api-key:{}", key.api_key_id),
        AuthContext::Session { session, .. } => format!("session:{}", session.session_id),
        AuthContext::ServiceKey { service_key, .. } => {
            format!("service-key:{}", service_key.service_key_id)
        }
    })
}

/// How a task is doing.
#[derive(Debug, PartialEq)]
enum State {
    Working,
    /// The tool asks for the client's input. `requests` has what is not
    /// answered yet, by the tool's own keys.
    InputRequired {
        requests: Map<String, JsonValue>,
        request_state: Option<String>,
    },
    Completed(JsonValue),
    Failed(JsonValue),
    Cancelled(Option<String>),
}

impl State {
    fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Completed(_) | Self::Failed(_) | Self::Cancelled(_)
        )
    }
}

/// The key a client sees for a tool's request. A tool may ask for the same key
/// again in a later round, but a task must not use a key twice.
fn request_key(round: i32, key: &str) -> String {
    format!("{round}:{key}")
}

/// The fields of a task that every answer about it has.
fn task_object(task: &McpTask, status: &str, updated_at: DateTime<Utc>) -> Map<String, JsonValue> {
    let time = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Millis, true);
    // Most tasks end soon. Ask less often about the others.
    let long = Utc::now() - task.created_at > chrono::Duration::minutes(1);
    let fields = json!({
        "taskId": task.task_id,
        "status": status,
        "createdAt": time(task.created_at),
        "lastUpdatedAt": time(updated_at.max(task.created_at)),
        "ttlMs": (task.expires_at - task.created_at).num_milliseconds(),
        "pollIntervalMs": if long { 5000 } else { 1000 },
        "_meta": modern_result_meta(),
    });
    match fields {
        JsonValue::Object(fields) => fields,
        _ => Map::new(),
    }
}

/// The result of `tools/call` for a call that became a task.
pub(super) fn created(task: &McpTask) -> JsonValue {
    let mut result = task_object(task, "working", task.updated_at);
    result.insert("resultType".to_string(), json!("task"));
    JsonValue::Object(result)
}

/// The result of `tasks/get`.
fn described(task: &McpTask, state: State, updated_at: DateTime<Utc>) -> JsonValue {
    let (status, extra) = match state {
        State::Working => ("working", None),
        State::InputRequired { requests, .. } => {
            let requests: Map<String, JsonValue> = requests
                .into_iter()
                .map(|(key, request)| (request_key(task.round, &key), request))
                .collect();
            ("input_required", Some(("inputRequests", json!(requests))))
        }
        State::Completed(result) => ("completed", Some(("result", result))),
        State::Failed(error) => ("failed", Some(("error", error))),
        State::Cancelled(reason) => (
            "cancelled",
            reason.map(|reason| ("statusMessage", json!(reason))),
        ),
    };
    let mut result = task_object(task, status, updated_at);
    result.insert("resultType".to_string(), json!("complete"));
    if let Some((key, value)) = extra {
        result.insert(key.to_string(), value);
    }
    JsonValue::Object(result)
}

/// The text of a failed or cancelled run's result.
fn ending_text(result: Option<&JsonValue>) -> Option<String> {
    let result = result.filter(|result| !result.is_null())?;
    let message = result.pointer("/$val/msg").and_then(JsonValue::as_str);
    Some(message.map_or_else(|| result.to_string(), str::to_string))
}

/// The state of a task from the newest run of its newest call, and when it
/// changed. `run` has its result in full.
fn state(
    task: &McpTask,
    run: Option<&Run>,
    output_schema: Option<&JsonValue>,
) -> (State, DateTime<Utc>) {
    if let Some(error) = &task.error {
        return (State::Failed(error.0.clone()), task.updated_at);
    }
    let Some(run) = run else {
        return (State::Working, task.updated_at);
    };
    let changed = run.stop_time.unwrap_or(run.start_time).max(task.updated_at);
    let will_retry = || {
        run.info
            .as_ref()
            .is_some_and(|info| info.get("retry_run_id").is_some())
    };
    let outcome = match RunStatus::from_id(run.status_id) {
        Some(RunStatus::Succeeded) => Outcome::Stopped {
            result: run.result.clone(),
        },
        Some(RunStatus::Failed) if !will_retry() => Outcome::Failed {
            error: ending_text(run.result.as_ref()),
        },
        Some(RunStatus::Cancelled) => {
            return (State::Cancelled(ending_text(run.result.as_ref())), changed);
        }
        _ => return (State::Working, changed),
    };
    let protocol = ProtocolContext {
        era: ProtocolEra::Modern,
        log_level: None,
        client_capabilities: task.call.0["clientCapabilities"].clone(),
    };
    let state = match call_result(outcome, output_schema, &protocol) {
        Err(CallError {
            code,
            message,
            data,
        }) => {
            let mut error = json!({"code": code, "message": message});
            if let Some(data) = data {
                error["data"] = data;
            }
            State::Failed(error)
        }
        Ok(result) if result["resultType"] != "input_required" => State::Completed(result),
        // The tool waits for answers that will not come.
        Ok(_) if task.cancelled_at.is_some() => State::Cancelled(None),
        Ok(result) => State::InputRequired {
            requests: result["inputRequests"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, _)| task.input_responses.0.get(key.as_str()).is_none())
                .map(|(key, request)| (key.clone(), request.clone()))
                .collect(),
            request_state: result["requestState"].as_str().map(str::to_string),
        },
    };
    (state, changed)
}

/// Add a client's answers to those the task has. Answers to anything else
/// than an open request are ignored, as the spec asks for.
fn add_answers(
    task: &mut McpTask,
    open: &Map<String, JsonValue>,
    responses: &Map<String, JsonValue>,
) -> bool {
    let mut added = false;
    for key in open.keys() {
        if let (Some(response), Some(answers)) = (
            responses.get(&request_key(task.round, key)),
            task.input_responses.0.as_object_mut(),
        ) {
            answers.insert(key.clone(), response.clone());
            added = true;
        }
    }
    added
}

/// Answer a request about a task.
pub(super) async fn handle(
    call: &CallContext<'_>,
    method: &str,
    id: Option<JsonValue>,
    params: Option<JsonValue>,
) -> Result<Response, Response> {
    if !call.protocol.supports_tasks() {
        return Err(missing_capability(id));
    }
    let mut request = TaskRequest { call, id };
    let params = params.unwrap_or_default();
    let Some(task_id) = params["taskId"].as_str() else {
        return Err(request.invalid("taskId must be a string"));
    };
    let result = match method {
        "tasks/get" => request.get(task_id).await?,
        "tasks/update" => {
            let responses = params["inputResponses"]
                .as_object()
                .filter(|responses| responses.values().all(JsonValue::is_object))
                .ok_or_else(|| {
                    request.invalid("inputResponses must be an object of response objects")
                })?;
            request.update(task_id, responses).await?;
            json!({"resultType": "complete", "_meta": modern_result_meta()})
        }
        _ => {
            request.cancel(task_id).await?;
            json!({"resultType": "complete", "_meta": modern_result_meta()})
        }
    };
    Ok(Json(JsonRpcResponse::success(request.id.take(), result)).into_response())
}

struct TaskRequest<'a> {
    call: &'a CallContext<'a>,
    id: Option<JsonValue>,
}

impl TaskRequest<'_> {
    fn invalid(&self, message: &str) -> Response {
        json_rpc_http_response(
            StatusCode::BAD_REQUEST,
            self.id.clone(),
            INVALID_PARAMS,
            message,
            None,
        )
    }

    fn failed(&self, error: impl std::fmt::Display) -> Response {
        tracing::error!("MCP task request failed: {error}");
        json_rpc_http_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            self.id.clone(),
            INTERNAL_ERROR,
            "Failed to read the task",
            None,
        )
    }

    /// The caller's task, and its tool, which they must still be allowed to use.
    async fn find(&self, task_id: &str) -> Result<(McpTask, ToolAccess), Response> {
        let CallContext {
            db,
            conf,
            ctx,
            token,
            ..
        } = *self.call;
        let verified = match token {
            Some(_) => {
                let tools = mcp_oauth::service_tools(db, ctx).await?;
                mcp_oauth::service_caller(db, ctx, conf, token, &tools).await?
            }
            None => None,
        };
        let caller = caller(ctx, verified.as_ref().map(|verified| &verified.token));
        let task = match Uuid::parse_str(task_id) {
            Ok(task_id) => McpTask::get(
                db,
                &ctx.env.env_id,
                &ctx.service,
                caller.as_deref(),
                &task_id,
            )
            .await
            .map_err(|error| self.failed(error))?,
            Err(_) => None,
        };
        let Some(task) = task else {
            // A service that asks its callers to sign in answers nobody else.
            mcp_service_caller(db, conf, ctx, token).await?;
            return Err(json_rpc_http_response(
                StatusCode::OK,
                self.id.clone(),
                INVALID_PARAMS,
                "Task not found or expired",
                None,
            ));
        };
        let tool = task.call.0["name"].as_str().unwrap_or_default();
        let access = find_tool(self.call, &self.id, tool).await?;
        Ok((task, access))
    }

    async fn state(
        &self,
        task: &McpTask,
        access: &ToolAccess,
    ) -> Result<(State, DateTime<Utc>), Response> {
        let CallContext { db, blob_store, .. } = self.call;
        let mut run = Run::newest_of_event(db, &task.env_id, &task.event_id)
            .await
            .map_err(|error| self.failed(error))?;
        if let Some(run) = &mut run {
            let result = run.result.take();
            run.result =
                super::rehydrate_payload_json(db, blob_store.as_ref(), task.env_id, result).await;
        }
        Ok(state(
            task,
            run.as_ref(),
            access.tool.output_schema.as_ref(),
        ))
    }

    async fn get(&self, task_id: &str) -> Result<JsonValue, Response> {
        let (mut task, access) = self.find(task_id).await?;
        let (mut state, mut updated_at) = self.state(&task, &access).await?;
        if let State::InputRequired {
            requests,
            request_state,
        } = &state
            && requests.is_empty()
        {
            // The tool only wants to be called again, or the last answer came
            // when its next call could not start.
            let request_state = request_state.clone();
            self.call_again(&mut task, &access, request_state).await?;
            (state, updated_at) = (State::Working, task.updated_at);
        }
        Ok(described(&task, state, updated_at))
    }

    async fn update(
        &self,
        task_id: &str,
        responses: &Map<String, JsonValue>,
    ) -> Result<(), Response> {
        for _ in 0..ATTEMPTS {
            let (mut task, access) = self.find(task_id).await?;
            let State::InputRequired {
                requests,
                request_state,
            } = self.state(&task, &access).await?.0
            else {
                return Ok(());
            };
            if !add_answers(&mut task, &requests, responses) {
                return Ok(());
            }
            if !self.save(&mut task).await? {
                continue;
            }
            let answers = &task.input_responses.0;
            if requests.keys().all(|key| answers.get(key).is_some()) {
                self.call_again(&mut task, &access, request_state).await?;
            }
            return Ok(());
        }
        Err(self.failed("other requests kept changing it"))
    }

    async fn cancel(&self, task_id: &str) -> Result<(), Response> {
        let reason = "Cancelled by the client";
        let db = self.call.db;
        for _ in 0..ATTEMPTS {
            let (mut task, access) = self.find(task_id).await?;
            if task.cancelled_at.is_some() || self.state(&task, &access).await?.0.is_final() {
                return Ok(());
            }
            task.cancelled_at = Some(Utc::now());
            if !self.save(&mut task).await? {
                continue;
            }
            hot::db::CancelRequest::create(db, &task.env_id, &task.event_id, reason)
                .await
                .map_err(|error| self.failed(error))?;
            let run = Run::newest_of_event(db, &task.env_id, &task.event_id)
                .await
                .map_err(|error| self.failed(error))?;
            if let Some(run) = run
                && Run::cancel_pending_retry(db, &run.run_id, reason)
                    .await
                    .map_err(|error| self.failed(error))?
            {
                super::runs::publish_cancelled(Some(self.call.stream_pubsub), &run, reason).await;
            }
            return Ok(());
        }
        Err(self.failed("other requests kept changing it"))
    }

    async fn save(&self, task: &mut McpTask) -> Result<bool, Response> {
        task.save(self.call.db)
            .await
            .map_err(|error| self.failed(error))
    }

    /// Call the tool again, with the answers to what it asked for.
    async fn call_again(
        &self,
        task: &mut McpTask,
        access: &ToolAccess,
        request_state: Option<String>,
    ) -> Result<(), Response> {
        let before = task.clone();
        let params = ToolsCallParams {
            name: access.tool.name.clone(),
            arguments: Some(task.call.0["arguments"].clone()).filter(|value| !value.is_null()),
            input_responses: Some(task.input_responses.0.clone()),
            request_state,
        };
        // Change the task first, so only one request makes the call.
        task.event_id = Uuid::now_v7();
        task.round += 1;
        task.input_responses.0 = json!({});
        if !self.save(task).await? {
            return Ok(());
        }
        // `tasks/get` reads how it ends, so nothing listens for it here.
        let listen = false;
        match start_tool_call(self.call, &self.id, access, &params, task.event_id, listen).await {
            Ok(_) => Ok(()),
            Err(response) => {
                // The next `tasks/get` tries it again.
                task.event_id = before.event_id;
                task.round = before.round;
                task.input_responses = before.input_responses;
                self.save(task).await?;
                Err(response)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> McpTask {
        let call = json!({
            "name": "delete",
            "arguments": {},
            "clientCapabilities": {"elicitation": {}},
        });
        McpTask::new(Uuid::now_v7(), "files", None, call, Uuid::now_v7())
    }

    fn run(status: RunStatus, result: JsonValue) -> Run {
        Run {
            run_id: Uuid::now_v7(),
            env_id: Uuid::now_v7(),
            stream_id: Uuid::now_v7(),
            build_id: None,
            run_type_id: 1,
            run_type: "call".to_string(),
            origin_run_id: None,
            event_id: None,
            start_time: Utc::now(),
            stop_time: None,
            status_id: status.as_id(),
            status: status.as_str().to_string(),
            by_user_id: None,
            result: Some(result).filter(|result| !result.is_null()),
            info: None,
            project_id: None,
            project_name: None,
            event_fn: None,
            retry_attempt: 0,
            next_retry_at: None,
            queued_at: None,
            access_id: None,
            event_handler_fn: None,
            agent_type: None,
        }
    }

    fn question(message: &str) -> JsonValue {
        json!({"method": "elicitation/create", "params": {"message": message}})
    }

    #[test]
    fn the_newest_run_says_how_a_task_is_doing() {
        let task = task();
        let of = |run: &Run| state(&task, Some(run), None).0;
        assert_eq!(state(&task, None, None).0, State::Working);
        assert_eq!(of(&run(RunStatus::Running, json!(null))), State::Working);
        assert_eq!(
            of(&run(RunStatus::PendingRetry, json!(null))),
            State::Working
        );

        let State::Completed(result) = of(&run(RunStatus::Succeeded, json!("done"))) else {
            panic!("not completed")
        };
        assert_eq!(result["content"][0]["text"], "\"done\"");
        assert_eq!(result["resultType"], "complete");

        // A tool that failed completed its task, with an error.
        let failure = json!({"$type": "::hot::run/Failure", "$val": {"msg": "No", "err": null}});
        let mut failed = run(RunStatus::Failed, failure);
        let State::Completed(result) = of(&failed) else {
            panic!("not completed")
        };
        assert_eq!(
            (&result["isError"], &result["content"][0]["text"]),
            (&json!(true), &json!("No"))
        );
        failed.info = Some(json!({"retry_run_id": Uuid::now_v7()}));
        assert_eq!(of(&failed), State::Working);

        let cancelled = json!({"$type": "::hot::run/Cancellation", "$val": {"msg": "Stop"}});
        assert_eq!(
            of(&run(RunStatus::Cancelled, cancelled)),
            State::Cancelled(Some("Stop".to_string()))
        );
    }

    #[test]
    fn a_result_that_breaks_the_protocol_fails_the_task() {
        let task = task();
        let schema = json!({"type": "integer"});
        let State::Failed(error) = state(
            &task,
            Some(&run(RunStatus::Succeeded, json!("text"))),
            Some(&schema),
        )
        .0
        else {
            panic!("not failed")
        };
        assert_eq!(error["code"], INTERNAL_ERROR);
        let sampling = json!({"resultType": "input_required", "inputRequests": {
            "a": {"method": "sampling/createMessage", "params": {"messages": [], "maxTokens": 1}}
        }});
        let State::Failed(error) = state(&task, Some(&run(RunStatus::Succeeded, sampling)), None).0
        else {
            panic!("not failed")
        };
        assert_eq!(error["code"], UNSUPPORTED_CLIENT_CAPABILITY);
        assert!(error["data"]["requiredCapabilities"]["sampling"].is_object());
    }

    #[test]
    fn answers_go_to_the_open_requests_of_this_round() {
        let mut task = task();
        let result = json!({
            "resultType": "input_required",
            "inputRequests": {"sure": question("Sure?"), "why": question("Why?")},
            "requestState": "s1",
        });
        let run = run(RunStatus::Succeeded, result);
        let open = |task: &McpTask| match state(task, Some(&run), None).0 {
            State::InputRequired { requests, .. } => requests,
            other => panic!("{other:?}"),
        };
        let answer = |key: &str| match json!({(key): {"action": "accept"}}) {
            JsonValue::Object(answers) => answers,
            _ => unreachable!(),
        };
        let requests = open(&task);
        let shown = described(&task, state(&task, Some(&run), None).0, Utc::now());
        assert_eq!(shown["status"], "input_required");
        assert_eq!(
            shown["inputRequests"]["0:sure"]["params"]["message"],
            "Sure?"
        );
        assert!(shown.get("requestState").is_none());

        // Not the key the client got, and one of another round.
        assert!(!add_answers(&mut task, &requests, &answer("sure")));
        assert!(!add_answers(&mut task, &requests, &answer("1:sure")));
        assert!(add_answers(&mut task, &requests, &answer("0:sure")));
        let requests = open(&task);
        assert_eq!(requests.keys().collect::<Vec<_>>(), ["why"]);
        assert!(!add_answers(&mut task, &requests, &answer("0:sure")));
        assert!(add_answers(&mut task, &requests, &answer("0:why")));
        assert!(open(&task).is_empty());

        task.cancelled_at = Some(Utc::now());
        assert_eq!(state(&task, Some(&run), None).0, State::Cancelled(None));
    }

    #[test]
    fn a_new_task_is_working_and_has_whole_milliseconds() {
        let task = task();
        let result = created(&task);
        assert_eq!(
            (&result["resultType"], &result["status"]),
            (&json!("task"), &json!("working"))
        );
        assert_eq!(result["ttlMs"], 86_400_000);
        assert_eq!(result["pollIntervalMs"], 1000);
        assert_eq!(result["taskId"], json!(task.task_id));
    }
}
