use super::auth::Caller;
use super::error::{ErrorBody, ServeError};
use super::plans::{valid_jti, MAX_JTI};
use super::{AppState, DeltaSink};
use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use dive_core::run::RunToken;
use dive_core::store::{EntryBody, NewEntry, RunMeta, RunStatus};
use dive_core::{EventSink, TeeSink};
use dive_llm::types::ChatMessage;
use dive_runtime::ops::chat::{self as ops, AgentInfo, StartTurn, TurnFailure, Turning};
use dive_runtime::ops::run::RunControl;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use utoipa::ToSchema;

pub const MODELS_SCOPE: &str = "models:read";

pub const CONVERSATIONS_SCOPE: &str = "conversations:write";

#[derive(Debug, Serialize, ToSchema)]
pub struct ModelBody {
    #[schema(example = "support")]
    pub id: String,
    #[schema(example = "model")]
    pub object: String,
    pub created: i64,
    #[schema(example = "app")]
    pub owned_by: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_version: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ModelList {
    #[schema(example = "list")]
    pub object: String,
    pub data: Vec<ModelBody>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ConversationRequest {
    #[schema(value_type = Option<Object>)]
    pub metadata: Option<Value>,
    #[schema(value_type = Option<Vec<Object>>)]
    pub items: Option<Vec<Value>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ConversationBody {
    #[schema(example = "a91e04c2b7d1")]
    pub id: String,
    #[schema(example = "conversation")]
    pub object: String,
    pub created_at: i64,
    #[schema(value_type = Object)]
    pub metadata: Value,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ResponseRequest {
    #[schema(example = "support")]
    pub model: Option<String>,
    #[schema(value_type = Object, example = json!("Where is my order?"))]
    pub input: Option<Value>,
    #[schema(value_type = Object, example = json!("a91e04c2b7d1"))]
    pub conversation: Option<Value>,
    #[serde(default)]
    pub stream: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ResponseBody {
    pub id: String,
    #[schema(example = "response")]
    pub object: String,
    pub created_at: i64,
    #[schema(example = "completed")]
    pub status: String,
    #[schema(example = "support")]
    pub model: String,
    #[schema(value_type = Vec<Object>)]
    pub output: Vec<Value>,
    #[schema(value_type = Option<Object>)]
    pub error: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub usage: Option<Value>,
    #[schema(value_type = Object)]
    pub conversation: Value,
}

fn owner_of(state: &AppState, agent: &AgentInfo) -> String {
    match agent.catalog_version {
        Some(_) => "tenant".to_string(),
        None => state
            .runtime
            .config
            .identity
            .deployment
            .clone()
            .unwrap_or_else(|| "dive".to_string()),
    }
}

#[utoipa::path(
    get,
    path = "/v1/models",
    tag = "chat",
    security(("run_token" = ["models:read"])),
    responses(
        (status = 200, description = "Every agent you can chat with, as OpenAI models", body = ModelList),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
    )
)]
pub async fn models(
    State(state): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<ModelList>, ServeError> {
    caller.claims.require(MODELS_SCOPE)?;
    let runtime = state.tenant_view(&caller.claims).await?;
    let data = ops::agents(&runtime)
        .into_iter()
        .map(|agent| ModelBody {
            owned_by: owner_of(&state, &agent),
            id: agent.name,
            object: "model".into(),
            created: 0,
            description: agent.description,
            catalog_version: agent.catalog_version,
        })
        .collect();
    Ok(Json(ModelList {
        object: "list".into(),
        data,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/conversations",
    tag = "chat",
    request_body = ConversationRequest,
    security(("run_token" = ["conversations:write"])),
    responses(
        (status = 200, description = "The conversation, a new chat session for the token's tenant and user", body = ConversationBody),
        (status = 400, description = "bad_request", body = ErrorBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
    )
)]
pub async fn create_conversation(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    body: Bytes,
) -> Result<Json<ConversationBody>, ServeError> {
    let claims = &caller.claims;
    claims.require(CONVERSATIONS_SCOPE)?;
    let request: ConversationRequest = if body.iter().all(u8::is_ascii_whitespace) {
        ConversationRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|error| ServeError::BadRequest(error.to_string()))?
    };
    if request
        .items
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        return Err(ServeError::BadRequest(
            "a conversation starts empty; send its first message to /v1/responses".into(),
        ));
    }
    let identity =
        dive_runtime::identity::serve(&state.runtime.config.identity, &claims.sub, &claims.tenant)
            .map_err(|error| ServeError::Internal(error.into()))?;
    let meta = ops::create(state.store.as_ref(), &identity).await?;
    Ok(Json(ConversationBody {
        id: meta.id,
        object: "conversation".into(),
        created_at: meta.created_at / 1000,
        metadata: request
            .metadata
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
    }))
}

fn conversation_id(value: Option<&Value>) -> Result<String, ServeError> {
    let id = match value {
        Some(Value::String(id)) => Some(id.as_str()),
        Some(Value::Object(object)) => object.get("id").and_then(Value::as_str),
        _ => None,
    };
    id.filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            ServeError::BadRequest("the body needs the `conversation` the turn continues".into())
        })
}

fn part_text(part: &Value) -> Result<&str, ServeError> {
    match part.get("type").and_then(Value::as_str) {
        Some("input_text") | Some("text") => part
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ServeError::BadRequest("an input_text part needs its `text`".into())),
        Some(other) => Err(ServeError::BadRequest(format!(
            "input parts of type {other} aren't supported; send input_text"
        ))),
        None => Err(ServeError::BadRequest(
            "each content part needs a `type`".into(),
        )),
    }
}

fn item_text(item: &Value) -> Result<String, ServeError> {
    match item.get("type").and_then(Value::as_str) {
        None | Some("message") => {}
        Some(other) => {
            return Err(ServeError::BadRequest(format!(
                "input items of type {other} aren't supported; send user messages"
            )))
        }
    }
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return Err(ServeError::BadRequest(
            "only user messages can be sent; the conversation holds the rest".into(),
        ));
    }
    match item.get("content") {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(parts)) => Ok(parts
            .iter()
            .map(part_text)
            .collect::<Result<Vec<_>, _>>()?
            .join("\n\n")),
        _ => Err(ServeError::BadRequest(
            "a message needs its `content`".into(),
        )),
    }
}

pub fn input_text(input: Option<&Value>) -> Result<String, ServeError> {
    let text = match input {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(item_text)
            .collect::<Result<Vec<_>, _>>()?
            .join("\n\n"),
        _ => {
            return Err(ServeError::BadRequest(
                "the body needs an `input`: a string or a list of user messages".into(),
            ))
        }
    };
    if text.trim().is_empty() {
        return Err(ServeError::BadRequest("the input is empty".into()));
    }
    Ok(text)
}

fn refused(failure: TurnFailure) -> ServeError {
    match failure {
        TurnFailure::NoConversation(_) | TurnFailure::NoAgent(_) => {
            ServeError::NotFound(failure.to_string())
        }
        TurnFailure::OtherTenant(_) => ServeError::Forbidden(failure.to_string()),
        TurnFailure::Busy { run, session } => ServeError::TurnInProgress { run, session },
        TurnFailure::Duplicate { run, session } => ServeError::Duplicate { run, session },
        TurnFailure::JtiTaken => ServeError::JtiTaken,
        TurnFailure::Internal(error) => ServeError::Internal(error),
    }
}

pub enum Feed {
    Delta(String),
    Entry(Box<NewEntry>),
    Dive(&'static str, Value),
}

struct FeedSink {
    feed: mpsc::UnboundedSender<Feed>,
}

impl FeedSink {
    fn dive(&self, kind: &'static str, data: Value) {
        let _ = self.feed.send(Feed::Dive(kind, data));
    }
}

impl EventSink for FeedSink {
    fn text_delta(&self, text: &str) {
        if !text.is_empty() {
            let _ = self.feed.send(Feed::Delta(text.to_string()));
        }
    }

    fn handoff(&self, from: &str, to: &str, back: bool) {
        self.dive(
            "dive.handoff",
            json!({"from": from, "to": to, "transfer_back": back}),
        );
    }

    fn subagent_started(&self, _run: u64, agent: &str, caller: &str, input: &Value) {
        self.dive(
            "dive.subagent.started",
            json!({"agent": agent, "caller": caller, "input": input}),
        );
    }

    fn subagent_finished(
        &self,
        _run: u64,
        agent: &str,
        output: &Value,
        is_error: bool,
        _elapsed: Duration,
    ) {
        self.dive(
            "dive.subagent.finished",
            json!({"agent": agent, "output": output, "is_error": is_error}),
        );
    }

    fn step_started(&self, call_stack: &[String], path: &str, tool: &str, input: &Value) {
        self.dive(
            "dive.plan_step.started",
            json!({"path": dive_core::run::step_path(call_stack, path), "tool": tool, "input": input}),
        );
    }

    fn step_finished(
        &self,
        call_stack: &[String],
        path: &str,
        tool: &str,
        result: &Value,
        is_error: bool,
        _elapsed: Duration,
    ) {
        self.dive(
            "dive.plan_step.finished",
            json!({"path": dive_core::run::step_path(call_stack, path), "tool": tool, "output": result, "is_error": is_error}),
        );
    }
}

struct OpenText {
    index: usize,
    id: String,
    text: String,
}

pub struct Translator {
    run: String,
    pub output: Vec<Value>,
    open: Option<OpenText>,
    sequence: u64,
}

fn message_item(id: &str, text: &str, status: &str) -> Value {
    let content = if status == "completed" {
        json!([{"type": "output_text", "text": text, "annotations": []}])
    } else {
        json!([])
    };
    json!({"id": id, "type": "message", "status": status, "role": "assistant", "content": content})
}

fn output_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

impl Translator {
    pub fn new(run: &str) -> Self {
        Self {
            run: run.to_string(),
            output: Vec::new(),
            open: None,
            sequence: 0,
        }
    }

    fn event(&mut self, kind: &str, mut data: Map<String, Value>) -> (String, Value) {
        data.insert("type".into(), json!(kind));
        data.insert("sequence_number".into(), json!(self.sequence));
        self.sequence += 1;
        (kind.to_string(), Value::Object(data))
    }

    fn fields(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    pub fn emit(&mut self, kind: &str, data: Value) -> (String, Value) {
        self.event(kind, Self::fields(data))
    }

    fn open(&mut self, events: &mut Vec<(String, Value)>) {
        if self.open.is_some() {
            return;
        }
        let index = self.output.len();
        let id = format!("msg_{}_{index}", self.run);
        self.output.push(message_item(&id, "", "in_progress"));
        events.push(self.emit(
            "response.output_item.added",
            json!({"output_index": index, "item": message_item(&id, "", "in_progress")}),
        ));
        events.push(self.emit(
            "response.content_part.added",
            json!({"item_id": id, "output_index": index, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}}),
        ));
        self.open = Some(OpenText {
            index,
            id,
            text: String::new(),
        });
    }

    fn append(&mut self, text: &str, events: &mut Vec<(String, Value)>) {
        self.open(events);
        let Some(open) = self.open.as_mut() else {
            return;
        };
        open.text.push_str(text);
        let (id, index) = (open.id.clone(), open.index);
        events.push(self.emit(
            "response.output_text.delta",
            json!({"item_id": id, "output_index": index, "content_index": 0, "delta": text}),
        ));
    }

    fn close(&mut self, text: Option<&str>, events: &mut Vec<(String, Value)>) {
        let Some(open) = self.open.take() else {
            return;
        };
        let text = text.unwrap_or(&open.text).to_string();
        let item = message_item(&open.id, &text, "completed");
        self.output[open.index] = item.clone();
        events.push(self.emit(
            "response.output_text.done",
            json!({"item_id": open.id, "output_index": open.index, "content_index": 0, "text": text}),
        ));
        events.push(self.emit(
            "response.content_part.done",
            json!({"item_id": open.id, "output_index": open.index, "content_index": 0, "part": {"type": "output_text", "text": text, "annotations": []}}),
        ));
        events.push(self.emit(
            "response.output_item.done",
            json!({"output_index": open.index, "item": item}),
        ));
    }

    pub fn delta(&mut self, text: &str) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        self.append(text, &mut events);
        events
    }

    fn whole(&mut self, item: Value, events: &mut Vec<(String, Value)>) {
        let index = self.output.len();
        self.output.push(item.clone());
        let mut added = item.clone();
        if added.get("type").and_then(Value::as_str) == Some("function_call") {
            added["status"] = json!("in_progress");
            added["arguments"] = json!("");
        }
        events.push(self.emit(
            "response.output_item.added",
            json!({"output_index": index, "item": added}),
        ));
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            events.push(self.emit(
                "response.function_call_arguments.done",
                json!({"item_id": item["id"], "output_index": index, "arguments": item["arguments"]}),
            ));
        }
        events.push(self.emit(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        ));
    }

    pub fn entry(&mut self, entry: &NewEntry) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        if !entry.path.is_empty() {
            return events;
        }
        let EntryBody::Message { message } = &entry.body else {
            return events;
        };
        match message {
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            } => {
                let text = content.as_deref().filter(|text| !text.is_empty());
                match (text, self.open.is_some()) {
                    (_, true) => self.close(text, &mut events),
                    (Some(text), false) => {
                        self.append(text, &mut events);
                        self.close(Some(text), &mut events);
                    }
                    (None, false) => {}
                }
                for call in tool_calls {
                    let index = self.output.len();
                    let item = json!({
                        "id": format!("fc_{}_{index}", self.run),
                        "type": "function_call",
                        "status": "completed",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": output_string(&call.arguments),
                    });
                    self.whole(item, &mut events);
                }
            }
            ChatMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                self.close(None, &mut events);
                let index = self.output.len();
                let item = json!({
                    "id": format!("fco_{}_{index}", self.run),
                    "type": "function_call_output",
                    "status": "completed",
                    "call_id": tool_call_id,
                    "output": output_string(content),
                });
                self.whole(item, &mut events);
            }
            ChatMessage::User { .. } => {}
        }
        events
    }

    pub fn finish(&mut self) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        self.close(None, &mut events);
        events
    }
}

fn usage_of(run_usage: Option<&Value>) -> Option<Value> {
    let usage = run_usage?;
    let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cached = number("cache_read_input_tokens");
    let input = number("input_tokens") + number("cache_creation_input_tokens") + cached;
    let output = number("output_tokens");
    Some(json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": input + output,
    }))
}

fn status_name(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Completed => "completed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Running | RunStatus::Queued | RunStatus::Suspended => "in_progress",
        _ => "failed",
    }
}

pub struct Shape<'a> {
    pub run: &'a str,
    pub session: &'a str,
    pub model: &'a str,
    pub created_at: i64,
}

pub fn response(
    shape: &Shape,
    status: &str,
    output: Vec<Value>,
    error: Option<Value>,
    usage: Option<Value>,
) -> Value {
    serde_json::to_value(ResponseBody {
        id: shape.run.to_string(),
        object: "response".into(),
        created_at: shape.created_at,
        status: status.to_string(),
        model: shape.model.to_string(),
        output,
        error,
        usage,
        conversation: json!({"id": shape.session}),
    })
    .unwrap_or(Value::Null)
}

async fn finished(state: &AppState, meta: &RunMeta, model: &str) -> Result<Value, ServeError> {
    let meta = state
        .store
        .get_run(&meta.id)
        .await?
        .unwrap_or_else(|| meta.clone());
    let entries = state
        .store
        .load_entries(&meta.session, Some(meta.first_seq.saturating_sub(1)))
        .await?;
    let mut translator = Translator::new(&meta.id);
    let mut ended = None;
    for entry in entries.into_iter().filter(|entry| entry.run_id == meta.id) {
        if let EntryBody::RunEnded(end) = &entry.body {
            ended = Some(end.clone());
        }
        translator.entry(&NewEntry::from(entry));
    }
    translator.finish();
    let status = status_name(meta.status);
    let error = match (status, &ended) {
        ("completed", _) | ("in_progress", _) => None,
        ("cancelled", _) => Some(json!({"code": "cancelled", "message": "the turn was cancelled"})),
        (_, end) => Some(json!({
            "code": "server_error",
            "message": end
                .as_ref()
                .and_then(|end| end.error.clone())
                .unwrap_or_else(|| format!("the turn ended {}", meta.status.as_str())),
        })),
    };
    let shape = Shape {
        run: &meta.id,
        session: &meta.session,
        model,
        created_at: meta.started_at / 1000,
    };
    Ok(response(
        &shape,
        status,
        translator.output,
        error,
        usage_of(ended.as_ref().and_then(|end| end.run_usage.as_ref())),
    ))
}

#[utoipa::path(
    post,
    path = "/v1/responses",
    tag = "chat",
    request_body = ResponseRequest,
    security(("run_token" = [])),
    responses(
        (status = 200, description = "The finished turn as an OpenAI Response. With `stream: true`, Responses-shaped server-sent events instead: `response.created`, `response.in_progress`, `response.output_item.added`, `response.content_part.added`, `response.output_text.delta`, `response.output_text.done`, `response.content_part.done`, `response.function_call_arguments.done`, `response.output_item.done`, then `response.completed` or `response.failed`, plus `dive.handoff`, `dive.subagent.started`, `dive.subagent.finished`, `dive.plan_step.started` and `dive.plan_step.finished`.",
            content(
                (ResponseBody = "application/json"),
                (String = "text/event-stream"),
            )),
        (status = 400, description = "bad_request", body = ErrorBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
        (status = 409, description = "turn_in_progress or idempotency_violation", body = ErrorBody),
        (status = 429, description = "at_capacity", body = ErrorBody),
        (status = 503, description = "shutting_down", body = ErrorBody),
    )
)]
pub async fn respond(
    State(state): State<Arc<AppState>>,
    caller: Caller,
    body: Result<Json<ResponseRequest>, JsonRejection>,
) -> Result<Response, ServeError> {
    if state.draining() {
        return Err(ServeError::ShuttingDown);
    }
    let claims = &caller.claims;
    let Json(body) = body.map_err(|rejection| ServeError::BadRequest(rejection.body_text()))?;
    let conversation = conversation_id(body.conversation.as_ref())?;
    match claims.session.as_deref() {
        Some(claimed) if claimed == conversation => {}
        Some(claimed) => {
            return Err(ServeError::Forbidden(format!(
                "the token continues conversation {claimed}, not {conversation}"
            )))
        }
        None => {
            return Err(ServeError::Forbidden(
                "the token has no session claim, so it can't run a turn".into(),
            ))
        }
    }
    let run_id = claims
        .jti
        .clone()
        .ok_or_else(|| ServeError::InvalidToken("a turn token needs a jti".into()))?;
    if !valid_jti(&run_id) {
        return Err(ServeError::InvalidToken(format!(
            "a jti is 1 to {MAX_JTI} letters, digits, `-`, `_`, `.` or `~`"
        )));
    }
    let model = body
        .model
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| ServeError::BadRequest("the body needs the `model` to talk to".into()))?;
    let message = input_text(body.input.as_ref())?;
    let identity =
        dive_runtime::identity::serve(&state.runtime.config.identity, &claims.sub, &claims.tenant)
            .map_err(|error| ServeError::Internal(error.into()))?;
    let request = StartTurn {
        session: conversation,
        agent: model.clone(),
        message,
        run_id: run_id.clone(),
        identity,
        token: Some(RunToken::new(caller.token.clone())),
    };
    let runtime = ops::check_turn(&state.runtime, &state.store, &request)
        .await
        .map_err(refused)?;
    let slot = state.limits.acquire(&claims.tenant)?;
    let control = RunControl::new();
    let deltas = super::delta_channel();
    let (feed, feeding) = mpsc::unbounded_channel();
    let events: Arc<dyn EventSink> = Arc::new(TeeSink::new(vec![
        Arc::new(DeltaSink::new(deltas.clone())) as Arc<dyn EventSink>,
        Arc::new(FeedSink { feed: feed.clone() }),
    ]));
    let tap: dive_runtime::chat::EntryTap = Arc::new(move |entry: &NewEntry, _seq| {
        let _ = feed.send(Feed::Entry(Box::new(entry.clone())));
    });
    let (started, starting) = oneshot::channel();
    let (done, ended) = oneshot::channel();
    state.track_turn(&run_id, control.clone(), deltas);
    let execution = ops::run_turn(Turning {
        runtime,
        store: state.store.clone(),
        request,
        control,
        events,
        tap: Some(tap),
        started,
    });
    let forgetting = Arc::clone(&state);
    let forgotten = run_id.clone();
    state.spawn(async move {
        let result = execution.await;
        if let Err(error) = &result {
            tracing::info!(run = %forgotten, error = %error, "chat turn ended with an error");
        }
        forgetting.forget(&forgotten);
        drop(slot);
        let _ = done.send(result);
    });
    if starting.await.is_err() {
        return Err(match ended.await {
            Ok(Err(failure)) => refused(failure),
            _ => ServeError::Internal(anyhow::anyhow!("the turn ended before it started")),
        });
    }
    let meta = state
        .store
        .get_run(&run_id)
        .await?
        .ok_or_else(|| ServeError::run_not_found(&run_id))?;
    if !body.stream {
        let _ = ended.await;
        return Ok(Json(finished(&state, &meta, &model).await?).into_response());
    }
    let (out, events) = mpsc::channel::<Event>(64);
    tokio::spawn(stream_turn(state.clone(), meta, model, feeding, ended, out));
    let stream = futures::stream::unfold(events, |mut events| async move {
        events
            .recv()
            .await
            .map(|event| (Ok::<Event, Infallible>(event), events))
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(state.heartbeat))
        .into_response())
}

fn sse((kind, data): (String, Value)) -> Event {
    Event::default()
        .event(kind.clone())
        .json_data(&data)
        .unwrap_or_else(|_| Event::default().event(kind))
}

type Ended = oneshot::Receiver<Result<(), TurnFailure>>;

async fn stream_turn(
    state: Arc<AppState>,
    meta: RunMeta,
    model: String,
    mut feeding: mpsc::UnboundedReceiver<Feed>,
    mut ended: Ended,
    out: mpsc::Sender<Event>,
) {
    let mut translator = Translator::new(&meta.id);
    let shape = Shape {
        run: &meta.id,
        session: &meta.session,
        model: &model,
        created_at: meta.started_at / 1000,
    };
    let opening = response(&shape, "in_progress", Vec::new(), None, None);
    let mut events = vec![
        translator.emit("response.created", json!({"response": opening})),
        translator.emit("response.in_progress", json!({"response": opening})),
    ];
    let send = |events: Vec<(String, Value)>| {
        let out = out.clone();
        async move {
            for event in events {
                if out.send(sse(event)).await.is_err() {
                    return false;
                }
            }
            true
        }
    };
    if !send(std::mem::take(&mut events)).await {
        return;
    }
    let mut feed_open = true;
    loop {
        tokio::select! {
            biased;
            next = feeding.recv(), if feed_open => match next {
                Some(feed) => {
                    let events = translate(&mut translator, feed);
                    if !send(events).await {
                        return;
                    }
                }
                None => feed_open = false,
            },
            _ = &mut ended => break,
        }
    }
    while let Ok(feed) = feeding.try_recv() {
        let events = translate(&mut translator, feed);
        if !send(events).await {
            return;
        }
    }
    let mut closing = translator.finish();
    let last = match finished(&state, &meta, &model).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(run = %meta.id, error = %error, "couldn't read back a finished chat turn");
            response(
                &shape,
                "failed",
                translator.output.clone(),
                Some(json!({"code": "server_error", "message": "internal error"})),
                None,
            )
        }
    };
    let kind = if last["status"] == "completed" {
        "response.completed"
    } else {
        "response.failed"
    };
    closing.push(translator.emit(kind, json!({"response": last})));
    send(closing).await;
}

fn translate(translator: &mut Translator, feed: Feed) -> Vec<(String, Value)> {
    match feed {
        Feed::Delta(text) => translator.delta(&text),
        Feed::Entry(entry) => translator.entry(&entry),
        Feed::Dive(kind, data) => vec![translator.emit(kind, data)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_llm::types::ToolCall;

    fn assistant(text: Option<&str>, calls: Vec<ToolCall>) -> NewEntry {
        NewEntry::message(
            "helper",
            ChatMessage::Assistant {
                content: text.map(str::to_string),
                tool_calls: calls,
                thinking: Vec::new(),
            },
        )
    }

    fn kinds(events: &[(String, Value)]) -> Vec<&str> {
        events.iter().map(|(kind, _)| kind.as_str()).collect()
    }

    #[test]
    fn streamed_deltas_and_the_finished_entry_make_one_message_item() {
        let mut translator = Translator::new("r1");
        let mut events = translator.delta("Hel");
        events.extend(translator.delta("lo"));
        events.extend(translator.entry(&assistant(Some("Hello"), Vec::new())));
        assert_eq!(
            kinds(&events),
            [
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
            ]
        );
        let mut replayed = Translator::new("r1");
        replayed.entry(&assistant(Some("Hello"), Vec::new()));
        assert_eq!(translator.output, replayed.output);
        assert_eq!(translator.output[0]["id"], "msg_r1_0");
        assert_eq!(translator.output[0]["content"][0]["text"], "Hello");
        let numbers: Vec<u64> = events
            .iter()
            .map(|(_, data)| data["sequence_number"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, (0..7).collect::<Vec<u64>>());
    }

    #[test]
    fn a_tool_call_and_its_result_become_function_call_items() {
        let mut translator = Translator::new("r1");
        let mut events = translator.entry(&assistant(
            None,
            vec![ToolCall {
                id: "c1".into(),
                name: "user__lookup".into(),
                arguments: json!({"order": 7}),
            }],
        ));
        events.extend(translator.entry(&NewEntry::message(
            "helper",
            ChatMessage::ToolResult {
                tool_call_id: "c1".into(),
                content: json!({"status": "shipped"}),
                is_error: false,
            },
        )));
        assert_eq!(
            kinds(&events),
            [
                "response.output_item.added",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.output_item.done",
            ]
        );
        assert_eq!(translator.output[0]["type"], "function_call");
        assert_eq!(translator.output[0]["arguments"], "{\"order\":7}");
        assert_eq!(translator.output[1]["type"], "function_call_output");
        assert_eq!(translator.output[1]["call_id"], "c1");
    }

    #[test]
    fn input_is_a_string_or_user_messages_and_nothing_else() {
        assert_eq!(input_text(Some(&json!("hi"))).unwrap(), "hi");
        assert_eq!(
            input_text(Some(&json!([
                {"role": "user", "content": "one"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "two"}]}
            ])))
            .unwrap(),
            "one\n\ntwo"
        );
        for bad in [
            json!([{"role": "assistant", "content": "no"}]),
            json!([{"type": "function_call_output", "call_id": "c", "output": "x"}]),
            json!([{"role": "user", "content": [{"type": "input_image", "image_url": "x"}]}]),
            json!(""),
            json!(7),
        ] {
            assert_eq!(input_text(Some(&bad)).unwrap_err().code(), "bad_request");
        }
    }
}
