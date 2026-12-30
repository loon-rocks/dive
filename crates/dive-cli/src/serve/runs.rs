use super::auth::{Caller, Claims};
use super::error::{ErrorBody, ServeError};
use super::plans::{valid_jti, MAX_JTI};
use super::AppState;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use dive_core::store::{Answer, AnswerOutcome, Question, RunMeta, RunStatus, SealedToken};
use dive_runtime::ops::run::{self, Outcome, RunView};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct RunBody {
    pub id: String,
    pub session_id: String,
    #[schema(example = "triage")]
    pub plan: Option<String>,
    #[schema(value_type = String, example = "completed")]
    pub status: RunStatus,
    #[schema(value_type = Option<String>, example = "ok")]
    pub outcome: Option<Outcome>,
    #[schema(value_type = Option<Object>)]
    pub result: Option<Value>,
    pub error: Option<String>,
    pub first_seq: u64,
    pub last_seq: Option<u64>,
    pub cancel_requested: bool,
    #[schema(value_type = Option<Object>)]
    pub usage: Option<Value>,
    #[schema(example = "2026-11-11T17:02:11Z")]
    pub started_at: String,
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<QuestionBody>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QuestionBody {
    #[schema(example = "step:approve")]
    pub path: String,
    pub prompt: String,
    #[schema(value_type = Object)]
    pub schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub default: Option<Value>,
}

impl From<Question> for QuestionBody {
    fn from(question: Question) -> Self {
        Self {
            path: question.path,
            prompt: question.prompt,
            schema: question.schema,
            default: question.default,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AnswerBody {
    #[schema(value_type = String, required = true, example = "step:approve")]
    pub path: Option<String>,
    #[schema(value_type = Value, required = true, example = json!({"ok": true}))]
    pub answer: Option<Value>,
}

impl From<RunView> for RunBody {
    fn from(view: RunView) -> Self {
        Self {
            id: view.id,
            session_id: view.session_id,
            plan: view.plan,
            status: view.status,
            outcome: view.outcome,
            result: view.result,
            error: view.error,
            first_seq: view.first_seq,
            last_seq: view.last_seq,
            cancel_requested: view.cancel_requested,
            usage: view.usage,
            started_at: view.started_at,
            ended_at: view.ended_at,
            question: view.question.map(QuestionBody::from),
        }
    }
}

pub async fn owned_run(
    state: &AppState,
    claims: &Claims,
    run: &str,
) -> Result<RunMeta, ServeError> {
    state
        .store
        .get_run(run)
        .await?
        .filter(|meta| meta.tenant == claims.tenant)
        .ok_or_else(|| ServeError::run_not_found(run))
}

async fn body(state: &AppState, meta: &RunMeta) -> Result<Json<RunBody>, ServeError> {
    Ok(Json(RunBody::from(
        run::view(state.store.as_ref(), meta).await?,
    )))
}

#[utoipa::path(
    get,
    path = "/v1/runs/{run}",
    tag = "runs",
    params(("run" = String, Path, description = "The run's id")),
    security(("run_token" = ["runs:read"])),
    responses(
        (status = 200, description = "The run", body = RunBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn show(
    State(state): State<Arc<AppState>>,
    Path(run): Path<String>,
    caller: Caller,
) -> Result<Json<RunBody>, ServeError> {
    caller.claims.require("runs:read")?;
    let meta = owned_run(&state, &caller.claims, &run).await?;
    body(&state, &meta).await
}

#[utoipa::path(
    post,
    path = "/v1/runs/{run}/cancel",
    tag = "runs",
    params(("run" = String, Path, description = "The run's id")),
    security(("run_token" = ["runs:cancel"])),
    responses(
        (status = 202, description = "The cancel was recorded; the run as it stands", body = RunBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
    )
)]
pub async fn cancel(
    State(state): State<Arc<AppState>>,
    Path(run): Path<String>,
    caller: Caller,
) -> Result<(StatusCode, Json<RunBody>), ServeError> {
    caller.claims.require("runs:cancel")?;
    let meta = owned_run(&state, &caller.claims, &run).await?;
    if !matches!(
        meta.status,
        RunStatus::Running | RunStatus::Queued | RunStatus::Suspended
    ) {
        return Ok((StatusCode::ACCEPTED, body(&state, &meta).await?));
    }
    state.store.request_cancel(&run, &caller.claims.sub).await?;
    state.cancel_here(&run, &caller.claims.sub);
    let meta = owned_run(&state, &caller.claims, &run).await?;
    Ok((StatusCode::ACCEPTED, body(&state, &meta).await?))
}

#[utoipa::path(
    post,
    path = "/v1/runs/{run}/answers",
    tag = "runs",
    params(("run" = String, Path, description = "The run's id")),
    request_body = AnswerBody,
    security(("run_token" = [])),
    responses(
        (status = 202, description = "The answer was recorded and the run is queued to continue", body = RunBody),
        (status = 400, description = "bad_request", body = ErrorBody),
        (status = 401, description = "invalid_token", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_found", body = ErrorBody),
        (status = 409, description = "not_asking when the run isn't waiting for an answer to `path`, or idempotency_violation when the token's jti started a run or brought an earlier answer", body = ErrorBody),
        (status = 422, description = "invalid_input", body = ErrorBody),
    )
)]
pub async fn answer(
    State(state): State<Arc<AppState>>,
    Path(run): Path<String>,
    caller: Caller,
    request: Result<Json<AnswerBody>, JsonRejection>,
) -> Result<(StatusCode, Json<RunBody>), ServeError> {
    let claims = &caller.claims;
    let meta = owned_run(&state, claims, &run).await?;
    if meta.owner != claims.sub {
        return Err(ServeError::Forbidden(
            "only the user who started a run can answer it".into(),
        ));
    }
    let plan = state
        .store
        .get_session(&meta.session)
        .await?
        .and_then(|session| session.plan);
    match (claims.plan.as_deref(), plan.as_deref()) {
        (Some(claimed), Some(plan)) if claimed == plan => {}
        (Some(claimed), Some(plan)) => {
            return Err(ServeError::Forbidden(format!(
                "the token answers plan '{claimed}', not '{plan}'"
            )))
        }
        (Some(_), None) => {
            return Err(ServeError::NotAsking(format!(
                "run {run} isn't a plan run, so it never waits for an answer"
            )))
        }
        (None, _) => {
            return Err(ServeError::Forbidden(
                "the token has no plan claim, so it can't answer a run".into(),
            ))
        }
    }
    let jti = claims
        .jti
        .clone()
        .ok_or_else(|| ServeError::InvalidToken("an answer token needs a jti".into()))?;
    if !valid_jti(&jti) {
        return Err(ServeError::InvalidToken(format!(
            "a jti is 1 to {MAX_JTI} letters, digits, `-`, `_`, `.` or `~`"
        )));
    }
    if jti == meta.id
        || meta.answer_jtis.contains(&jti)
        || state.store.get_run(&jti).await?.is_some()
    {
        return Err(ServeError::JtiTaken);
    }
    let Json(request) =
        request.map_err(|rejection| ServeError::BadRequest(rejection.body_text()))?;
    let path = request
        .path
        .ok_or_else(|| ServeError::BadRequest("the body needs the question's `path`".into()))?;
    let value = request
        .answer
        .ok_or_else(|| ServeError::BadRequest("the body needs an `answer`".into()))?;
    let Some(question) = meta
        .asking
        .as_ref()
        .filter(|_| meta.status == RunStatus::Suspended)
    else {
        return Err(ServeError::NotAsking(format!(
            "run {run} isn't waiting for an answer"
        )));
    };
    if question.path != path {
        return Err(not_this_question(&run, &question.path));
    }
    if let Some(problem) = dive_core::pipeline::answer_problem(&value, &question.schema) {
        return Err(ServeError::InvalidInput {
            message: "the answer doesn't match the question's schema".into(),
            problems: vec![problem],
        });
    }
    let answer = Answer {
        path,
        by: claims.sub.clone(),
        value,
        token: Some(SealedToken::new(caller.token.clone())),
        jti: Some(jti),
        token_expires_at: Some(claims.expires_at_ms()),
    };
    match state.store.answer(&run, &answer).await? {
        AnswerOutcome::Queued => {}
        AnswerOutcome::NotAsking => {
            return Err(ServeError::NotAsking(format!(
                "run {run} isn't waiting for an answer"
            )))
        }
        AnswerOutcome::OtherQuestion(asking) => return Err(not_this_question(&run, &asking)),
        AnswerOutcome::JtiUsed => return Err(ServeError::JtiTaken),
    }
    let resumer = Arc::clone(&state);
    tokio::spawn(async move { resumer.resume_queued().await });
    let meta = owned_run(&state, claims, &run).await?;
    Ok((StatusCode::ACCEPTED, body(&state, &meta).await?))
}

fn not_this_question(run: &str, asking: &str) -> ServeError {
    ServeError::NotAsking(format!(
        "run {run} is waiting for an answer at {asking}, not this one"
    ))
}
