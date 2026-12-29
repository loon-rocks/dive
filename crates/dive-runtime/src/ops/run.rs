use crate::cancel::CancelHandle;
use crate::runtime::{PipelineHooks, Runtime};
use crate::writer::{RunWriter, StoreLost};
use dive_core::packs::Origin;
use dive_core::pipeline::doc::{apply_schema_defaults, validate_input, PlanDoc};
use dive_core::pipeline::{
    catalog, AskOutcome, AskRequest, ExitStatus, Interlocutor, PipelineError, PipelineOutcome,
    Restored,
};
use dive_core::run::{Identity, Run, RunId, RunToken};
use dive_core::store::{
    Claimed, Entry, EntryBody, EntryHook, NewEntry, NewSession, Question, RunEnded, RunMeta,
    RunStarted, RunStatus, SealedToken, SessionKind, StartError, StartRun, StoreError, RUN_AUTHOR,
};
use dive_core::usage::UsageReport;
use dive_core::{EventSink, Store, TeeSink};
use futures::Stream;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const FOLLOW_POLL: Duration = Duration::from_millis(250);

pub const SHUTDOWN_REASON: &str = "the process running it shut down";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanInfo {
    pub identifier: String,
    pub name: String,
    pub description: String,
    pub input_schema: Option<Value>,
    pub result_schema: Option<Value>,
    pub catalog_version: Option<u64>,
}

impl PlanInfo {
    fn of(runtime: &Runtime, doc: &PlanDoc) -> Self {
        Self {
            identifier: doc.identifier.clone(),
            name: doc.name.clone(),
            description: doc.description.clone(),
            input_schema: doc.input_schema.clone(),
            result_schema: doc.output_schema.clone(),
            catalog_version: runtime.tenant().and_then(|tenant| {
                tenant.version_of(dive_core::catalog::Kind::Plan, &doc.identifier)
            }),
        }
    }
}

fn startable(runtime: &Runtime, doc: &PlanDoc) -> bool {
    doc.path.is_some()
        || doc.pack.is_some()
        || runtime
            .tenant()
            .is_some_and(|tenant| tenant.has_plan(&doc.identifier))
}

fn callable(runtime: &Runtime) -> Vec<PlanDoc> {
    let packs = runtime.packs.pack_set();
    runtime
        .plan_docs()
        .docs
        .into_iter()
        .filter(|doc| startable(runtime, doc))
        .filter(|doc| packs.shows(&Origin::Outside, &doc.identifier))
        .collect()
}

pub fn plans(runtime: &Runtime) -> Vec<PlanInfo> {
    callable(runtime)
        .iter()
        .map(|doc| PlanInfo::of(runtime, doc))
        .collect()
}

pub fn plan(runtime: &Runtime, identifier: &str) -> Option<PlanInfo> {
    callable(runtime)
        .iter()
        .find(|doc| doc.identifier == identifier)
        .map(|doc| PlanInfo::of(runtime, doc))
}

#[derive(Debug)]
pub struct StartPlan {
    pub plan: String,
    pub input: Value,
    pub title: Option<String>,
    pub run_id: String,
    pub identity: Identity,
    pub token: Option<RunToken>,
    pub resumable: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StartFailure {
    #[error("no plan named '{0}'")]
    NoPlan(String),
    #[error("plan '{plan}' can't run here: {reason}")]
    Unrunnable { plan: String, reason: String },
    #[error("the input doesn't match the input schema of plan '{plan}'")]
    InvalidInput { plan: String, problems: Vec<String> },
    #[error("run {run} already started")]
    Duplicate { run: String, session: String },
    #[error("this token's jti was already used")]
    JtiTaken,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<StoreError> for StartFailure {
    fn from(error: StoreError) -> Self {
        Self::Internal(anyhow::Error::new(error))
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunControl {
    cancel: CancelHandle,
    interrupted: Arc<AtomicBool>,
    cancelled_by: Arc<std::sync::Mutex<Option<String>>>,
    forced: tokio_util::sync::CancellationToken,
    lost: Arc<OnceLock<StoreLost>>,
}

impl RunControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::SeqCst);
        self.cancel.cancel();
    }

    pub fn force(&self) {
        self.interrupt();
        self.forced.cancel();
    }

    pub fn handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    pub fn cancel(&self, by: &str) {
        self.cancelled_by
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(|| by.to_string());
        self.cancel.cancel();
    }

    pub fn store_lost(&self) -> Option<StoreLost> {
        self.lost.get().cloned()
    }

    fn cancelled_by(&self) -> Option<String> {
        self.cancelled_by
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

pub type Execution = Pin<Box<dyn Future<Output = RunStatus> + Send>>;

pub struct StartedRun {
    pub run_id: String,
    pub session_id: String,
    pub execution: Execution,
}

pub fn check_plan(
    runtime: &Runtime,
    plan: &str,
    input: &mut Value,
) -> Result<PlanDoc, StartFailure> {
    let loaded = runtime.plan_docs();
    let packs = runtime.packs.pack_set();
    let doc = loaded
        .docs
        .iter()
        .filter(|doc| startable(runtime, doc))
        .find(|doc| doc.identifier == plan && packs.shows(&Origin::Outside, &doc.identifier))
        .cloned()
        .ok_or_else(|| StartFailure::NoPlan(plan.to_string()))?;
    let tools = runtime.tool_catalog(&loaded.docs)?;
    let requirements = runtime.requirements_over(&loaded.docs, &runtime.agent_set(), &tools);
    if let Some(refusal) =
        requirements.refusal(&dive_core::requirements::Item::Plan(plan.to_string()))
    {
        return Err(StartFailure::Unrunnable {
            plan: plan.to_string(),
            reason: refusal.to_string(),
        });
    }
    let mut check = catalog::resolve_plan_tools_deep(&doc, &loaded.docs, &tools);
    check.errors.append(&mut check.notes);
    if !check.errors.is_empty() {
        return Err(StartFailure::Unrunnable {
            plan: plan.to_string(),
            reason: format!("unresolvable tools: {}", check.errors.join("; ")),
        });
    }
    if let Some(schema) = &doc.input_schema {
        apply_schema_defaults(schema, input);
    }
    validate_input(&doc, input).map_err(|problems| StartFailure::InvalidInput {
        plan: plan.to_string(),
        problems,
    })?;
    Ok(doc)
}

pub async fn start_plan(
    runtime: &Arc<Runtime>,
    store: &Arc<dyn Store>,
    request: StartPlan,
    control: RunControl,
    events: Arc<dyn EventSink>,
) -> Result<StartedRun, StartFailure> {
    let StartPlan {
        plan,
        mut input,
        title,
        run_id,
        identity,
        token,
        resumable,
    } = request;
    let runtime = &runtime
        .for_tenant(&identity.tenant, &identity.user)
        .await
        .map_err(StartFailure::Internal)?;
    let doc = check_plan(runtime, &plan, &mut input)?;
    if let Some(existing) = store.get_run(&run_id).await? {
        return Err(duplicate(existing, &identity.tenant));
    }
    let steps = Arc::new(StepEntries::new(resumable));
    let events: Arc<dyn EventSink> = Arc::new(TeeSink::new(vec![steps.clone(), events]));
    let sealed = token.as_ref().map(|token| SealedToken::new(token.expose()));
    let mut run = Run::new(identity, events.clone()).with_id(RunId::from(run_id.as_str()));
    if let Some(token) = token {
        run = run.with_token(token);
    }
    let run = Arc::new(run);
    let pin = runtime.tenant().map(|tenant| tenant.pin());
    let writer = begin(
        store,
        &run,
        &doc,
        &input,
        Beginning {
            title: title.as_deref(),
            control: &control,
            catalog: pin,
            resumable,
            token: sealed,
        },
    )
    .await?;
    steps.attach(writer.hook());
    let session_id = writer.session().to_string();
    let execution = execute(
        runtime,
        store,
        Execute {
            run,
            events,
            doc,
            input,
            restored: Restored::default(),
            answers: HashMap::new(),
            writer,
            control,
            resumable,
        },
    )
    .await
    .map_err(StartFailure::Internal)?;
    Ok(StartedRun {
        run_id,
        session_id,
        execution,
    })
}

struct Execute {
    run: Arc<Run>,
    events: Arc<dyn EventSink>,
    doc: PlanDoc,
    input: Value,
    restored: Restored,
    answers: HashMap<String, Value>,
    writer: RunWriter,
    control: RunControl,
    resumable: bool,
}

async fn execute(
    runtime: &Runtime,
    store: &Arc<dyn Store>,
    work: Execute,
) -> anyhow::Result<Execution> {
    let Execute {
        run,
        events,
        doc,
        input,
        restored,
        answers,
        writer,
        control,
        resumable,
    } = work;
    let asker = resumable.then(|| Arc::new(Asker::new(answers)));
    let pipeline = match runtime
        .pipeline_with(
            store,
            events,
            PipelineHooks {
                gate: None,
                interlocutor: asker.clone().map(|asker| asker as Arc<dyn Interlocutor>),
                cancel: Some(control.cancel.clone()),
            },
        )
        .await
    {
        Ok(pipeline) => pipeline,
        Err(error) => {
            let message = error.to_string();
            if let Err(fence) = writer.finish(RunEnded::failed(&message)).await {
                tracing::warn!(error = %fence, "couldn't close the plan run");
            }
            return Err(error);
        }
    };
    Ok(Box::pin(async move {
        let query = format!("Run the '{}' plan", doc.name);
        let work = run.scope(pipeline.run_explicit_from(
            &query,
            doc.steps.clone(),
            doc.finish.clone(),
            Some(input),
            doc.pack.as_ref(),
            restored,
        ));
        let asked = asker
            .as_ref()
            .map(|asker| asker.stop.clone())
            .unwrap_or_default();
        let result = tokio::select! {
            result = control.cancel.run(work) => result.ok(),
            _ = control.forced.cancelled() => None,
            _ = asked.cancelled() => None,
        };
        if let Some(lost) = writer.lost() {
            tracing::warn!(run = %run.id, last_seq = lost.last_seq, "the plan run lost the store: {}", lost.reason);
            let _ = control.lost.set(lost);
            return RunStatus::Interrupted;
        }
        let mut cancelled = writer.cancel_requested();
        if !cancelled {
            if let Some(by) = control.cancelled_by() {
                writer.push(NewEntry::new(RUN_AUTHOR, EntryBody::CancelRequested { by }));
                cancelled = true;
            }
        }
        let question = asker.as_ref().and_then(|asker| asker.pending());
        if let Some(question) = question.filter(|_| !cancelled) {
            return match writer.suspend(question).await {
                Ok(()) => RunStatus::Suspended,
                Err(error) => {
                    tracing::warn!(error = %error, run = %run.id, "couldn't suspend the plan run at its ask");
                    RunStatus::Interrupted
                }
            };
        }
        let stopped = matches!(result, None | Some(Err(PipelineError::Aborted { .. })));
        if resumable && stopped && !cancelled && control.interrupted() {
            return match writer.requeue(SHUTDOWN_REASON).await {
                Ok(()) => RunStatus::Queued,
                Err(error) => {
                    tracing::warn!(error = %error, run = %run.id, "couldn't put the plan run back in the queue");
                    RunStatus::Interrupted
                }
            };
        }
        let ended = ending(result, &run.usage(), cancelled || !control.interrupted());
        let status = ended.status;
        if let Err(error) = writer.finish(ended).await {
            tracing::warn!(error = %error, run = %run.id, "couldn't close the plan run");
        }
        status
    }))
}

#[derive(Debug, thiserror::Error)]
pub enum ResumeFailure {
    #[error("run {0} has no run_started entry to resume from")]
    NoStart(String),
    #[error("the plan this run started with can't be loaded: {0}")]
    Snapshot(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

pub struct Saved {
    pub started: RunStarted,
    pub restored: Restored,
    pub answers: HashMap<String, Value>,
}

struct Asker {
    answers: HashMap<String, Value>,
    pending: std::sync::Mutex<Option<Question>>,
    stop: CancellationToken,
}

impl Asker {
    fn new(answers: HashMap<String, Value>) -> Self {
        Self {
            answers,
            pending: std::sync::Mutex::new(None),
            stop: CancellationToken::new(),
        }
    }

    fn pending(&self) -> Option<Question> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[async_trait::async_trait]
impl Interlocutor for Asker {
    async fn ask(&self, request: AskRequest) -> AskOutcome {
        let path = dive_core::run::step_path(&request.call_stack, &request.path.to_string());
        if let Some(answer) = self.answers.get(&path) {
            return AskOutcome::Answered(answer.clone());
        }
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(Question {
                path,
                prompt: request.prompt,
                schema: request.schema,
                default: request.default,
            });
        self.stop.cancel();
        std::future::pending().await
    }
}

pub fn saved(run: &RunMeta, entries: &[Entry]) -> Option<Saved> {
    let mut started = None;
    let mut restored = Restored::default();
    let mut answers = HashMap::new();
    for entry in entries.iter().filter(|entry| entry.run_id == run.id) {
        match &entry.body {
            EntryBody::RunStarted(first) => started = Some(first.clone()),
            EntryBody::Checkpoint {
                step,
                result,
                branch_steps,
            } => {
                restored.results.insert(step.clone(), result.clone());
                restored.branch_steps = *branch_steps;
            }
            EntryBody::Answer { answer } => {
                answers.insert(entry.path.clone(), answer.clone());
            }
            _ => {}
        }
    }
    started.map(|started| Saved {
        started,
        restored,
        answers,
    })
}

pub async fn resume_plan(
    runtime: &Arc<Runtime>,
    store: &Arc<dyn Store>,
    claimed: Claimed,
    claimed_at: tokio::time::Instant,
    control: RunControl,
    events: Arc<dyn EventSink>,
) -> Result<StartedRun, ResumeFailure> {
    let Claimed { lease, run: meta } = claimed;
    let writer = RunWriter::resume(
        Arc::clone(store),
        lease,
        claimed_at,
        Some(control.cancel.clone()),
    );
    match prepare(runtime, store, &meta, writer, control, events).await {
        Ok(execution) => Ok(StartedRun {
            run_id: meta.id,
            session_id: meta.session,
            execution,
        }),
        Err((Some(writer), failure @ ResumeFailure::Store(_))) => {
            tracing::warn!(
                error = %failure,
                run = %meta.id,
                "requeueing a run after a store error while preparing to resume"
            );
            if let Err(error) = writer.requeue(&failure.to_string()).await {
                tracing::warn!(
                    error = %error,
                    run = %meta.id,
                    "couldn't put a run back in the queue"
                );
            }
            Err(failure)
        }
        Err((Some(writer), failure)) => {
            if let Err(error) = writer.finish(RunEnded::failed(&failure.to_string())).await {
                tracing::warn!(error = %error, run = %meta.id, "couldn't close a run that can't resume");
            }
            Err(failure)
        }
        Err((None, failure)) => Err(failure),
    }
}

type Unprepared = (Option<RunWriter>, ResumeFailure);

fn store_error(error: &anyhow::Error) -> Option<StoreError> {
    error.chain().find_map(|cause| {
        if let Some(store) = cause.downcast_ref::<StoreError>() {
            return Some(StoreError(store.0.clone()));
        }
        if let Some(dive_core::catalog::CatalogError::Store(message)) =
            cause.downcast_ref::<dive_core::catalog::CatalogError>()
        {
            return Some(StoreError(format!("catalog: {message}")));
        }
        None
    })
}

async fn prepare(
    runtime: &Arc<Runtime>,
    store: &Arc<dyn Store>,
    meta: &RunMeta,
    writer: RunWriter,
    control: RunControl,
    events: Arc<dyn EventSink>,
) -> Result<Execution, Unprepared> {
    let entries = match store
        .load_entries(&meta.session, Some(meta.first_seq.saturating_sub(1)))
        .await
    {
        Ok(entries) => entries,
        Err(error) => return Err((Some(writer), error.into())),
    };
    let Some(Saved {
        started,
        restored,
        answers,
    }) = saved(meta, &entries)
    else {
        return Err((Some(writer), ResumeFailure::NoStart(meta.id.clone())));
    };
    let snapshot = started.plan.clone().unwrap_or(Value::Null);
    let mut doc: PlanDoc = match serde_json::from_value(snapshot) {
        Ok(doc) => doc,
        Err(error) => {
            return Err((Some(writer), ResumeFailure::Snapshot(error.to_string())));
        }
    };
    let identity = started.identity.clone();
    let runtime = match runtime.for_tenant(&identity.tenant, &identity.user).await {
        Ok(runtime) => runtime,
        Err(error) => {
            let failure = match store_error(&error) {
                Some(store) => ResumeFailure::Store(store),
                None => ResumeFailure::Internal(error),
            };
            return Err((Some(writer), failure));
        }
    };
    if let Some(deployed) = runtime
        .plan_docs()
        .docs
        .into_iter()
        .find(|deployed| deployed.identifier == doc.identifier)
    {
        doc.pack = deployed.pack;
        doc.path = deployed.path;
    }
    let steps = Arc::new(StepEntries::new(true));
    steps.attach(writer.hook());
    let events: Arc<dyn EventSink> = Arc::new(TeeSink::new(vec![steps, events]));
    let mut run = Run::new(identity, events.clone()).with_id(RunId::from(meta.id.as_str()));
    if let Some(token) = &meta.token {
        run = run.with_token(RunToken::new(token.expose()));
    }
    execute(
        &runtime,
        store,
        Execute {
            run: Arc::new(run),
            events,
            doc,
            input: started.input,
            restored,
            answers,
            writer,
            control,
            resumable: true,
        },
    )
    .await
    .map_err(|error| (None, ResumeFailure::Internal(error)))
}

struct Beginning<'a> {
    title: Option<&'a str>,
    control: &'a RunControl,
    catalog: Option<dive_core::store::CatalogPin>,
    resumable: bool,
    token: Option<SealedToken>,
}

async fn begin(
    store: &Arc<dyn Store>,
    run: &Run,
    doc: &PlanDoc,
    input: &Value,
    beginning: Beginning<'_>,
) -> Result<RunWriter, StartFailure> {
    let Beginning {
        title,
        control,
        catalog,
        resumable,
        token,
    } = beginning;
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&doc.name);
    let session = store
        .create_session(NewSession::plan(title, &doc.identifier, &run.identity))
        .await?;
    let start = StartRun {
        run_id: run.id.to_string(),
        session: session.id.clone(),
        kind: SessionKind::Plan,
        holder: crate::writer::holder().to_string(),
        token_expires_at: None,
        started: RunStarted {
            input: input.clone(),
            identity: run.identity.clone(),
            trace_id: run.trace.as_ref().map(|trace| trace.trace_id.clone()),
            plan: serde_json::to_value(doc).ok(),
            synthetic: false,
            catalog,
        },
        resumable,
        token,
    };
    match RunWriter::start(Arc::clone(store), start, Some(control.cancel.clone())).await {
        Ok(writer) => Ok(writer),
        Err(error) => {
            if let Err(cleanup) = store.delete_session(&session.id).await {
                tracing::warn!(error = %cleanup, session = %session.id, "couldn't remove an unused session");
            }
            Err(match error {
                StartError::Duplicate { .. } => match store.get_run(run.id.as_str()).await? {
                    Some(existing) => duplicate(existing, &run.identity.tenant),
                    None => StartFailure::Internal(anyhow::Error::new(error)),
                },
                other => StartFailure::Internal(anyhow::Error::new(other)),
            })
        }
    }
}

fn duplicate(existing: RunMeta, tenant: &str) -> StartFailure {
    if existing.tenant == tenant {
        StartFailure::Duplicate {
            run: existing.id,
            session: existing.session,
        }
    } else {
        StartFailure::JtiTaken
    }
}

pub fn ending(
    result: Option<Result<PipelineOutcome, PipelineError>>,
    usage: &UsageReport,
    cancelled: bool,
) -> RunEnded {
    let stopped = if cancelled {
        RunStatus::Cancelled
    } else {
        RunStatus::Interrupted
    };
    let ended = match result {
        None | Some(Err(PipelineError::Aborted { .. })) => RunEnded::new(stopped),
        Some(Ok(outcome)) => {
            let output = Some(crate::telemetry::plan_output(&outcome));
            match &outcome.exit {
                Some(exit) if exit.status == ExitStatus::Error => RunEnded {
                    error: Some(exit.message.clone()),
                    ..RunEnded::completed(output)
                },
                _ => RunEnded::completed(output),
            }
        }
        Some(Err(error)) => RunEnded::failed(&error.to_string()),
    };
    ended.with_usage(serde_json::to_value(usage).ok())
}

#[derive(Default)]
struct StepEntries {
    hook: OnceLock<EntryHook>,
    checkpoints: bool,
}

impl StepEntries {
    fn new(checkpoints: bool) -> Self {
        Self {
            hook: OnceLock::new(),
            checkpoints,
        }
    }

    fn attach(&self, hook: EntryHook) {
        let _ = self.hook.set(hook);
    }

    fn push(&self, call_stack: &[String], path: &str, body: EntryBody) {
        if let Some(hook) = self.hook.get() {
            hook(NewEntry::new(RUN_AUTHOR, body).at_path(&step_path(call_stack, path), None));
        }
    }
}

pub use dive_core::run::step_path;

impl EventSink for StepEntries {
    fn step_started(&self, call_stack: &[String], path: &str, tool: &str, input: &Value) {
        self.push(
            call_stack,
            path,
            EntryBody::StepStarted {
                step: path.to_string(),
                tool: Some(tool.to_string()),
                input: input.clone(),
            },
        );
    }

    fn step_finished(
        &self,
        call_stack: &[String],
        path: &str,
        _tool: &str,
        result: &Value,
        is_error: bool,
        _elapsed: Duration,
    ) {
        self.push(
            call_stack,
            path,
            EntryBody::StepFinished {
                step: path.to_string(),
                output: result.clone(),
                is_error,
            },
        );
    }

    fn step_committed(&self, step: &str, result: &Value, branch_steps: usize) {
        if !self.checkpoints {
            return;
        }
        if let Some(hook) = self.hook.get() {
            hook(NewEntry::new(
                RUN_AUTHOR,
                EntryBody::Checkpoint {
                    step: step.to_string(),
                    result: result.clone(),
                    branch_steps,
                },
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    ExitGate,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunView {
    pub id: String,
    pub session_id: String,
    pub plan: Option<String>,
    pub status: RunStatus,
    pub outcome: Option<Outcome>,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub first_seq: u64,
    pub last_seq: Option<u64>,
    pub cancel_requested: bool,
    pub usage: Option<Value>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub question: Option<Question>,
}

fn timestamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

pub async fn view(store: &dyn Store, run: &RunMeta) -> Result<RunView, StoreError> {
    let plan = store
        .get_session(&run.session)
        .await?
        .and_then(|session| session.plan);
    let ended = match run.last_seq {
        Some(last) if run.status != RunStatus::Running => store
            .load_entries(&run.session, Some(last.saturating_sub(1)))
            .await?
            .into_iter()
            .filter(|entry| entry.run_id == run.id)
            .find_map(|entry| match entry.body {
                EntryBody::RunEnded(ended) => Some(ended),
                _ => None,
            }),
        _ => None,
    };
    let outcome = (run.status == RunStatus::Completed).then(|| {
        match ended.as_ref().and_then(|ended| ended.error.as_ref()) {
            Some(_) => Outcome::ExitGate,
            None => Outcome::Ok,
        }
    });
    let (result, error, usage) = match ended {
        Some(ended) => (ended.outcome, ended.error, ended.run_usage),
        None => (None, None, None),
    };
    Ok(RunView {
        id: run.id.clone(),
        session_id: run.session.clone(),
        plan,
        status: run.status,
        outcome,
        result,
        error,
        first_seq: run.first_seq,
        last_seq: run.last_seq,
        cancel_requested: run.cancel_requested,
        usage,
        started_at: timestamp(run.started_at),
        ended_at: run.ended_at.map(timestamp),
        question: run.asking.clone(),
    })
}

struct Follow {
    store: Arc<dyn Store>,
    session: String,
    run: String,
    cursor: u64,
    pending: VecDeque<Followed>,
    done: bool,
    poll: Duration,
    first: bool,
    asking: Option<Question>,
}

#[derive(Debug, Clone)]
pub enum Followed {
    Entry(Box<Entry>),
    Suspended(Question),
}

fn asked(entry: &Entry) -> Option<Question> {
    let EntryBody::Ask { question } = &entry.body else {
        return None;
    };
    Some(Question {
        path: entry.path.clone(),
        prompt: question["prompt"].as_str().unwrap_or_default().to_string(),
        schema: question.get("schema").cloned().unwrap_or(Value::Null),
        default: question
            .get("default")
            .filter(|value| !value.is_null())
            .cloned(),
    })
}

pub fn follow(
    store: Arc<dyn Store>,
    run: &RunMeta,
    after: Option<u64>,
    poll: Duration,
) -> impl Stream<Item = Result<Entry, StoreError>> + Send + 'static {
    use futures::StreamExt;
    follow_run(store, run, after, poll).filter_map(|item| async move {
        match item {
            Ok(Followed::Entry(entry)) => Some(Ok(*entry)),
            Ok(Followed::Suspended(_)) => None,
            Err(error) => Some(Err(error)),
        }
    })
}

pub fn follow_run(
    store: Arc<dyn Store>,
    run: &RunMeta,
    after: Option<u64>,
    poll: Duration,
) -> impl Stream<Item = Result<Followed, StoreError>> + Send + 'static {
    let state = Follow {
        store,
        session: run.session.clone(),
        run: run.id.clone(),
        cursor: after.unwrap_or(0).max(run.first_seq.saturating_sub(1)),
        pending: VecDeque::new(),
        done: false,
        poll,
        first: true,
        asking: run
            .asking
            .clone()
            .filter(|_| run.status == RunStatus::Suspended),
    };
    futures::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                if matches!(&item, Followed::Entry(entry) if matches!(entry.body, EntryBody::RunEnded(_)))
                {
                    state.done = true;
                }
                return Some((Ok(item), state));
            }
            if state.done {
                return None;
            }
            let first = state.first;
            if !first {
                tokio::time::sleep(state.poll).await;
            }
            state.first = false;
            match state
                .store
                .load_entries(&state.session, Some(state.cursor))
                .await
            {
                Ok(entries) => {
                    let mut last = None;
                    for entry in entries {
                        state.cursor = state.cursor.max(entry.seq);
                        if entry.run_id == state.run {
                            last = Some(asked(&entry));
                            state.pending.push_back(Followed::Entry(Box::new(entry)));
                        }
                    }
                    let waiting = match last {
                        Some(question) => question,
                        None if first => state.asking.take(),
                        None => None,
                    };
                    if let Some(question) = waiting {
                        state.pending.push_back(Followed::Suspended(question));
                    }
                }
                Err(error) => {
                    state.done = true;
                    return Some((Err(error), state));
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn identity() -> Identity {
        crate::ops::session::tests::identity()
    }

    async fn ended_run(store: &Arc<dyn Store>) -> RunMeta {
        let run = Arc::new(Run::new(identity(), Arc::new(dive_core::NullSink)));
        let doc: PlanDoc =
            serde_yaml::from_str("identifier: digest\nname: Digest\ndescription: d\nsteps: []\n")
                .unwrap();
        let control = RunControl::new();
        let writer = begin(
            store,
            &run,
            &doc,
            &serde_json::json!({"day": 1}),
            Beginning {
                title: Some("Digest for Monday"),
                control: &control,
                catalog: None,
                resumable: false,
                token: None,
            },
        )
        .await
        .unwrap();
        let steps = StepEntries::default();
        steps.attach(writer.hook());
        steps.step_started(&[], "E0", "builtin__reshape", &serde_json::json!({}));
        steps.step_finished(
            &["inner".to_string()],
            "E1",
            "builtin__reshape",
            &serde_json::json!({"ok": true}),
            false,
            Duration::ZERO,
        );
        writer
            .finish(RunEnded::completed(Some(
                serde_json::json!({"day": "monday"}),
            )))
            .await
            .unwrap();
        store.get_run(run.id.as_str()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_finished_run_reads_back_with_its_plan_result_and_ok_outcome() {
        let store: Arc<dyn Store> = Arc::new(dive_store::MemoryStore::new());
        let meta = ended_run(&store).await;
        let view = view(store.as_ref(), &meta).await.unwrap();
        assert_eq!(view.plan.as_deref(), Some("digest"));
        assert_eq!(view.status, RunStatus::Completed);
        assert_eq!(view.outcome, Some(Outcome::Ok));
        assert_eq!(view.result, Some(serde_json::json!({"day": "monday"})));
        let session = store.get_session(&meta.session).await.unwrap().unwrap();
        assert_eq!(session.title, "Digest for Monday");
    }

    #[tokio::test]
    async fn following_a_finished_run_replays_its_entries_after_the_cursor_and_ends() {
        let store: Arc<dyn Store> = Arc::new(dive_store::MemoryStore::new());
        let meta = ended_run(&store).await;
        let all: Vec<Entry> = follow(store.clone(), &meta, None, Duration::from_millis(1))
            .map(Result::unwrap)
            .collect()
            .await;
        let kinds: Vec<&str> = all
            .iter()
            .map(|entry| match &entry.body {
                EntryBody::RunStarted(_) => "run_started",
                EntryBody::StepStarted { .. } => "step_started",
                EntryBody::StepFinished { .. } => "step_finished",
                EntryBody::RunEnded(_) => "run_ended",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["run_started", "step_started", "step_finished", "run_ended"]
        );
        assert_eq!(all[1].path, "step:E0");
        assert_eq!(all[2].path, "plan:inner/step:E1");
        let rest: Vec<u64> = follow(
            store.clone(),
            &meta,
            Some(all[1].seq),
            Duration::from_millis(1),
        )
        .map(|entry| entry.unwrap().seq)
        .collect()
        .await;
        assert_eq!(rest, vec![all[2].seq, all[3].seq]);
    }

    fn two_step_runtime(root: &std::path::Path) -> Arc<Runtime> {
        let tools = root.join("tools");
        let plans = root.join("plans");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            tools.join("stamp.yaml"),
            "version: 1\nname: stamp\ndescription: Stamps.\nkind: exec\ncommand: bash\nargs: [\"-c\", \"echo '{}'\"]\ninput_schema: {type: object}\n",
        )
        .unwrap();
        std::fs::write(
            plans.join("stamps.yaml"),
            "version: 2\nidentifier: stamps\nname: Stamps\ndescription: Two stamps.\nsteps:\n- id: a\n  tool_name: user__stamp\n  input: {}\n- id: b\n  tool_name: user__stamp\n  input: {}\nfinish:\n  output:\n    done: '{{b}}'\n",
        )
        .unwrap();
        let mut config = dive_config::Config::default();
        config.tools.paths = vec![tools];
        config.plans.paths = vec![plans];
        let options = crate::runtime::RuntimeOptions {
            storage_backend: Some("memory".to_string()),
            ..Default::default()
        };
        Arc::new(
            Runtime::with_packs(config, crate::packs::InstalledPacks::default(), options)
                .unwrap()
                .on_workspace(&crate::runtime::Workspace::new(root)),
        )
    }

    fn stamps() -> StartPlan {
        StartPlan {
            plan: "stamps".to_string(),
            input: serde_json::json!({}),
            title: None,
            run_id: uuid::Uuid::new_v4().to_string(),
            identity: identity(),
            token: None,
            resumable: false,
        }
    }

    #[tokio::test]
    async fn a_plan_run_whose_store_refuses_its_writes_reports_the_store_lost_not_a_cancel() {
        let root = tempfile::tempdir().unwrap();
        let runtime = two_step_runtime(root.path());
        let store: Arc<dyn Store> = Arc::new(crate::writer::tests::Flaky::refusing_after(1));
        let control = RunControl::new();
        let started = start_plan(
            &runtime,
            &store,
            stamps(),
            control.clone(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .unwrap();
        assert_eq!(control.store_lost(), None);
        let status = started.execution.await;
        assert_eq!(status, RunStatus::Interrupted);
        let lost = control
            .store_lost()
            .expect("the control reports the lost store");
        assert_eq!(lost.run, started.run_id);
        assert_eq!(lost.session, started.session_id);
        let entries = store.load_entries(&started.session_id, None).await.unwrap();
        assert_eq!(lost.last_seq, entries.last().unwrap().seq);
        assert!(entries
            .iter()
            .all(|entry| !matches!(entry.body, EntryBody::CancelRequested { .. })));
    }

    #[tokio::test]
    async fn a_cancelled_plan_run_still_ends_cancelled_with_no_store_lost() {
        let root = tempfile::tempdir().unwrap();
        let runtime = two_step_runtime(root.path());
        let store: Arc<dyn Store> = Arc::new(crate::writer::tests::Flaky::new());
        let control = RunControl::new();
        let started = start_plan(
            &runtime,
            &store,
            stamps(),
            control.clone(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .unwrap();
        control.cancel("ada");
        assert_eq!(started.execution.await, RunStatus::Cancelled);
        assert_eq!(control.store_lost(), None);
        let run = store.get_run(&started.run_id).await.unwrap().unwrap();
        assert_eq!(run.status, RunStatus::Cancelled);
    }

    #[test]
    fn an_exit_gate_completes_the_run_with_its_message_and_a_stop_without_a_cancel_interrupts() {
        let interrupted = ending(None, &UsageReport::default(), false);
        assert_eq!(interrupted.status, RunStatus::Interrupted);
        let cancelled = ending(None, &UsageReport::default(), true);
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        let failed = ending(
            Some(Err(PipelineError::OutputRender("boom".into()))),
            &UsageReport::default(),
            true,
        );
        assert_eq!(failed.status, RunStatus::Failed);
    }

    async fn queued_stamps_run(runtime: &Runtime, store: &Arc<dyn Store>) -> (String, String) {
        let doc = runtime
            .plan_docs()
            .docs
            .into_iter()
            .find(|doc| doc.identifier == "stamps")
            .unwrap();
        let run = Arc::new(Run::new(identity(), Arc::new(dive_core::NullSink)));
        let control = RunControl::new();
        let writer = begin(
            store,
            &run,
            &doc,
            &serde_json::json!({}),
            Beginning {
                title: None,
                control: &control,
                catalog: None,
                resumable: true,
                token: None,
            },
        )
        .await
        .unwrap();
        let session_id = writer.session().to_string();
        let run_id = run.id.to_string();
        writer.requeue(SHUTDOWN_REASON).await.unwrap();
        (run_id, session_id)
    }

    #[tokio::test]
    async fn a_transient_load_entries_error_during_resume_requeues_without_burning_max_lost() {
        let root = tempfile::tempdir().unwrap();
        let runtime = two_step_runtime(root.path());
        let flaky = Arc::new(crate::writer::tests::Flaky::new());
        let store: Arc<dyn Store> = flaky.clone();
        let (run_id, session_id) = queued_stamps_run(&runtime, &store).await;

        let attempts = dive_core::store::MAX_LOST as usize + 2;
        flaky.fail_loads(attempts);

        for _ in 0..attempts {
            let claimed_at = tokio::time::Instant::now();
            let claimed = store
                .claim_queued("worker-a", 10, &[])
                .await
                .unwrap()
                .pop()
                .expect("the queued run can be claimed");
            let err = resume_plan(
                &runtime,
                &store,
                claimed,
                claimed_at,
                RunControl::new(),
                Arc::new(dive_core::NullSink),
            )
            .await
            .err()
            .expect("transient load_entries error fails this resume attempt");
            assert!(
                matches!(err, ResumeFailure::Store(_)),
                "expected store error, got {err:?}"
            );

            let meta = store.get_run(&run_id).await.unwrap().unwrap();
            assert_eq!(meta.status, RunStatus::Queued);
            assert_eq!(
                meta.lost, 0,
                "transient store errors must not burn MAX_LOST"
            );
            assert_eq!(meta.ended_at, None);

            let session = store.get_session(&session_id).await.unwrap().unwrap();
            assert_eq!(session.lease_holder, None);
        }

        let entries = store.load_entries(&session_id, None).await.unwrap();
        assert!(entries
            .iter()
            .all(|entry| !matches!(entry.body, EntryBody::RunEnded(_))));
        assert!(entries
            .iter()
            .all(|entry| !matches!(entry.body, EntryBody::RunRequeued { lost: true, .. })));

        let claimed_at = tokio::time::Instant::now();
        let claimed = store
            .claim_queued("worker-a", 10, &[])
            .await
            .unwrap()
            .pop()
            .expect("the run remains claimable after transient errors clear");
        let started = resume_plan(
            &runtime,
            &store,
            claimed,
            claimed_at,
            RunControl::new(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .unwrap();
        assert_eq!(started.execution.await, RunStatus::Completed);
        let meta = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(meta.status, RunStatus::Completed);
        assert_eq!(meta.lost, 0);
    }

    struct FlakyCatalog {
        inner: dive_store::MemoryCatalog,
        fail_live: std::sync::atomic::AtomicUsize,
    }

    impl FlakyCatalog {
        fn failing(times: usize) -> Self {
            Self {
                inner: dive_store::MemoryCatalog::new(),
                fail_live: std::sync::atomic::AtomicUsize::new(times),
            }
        }
    }

    #[async_trait::async_trait]
    impl dive_core::catalog::Catalog for FlakyCatalog {
        async fn save(
            &self,
            tenant: &str,
            kind: dive_core::catalog::Kind,
            name: &str,
            source: &str,
            author: &str,
        ) -> Result<dive_core::catalog::Saved, dive_core::catalog::CatalogError> {
            self.inner.save(tenant, kind, name, source, author).await
        }

        async fn live(
            &self,
            tenant: &str,
        ) -> Result<dive_core::catalog::Live, dive_core::catalog::CatalogError> {
            let failed = self
                .fail_live
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
            if failed.is_ok() {
                return Err(dive_core::catalog::CatalogError::Store(
                    "postgres: connection reset".to_string(),
                ));
            }
            self.inner.live(tenant).await
        }

        async fn get(
            &self,
            tenant: &str,
            kind: dive_core::catalog::Kind,
            name: &str,
            version: Option<u64>,
        ) -> Result<Option<dive_core::catalog::Version>, dive_core::catalog::CatalogError> {
            self.inner.get(tenant, kind, name, version).await
        }

        async fn versions(
            &self,
            tenant: &str,
            kind: dive_core::catalog::Kind,
            name: &str,
        ) -> Result<Vec<dive_core::catalog::Version>, dive_core::catalog::CatalogError> {
            self.inner.versions(tenant, kind, name).await
        }

        async fn set_live(
            &self,
            tenant: &str,
            kind: dive_core::catalog::Kind,
            name: &str,
            version: u64,
            by: &str,
        ) -> Result<u64, dive_core::catalog::CatalogError> {
            self.inner.set_live(tenant, kind, name, version, by).await
        }

        async fn remove(
            &self,
            tenant: &str,
            kind: dive_core::catalog::Kind,
            name: &str,
            by: &str,
        ) -> Result<Option<u64>, dive_core::catalog::CatalogError> {
            self.inner.remove(tenant, kind, name, by).await
        }

        async fn at(
            &self,
            tenant: &str,
            revision: u64,
        ) -> Result<dive_core::catalog::Live, dive_core::catalog::CatalogError> {
            self.inner.at(tenant, revision).await
        }
    }

    #[tokio::test]
    async fn a_transient_catalog_store_error_in_for_tenant_requeues_without_burning_max_lost() {
        let root = tempfile::tempdir().unwrap();
        let plans = root.path().join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            plans.join("stamps.yaml"),
            "version: 2\nidentifier: stamps\nname: Stamps\ndescription: Pure reshape.\nsteps:\n- id: a\n  tool_name: builtin__reshape\n  input:\n    shape: {ok: true}\nfinish:\n  output:\n    done: '{{a}}'\n",
        )
        .unwrap();
        let mut config = dive_config::Config::default();
        config.plans.paths = vec![plans];
        let options = crate::runtime::RuntimeOptions {
            mode: crate::runtime::Mode::Serve,
            storage_backend: Some("memory".to_string()),
            ..Default::default()
        };
        let runtime = Arc::new(
            Runtime::with_packs(config, crate::packs::InstalledPacks::default(), options)
                .unwrap()
                .on_workspace(&crate::runtime::Workspace::new(root.path()))
                .with_catalog(Arc::new(FlakyCatalog::failing(2))),
        );
        let store: Arc<dyn Store> = Arc::new(dive_store::MemoryStore::new());
        let (run_id, session_id) = queued_stamps_run(&runtime, &store).await;

        for _ in 0..2 {
            let claimed_at = tokio::time::Instant::now();
            let claimed = store
                .claim_queued("worker-a", 10, &[])
                .await
                .unwrap()
                .pop()
                .expect("the queued run can be claimed");
            let err = resume_plan(
                &runtime,
                &store,
                claimed,
                claimed_at,
                RunControl::new(),
                Arc::new(dive_core::NullSink),
            )
            .await
            .err()
            .expect("transient catalog error fails this resume attempt");
            assert!(
                matches!(err, ResumeFailure::Store(_)),
                "expected store error, got {err:?}"
            );
            let meta = store.get_run(&run_id).await.unwrap().unwrap();
            assert_eq!(meta.status, RunStatus::Queued);
            assert_eq!(meta.lost, 0);
            let session = store.get_session(&session_id).await.unwrap().unwrap();
            assert_eq!(session.lease_holder, None);
        }

        let claimed_at = tokio::time::Instant::now();
        let claimed = store
            .claim_queued("worker-a", 10, &[])
            .await
            .unwrap()
            .pop()
            .expect("the run can be claimed once the catalog recovers");
        let started = resume_plan(
            &runtime,
            &store,
            claimed,
            claimed_at,
            RunControl::new(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .unwrap();
        assert_eq!(started.execution.await, RunStatus::Completed);
        let meta = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(meta.status, RunStatus::Completed);
        assert_eq!(meta.lost, 0);
    }

    #[tokio::test]
    async fn a_corrupt_plan_snapshot_during_resume_fails_the_run() {
        let root = tempfile::tempdir().unwrap();
        let runtime = two_step_runtime(root.path());
        let store: Arc<dyn Store> = Arc::new(dive_store::MemoryStore::new());
        let session = store
            .create_session(NewSession::plan("Broken", "stamps", &identity()))
            .await
            .unwrap();
        let run_id = uuid::Uuid::new_v4().to_string();
        let lease = store
            .start_run(StartRun {
                run_id: run_id.clone(),
                session: session.id.clone(),
                kind: SessionKind::Plan,
                holder: "worker-a".to_string(),
                token_expires_at: None,
                started: RunStarted {
                    input: serde_json::json!({}),
                    identity: identity(),
                    trace_id: None,
                    plan: Some(serde_json::json!({"not": "a plan"})),
                    synthetic: false,
                    catalog: None,
                },
                resumable: true,
                token: None,
            })
            .await
            .unwrap();
        store.requeue(&lease, SHUTDOWN_REASON).await.unwrap();
        let claimed_at = tokio::time::Instant::now();
        let claimed = store
            .claim_queued("worker-b", 10, &[])
            .await
            .unwrap()
            .pop()
            .unwrap();

        let err = resume_plan(
            &runtime,
            &store,
            claimed,
            claimed_at,
            RunControl::new(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .err()
        .expect("corrupt snapshot fails resume");
        assert!(
            matches!(err, ResumeFailure::Snapshot(_)),
            "expected Snapshot failure, got {err:?}"
        );

        let meta = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(meta.status, RunStatus::Failed);
        assert!(meta.ended_at.is_some());
        let entries = store.load_entries(&session.id, None).await.unwrap();
        assert!(entries.iter().any(|entry| matches!(
            entry.body,
            EntryBody::RunEnded(RunEnded {
                status: RunStatus::Failed,
                ..
            })
        )));
    }

    #[tokio::test]
    async fn a_missing_run_started_entry_during_resume_fails_the_run() {
        let root = tempfile::tempdir().unwrap();
        let runtime = two_step_runtime(root.path());
        let store: Arc<dyn Store> = Arc::new(dive_store::MemoryStore::new());
        let (run_id, session_id) = queued_stamps_run(&runtime, &store).await;
        let claimed_at = tokio::time::Instant::now();
        let mut claimed = store
            .claim_queued("worker-b", 10, &[])
            .await
            .unwrap()
            .pop()
            .unwrap();
        claimed.run.first_seq = 2;

        let err = resume_plan(
            &runtime,
            &store,
            claimed,
            claimed_at,
            RunControl::new(),
            Arc::new(dive_core::NullSink),
        )
        .await
        .err()
        .expect("missing run_started fails resume");
        assert!(
            matches!(err, ResumeFailure::NoStart(_)),
            "expected NoStart failure, got {err:?}"
        );

        let meta = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(meta.status, RunStatus::Failed);
        assert!(meta.ended_at.is_some());
        let entries = store.load_entries(&session_id, None).await.unwrap();
        assert!(entries.iter().any(|entry| matches!(
            entry.body,
            EntryBody::RunEnded(RunEnded {
                status: RunStatus::Failed,
                ..
            })
        )));
    }
}
