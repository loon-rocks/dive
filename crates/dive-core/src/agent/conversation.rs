use super::deferral;
use super::doc::{global_fragments, input_problems, render_system_prompt, AgentDoc, AgentSet};
use super::task::{run_task_agent, TaskError, TaskSpec, TaskTools};
use super::{Agent, AgentError, EventSink};
use crate::pipeline::{named_agent_tool_def, Pipeline, AGENT_TOOL_PREFIX, MAX_SUBAGENT_DEPTH};
use crate::store::{EntryBody, EntryHook, NewEntry, USER_AUTHOR};
use crate::tools::{AllowlistRegistry, ToolDef, ToolError, ToolOutcome, ToolRegistry, ToolServer};
use crate::usage::CallSite;
use async_trait::async_trait;
use dive_llm::types::{ChatMessage, ToolCall, ToolSpec};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub const HANDOFF_PREFIX: &str = "transfer_to_";

struct Handoff {
    target: String,
    message: String,
    wait_for_user: bool,
    via: String,
}

pub const TRANSFER_BACK: &str = "transfer_back";

pub const CONTEXT_AUTHOR_PREFIX: &str = "context:";

pub const ERROR_AUTHOR_PREFIX: &str = "error:";

pub const MAX_HANDOFFS_PER_TURN: usize = 4;

pub type ContextHook = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;

pub type HandoffGuard = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

static SUBAGENT_RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
pub struct Conversation {
    pub agents: Arc<AgentSet>,
    pub catalog: Arc<dyn ToolRegistry>,
    pub pipeline: Arc<Pipeline>,
    pub events: Arc<dyn EventSink>,
    pub session: BTreeMap<&'static str, String>,
    pub prompt_overrides: BTreeMap<String, String>,
    pub context: Option<ContextHook>,
    pub default_max_iterations: u32,
    pub progress_tools: Vec<String>,
    pub stop_tools: Vec<String>,
    pub standing_tools: Vec<String>,
    pub handoff_guard: Option<HandoffGuard>,
    pub files: Option<Arc<dyn crate::files::BlobStore>>,
    pub trace: crate::trace::Content,
    pub entries: Option<EntryHook>,
}

pub const SUBAGENT_PATH_PREFIX: &str = "agent:";

#[derive(Clone, Default)]
struct TurnLog {
    written: Arc<Mutex<Vec<NewEntry>>>,
    hook: Option<EntryHook>,
}

impl TurnLog {
    fn new(hook: Option<EntryHook>) -> Self {
        Self {
            written: Arc::default(),
            hook,
        }
    }

    fn emit(&self, entry: NewEntry) -> Option<u64> {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry.clone());
        self.hook.as_ref().and_then(|hook| hook(entry))
    }

    fn entries(&self) -> Vec<NewEntry> {
        let mut entries = self
            .written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        crate::context::order_tool_results(&mut entries);
        entries
    }

    fn block(&self, block: SubagentBlock) {
        let parent = self.emit(block.started);
        let path = format!("{SUBAGENT_PATH_PREFIX}{}", block.agent);
        for message in block.messages {
            self.emit(NewEntry::message(&block.agent, message).at_path(&path, parent));
        }
        self.emit(block.finished.at_path("", parent));
    }
}

struct SubagentBlock {
    agent: String,
    started: NewEntry,
    messages: Vec<ChatMessage>,
    finished: NewEntry,
}

#[derive(Debug, thiserror::Error)]
pub enum ConversationError {
    #[error("no agent named '{name}' (available: {available})")]
    UnknownAgent { name: String, available: String },
    #[error("agent '{agent}': {message}")]
    Setup { agent: String, message: String },
    #[error(transparent)]
    Unrunnable(#[from] crate::requirements::Unrunnable),
    #[error("agent '{agent}': {source}")]
    Turn {
        agent: String,
        #[source]
        source: AgentError,
        partial: Box<Partial>,
    },
}

#[derive(Debug, Default)]
pub struct Partial {
    pub entries: Vec<NewEntry>,
    pub spans: Vec<crate::trace::Span>,
}

#[derive(Debug)]
pub struct ConversationTurn {
    pub text: String,
    pub active: String,
    pub entries: Vec<NewEntry>,
    pub tool_calls_made: u32,
    pub tools_used: Vec<String>,
    pub spans: Vec<crate::trace::Span>,
}

impl Conversation {
    pub fn agent(&self, name: &str) -> Result<AgentDoc, ConversationError> {
        self.agents
            .get(name)
            .ok_or_else(|| ConversationError::UnknownAgent {
                name: name.to_string(),
                available: self
                    .agents
                    .iter()
                    .map(|doc| doc.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    }

    pub async fn run_turn(
        &self,
        history: &[NewEntry],
        active: &str,
        user: &str,
    ) -> Result<ConversationTurn, ConversationError> {
        self.run_turn_from(history, active, Some(user)).await
    }

    pub async fn run_turn_from(
        &self,
        history: &[NewEntry],
        active: &str,
        user: Option<&str>,
    ) -> Result<ConversationTurn, ConversationError> {
        self.run_turn_with(history, active, user.map(ChatMessage::user))
            .await
    }

    pub async fn run_turn_with(
        &self,
        history: &[NewEntry],
        active: &str,
        user: Option<ChatMessage>,
    ) -> Result<ConversationTurn, ConversationError> {
        if let Some(refusal) = self
            .pipeline
            .requirements
            .refusal(&crate::requirements::Item::Agent(active.to_string()))
        {
            return Err(refusal.into());
        }
        let mut open = crate::trace::Open::new(crate::trace::SpanKind::Turn, active)
            .attr("gen_ai.operation.name", "invoke_agent")
            .attr("gen_ai.agent.name", active);
        if let Some(ChatMessage::User { content, .. }) = &user {
            open = open.input(&Value::String(content.clone()));
        }
        let root = crate::trace::Root {
            open,
            events: self.events.clone(),
            content: self.trace,
            trace_id: None,
        };
        let (result, traced) = crate::trace::root(root, self.turn(history, active, user)).await;
        match &result {
            Ok(turn) => traced.close(false, Some(&Value::String(turn.text.clone()))),
            Err(error) => traced.close(true, Some(&json!({ "error": error.to_string() }))),
        }
        let spans = traced.spans();
        match result {
            Ok(turn) => Ok(ConversationTurn { spans, ..turn }),
            Err(ConversationError::Turn {
                agent,
                source,
                mut partial,
            }) => {
                partial.spans = spans;
                Err(ConversationError::Turn {
                    agent,
                    source,
                    partial,
                })
            }
            Err(other) => Err(other),
        }
    }

    async fn turn(
        &self,
        history: &[NewEntry],
        active: &str,
        user: Option<ChatMessage>,
    ) -> Result<ConversationTurn, ConversationError> {
        let log = TurnLog::new(self.entries.clone());
        if let Some(user) = user {
            log.emit(NewEntry::message(USER_AUTHOR, user));
        }
        let mut active = active.to_string();
        let mut tool_calls_made = 0;
        let mut tools_used: Vec<String> = Vec::new();
        let mut handoffs = 0;
        let outer_call_path = crate::run::call_path();
        loop {
            let doc = &self.agent(&active)?;
            let may_hand_off = handoffs < MAX_HANDOFFS_PER_TURN;
            let so_far = log.entries();
            let back_to = if may_hand_off {
                self.handed_over_by(&active, history.iter().chain(so_far.iter()))
            } else {
                None
            };
            let tools = Arc::new(
                ConversationTools::new(self, doc, 0, may_hand_off)
                    .back_to(back_to)
                    .logging(log.clone()),
            );
            if let Some(note) = self.context_note(&active, history.iter().chain(so_far.iter())) {
                log.emit(note);
            }
            let mut agent = self.build_agent(doc, tools.clone())?;
            let writer = log.clone();
            let author = active.clone();
            agent.on_message = Some(Arc::new(move |message: &ChatMessage, stamp| {
                writer.emit(NewEntry::message(&author, message.clone()).stamped(stamp.clone()));
            }));
            let mut messages = view(&active, history.iter().chain(log.entries().iter()));
            if messages.is_empty() {
                return Err(ConversationError::Setup {
                    agent: active.clone(),
                    message: "there is nothing to start the turn from: no message, no history and no context".to_string(),
                });
            }
            let segment_prefix = match (&outer_call_path, handoffs) {
                (Some(outer), 0) => format!("{outer}/agent:{active}"),
                (Some(outer), n) => format!("{outer}/handoff:{n}/agent:{active}"),
                (None, 0) => format!("agent:{active}"),
                (None, n) => format!("handoff:{n}/agent:{active}"),
            };
            let result = crate::run::in_call(segment_prefix, agent.run_turn(&mut messages)).await;
            let outcome = result.map_err(|source| ConversationError::Turn {
                agent: active.clone(),
                source,
                partial: Box::new(Partial {
                    entries: log.entries(),
                    spans: Vec::new(),
                }),
            })?;
            tool_calls_made += outcome.tool_calls_made;
            for tool in outcome.tools_used {
                if !tools_used.contains(&tool) {
                    tools_used.push(tool);
                }
            }
            let Some(Handoff {
                target,
                message,
                wait_for_user,
                via,
            }) = tools.take_handoff()
            else {
                return Ok(ConversationTurn {
                    text: outcome.text,
                    active,
                    entries: log.entries(),
                    tool_calls_made,
                    tools_used,
                    spans: Vec::new(),
                });
            };
            handoffs += 1;
            self.events.handoff(&active, &target, via == TRANSFER_BACK);
            log.emit(NewEntry::new(
                &active,
                EntryBody::Handoff {
                    from: active.clone(),
                    to: target.clone(),
                    message: message.clone(),
                    via: Some(via),
                },
            ));
            if wait_for_user {
                let text = if outcome.text.trim().is_empty() {
                    message
                } else {
                    outcome.text
                };
                return Ok(ConversationTurn {
                    text,
                    active: target,
                    entries: log.entries(),
                    tool_calls_made,
                    tools_used,
                    spans: Vec::new(),
                });
            }
            active = target;
        }
    }

    fn context_note<'a>(
        &self,
        agent: &str,
        entries: impl Iterator<Item = &'a NewEntry>,
    ) -> Option<NewEntry> {
        let sections = self.context.as_ref().map(|context| context(agent))?;
        if sections.is_empty() {
            return None;
        }
        let author = format!("{CONTEXT_AUTHOR_PREFIX}{agent}");
        let content = sections.join("\n\n");
        let last = entries
            .filter(|entry| entry.author == author)
            .filter_map(|entry| match &entry.body {
                EntryBody::Message {
                    message: ChatMessage::User { content, .. },
                } => Some(content.clone()),
                _ => None,
            })
            .last();
        (last.as_deref() != Some(content.as_str()))
            .then(|| NewEntry::message(&author, ChatMessage::user(content)))
    }

    fn system_prompt_with_context(&self, doc: &AgentDoc) -> Result<String, ConversationError> {
        let mut prompt = self.system_prompt(doc)?;
        if let Some(context) = &self.context {
            for section in context(&doc.name) {
                prompt.push_str("\n\n");
                prompt.push_str(&section);
            }
        }
        Ok(prompt)
    }

    fn system_prompt(&self, doc: &AgentDoc) -> Result<String, ConversationError> {
        let mut prompt = match self.prompt_overrides.get(&doc.name) {
            Some(prompt) => prompt.clone(),
            None => render_system_prompt(doc, &global_fragments(), &self.session).map_err(
                |message| ConversationError::Setup {
                    agent: doc.name.clone(),
                    message,
                },
            )?,
        };
        prompt.push_str("\n\n");
        prompt.push_str(crate::prompts::FILES_RULE);
        Ok(prompt)
    }

    fn build_agent(
        &self,
        doc: &AgentDoc,
        tools: Arc<ConversationTools>,
    ) -> Result<Agent, ConversationError> {
        let (provider, choice) = self
            .pipeline
            .router
            .resolve_named(&doc.model)
            .map_err(|e| ConversationError::Setup {
                agent: doc.name.clone(),
                message: e.to_string(),
            })?;
        Ok(Agent {
            provider,
            model: choice.model.clone(),
            temperature: choice.temperature,
            stop_tools: tools
                .handoff_tools()
                .into_iter()
                .chain(self.stop_tools.iter().cloned())
                .collect(),
            standing_tools: tools.standing(),
            registry: tools,
            events: self.events.clone(),
            system_prompt: self.system_prompt(doc)?,
            max_iterations: doc.max_iterations.unwrap_or(self.default_max_iterations),
            progress_tools: self.progress_tools.clone(),
            call_site: CallSite::role(doc.model.clone()).at(format!("agent:{}", doc.name)),
            files: self
                .files
                .clone()
                .filter(|_| choice.any_model_takes_images()),
            on_message: None,
        })
    }

    async fn run_subagent(
        &self,
        caller: &str,
        name: &str,
        input: Value,
        depth: usize,
    ) -> (ToolOutcome, Option<SubagentBlock>) {
        let refuse = |message: String| {
            (
                ToolOutcome {
                    result: json!({ "error": message }),
                    is_error: true,
                },
                None,
            )
        };
        if depth > MAX_SUBAGENT_DEPTH {
            return refuse(format!(
                "agent '{name}' not started: subagents nest at most {MAX_SUBAGENT_DEPTH} deep"
            ));
        }
        let doc = match self.agent(name) {
            Ok(doc) => doc,
            Err(error) => return refuse(error.to_string()),
        };
        let doc = &doc;
        let problems = input_problems(&doc.subagent_input_schema(), &input);
        if !problems.is_empty() {
            return refuse(format!(
                "invalid input for agent '{name}': {}",
                problems.join("; ")
            ));
        }
        let system = match self.system_prompt_with_context(doc) {
            Ok(system) => system,
            Err(error) => return refuse(error.to_string()),
        };
        let prompt = match &doc.input_schema {
            None => input["prompt"].as_str().unwrap_or_default().to_string(),
            Some(_) => serde_json::to_string_pretty(&input).unwrap_or_default(),
        };
        let tools = ConversationTools::new(self, doc, depth, false);
        let specs: Vec<ToolSpec> =
            deferral::specs(tools.tools().await.unwrap_or_default(), &tools.standing());
        let spec = TaskSpec {
            model: doc.model.clone(),
            system,
            prompt,
            tools: specs,
            max_iterations: doc.max_iterations.or(Some(self.default_max_iterations)),
            output_schema: doc.output_schema.clone(),
        };
        let site = CallSite::role(doc.model.clone()).at(format!("agent:{caller}/agent__{name}"));
        let run_id = SUBAGENT_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let sink = super::events::SubagentSink {
            inner: self.events.clone(),
            run: run_id,
        };
        self.events.subagent_started(run_id, name, caller, &input);
        let started = std::time::Instant::now();
        let path_prefix = match crate::run::call_path() {
            Some(parent) => format!("{parent}/agent:{name}"),
            None => format!("agent:{caller}/agent:{name}"),
        };
        let runner = RegistryTools {
            registry: &tools,
            events: &sink,
            path_prefix,
        };
        let run = run_task_agent(&spec, &self.pipeline.router, &site, &sink, &runner).await;
        let (finished, failed) = match &run {
            Ok(outcome) => (outcome.output.clone(), !outcome.final_),
            Err(TaskError::Failed(message)) => (json!({ "error": message }), true),
            Err(TaskError::Aborted(_)) => (json!({ "error": "aborted" }), true),
        };
        self.events
            .subagent_finished(run_id, name, &finished, failed, started.elapsed());
        let outcome = match run {
            Ok(outcome) => outcome,
            Err(TaskError::Failed(message)) => {
                return refuse(format!("agent '{name}' failed: {message}"))
            }
            Err(TaskError::Aborted(_)) => return refuse(format!("agent '{name}' was aborted")),
        };
        let result = if outcome.final_ {
            ToolOutcome {
                result: outcome.output.clone(),
                is_error: false,
            }
        } else {
            ToolOutcome {
                result: json!({
                    "error": format!("agent '{name}' ran out of rounds before answering"),
                    "partial": outcome.output,
                }),
                is_error: true,
            }
        };
        let span = crate::trace::current_span_id();
        let block = SubagentBlock {
            agent: name.to_string(),
            started: NewEntry::new(
                caller,
                EntryBody::AgentStarted {
                    agent: name.to_string(),
                    caller: caller.to_string(),
                    input,
                },
            )
            .in_span(span),
            messages: outcome.messages,
            finished: NewEntry::new(
                caller,
                EntryBody::AgentFinished {
                    agent: name.to_string(),
                    output: outcome.output,
                    final_: outcome.final_,
                },
            ),
        };
        (result, Some(block))
    }
}

pub fn starts_run(call: &ToolCall, agent: &str, input: &Value) -> bool {
    call.name.strip_prefix(AGENT_TOOL_PREFIX) == Some(agent) && call.arguments == *input
}

pub fn failed_turn(
    error: &ConversationError,
    active: &str,
    user: Option<ChatMessage>,
) -> ConversationTurn {
    let (agent, mut entries, spans) = match error {
        ConversationError::Turn { agent, partial, .. } => (
            agent.clone(),
            partial.entries.clone(),
            partial.spans.clone(),
        ),
        _ => (
            active.to_string(),
            user.map(|user| NewEntry::message(USER_AUTHOR, user))
                .into_iter()
                .collect(),
            Vec::new(),
        ),
    };
    while let Some(unanswered) = unanswered_calls(&entries) {
        entries.truncate(unanswered);
    }
    entries.push(NewEntry::message(
        &format!("{ERROR_AUTHOR_PREFIX}{agent}"),
        ChatMessage::user(error.to_string()),
    ));
    ConversationTurn {
        text: String::new(),
        active: agent,
        entries,
        tool_calls_made: 0,
        tools_used: Vec::new(),
        spans,
    }
}

fn unanswered_calls(entries: &[NewEntry]) -> Option<usize> {
    let (at, calls) =
        entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, entry)| match &entry.body {
                EntryBody::Message {
                    message: ChatMessage::Assistant { tool_calls, .. },
                } if !tool_calls.is_empty() => Some((at, tool_calls)),
                _ => None,
            })?;
    let answered = |id: &str| {
        entries[at + 1..].iter().any(|entry| {
            matches!(&entry.body, EntryBody::Message { message: ChatMessage::ToolResult { tool_call_id, .. } } if tool_call_id == id)
        })
    };
    (!calls.iter().all(|call| answered(&call.id))).then_some(at)
}

pub fn view<'a>(agent: &str, entries: impl Iterator<Item = &'a NewEntry>) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let mut note: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    let flush =
        |messages: &mut Vec<ChatMessage>, note: &mut Vec<String>, images: &mut Vec<String>| {
            if !note.is_empty() || !images.is_empty() {
                messages.push(ChatMessage::User {
                    content: note.join("\n\n"),
                    images: std::mem::take(images),
                });
                note.clear();
            }
        };
    for entry in entries.filter(|entry| entry.path.is_empty()) {
        match &entry.body {
            EntryBody::Message { message } if entry.author == agent => {
                flush(&mut messages, &mut note, &mut images);
                messages.push(message.clone());
            }
            EntryBody::Message {
                message:
                    ChatMessage::User {
                        content,
                        images: attached,
                    },
            } if entry.author == USER_AUTHOR => {
                note.push(content.clone());
                images.extend(attached.iter().cloned());
            }
            EntryBody::Message {
                message: ChatMessage::User { content, .. },
            } if entry
                .author
                .strip_prefix(CONTEXT_AUTHOR_PREFIX)
                .is_some_and(|owner| owner == agent) =>
            {
                note.push(content.clone())
            }
            EntryBody::Message {
                message: ChatMessage::User { content, .. },
            } if entry
                .author
                .strip_prefix(ERROR_AUTHOR_PREFIX)
                .is_some_and(|owner| owner == agent) =>
            {
                note.push(format!(
                    "[Your previous turn stopped with this error, so it has no reply; the steps above it ran] {content}"
                ))
            }
            EntryBody::Message {
                message:
                    ChatMessage::Assistant {
                        content: Some(text),
                        ..
                    },
            } if !text.trim().is_empty() => note.push(format!("[{}] {text}", entry.author)),
            EntryBody::Handoff {
                from, to, message, ..
            } => note.push(format!(
                "[{from} handed the conversation to {to}] {message}"
            )),
            _ => {}
        }
    }
    flush(&mut messages, &mut note, &mut images);
    messages
}

struct RegistryTools<'a> {
    registry: &'a dyn ToolRegistry,
    events: &'a dyn EventSink,
    path_prefix: String,
}

#[async_trait]
impl TaskTools for RegistryTools<'_> {
    async fn execute(&self, calls: &[ToolCall], round: u32) -> Result<Vec<ChatMessage>, TaskError> {
        let runs = calls.iter().enumerate().map(|(index, call)| {
            let call_path = crate::run::agent_call_path(&self.path_prefix, round, index);
            async move {
                let open = crate::trace::Open::tool(&call.name)
                    .attr("gen_ai.tool.call.id", call.id.clone())
                    .input(&call.arguments);
                let (outcome, traced) =
                    crate::trace::span(crate::trace::FrameKind::Tool, open, async {
                        self.events.tool_started(&call.name, &call.arguments);
                        let started = std::time::Instant::now();
                        let outcome = self.registry.invoke(&call.name, call.arguments.clone());
                        let outcome = crate::run::in_call(call_path, outcome)
                            .await
                            .unwrap_or_else(|e| ToolOutcome {
                                result: e.result(),
                                is_error: true,
                            });
                        self.events
                            .tool_finished(&call.name, started.elapsed(), outcome.is_error);
                        outcome
                    })
                    .await;
                traced.close(outcome.is_error, Some(&outcome.result));
                ChatMessage::ToolResult {
                    tool_call_id: call.id.clone(),
                    content: outcome.result,
                    is_error: outcome.is_error,
                }
            }
        });
        Ok(futures::future::join_all(runs).await)
    }
}

struct ConversationTools {
    conversation: Conversation,
    base: AllowlistRegistry,
    lists_search: bool,
    pre_loaded: Vec<String>,
    subagents: Vec<ToolDef>,
    handoffs: Vec<String>,
    back_to: Option<String>,
    caller: String,
    depth: usize,
    log: TurnLog,
    handoff: Mutex<Option<Handoff>>,
}

impl Conversation {
    fn handed_over_by<'a>(
        &self,
        active: &str,
        entries: impl Iterator<Item = &'a NewEntry>,
    ) -> Option<String> {
        let last = entries
            .filter_map(|entry| match &entry.body {
                EntryBody::Handoff { from, to, via, .. } if to == active => {
                    Some((from.clone(), via.clone()))
                }
                _ => None,
            })
            .last()?;
        let (from, via) = last;
        let returned = via.as_deref() == Some(TRANSFER_BACK);
        (!returned && from != active && self.agents.get(&from).is_some()).then_some(from)
    }
}

impl ConversationTools {
    fn back_to(mut self, caller: Option<String>) -> Self {
        self.back_to = caller;
        self
    }

    fn logging(mut self, log: TurnLog) -> Self {
        self.log = log;
        self
    }

    fn new(conversation: &Conversation, doc: &AgentDoc, depth: usize, may_hand_off: bool) -> Self {
        let origin = crate::packs::Origin::of(doc.source.pack());
        Self {
            conversation: conversation.clone(),
            base: AllowlistRegistry::new(conversation.catalog.clone(), doc.tool_names()),
            lists_search: deferral::lists_search(&doc.tool_names()),
            pre_loaded: doc.pre_loaded(),
            subagents: doc
                .subagents
                .iter()
                .filter(|name| conversation.pipeline.packs.shows(&origin, name))
                .filter(|name| conversation.pipeline.requirements.agent_runnable(name))
                .filter_map(|name| conversation.agents.get(name))
                .map(|doc| named_agent_tool_def(&doc))
                .collect(),
            handoffs: doc
                .handoffs
                .iter()
                .filter(|name| may_hand_off && conversation.agents.get(name).is_some())
                .filter(|name| conversation.pipeline.requirements.agent_runnable(name))
                .cloned()
                .collect(),
            back_to: None,
            caller: doc.name.clone(),
            depth,
            log: TurnLog::default(),
            handoff: Mutex::new(None),
        }
    }

    fn standing(&self) -> Vec<String> {
        let mut standing: Vec<String> = self.conversation.pipeline.always_loaded.to_vec();
        standing.extend(self.conversation.standing_tools.iter().cloned());
        standing.extend(self.pre_loaded.iter().cloned());
        standing.extend(self.subagents.iter().map(|def| def.name.clone()));
        standing.extend(self.handoff_tools());
        standing
    }

    async fn search_def(&self) -> Option<ToolDef> {
        self.conversation
            .catalog
            .tools()
            .await
            .ok()?
            .into_iter()
            .find(|def| def.name == deferral::SEARCH_TOOL)
    }

    async fn search(&self, input: Value) -> ToolOutcome {
        let defs = self.base.tools().await.unwrap_or_default();
        let standing = self.standing();
        let own = deferral::deferrable(&defs, &standing)
            .into_iter()
            .cloned()
            .collect();
        let mut pipeline = (*self.conversation.pipeline).clone();
        pipeline.search_pool = Some(pipeline.agent_search_pool(own, self.lists_search).await);
        let call = pipeline
            .call_plan(
                deferral::SEARCH_PLAN,
                deferral::search_input(input, self.lists_search),
            )
            .await;
        ToolOutcome {
            result: call.result,
            is_error: call.is_error,
        }
    }

    fn handoff_tools(&self) -> Vec<String> {
        let mut tools: Vec<String> = self
            .handoffs
            .iter()
            .map(|name| format!("{HANDOFF_PREFIX}{name}"))
            .collect();
        if self.back_to.is_some() {
            tools.push(TRANSFER_BACK.to_string());
        }
        tools
    }

    fn back_def(caller: &str) -> ToolDef {
        ToolDef {
            name: TRANSFER_BACK.to_string(),
            description: format!(
                "Hand the conversation back to {caller}, the agent that handed it to you, once \
                 you've done what it handed over. {caller} continues this turn with your \
                 message; say what you did and anything it needs to pick up from here. Your \
                 turn ends when you call it."
            ),
            input_schema: json!({
                "type": "object",
                "required": ["message"],
                "properties": {
                    "message": {
                        "type": "string",
                        "description": format!("What you did and what {caller} needs to continue")
                    },
                    "wait_for_user": {
                        "type": "boolean",
                        "description": format!("True to end the turn here and let {caller} answer the user's next message; false (the default) to have {caller} continue this turn now")
                    }
                }
            }),
            output_schema: None,
            output_example: None,
            read_only: Some(true),
            file_input: Default::default(),
        }
    }

    fn take_handoff(&self) -> Option<Handoff> {
        self.handoff.lock().unwrap().take()
    }

    fn handoff_def(target: &str) -> ToolDef {
        ToolDef {
            name: format!("{HANDOFF_PREFIX}{target}"),
            description: format!(
                "Hand the conversation to the {target} agent, which continues this turn with the \
                 user and everything said so far. Use it when {target} is the right agent for \
                 what the user needs now; your turn ends when you call it. With wait_for_user, \
                 {target} does not run now: it takes over from the user's next message, and any \
                 text you send with this call is your reply to the user."
            ),
            input_schema: json!({
                "type": "object",
                "required": ["message"],
                "properties": {
                    "message": {
                        "type": "string",
                        "description": format!("What {target} needs to know to pick up from here")
                    },
                    "wait_for_user": {
                        "type": "boolean",
                        "description": format!("True to end the turn here and let {target} answer the user's next message; false (the default) to have {target} continue this turn now")
                    }
                }
            }),
            output_schema: None,
            output_example: None,
            read_only: Some(true),
            file_input: Default::default(),
        }
    }
}

#[async_trait]
impl ToolRegistry for ConversationTools {
    async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
        let mut defs = self.base.tools().await?;
        let standing = self.standing();
        if !defs.iter().any(|def| def.name == deferral::SEARCH_TOOL)
            && !deferral::deferrable(&defs, &standing).is_empty()
        {
            deferral::with_search(&mut defs, &standing, self.search_def().await);
        }
        defs.extend(self.subagents.iter().cloned());
        defs.extend(self.handoffs.iter().map(|name| Self::handoff_def(name)));
        if let Some(caller) = &self.back_to {
            defs.push(Self::back_def(caller));
        }
        Ok(defs)
    }

    async fn invoke(&self, name: &str, input: Value) -> Result<ToolOutcome, ToolError> {
        let target = match (name, &self.back_to) {
            (TRANSFER_BACK, Some(caller)) => Some(caller.clone()),
            _ => name
                .strip_prefix(HANDOFF_PREFIX)
                .filter(|target| self.handoffs.iter().any(|handoff| handoff == target))
                .map(str::to_string),
        };
        if let (Some(target), Some(guard)) = (&target, &self.conversation.handoff_guard) {
            if let Some(refusal) = guard(&self.caller, target) {
                return Ok(ToolOutcome {
                    result: json!({ "error": refusal }),
                    is_error: true,
                });
            }
        }
        if let (TRANSFER_BACK, Some(caller)) = (name, &self.back_to) {
            *self.handoff.lock().unwrap() = Some(Handoff {
                target: caller.clone(),
                message: input["message"].as_str().unwrap_or_default().to_string(),
                wait_for_user: input["wait_for_user"].as_bool().unwrap_or(false),
                via: TRANSFER_BACK.to_string(),
            });
            return Ok(ToolOutcome {
                result: json!({ "transferred_to": caller }),
                is_error: false,
            });
        }
        if let Some(target) = name.strip_prefix(HANDOFF_PREFIX) {
            if self.handoffs.iter().any(|handoff| handoff == target) {
                let message = input["message"].as_str().unwrap_or_default().to_string();
                let wait_for_user = input["wait_for_user"].as_bool().unwrap_or(false);
                *self.handoff.lock().unwrap() = Some(Handoff {
                    target: target.to_string(),
                    message,
                    wait_for_user,
                    via: name.to_string(),
                });
                return Ok(ToolOutcome {
                    result: json!({ "transferred_to": target }),
                    is_error: false,
                });
            }
        }
        if name == deferral::SEARCH_TOOL {
            return Ok(self.search(input).await);
        }
        if self.subagents.iter().any(|def| def.name == name) {
            let agent = name.strip_prefix(AGENT_TOOL_PREFIX).unwrap_or(name);
            let (outcome, entry) = Box::pin(self.conversation.run_subagent(
                &self.caller,
                agent,
                input,
                self.depth + 1,
            ))
            .await;
            if let Some(block) = entry {
                self.log.block(block);
            }
            return Ok(outcome);
        }
        self.base.invoke(name, input).await
    }

    async fn servers(&self) -> Vec<ToolServer> {
        self.base.servers().await
    }

    async fn server_identity(
        &self,
        server: &str,
    ) -> Option<Result<crate::tools::ServerIdentity, String>> {
        self.base.server_identity(server).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::doc::builtin_agents;
    use dive_config::{ModelChoice, ModelRoles};
    use dive_llm::types::{
        ChatRequest, ChatResponse, EventStream, StopReason, StreamEvent, ToolCall, Usage,
    };
    use dive_llm::{ChatProvider, LlmError};
    use futures::StreamExt;
    use std::collections::HashMap;

    struct Scripted {
        responses: Mutex<Vec<ChatResponse>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl Scripted {
        fn next(&self, req: ChatRequest) -> ChatResponse {
            self.requests.lock().unwrap().push(req);
            self.responses.lock().unwrap().remove(0)
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, req: ChatRequest) -> Result<ChatResponse, LlmError> {
            Ok(self.next(req))
        }
        async fn chat_stream(&self, req: ChatRequest) -> Result<EventStream, LlmError> {
            let response = self.next(req);
            Ok(futures::stream::iter(vec![Ok(StreamEvent::Completed(response))]).boxed())
        }
    }

    struct Echo;

    #[async_trait]
    impl ToolRegistry for Echo {
        async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
            Ok(vec![ToolDef {
                name: "t__echo".into(),
                description: "echo".into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
                output_example: None,
                read_only: Some(true),
                file_input: Default::default(),
            }])
        }
        async fn invoke(&self, _: &str, input: Value) -> Result<ToolOutcome, ToolError> {
            Ok(ToolOutcome {
                result: json!({"echoed": input}),
                is_error: false,
            })
        }
    }

    fn text(content: &str) -> ChatResponse {
        ChatResponse {
            content: Some(content.into()),
            tool_calls: vec![],
            thinking: Vec::new(),
            structured: None,
            stop_reason: StopReason::EndTurn,
            usage: Usage::default(),
        }
    }

    fn call(id: &str, name: &str, arguments: Value) -> ChatResponse {
        ChatResponse {
            content: None,
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            }],
            thinking: Vec::new(),
            structured: None,
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        }
    }

    const AGENTS: &[&str] = &[
        "name: front\ndescription: routes\nmodel: chat\ntools: [t__echo]\nhandoffs: [back, drafter]\nsubagents: [helper]\nsystem_prompt: You are front.\n",
        "name: drafter\ndescription: drafts\nmodel: chat\ntools: []\nsystem_prompt: You draft.\n",
        "name: back\ndescription: works\nmodel: chat\ntools: []\nhandoffs: [front]\nsystem_prompt: You are back.\n",
        "name: helper\ndescription: helps\nmodel: chat\ntools: [t__echo]\nsystem_prompt: You help.\n",
    ];

    fn conversation(responses: Vec<ChatResponse>) -> (Conversation, Arc<Scripted>) {
        let provider = Arc::new(Scripted {
            responses: Mutex::new(responses),
            requests: Mutex::new(Vec::new()),
        });
        let ledger = Arc::new(crate::usage::UsageLedger::unpriced());
        let mut providers: HashMap<String, Arc<dyn ChatProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(dive_llm::MeteredProvider::new(
                provider.clone(),
                "mock".into(),
                ledger.clone(),
            )),
        );
        let router = Arc::new(dive_llm::ModelRouter::with_providers(
            providers,
            ModelRoles::from([(
                "default",
                ModelChoice {
                    kind: None,
                    provider: "mock".into(),
                    model: "m".into(),
                    temperature: None,
                    description: None,
                    fallbacks: Vec::new(),
                    context_window: None,
                    images: None,
                },
            )]),
        ));
        let agents = Arc::new(AgentSet::layered(builtin_agents(AGENTS), Vec::new()));
        let pipeline = Arc::new(Pipeline {
            router,
            registry: Arc::new(Echo),
            events: Arc::new(crate::NullSink),
            plans: Arc::new(Vec::new()),
            call_stack: Vec::new(),
            store: None,
            gate: None,
            interlocutor: None,
            catalog: None,
            requirements: Default::default(),
            user_context: String::new(),
            current_date: "2026-09-30".into(),
            max_attempts: 1,
            max_agent_iterations: 15,
            usage: ledger,
            agents: agents.clone(),
            agent_depth: 0,
            always_loaded: Default::default(),
            search_pool: None,
            drafted: Default::default(),
            packs: Default::default(),
            origin: Default::default(),
            files: None,
        });
        let conversation = Conversation {
            agents,
            catalog: Arc::new(Echo),
            pipeline,
            events: Arc::new(crate::NullSink),
            session: BTreeMap::from([("date", "today".to_string()), ("user", String::new())]),
            prompt_overrides: BTreeMap::new(),
            context: None,
            default_max_iterations: 8,
            progress_tools: Vec::new(),
            stop_tools: Vec::new(),
            standing_tools: Vec::new(),
            handoff_guard: None,
            files: None,
            trace: Default::default(),
            entries: None,
        };
        (conversation, provider)
    }

    fn conversation_where_front_cant_run() -> (Conversation, Arc<Scripted>) {
        let (mut conversation, provider) = conversation(Vec::new());
        let mut pipeline = (*conversation.pipeline).clone();
        pipeline.requirements = Arc::new(crate::requirements::Requirements::compute(
            &[],
            &conversation.agents,
            &crate::pipeline::ToolCatalog::default(),
        ));
        conversation.pipeline = Arc::new(pipeline);
        (conversation, provider)
    }

    #[tokio::test]
    async fn a_turn_for_an_agent_that_cant_run_here_is_refused() {
        let (conversation, _) = conversation_where_front_cant_run();
        let error = conversation.run_turn(&[], "front", "hi").await.unwrap_err();
        assert!(matches!(error, ConversationError::Unrunnable(_)), "{error}");
    }

    #[tokio::test]
    async fn a_refused_turn_makes_no_model_call() {
        let (conversation, provider) = conversation_where_front_cant_run();
        let _ = conversation.run_turn(&[], "front", "hi").await;
        assert!(provider.requests.lock().unwrap().is_empty());
    }

    struct Services;

    #[async_trait]
    impl ToolRegistry for Services {
        async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
            Ok([
                ("crm__find_contact", "Find a customer contact by name"),
                (
                    "billing__list_invoices",
                    "List the invoices billed to a customer",
                ),
                (
                    "hr__find_person",
                    "Find a person contact by name in the staff directory",
                ),
            ]
            .into_iter()
            .map(|(name, description)| ToolDef {
                name: name.into(),
                description: description.into(),
                input_schema: json!({"type": "object"}),
                output_schema: None,
                output_example: None,
                read_only: Some(true),
                file_input: Default::default(),
            })
            .collect())
        }
        async fn invoke(&self, name: &str, _: Value) -> Result<ToolOutcome, ToolError> {
            Ok(ToolOutcome {
                result: json!({"called": name}),
                is_error: false,
            })
        }
    }

    fn searching(tools: &str, responses: Vec<ChatResponse>) -> (Conversation, Arc<Scripted>) {
        let (mut conversation, provider) = conversation(responses);
        let finder = crate::agent::doc::parse_agent_source(&format!(
            "name: finder\ndescription: finds\nmodel: chat\ntools: {tools}\nsystem_prompt: You find.\n"
        ))
        .unwrap();
        conversation.agents = Arc::new(AgentSet::layered(vec![finder], Vec::new()));
        let plans: Vec<crate::pipeline::doc::PlanDoc> = crate::pipeline::doc::BUILTIN_PLANS
            .iter()
            .map(|raw| crate::pipeline::doc::parse_plan_source(raw, "built-in plan").unwrap())
            .collect();
        let mut pipeline = (*conversation.pipeline).clone();
        pipeline.registry = Arc::new(Services);
        pipeline.plans = Arc::new(plans.clone());
        pipeline.agents = conversation.agents.clone();
        let pipeline = Arc::new(pipeline);
        conversation.catalog = Arc::new(crate::toolbox::AgentToolbox::new(
            Arc::new(Services),
            pipeline.clone(),
            plans,
        ));
        conversation.pipeline = pipeline;
        (conversation, provider)
    }

    #[tokio::test]
    async fn an_agent_defers_its_tools_and_loads_what_a_search_of_its_own_list_finds() {
        let (conversation, provider) = searching(
            r#"["crm__*", "billing__*"]"#,
            vec![
                call(
                    "s1",
                    deferral::SEARCH_TOOL,
                    json!({"query": "find a customer contact"}),
                ),
                call("c1", "crm__find_contact", json!({})),
                text("found"),
                text("again"),
            ],
        );
        let turn = conversation
            .run_turn(&[], "finder", "who is dana")
            .await
            .unwrap();
        assert_eq!(
            turn.tools_used,
            [deferral::SEARCH_TOOL, "crm__find_contact"]
        );
        let requests = provider.requests.lock().unwrap().clone();
        let deferred: Vec<(String, bool)> = requests[0]
            .tools
            .iter()
            .map(|spec| (spec.name.clone(), spec.deferred))
            .collect();
        assert_eq!(
            deferred,
            [
                ("crm__find_contact".to_string(), true),
                ("billing__list_invoices".to_string(), true),
                (deferral::SEARCH_TOOL.to_string(), false),
            ]
        );
        assert!(requests[0].tool_references.is_empty());
        let loaded = &requests[1].tool_references["s1"];
        assert!(loaded.contains(&"crm__find_contact".to_string()));
        assert!(!loaded.contains(&"hr__find_person".to_string()));

        conversation
            .run_turn(&turn.entries, "finder", "and again")
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap().clone();
        assert_eq!(&requests[3].tool_references["s1"], loaded);
    }

    #[tokio::test]
    async fn pre_loaded_tools_load_from_the_start_and_the_rest_wait_for_search() {
        let (conversation, provider) = searching(
            r#"[{"crm__find_contact": {"pre_load": true}}, "hr__*"]"#,
            vec![text("done")],
        );
        conversation.run_turn(&[], "finder", "go").await.unwrap();
        let requests = provider.requests.lock().unwrap().clone();
        let deferred = |name: &str| {
            requests[0]
                .tools
                .iter()
                .find(|spec| spec.name == name)
                .map(|spec| spec.deferred)
        };
        assert_eq!(deferred("crm__find_contact"), Some(false));
        assert_eq!(deferred("hr__find_person"), Some(true));
    }

    #[tokio::test]
    async fn an_agent_listing_search_searches_the_whole_catalog_and_its_own_tools() {
        let (conversation, provider) = searching(
            &format!(
                r#"["{}", "{}"]"#,
                deferral::SEARCH_TOOL,
                "builtin__save_tool"
            ),
            vec![
                call(
                    "s1",
                    deferral::SEARCH_TOOL,
                    json!({"query": "find a person by name in the staff directory"}),
                ),
                call(
                    "s2",
                    deferral::SEARCH_TOOL,
                    json!({"query": "save a drafted tool"}),
                ),
                text("done"),
            ],
        );
        conversation.run_turn(&[], "finder", "go").await.unwrap();
        let requests = provider.requests.lock().unwrap().clone();
        assert!(requests[0]
            .tools
            .iter()
            .any(|spec| spec.name == "builtin__save_tool" && spec.deferred));
        let found = &requests[2].tool_references;
        assert!(found["s1"].contains(&"hr__find_person".to_string()));
        assert!(found["s2"].contains(&"builtin__save_tool".to_string()));
    }

    #[tokio::test]
    async fn an_agent_whose_tools_are_all_standing_gets_no_search() {
        let (mut conversation, provider) =
            searching(r#"["crm__*", "billing__*"]"#, vec![text("hi")]);
        conversation.standing_tools = vec!["crm__*".to_string(), "billing__*".to_string()];
        conversation.run_turn(&[], "finder", "hello").await.unwrap();
        let requests = provider.requests.lock().unwrap().clone();
        assert!(requests[0].tools.iter().all(|spec| !spec.deferred));
        assert!(requests[0]
            .tools
            .iter()
            .all(|spec| spec.name != deferral::SEARCH_TOOL));
    }

    #[test]
    fn subagents_outside_a_packs_interface_are_not_offered() {
        let (mut conversation, _) = conversation(Vec::new());
        let mut secret = crate::agent::doc::parse_agent_source(
            "name: secret\ndescription: d\nmodel: chat\ntools: []\nsystem_prompt: hi\n",
        )
        .unwrap();
        secret.name = "example__agent__secret".to_string();
        conversation.agents = Arc::new((*conversation.agents).clone().with_packs([secret]));
        let mut packs = crate::packs::PackSet::default();
        packs.insert(crate::packs::PackItem {
            pack: "example".to_string(),
            kind: crate::packs::ItemKind::Agent,
            name: "secret".to_string(),
            public: false,
        });
        let mut pipeline = (*conversation.pipeline).clone();
        pipeline.packs = Arc::new(packs);
        conversation.pipeline = Arc::new(pipeline);
        let mut front = conversation.agents.get("front").unwrap();
        front.subagents = vec!["example__agent__secret".to_string(), "helper".to_string()];
        let offered: Vec<String> = ConversationTools::new(&conversation, &front, 0, true)
            .subagents
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert_eq!(offered, ["agent__helper"]);
    }

    fn kinds(entries: &[NewEntry]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|entry| {
                let kind = serde_json::to_value(&entry.body).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_string();
                (entry.author.clone(), kind)
            })
            .collect()
    }

    fn user_text(request: &ChatRequest) -> String {
        request
            .messages
            .iter()
            .filter_map(|message| match message {
                ChatMessage::User { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn turn_entries_carry_tool_durations_and_model_usage() {
        let mut answer = text("echoed");
        answer.usage = Usage {
            input_tokens: 30,
            output_tokens: 4,
            output_image_tokens: 0,
            ..Default::default()
        };
        let (conversation, _) = conversation(vec![
            call("c1", "t__echo", json!({"x": 1})),
            call("c2", "transfer_to_back", json!({"message": "over to you"})),
            answer,
        ]);
        let turn = conversation.run_turn(&[], "front", "go").await.unwrap();
        let stamps: Vec<(String, Option<bool>, Option<String>)> = turn
            .entries
            .iter()
            .map(|entry| {
                let kind = match &entry.body {
                    EntryBody::Message {
                        message: ChatMessage::Assistant { .. },
                    } => "assistant",
                    EntryBody::Message {
                        message: ChatMessage::ToolResult { .. },
                    } => "tool_result",
                    EntryBody::Message { .. } => "user",
                    EntryBody::Handoff { .. } => "handoff",
                    _ => "other",
                };
                (
                    kind.to_string(),
                    entry.ms.map(|_| true),
                    entry.usage.as_ref().map(|usage| usage.model.clone()),
                )
            })
            .collect();
        let m = || Some("m".to_string());
        assert_eq!(
            stamps,
            [
                ("user".to_string(), None, None),
                ("assistant".to_string(), Some(true), m()),
                ("tool_result".to_string(), Some(true), None),
                ("assistant".to_string(), Some(true), m()),
                ("tool_result".to_string(), Some(true), None),
                ("handoff".to_string(), None, None),
                ("assistant".to_string(), Some(true), m()),
            ]
        );
        let last = turn.entries.last().unwrap().usage.clone().unwrap();
        assert_eq!((last.input_tokens, last.output_tokens), (30, 4));
    }

    #[tokio::test]
    async fn a_turn_without_a_message_starts_from_the_agents_context() {
        let (mut conversation, provider) = conversation(vec![text("Here is what I found.")]);
        let refused = conversation.run_turn_from(&[], "front", None).await;
        assert!(
            matches!(refused, Err(ConversationError::Setup { .. })),
            "nothing to start from"
        );
        conversation.context = Some(Arc::new(|agent: &str| {
            vec![format!("## Evidence for {agent}")]
        }));
        let turn = conversation
            .run_turn_from(&[], "front", None)
            .await
            .unwrap();
        assert_eq!(turn.text, "Here is what I found.");
        assert!(turn.entries.iter().all(|entry| entry.author != USER_AUTHOR));
        assert_eq!(turn.entries[0].author, "context:front");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(user_text(&requests[0]), "## Evidence for front");
    }

    #[tokio::test]
    async fn a_failed_turn_keeps_the_stamps_of_every_entry_that_finished() {
        let mut empty = text("");
        empty.stop_reason = StopReason::MaxTokens;
        let (conversation, _) = conversation(vec![call("c1", "t__echo", json!({"x": 1})), empty]);
        let Err(ConversationError::Turn { partial, .. }) =
            conversation.run_turn(&[], "front", "go").await
        else {
            panic!("the turn should fail");
        };
        assert_eq!(partial.entries.len(), 4);
        assert!(partial.entries[0].ms.is_none());
        assert!(partial.entries[1].usage.is_some());
        assert!(partial.entries[2].ms.is_some());
        assert!(partial.entries[3].usage.is_some());
    }

    #[tokio::test]
    async fn a_failed_turn_is_kept_with_its_error_and_the_agent_reads_it_next_turn() {
        let mut empty = text("");
        empty.stop_reason = StopReason::MaxTokens;
        let (conversation, provider) = conversation(vec![
            call("c1", "t__echo", json!({"x": 1})),
            empty,
            text("I see the earlier error."),
        ]);
        let error = conversation.run_turn(&[], "front", "go").await.unwrap_err();
        let failed = failed_turn(&error, "front", None);
        let authors: Vec<&str> = failed
            .entries
            .iter()
            .map(|entry| entry.author.as_str())
            .collect();
        assert_eq!(authors.first(), Some(&USER_AUTHOR));
        assert_eq!(authors.last(), Some(&"error:front"));
        assert_eq!(failed.active, "front");
        conversation
            .run_turn(&failed.entries, "front", "what happened?")
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        let last = user_text(requests.last().unwrap());
        assert!(
            last.contains("[Your previous turn stopped with this error")
                && last.contains(&error.to_string()),
            "{last}"
        );
    }

    #[test]
    fn a_failed_turn_drops_a_tool_call_that_never_got_its_result() {
        let calls = ChatMessage::Assistant {
            content: None,
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "t__echo".into(),
                arguments: json!({}),
            }],
            thinking: Vec::new(),
        };
        let error = ConversationError::Turn {
            agent: "front".into(),
            source: AgentError::MaxIterations(1),
            partial: Box::new(Partial {
                entries: vec![
                    NewEntry::message(USER_AUTHOR, ChatMessage::user("go")),
                    NewEntry::message("front", calls),
                ],
                spans: Vec::new(),
            }),
        };
        let failed = failed_turn(&error, "front", None);
        let authors: Vec<&str> = failed
            .entries
            .iter()
            .map(|entry| entry.author.as_str())
            .collect();
        assert_eq!(authors, [USER_AUTHOR, "error:front"]);
    }

    #[tokio::test]
    async fn a_waiting_handoff_ends_the_turn_with_the_target_active() {
        let mut confirm = call(
            "c1",
            "transfer_to_back",
            json!({"message": "the plan is drafted", "wait_for_user": true}),
        );
        confirm.content = Some("Drafted the plan.".into());
        let (conversation, provider) =
            conversation(vec![confirm, text("the target must not run yet")]);
        let turn = conversation
            .run_turn(&[], "front", "draft me a plan")
            .await
            .unwrap();

        assert_eq!(turn.active, "back");
        assert_eq!(turn.text, "Drafted the plan.");
        assert_eq!(
            provider.requests.lock().unwrap().len(),
            1,
            "the target agent waits for the user's next message"
        );
        assert_eq!(kinds(&turn.entries).last().unwrap().1, "handoff");
    }

    #[tokio::test]
    async fn a_handoff_continues_the_turn_in_the_target_agent() {
        let (conversation, provider) = conversation(vec![
            call(
                "c1",
                "transfer_to_back",
                json!({"message": "they need the report"}),
            ),
            text("here is the report"),
        ]);
        let turn = conversation
            .run_turn(&[], "front", "report please")
            .await
            .unwrap();

        assert_eq!(turn.active, "back");
        assert_eq!(turn.text, "here is the report");
        let expected: Vec<(String, String)> = [
            ("user", "message"),
            ("front", "message"),
            ("front", "message"),
            ("front", "handoff"),
            ("back", "message"),
        ]
        .iter()
        .map(|(author, kind)| (author.to_string(), kind.to_string()))
        .collect();
        assert_eq!(kinds(&turn.entries), expected);

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests[0].system,
            format!("You are front.\n\n{}", crate::prompts::FILES_RULE)
        );
        let front_tools: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            front_tools,
            [
                "t__echo",
                "agent__helper",
                "transfer_to_back",
                "transfer_to_drafter"
            ]
        );
        assert_eq!(
            requests[1].system,
            format!("You are back.\n\n{}", crate::prompts::FILES_RULE)
        );
        assert_eq!(requests[1].messages.len(), 1, "back sees one merged note");
        let note = user_text(&requests[1]);
        assert!(note.contains("report please"), "{note}");
        assert!(
            note.contains("[front handed the conversation to back] they need the report"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn an_agent_naming_tools_that_are_not_installed_loads_and_runs_without_them() {
        let (mut conversation, provider) = conversation(vec![text("answered without the web")]);
        let reader = crate::agent::doc::parse_agent_source(
            "name: reader\ndescription: reads\nmodel: chat\ntools: [t__echo, web__tool__search, web__tool__fetch]\nsystem_prompt: You read.\n",
        )
        .unwrap();
        let agents = AgentSet::layered(builtin_agents(AGENTS), vec![vec![reader]]);
        assert_eq!(agents.agent_problems("reader", &[]), Vec::<String>::new());
        conversation.agents = Arc::new(agents);
        let turn = conversation
            .run_turn(&[], "reader", "what changed?")
            .await
            .unwrap();
        assert_eq!(turn.text, "answered without the web");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(tool_names(&requests[0]), ["t__echo"]);
    }

    fn tool_names(request: &ChatRequest) -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    }

    struct Recorder(Mutex<Vec<String>>);

    impl crate::EventSink for Recorder {
        fn text_delta(&self, text: &str) {
            self.0.lock().unwrap().push(format!("text {text}"));
        }
        fn handoff(&self, from: &str, to: &str, back: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("handoff {from}->{to} back={back}"));
        }
    }

    #[tokio::test]
    async fn a_handoff_is_announced_when_it_happens_not_when_the_turn_ends() {
        let (mut conversation, _) = conversation(vec![
            call("c1", "transfer_to_drafter", json!({"message": "draft it"})),
            call("c2", "transfer_back", json!({"message": "done"})),
            text("back with you"),
        ]);
        let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
        conversation.events = recorder.clone();
        conversation.run_turn(&[], "front", "go").await.unwrap();
        let events = recorder.0.lock().unwrap().clone();
        let handoffs: Vec<&String> = events.iter().filter(|e| e.starts_with("handoff")).collect();
        assert_eq!(
            handoffs,
            [
                "handoff front->drafter back=false",
                "handoff drafter->front back=true"
            ]
        );
    }

    #[tokio::test]
    async fn an_agent_handed_the_conversation_can_hand_it_back() {
        let (conversation, provider) = conversation(vec![
            call(
                "c1",
                "transfer_to_drafter",
                json!({"message": "make a weather tool"}),
            ),
            call(
                "c2",
                "transfer_back",
                json!({"message": "saved user__weather"}),
            ),
            text("redrafting with user__weather"),
        ]);
        let turn = conversation
            .run_turn(&[], "front", "plan my day around the weather")
            .await
            .unwrap();

        assert_eq!(turn.active, "front");
        assert_eq!(turn.text, "redrafting with user__weather");
        let requests = provider.requests.lock().unwrap();
        assert!(tool_names(&requests[1]).contains(&"transfer_back".to_string()));
        assert!(
            !tool_names(&requests[2]).contains(&"transfer_back".to_string()),
            "handing back doesn't give the caller a way back to the drafter"
        );
        let note = user_text(&requests[2]);
        assert!(
            note.contains("[drafter handed the conversation to front] saved user__weather"),
            "{note}"
        );
        let back = turn
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.body {
                EntryBody::Handoff { via, .. } => via.clone(),
                _ => None,
            });
        assert_eq!(back.as_deref(), Some(TRANSFER_BACK));
    }

    #[tokio::test]
    async fn a_guard_can_refuse_a_handoff_and_the_agent_carries_on() {
        let (mut conversation, provider) = conversation(vec![
            call(
                "c1",
                "transfer_to_drafter",
                json!({"message": "make a tool"}),
            ),
            text("I'll save the draft first."),
        ]);
        conversation.handoff_guard = Some(Arc::new(|from, to| {
            (from == "front" && to == "drafter")
                .then(|| "save or discard the draft first".to_string())
        }));
        let turn = conversation.run_turn(&[], "front", "go").await.unwrap();
        assert_eq!(turn.active, "front");
        assert_eq!(turn.text, "I'll save the draft first.");
        let requests = provider.requests.lock().unwrap();
        assert!(format!("{:?}", requests[1].messages).contains("save or discard the draft first"));
    }

    #[tokio::test]
    async fn an_agent_started_directly_has_no_one_to_hand_back_to() {
        let (conversation, provider) = conversation(vec![text("drafting")]);
        conversation
            .run_turn(&[], "drafter", "make a tool")
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        assert!(!tool_names(&requests[0]).contains(&"transfer_back".to_string()));
    }

    #[tokio::test]
    async fn the_way_back_survives_across_turns() {
        let (conversation, provider) = conversation(vec![
            call(
                "c1",
                "transfer_to_drafter",
                json!({"message": "make a weather tool", "wait_for_user": true}),
            ),
            text("which city?"),
        ]);
        let first = conversation
            .run_turn(&[], "front", "plan my day around the weather")
            .await
            .unwrap();
        assert_eq!(first.active, "drafter");
        conversation
            .run_turn(&first.entries, "drafter", "Denver")
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        assert!(tool_names(&requests[1]).contains(&"transfer_back".to_string()));
    }

    type SeenRun = Option<(String, String, Option<String>)>;

    #[derive(Default)]
    struct RunProbe(Mutex<Vec<SeenRun>>);

    #[async_trait]
    impl ToolRegistry for RunProbe {
        async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
            Echo.tools().await
        }
        async fn invoke(&self, _: &str, _: Value) -> Result<ToolOutcome, ToolError> {
            self.0
                .lock()
                .unwrap()
                .push(crate::run::Run::current().map(|run| {
                    (
                        run.id.to_string(),
                        run.identity.user.clone(),
                        run.token.as_ref().map(|token| token.expose().to_string()),
                    )
                }));
            Ok(ToolOutcome {
                result: json!({"seen": true}),
                is_error: false,
            })
        }
    }

    #[tokio::test]
    async fn a_tool_a_conversation_subagent_calls_sees_the_turns_run() {
        let (mut conversation, _) = conversation(vec![
            call("c1", "agent__helper", json!({"prompt": "look it up"})),
            call("c2", "t__echo", json!({})),
            text("found it"),
            text("the answer"),
        ]);
        let probe = Arc::new(RunProbe::default());
        conversation.catalog = probe.clone();
        conversation.standing_tools = vec!["t__echo".to_string()];
        let run = Arc::new(
            crate::run::Run::new(
                crate::run::Identity {
                    user: "ada".into(),
                    ..Default::default()
                },
                Arc::new(crate::NullSink),
            )
            .with_token(crate::run::RunToken::new("tok_REACH")),
        );
        let turn = run
            .scope(conversation.run_turn(&[], "front", "question"))
            .await
            .unwrap();
        assert_eq!(turn.text, "the answer");
        let seen = probe.0.lock().unwrap();
        assert_eq!(
            *seen,
            [Some((
                run.id.to_string(),
                "ada".to_string(),
                Some("tok_REACH".to_string())
            ))]
        );
    }

    #[tokio::test]
    async fn a_subagent_run_is_logged_but_never_enters_a_view() {
        let (conversation, provider) = conversation(vec![
            call("c1", "agent__helper", json!({"prompt": "look it up"})),
            text("found it"),
            text("the answer"),
        ]);
        let turn = conversation
            .run_turn(&[], "front", "question")
            .await
            .unwrap();
        assert_eq!(turn.text, "the answer");
        let folded = crate::context::fold(&turn.entries);
        let run = folded
            .iter()
            .find_map(|item| match item {
                crate::context::Folded::Subagent(run) => Some(run),
                crate::context::Folded::Entry(_) => None,
            })
            .expect("the subagent run is recorded");
        assert_eq!((run.agent, run.caller), ("helper", "front"));
        let order: Vec<&str> = turn
            .entries
            .iter()
            .map(|entry| match &entry.body {
                EntryBody::AgentStarted { .. } => "started",
                EntryBody::AgentFinished { .. } => "finished",
                EntryBody::Message { .. } if !entry.path.is_empty() => "inside",
                EntryBody::Message {
                    message: ChatMessage::Assistant { tool_calls, .. },
                } if !tool_calls.is_empty() => "call",
                EntryBody::Message {
                    message: ChatMessage::ToolResult { .. },
                } => "result",
                _ => "other",
            })
            .collect();
        assert_eq!(
            order,
            ["other", "call", "started", "inside", "inside", "finished", "result", "other"],
            "the run is recorded right after the message that started it"
        );
        assert_eq!(run.output, Some(&json!({"result": "found it"})));
        assert!(run.final_);
        assert_eq!(run.messages.len(), 2);
        assert!(turn
            .entries
            .iter()
            .filter(|entry| !entry.path.is_empty())
            .all(|entry| entry.path == "agent:helper" && entry.author == "helper"));

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests[1].system,
            format!("You help.\n\n{}", crate::prompts::FILES_RULE)
        );
        assert_eq!(user_text(&requests[1]), "look it up");

        assert_eq!(
            view("front", turn.entries.iter()).len(),
            4,
            "the caller sees its own call and result, never the subagent's messages"
        );
    }

    #[test]
    fn every_conversation_agent_is_told_how_to_show_and_pass_files() {
        let rule = crate::prompts::FILES_RULE;
        assert!(rule.contains("files"));
        assert!(rule.contains("![The pricing page](blob:sha256-"));
        assert!(rule.contains("pass its ref unchanged"));
    }

    #[tokio::test]
    async fn context_rides_in_the_history_so_the_system_prompt_stays_cacheable() {
        let (mut conversation, provider) =
            conversation(vec![text("first"), text("second"), text("third")]);
        let draft = Arc::new(Mutex::new("v1".to_string()));
        let shared = draft.clone();
        conversation.context = Some(Arc::new(move |agent: &str| {
            if agent == "front" {
                vec![format!("## Current draft\n{}", shared.lock().unwrap())]
            } else {
                Vec::new()
            }
        }));
        let first = conversation.run_turn(&[], "front", "one").await.unwrap();
        let mut history = first.entries;
        let second = conversation
            .run_turn(&history, "front", "two")
            .await
            .unwrap();
        assert!(
            !second
                .entries
                .iter()
                .any(|entry| entry.author == "context:front"),
            "an unchanged context isn't repeated"
        );
        history.extend(second.entries);
        *draft.lock().unwrap() = "v2".to_string();
        conversation
            .run_turn(&history, "front", "three")
            .await
            .unwrap();

        let requests = provider.requests.lock().unwrap();
        assert!(requests
            .iter()
            .all(|request| request.system == requests[0].system));
        assert!(!requests[0].system.contains("Current draft"));
        assert!(user_text(&requests[0]).contains("one\n\n## Current draft\nv1"));
        let earlier: Vec<String> = requests[1]
            .messages
            .iter()
            .map(|m| format!("{m:?}"))
            .collect();
        let later: Vec<String> = requests[2]
            .messages
            .iter()
            .map(|m| format!("{m:?}"))
            .collect();
        assert_eq!(
            later[..earlier.len()],
            earlier[..],
            "earlier turns are a stable prefix"
        );
        assert!(user_text(&requests[2]).contains("## Current draft\nv2"));
    }

    #[tokio::test]
    async fn a_subagent_s_model_and_tool_calls_land_on_the_caller_s_tool_result() {
        let (conversation, _) = conversation(vec![
            call("c1", "agent__helper", json!({"prompt": "look it up"})),
            call("c2", "t__echo", json!({"q": "x"})),
            text("found it"),
            text("the answer"),
        ]);
        let turn = conversation
            .run_turn(&[], "front", "question")
            .await
            .unwrap();
        let result = turn
            .entries
            .iter()
            .find(|entry| {
                matches!(
                    &entry.body,
                    EntryBody::Message {
                        message: ChatMessage::ToolResult { tool_call_id, .. }
                    } if tool_call_id == "c1"
                )
            })
            .expect("the subagent's tool result");
        let run = result
            .span
            .as_ref()
            .expect("the tool result names its span");
        let span = |id: &str| turn.spans.iter().find(|span| span.span_id == id).unwrap();
        assert_eq!(span(run).kind, crate::trace::SpanKind::Agent);
        let kinds: Vec<String> = turn
            .spans
            .iter()
            .filter(|span| span.parent_span_id.as_ref() == Some(run))
            .map(|span| match span.kind {
                crate::trace::SpanKind::Model => {
                    format!("model {}", span.attribute("dive.site").unwrap())
                }
                _ => format!("tool {}", span.name),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "model \"agent:front/agent__helper\"",
                "tool t__echo",
                "model \"agent:front/agent__helper\""
            ]
        );
        let root = turn
            .spans
            .iter()
            .find(|span| span.parent_span_id.is_none())
            .unwrap();
        assert_eq!(root.kind, crate::trace::SpanKind::Turn);
        for entry in turn.entries.iter().filter(|entry| entry.usage.is_some()) {
            let model = span(entry.span.as_ref().expect("a model round names its span"));
            assert_eq!(model.kind, crate::trace::SpanKind::Model);
            assert_eq!(model.parent_span_id.as_ref(), Some(&root.span_id));
        }
    }

    #[tokio::test]
    async fn a_subagent_gets_the_conversation_catalog_and_its_context() {
        let (mut conversation, provider) = conversation(vec![
            call("c1", "agent__helper", json!({"prompt": "look it up"})),
            text("found it"),
            text("the answer"),
        ]);
        conversation.context = Some(Arc::new(|agent: &str| {
            if agent == "helper" {
                vec!["## Current draft\n(the draft)".to_string()]
            } else {
                Vec::new()
            }
        }));
        conversation
            .run_turn(&[], "front", "question")
            .await
            .unwrap();
        let requests = provider.requests.lock().unwrap();
        assert!(requests[1]
            .system
            .ends_with("## Current draft\n(the draft)"));
        assert!(!requests[0].system.contains("Current draft"));
        let tools: Vec<&str> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["t__echo"]);
    }

    #[test]
    fn the_view_keeps_the_images_a_user_attached() {
        let entries = [NewEntry::message(
            USER_AUTHOR,
            ChatMessage::User {
                content: "fix this".into(),
                images: vec!["blob:sha256-a.png".into()],
            },
        )];
        let messages = view("front", entries.iter());
        assert!(matches!(
            &messages[..],
            [ChatMessage::User { content, images }] if content == "fix this" && images == &["blob:sha256-a.png".to_string()]
        ));
    }

    #[test]
    fn a_view_keeps_other_agents_text_but_not_their_tool_traffic() {
        let entries = [
            NewEntry::message(USER_AUTHOR, ChatMessage::user("hi")),
            NewEntry::message(
                "front",
                ChatMessage::Assistant {
                    content: Some("checking".into()),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "t__echo".into(),
                        arguments: json!({}),
                    }],
                    thinking: Vec::new(),
                },
            ),
            NewEntry::message(
                "front",
                ChatMessage::ToolResult {
                    tool_call_id: "c1".into(),
                    content: json!({"secret": 1}),
                    is_error: false,
                },
            ),
        ];
        let back = view("back", entries.iter());
        assert_eq!(back.len(), 1);
        let rendered = serde_json::to_string(&back).unwrap();
        assert!(rendered.contains("[front] checking"), "{rendered}");
        assert!(!rendered.contains("secret"), "{rendered}");

        assert_eq!(
            view("front", entries.iter()).len(),
            3,
            "an agent sees its own tool calls and results"
        );
    }

    #[tokio::test]
    async fn after_four_handoffs_the_holder_must_answer() {
        let mut responses = Vec::new();
        for (i, target) in ["back", "front", "back", "front"].iter().enumerate() {
            responses.push(call(
                &format!("c{i}"),
                &format!("transfer_to_{target}"),
                json!({"message": "yours"}),
            ));
        }
        responses.push(text("final answer"));
        let (conversation, provider) = conversation(responses);
        let turn = conversation.run_turn(&[], "front", "go").await.unwrap();

        assert_eq!(turn.text, "final answer");
        assert_eq!(turn.active, "front");
        let handoffs = turn
            .entries
            .iter()
            .filter(|entry| matches!(entry.body, EntryBody::Handoff { .. }))
            .count();
        assert_eq!(handoffs, MAX_HANDOFFS_PER_TURN);
        let requests = provider.requests.lock().unwrap();
        let last_tools: Vec<&str> = requests[4].tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            !last_tools
                .iter()
                .any(|name| name.starts_with(HANDOFF_PREFIX)),
            "{last_tools:?}"
        );
    }

    #[tokio::test]
    async fn an_unknown_agent_names_the_available_ones() {
        let (conversation, _) = conversation(Vec::new());
        let error = conversation
            .run_turn(&[], "nobody", "hi")
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("no agent named 'nobody'"), "{message}");
        assert!(message.contains("helper"), "{message}");
    }

    struct RecordingEcho(Mutex<Vec<(Value, Option<String>)>>);

    #[async_trait]
    impl ToolRegistry for RecordingEcho {
        async fn tools(&self) -> Result<Vec<ToolDef>, ToolError> {
            Echo.tools().await
        }
        async fn invoke(&self, name: &str, input: Value) -> Result<ToolOutcome, ToolError> {
            self.0
                .lock()
                .unwrap()
                .push((input.clone(), crate::run::call_path()));
            Echo.invoke(name, input).await
        }
    }

    fn calls_response(calls: Vec<(&str, &str, Value)>) -> ChatResponse {
        ChatResponse {
            content: None,
            tool_calls: calls
                .into_iter()
                .map(|(id, name, arguments)| ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments,
                })
                .collect(),
            thinking: Vec::new(),
            structured: None,
            stop_reason: StopReason::ToolUse,
            usage: Usage::default(),
        }
    }

    #[tokio::test]
    async fn conversation_and_subagent_calls_produce_distinct_deterministic_paths_with_empty_ids() {
        let recorder = Arc::new(RecordingEcho(Mutex::new(Vec::new())));
        let (mut conversation, _) = conversation(vec![
            // front round 1: direct tool call (index 0) and subagent call (index 1), both empty id.
            calls_response(vec![
                ("", "t__echo", json!({"n": 0})),
                ("", "agent__helper", json!({"prompt": "work"})),
            ]),
            // helper round 1: two tool calls with empty ids.
            calls_response(vec![
                ("", "t__echo", json!({"n": 1})),
                ("", "t__echo", json!({"n": 2})),
            ]),
            // helper round 2: another tool call with empty id.
            calls_response(vec![("", "t__echo", json!({"n": 3}))]),
            // helper final answer.
            text("helped"),
            // front final answer.
            text("done"),
        ]);
        conversation.catalog = recorder.clone();

        let turn = conversation.run_turn(&[], "front", "go").await.unwrap();
        assert_eq!(turn.text, "done");

        let paths: BTreeMap<i64, String> = recorder
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(input, path)| {
                (
                    input["n"].as_i64().unwrap(),
                    path.clone().expect("call path in scope"),
                )
            })
            .collect();
        assert_eq!(
            paths,
            BTreeMap::from([
                (0, "agent:front/round:1/call:0".to_string()),
                (
                    1,
                    "agent:front/round:1/call:1/agent:helper/round:1/call:0".to_string()
                ),
                (
                    2,
                    "agent:front/round:1/call:1/agent:helper/round:1/call:1".to_string()
                ),
                (
                    3,
                    "agent:front/round:1/call:1/agent:helper/round:2/call:0".to_string()
                ),
            ])
        );

        let keys: std::collections::BTreeSet<String> = paths
            .values()
            .map(|path| crate::http_tool::idempotency_key("run-1", path))
            .collect();
        assert_eq!(keys.len(), 4);
    }

    #[tokio::test]
    async fn handoff_cycle_keeps_agent_tool_call_paths_distinct() {
        let recorder = Arc::new(RecordingEcho(Mutex::new(Vec::new())));
        let (mut conversation, _) = conversation(vec![
            calls_response(vec![("", "t__echo", json!({"n": 1}))]),
            call("h1", "transfer_to_back", json!({"message": "over to you"})),
            call("h2", TRANSFER_BACK, json!({"message": "back to you"})),
            calls_response(vec![("", "t__echo", json!({"n": 2}))]),
            text("finished"),
        ]);
        conversation.catalog = recorder.clone();

        let turn = conversation.run_turn(&[], "front", "go").await.unwrap();
        assert_eq!(turn.text, "finished");

        let paths: BTreeMap<i64, String> = recorder
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(input, path)| {
                (
                    input["n"].as_i64().unwrap(),
                    path.clone().expect("call path in scope"),
                )
            })
            .collect();
        assert_eq!(
            paths,
            BTreeMap::from([
                (1, "agent:front/round:1/call:0".to_string()),
                (2, "handoff:2/agent:front/round:1/call:0".to_string()),
            ])
        );
    }
}
