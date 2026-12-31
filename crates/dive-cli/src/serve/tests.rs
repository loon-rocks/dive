use super::dev_key::{claims, DevKey, TokenRequest, DEV_AUDIENCE, DEV_ISSUER};
use super::{router, AppState};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use dive_core::store::RunStatus;
use dive_runtime::packs::InstalledPacks;
use dive_runtime::runtime::{Mode, Runtime, RuntimeOptions, Workspace};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const MARKER: &str = "tok_SERVE_LEAKCHECK";

struct Harness {
    _root: tempfile::TempDir,
    state: Arc<AppState>,
    key: DevKey,
    env_file: std::path::PathBuf,
}

fn tool(dir: &Path, name: &str, script: &str) {
    std::fs::write(
        dir.join(format!("{name}.yaml")),
        format!(
            "version: 1\nname: {name}\ndescription: Test step.\nkind: exec\ncommand: bash\nargs: [\"-c\", \"{script}\"]\ninput_schema: {{type: object}}\n"
        ),
    )
    .unwrap();
}

fn harness(max_runs: usize, max_runs_per_tenant: usize) -> Harness {
    harness_with(max_runs, max_runs_per_tenant, |_, _, _| {})
}

fn harness_with(
    max_runs: usize,
    max_runs_per_tenant: usize,
    setup: impl FnOnce(&Path, &Path, &mut dive_config::Config),
) -> Harness {
    let root = tempfile::tempdir().unwrap();
    let tools = root.path().join("tools");
    let plans = root.path().join("plans");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::create_dir_all(&plans).unwrap();
    let env_file = root.path().join("env.txt");
    tool(&tools, "stamp", "echo '{\\\"ok\\\": true}'");
    tool(
        &tools,
        "nap",
        &format!("env >> {}; sleep 1; echo '{{}}'", env_file.display()),
    );
    std::fs::write(
        plans.join("stamp.yaml"),
        "version: 2\nidentifier: stamp\nname: Stamp\ndescription: Stamps an issue.\ninput_schema:\n  type: object\n  required: [issue]\n  properties:\n    issue: {type: string}\nsteps:\n- id: a\n  tool_name: user__stamp\n  input: {}\nfinish:\n  output:\n    stamped: '{{a.ok}}'\n",
    )
    .unwrap();
    std::fs::write(
        plans.join("naps.yaml"),
        "version: 2\nidentifier: naps\nname: Naps\ndescription: Two naps in a row.\nsteps:\n- id: a\n  tool_name: user__nap\n  input: {}\n- id: b\n  tool_name: user__nap\n  input: {}\nfinish:\n  output:\n    done: '{{b}}'\n",
    )
    .unwrap();
    let mut config = dive_config::Config::default();
    config.tools.paths = vec![tools.clone()];
    config.plans.paths = vec![plans.clone()];
    config.identity.deployment = Some("test".into());
    config.identity.environment = Some("test".into());
    setup(&tools, &plans, &mut config);
    let options = RuntimeOptions {
        storage_backend: Some("memory".to_string()),
        mode: Mode::Serve,
        ..Default::default()
    };
    let runtime = Arc::new(
        Runtime::with_packs(config, InstalledPacks::default(), options)
            .unwrap()
            .on_workspace(&Workspace::new(root.path())),
    );
    let store = runtime.store().unwrap();
    let key = DevKey::generate().unwrap();
    let verifier = super::auth::Verifier::new(DEV_ISSUER, DEV_AUDIENCE)
        .trust_pem(key.public_pem().as_bytes(), "test")
        .unwrap();
    let serve = dive_config::ServeConfig {
        max_runs,
        max_runs_per_tenant,
        ..Default::default()
    };
    let mut state = AppState::new(runtime, store, verifier, &serve, true);
    Arc::get_mut(&mut state).unwrap().poll = Duration::from_millis(10);
    Harness {
        _root: root,
        state,
        key,
        env_file,
    }
}

impl Harness {
    fn app(&self) -> Router {
        router(self.state.clone())
    }

    fn token_with(&self, plan: Option<&str>, tenant: &str, scope: &str, extra: Value) -> String {
        let mut claims = claims(&TokenRequest {
            issuer: DEV_ISSUER,
            audience: DEV_AUDIENCE,
            plan,
            tenant,
            sub: "ada@example.com",
            scope,
            now: chrono::Utc::now().timestamp(),
        });
        if let (Some(claims), Some(extra)) = (claims.as_object_mut(), extra.as_object()) {
            claims.extend(extra.clone());
        }
        self.key.sign(&claims).unwrap()
    }

    fn start_token(&self, plan: &str, tenant: &str) -> String {
        self.token_with(Some(plan), tenant, "", json!({}))
    }

    fn reader(&self, tenant: &str) -> String {
        self.token_with(None, tenant, "plans:read runs:read runs:cancel", json!({}))
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        self.send(
            Request::get(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post(&self, path: &str, token: &str, body: &str) -> (StatusCode, Value) {
        self.send(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn start(&self, plan: &str, tenant: &str, input: Value) -> (StatusCode, Value) {
        let token = self.start_token(plan, tenant);
        self.post(
            &format!("/v1/plans/{plan}/runs"),
            &token,
            &json!({ "input": input }).to_string(),
        )
        .await
    }

    async fn finished(&self, run: &str, tenant: &str) -> Value {
        let reader = self.reader(tenant);
        for _ in 0..500 {
            let (_, body) = self.get(&format!("/v1/runs/{run}"), &reader).await;
            if body["status"] != "running" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("run {run} never finished");
    }

    async fn sse(
        &self,
        run: &str,
        tenant: &str,
        last: Option<u64>,
    ) -> Vec<(Option<u64>, String, Value)> {
        let mut request = Request::get(format!("/v1/runs/{run}/entries"))
            .header("authorization", format!("Bearer {}", self.reader(tenant)))
            .header("accept", "text/event-stream");
        if let Some(last) = last {
            request = request.header("last-event-id", last.to_string());
        }
        let response = self
            .app()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = tokio::time::timeout(Duration::from_secs(20), response.into_body().collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        parse_sse(&String::from_utf8_lossy(&bytes))
    }
}

fn parse_sse(text: &str) -> Vec<(Option<u64>, String, Value)> {
    text.split("\n\n")
        .filter_map(|block| {
            let mut id = None;
            let mut event = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("id: ") {
                    id = value.parse().ok();
                } else if let Some(value) = line.strip_prefix("event: ") {
                    event = Some(value.to_string());
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = serde_json::from_str(value).ok();
                }
            }
            Some((id, event?, data?))
        })
        .collect()
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_request_without_a_valid_token_is_refused_as_invalid_token() {
    let h = harness(4, 4);
    let (status, body) = h
        .send(Request::get("/v1/plans").body(Body::empty()).unwrap())
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNAUTHORIZED, "invalid_token")
    );
    let (status, body) = h.get("/v1/plans", "not-a-jwt").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNAUTHORIZED, "invalid_token")
    );
    let other = DevKey::generate().unwrap();
    let forged = other
        .sign(&claims(&TokenRequest {
            issuer: DEV_ISSUER,
            audience: DEV_AUDIENCE,
            plan: None,
            tenant: "acme",
            sub: "ada",
            scope: "plans:read",
            now: chrono::Utc::now().timestamp(),
        }))
        .unwrap();
    let (status, body) = h.get("/v1/plans", &forged).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNAUTHORIZED, "invalid_token")
    );
}

#[tokio::test]
async fn hmac_and_expired_and_foreign_audience_tokens_are_refused() {
    let h = harness(4, 4);
    let hmac = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &json!({"iss": DEV_ISSUER, "aud": DEV_AUDIENCE, "sub": "ada", "tenant": "acme", "scope": "plans:read", "exp": chrono::Utc::now().timestamp() + 60}),
        &jsonwebtoken::EncodingKey::from_secret(b"secret"),
    )
    .unwrap();
    let (status, _) = h.get("/v1/plans", &hmac).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let expired = h.token_with(
        None,
        "acme",
        "plans:read",
        json!({"exp": chrono::Utc::now().timestamp() - 120}),
    );
    let (status, body) = h.get("/v1/plans", &expired).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("expired"));
    let foreign = h.token_with(None, "acme", "plans:read", json!({"aud": "someone-else"}));
    let (status, _) = h.get("/v1/plans", &foreign).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn plans_are_listed_with_their_schemas_for_a_token_with_plans_read() {
    let h = harness(4, 4);
    let (status, body) = h
        .get(
            "/v1/plans",
            &h.token_with(None, "acme", "runs:read", json!({})),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    let (status, body) = h.get("/v1/plans", &h.reader("acme")).await;
    assert_eq!(status, StatusCode::OK);
    let identifiers: Vec<&str> = body["plans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|plan| plan["identifier"].as_str().unwrap())
        .collect();
    assert_eq!(identifiers.len(), 2, "{identifiers:?}");
    assert!(identifiers.contains(&"stamp") && identifiers.contains(&"naps"));
    let (status, body) = h.get("/v1/plans/stamp", &h.reader("acme")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["input_schema"]["required"][0], "issue");
    let (status, body) = h.get("/v1/plans/compose_plan", &h.reader("acme")).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
}

#[tokio::test]
async fn a_start_runs_the_plan_in_the_background_and_reads_back_completed_with_its_result() {
    let h = harness(4, 4);
    let (status, started) = h.start("stamp", "acme", json!({"issue": "ENG-142"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["status"], "running");
    let run = started["run_id"].as_str().unwrap();
    assert_eq!(started["entries_url"], format!("/v1/runs/{run}/entries"));
    let body = h.finished(run, "acme").await;
    assert_eq!(body["status"], "completed", "{body}");
    assert_eq!(body["outcome"], "ok");
    assert_eq!(body["plan"], "stamp");
    assert_eq!(body["result"]["stamped"], true);
    assert_eq!(body["session_id"], started["session_id"]);
}

#[tokio::test]
async fn each_start_refusal_has_its_own_code() {
    let h = harness(4, 4);
    let token = h.start_token("stamp", "acme");
    let (status, body) = h
        .post("/v1/plans/naps/runs", &token, "{\"input\": {}}")
        .await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    let reader = h.reader("acme");
    let (status, body) = h
        .post("/v1/plans/stamp/runs", &reader, "{\"input\": {}}")
        .await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    let (status, body) = h.post("/v1/plans/stamp/runs", &token, "not json").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_request")
    );
    let (status, body) = h
        .post("/v1/plans/stamp/runs", &token, "{\"title\": \"x\"}")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_request")
    );
    let (status, body) = h
        .post("/v1/plans/stamp/runs", &token, "{\"input\": {}}")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input")
    );
    assert!(!body["error"]["problems"].as_array().unwrap().is_empty());
    let (status, body) = h.start("missing", "acme", json!({})).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
}

#[tokio::test]
async fn a_reused_jti_is_an_idempotency_violation_naming_the_run_it_started() {
    let h = harness(4, 4);
    let token = h.start_token("stamp", "acme");
    let body = json!({"input": {"issue": "ENG-1"}}).to_string();
    let (first, second) = tokio::join!(
        h.post("/v1/plans/stamp/runs", &token, &body),
        h.post("/v1/plans/stamp/runs", &token, &body)
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::ACCEPTED, StatusCode::CONFLICT]);
    let (started, refused) = if first.0 == StatusCode::ACCEPTED {
        (first.1, second.1)
    } else {
        (second.1, first.1)
    };
    assert_eq!(code(&refused), "idempotency_violation");
    assert_eq!(refused["error"]["run_id"], started["run_id"]);
    assert_eq!(refused["error"]["session_id"], started["session_id"]);
    h.finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    let (status, again) = h.post("/v1/plans/stamp/runs", &token, &body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(again["error"]["run_id"], started["run_id"]);
}

#[tokio::test]
async fn another_tenants_run_is_not_found_for_status_entries_and_cancel() {
    let h = harness(4, 4);
    let (_, started) = h.start("stamp", "acme", json!({"issue": "ENG-1"})).await;
    let run = started["run_id"].as_str().unwrap();
    h.finished(run, "acme").await;
    let other = h.reader("globex");
    let (status, body) = h.get(&format!("/v1/runs/{run}"), &other).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
    let (status, _) = h.get(&format!("/v1/runs/{run}/entries"), &other).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h.post(&format!("/v1/runs/{run}/cancel"), &other, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_watcher_that_reconnects_with_last_event_id_gets_every_later_entry_once_in_order() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap();
    let all = h.sse(run, "acme", None).await;
    let entries: Vec<&(Option<u64>, String, Value)> = all
        .iter()
        .filter(|(_, event, _)| event == "entry")
        .collect();
    let kinds: Vec<&str> = entries
        .iter()
        .map(|(_, _, data)| data["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "run_started",
            "step_started",
            "step_finished",
            "checkpoint",
            "step_started",
            "step_finished",
            "checkpoint",
            "run_ended"
        ]
    );
    let seqs: Vec<u64> = entries.iter().map(|(id, _, _)| id.unwrap()).collect();
    let cut = seqs[2];
    let rest = h.sse(run, "acme", Some(cut)).await;
    let replayed: Vec<u64> = rest
        .iter()
        .filter(|(_, event, _)| event == "entry")
        .map(|(id, _, _)| id.unwrap())
        .collect();
    assert_eq!(replayed, seqs[3..].to_vec());
    let reader = h.reader("acme");
    let (status, body) = h
        .send(
            Request::get(format!("/v1/runs/{run}/entries?after={cut}"))
                .header("authorization", format!("Bearer {reader}"))
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let json_seqs: Vec<u64> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(json_seqs, seqs[3..].to_vec());
}

#[tokio::test]
async fn a_cancel_stops_the_run_after_the_tool_in_progress_and_no_later_step_starts() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, body) = h
        .post(&format!("/v1/runs/{run}/cancel"), &h.reader("acme"), "")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["cancel_requested"], true);
    let body = h.finished(run, "acme").await;
    assert_eq!(body["status"], "cancelled", "{body}");
    assert_eq!(body["outcome"], Value::Null);
    let events = h.sse(run, "acme", None).await;
    let kinds: Vec<&str> = events
        .iter()
        .filter(|(_, event, _)| event == "entry")
        .map(|(_, _, data)| data["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "step_started").count(),
        1,
        "{kinds:?}"
    );
    assert!(kinds.contains(&"cancel_requested"), "{kinds:?}");
    let (status, again) = h
        .post(&format!("/v1/runs/{run}/cancel"), &h.reader("acme"), "")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(again["status"], "cancelled");
}

#[tokio::test]
async fn at_max_runs_readiness_turns_false_and_starts_get_at_capacity() {
    let h = harness(1, 1);
    let ready = |h: &Harness| {
        let app = h.app();
        async move {
            app.oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(ready(&h).await, StatusCode::OK);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    assert_eq!(ready(&h).await, StatusCode::SERVICE_UNAVAILABLE);
    let response = h
        .app()
        .oneshot(
            Request::post("/v1/plans/naps/runs")
                .header(
                    "authorization",
                    format!("Bearer {}", h.start_token("naps", "globex")),
                )
                .header("content-type", "application/json")
                .body(Body::from("{\"input\": {}}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "5");
    h.finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    assert_eq!(ready(&h).await, StatusCode::OK);
}

#[tokio::test]
async fn draining_puts_running_plan_runs_back_in_the_queue_at_a_step_boundary() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.state.drain();
    assert!(!h.state.ready());
    tokio::time::timeout(Duration::from_secs(5), h.state.wait_for_runs())
        .await
        .unwrap();
    let meta = h.state.store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(meta.status, RunStatus::Queued);
    assert_eq!(meta.lost, 0);
    let (status, body) = h.start("stamp", "acme", json!({"issue": "x"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::SERVICE_UNAVAILABLE, "shutting_down")
    );
}

#[tokio::test]
async fn cancelling_a_queued_run_ends_it_cancelled_and_nothing_resumes_it() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.state.drain();
    tokio::time::timeout(Duration::from_secs(5), h.state.wait_for_runs())
        .await
        .unwrap();
    let (status, body) = h
        .post(&format!("/v1/runs/{run}/cancel"), &h.reader("acme"), "")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "cancelled", "{body}");
    assert!(h
        .state
        .store
        .claim_queued("again", 5, &[])
        .await
        .unwrap()
        .is_empty());
}

fn peer(h: &Harness) -> Arc<AppState> {
    AppState::new(
        h.state.runtime.clone(),
        h.state.store.clone(),
        h.state.verifier.clone(),
        &dive_config::ServeConfig::default(),
        false,
    )
}

#[tokio::test]
async fn another_server_resumes_a_drained_run_after_its_last_finished_step() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.state.drain();
    tokio::time::timeout(Duration::from_secs(5), h.state.wait_for_runs())
        .await
        .unwrap();
    let other = peer(&h);
    other.resume_queued().await;
    tokio::time::timeout(Duration::from_secs(10), other.wait_for_runs())
        .await
        .unwrap();
    let body = h.finished(&run, "acme").await;
    assert_eq!(body["status"], "completed", "{body}");
    let events = h.sse(&run, "acme", None).await;
    let entries: Vec<&Value> = events
        .iter()
        .filter(|(_, event, _)| event == "entry")
        .map(|(_, _, data)| data)
        .collect();
    let started_steps: Vec<&str> = entries
        .iter()
        .filter(|data| data["kind"] == "step_started")
        .map(|data| data["step"].as_str().unwrap())
        .collect();
    assert_eq!(started_steps, ["a", "b"], "{entries:?}");
    let kinds: Vec<&str> = entries
        .iter()
        .map(|data| data["kind"].as_str().unwrap())
        .filter(|kind| kind.starts_with("run_") || *kind == "checkpoint")
        .collect();
    assert_eq!(
        kinds,
        [
            "run_started",
            "checkpoint",
            "run_requeued",
            "run_resumed",
            "checkpoint",
            "run_ended"
        ],
        "{entries:?}"
    );
    assert!(other
        .store
        .claim_queued("again", 5, &[])
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_run_token_never_reaches_entries_or_exec_tool_environments() {
    let h = harness(4, 4);
    let token = h.token_with(Some("naps"), "acme", "", json!({"marker": MARKER}));
    let (status, started) = h
        .post("/v1/plans/naps/runs", &token, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let run = started["run_id"].as_str().unwrap();
    h.finished(run, "acme").await;
    let session = started["session_id"].as_str().unwrap();
    let entries = h.state.store.load_entries(session, None).await.unwrap();
    let logged = serde_json::to_string(&entries).unwrap();
    assert!(!logged.contains(&token));
    assert!(!logged.contains(MARKER));
    let env = std::fs::read_to_string(&h.env_file).unwrap();
    assert!(!env.is_empty());
    assert!(!env.contains(&token));
    assert!(!env.contains(MARKER));
}

#[tokio::test]
async fn health_is_always_ok_and_docs_exist_only_when_enabled() {
    let h = harness(4, 4);
    let status = |path: &'static str, app: Router| async move {
        app.oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    };
    assert_eq!(status("/healthz", h.app()).await, StatusCode::OK);
    assert_eq!(status("/docs", h.app()).await, StatusCode::OK);
    let (code, doc) = h
        .send(Request::get("/openapi.json").body(Body::empty()).unwrap())
        .await;
    assert_eq!(code, StatusCode::OK);
    assert!(doc["paths"]["/v1/plans/stamp/runs"]["post"].is_object());
    let mut hidden = harness(4, 4);
    Arc::get_mut(&mut hidden.state).unwrap().docs = false;
    assert_eq!(status("/docs", hidden.app()).await, StatusCode::NOT_FOUND);
    assert_eq!(
        status("/openapi.json", hidden.app()).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_token_not_yet_valid_or_with_an_unsafe_jti_is_refused() {
    let h = harness(4, 4);
    let early = h.token_with(
        None,
        "acme",
        "plans:read",
        json!({"nbf": chrono::Utc::now().timestamp() + 600}),
    );
    let (status, _) = h.get("/v1/plans", &early).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let odd = h.token_with(Some("stamp"), "acme", "", json!({"jti": "a/b?c"}));
    let (status, body) = h
        .post(
            "/v1/plans/stamp/runs",
            &odd,
            "{\"input\": {\"issue\": \"x\"}}",
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNAUTHORIZED, "invalid_token")
    );
}

#[tokio::test]
async fn a_jti_another_tenant_used_is_refused_without_naming_its_run() {
    let h = harness(4, 4);
    let jti = json!({"jti": "shared-jti-1"});
    let first = h.token_with(Some("stamp"), "acme", "", jti.clone());
    let (status, _) = h
        .post(
            "/v1/plans/stamp/runs",
            &first,
            "{\"input\": {\"issue\": \"x\"}}",
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let second = h.token_with(Some("stamp"), "globex", "", jti);
    let (status, body) = h
        .post(
            "/v1/plans/stamp/runs",
            &second,
            "{\"input\": {\"issue\": \"x\"}}",
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "idempotency_violation")
    );
    assert!(body["error"].get("run_id").is_none());
    assert!(body["error"].get("session_id").is_none());
}

#[tokio::test]
async fn forcing_ends_a_run_stuck_in_a_tool_as_interrupted() {
    let h = harness(4, 4);
    let (_, started) = h.start("naps", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.state.drain();
    h.state.force();
    tokio::time::timeout(Duration::from_millis(500), h.state.wait_for_runs())
        .await
        .unwrap();
    let meta = h.state.store.get_run(&run).await.unwrap().unwrap();
    assert_eq!(meta.status, RunStatus::Queued);
}

#[tokio::test]
async fn the_reaper_ends_a_run_whose_writer_went_away() {
    let h = harness(4, 4);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000));
    let clock = {
        let now = Arc::clone(&now);
        Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
    };
    let store: Arc<dyn dive_core::Store> = Arc::new(dive_store::MemoryStore::with_clock(clock));
    let state = AppState::new(
        h.state.runtime.clone(),
        store.clone(),
        h.state.verifier.clone(),
        &dive_config::ServeConfig::default(),
        false,
    );
    let identity =
        dive_runtime::identity::serve(&h.state.runtime.config.identity, "ada", "acme").unwrap();
    let session = store
        .create_session(dive_core::store::NewSession::plan(
            "Naps", "naps", &identity,
        ))
        .await
        .unwrap();
    store
        .start_run(dive_core::store::StartRun {
            run_id: "orphan".into(),
            session: session.id.clone(),
            kind: dive_core::store::SessionKind::Plan,
            holder: "gone".into(),
            token_expires_at: None,
            resumable: false,
            token: None,
            started: dive_core::store::RunStarted {
                input: json!({}),
                identity,
                trace_id: None,
                plan: None,
                synthetic: false,
                catalog: None,
            },
        })
        .await
        .unwrap();
    state.reap().await;
    assert_eq!(
        store.get_run("orphan").await.unwrap().unwrap().status,
        RunStatus::Running
    );
    now.fetch_add(
        dive_core::store::LEASE_EXPIRES_AFTER.as_millis() as i64 + 1,
        std::sync::atomic::Ordering::SeqCst,
    );
    state.reap().await;
    assert_eq!(
        store.get_run("orphan").await.unwrap().unwrap().status,
        RunStatus::Interrupted
    );
}

#[derive(Clone, Default)]
struct AppCalls(Arc<std::sync::Mutex<Vec<axum::http::HeaderMap>>>);

async fn app_server() -> (String, AppCalls) {
    let calls = AppCalls::default();
    let seen = calls.clone();
    let app = Router::new().route(
        "/dive/tools/lookup",
        axum::routing::post(move |headers: axum::http::HeaderMap| {
            let seen = seen.clone();
            async move {
                seen.0.lock().unwrap().push(headers);
                axum::Json(json!({"found": true}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls)
}

fn http_harness(base: &str, trusted: bool) -> Harness {
    let base = base.to_string();
    harness_with(4, 4, move |tools, plans, config| {
        std::fs::write(
            tools.join("lookup.yaml"),
            format!("version: 5\nname: lookup\ndescription: Looks up an issue.\nkind: http\nurl: {base}/dive/tools/lookup\ninput_schema: {{type: object}}\n"),
        )
        .unwrap();
        std::fs::write(
            plans.join("lookup.yaml"),
            "version: 2\nidentifier: lookup\nname: Lookup\ndescription: Looks up.\nsteps:\n- id: a\n  tool_name: user__lookup\n  input: {issue: ENG-1}\nfinish:\n  output:\n    found: '{{a.found}}'\n",
        )
        .unwrap();
        std::fs::write(
            plans.join("approve.yaml"),
            "version: 2\nidentifier: approve\nname: Approve\ndescription: Asks before looking up.\nsteps:\n- id: go\n  tool_name: ask\n  input:\n    prompt: Look it up?\n    outputSchema: {type: object, required: [ok], properties: {ok: {type: boolean}}}\n    whenUnanswered: default\n    default: {ok: false}\n- id: a\n  tool_name: user__lookup\n  input: {issue: ENG-1}\nfinish:\n  output:\n    ok: '{{go.answer.ok}}'\n    found: '{{a.found}}'\n",
        )
        .unwrap();
        std::fs::write(
            plans.join("each.yaml"),
            "version: 2\nidentifier: each\nname: Each\ndescription: Asks once per item.\nsteps:\n- id: m\n  tool_name: map\n  input:\n    over: [1, 2]\n    do:\n      tool_name: ask\n      input:\n        prompt: 'Keep {{item}}?'\n        outputSchema: {type: object, required: [ok], properties: {ok: {type: boolean}}}\n        whenUnanswered: default\n        default: {ok: false}\nfinish:\n  output:\n    kept: '{{m}}'\n",
        )
        .unwrap();
        if trusted {
            config.http.token_origins = vec![base];
        }
    })
}

fn sent(calls: &AppCalls, name: &str) -> Option<String> {
    calls.0.lock().unwrap()[0]
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

#[tokio::test]
async fn an_http_tool_receives_the_start_token_as_its_bearer_token() {
    let (base, calls) = app_server().await;
    let h = http_harness(&base, true);
    let token = h.start_token("lookup", "acme");
    let (_, started) = h
        .post("/v1/plans/lookup/runs", &token, "{\"input\": {}}")
        .await;
    h.finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    assert_eq!(
        sent(&calls, "authorization"),
        Some(format!("Bearer {token}"))
    );
}

#[tokio::test]
async fn a_resumed_run_sends_its_http_tools_the_token_it_started_with() {
    let (base, calls) = app_server().await;
    let h = http_harness(&base, true);
    let identity =
        dive_runtime::identity::serve(&h.state.runtime.config.identity, "ada", "acme").unwrap();
    let doc = h
        .state
        .runtime
        .plan_docs()
        .docs
        .into_iter()
        .find(|doc| doc.identifier == "lookup")
        .unwrap();
    let store = h.state.store.clone();
    let session = store
        .create_session(dive_core::store::NewSession::plan(
            "Lookup", "lookup", &identity,
        ))
        .await
        .unwrap();
    let lease = store
        .start_run(dive_core::store::StartRun {
            run_id: "queued".into(),
            session: session.id.clone(),
            kind: dive_core::store::SessionKind::Plan,
            holder: "gone".into(),
            token_expires_at: None,
            resumable: true,
            token: Some(dive_core::store::SealedToken::new("first-token")),
            started: dive_core::store::RunStarted {
                input: json!({}),
                identity,
                trace_id: None,
                plan: serde_json::to_value(&doc).ok(),
                synthetic: false,
                catalog: None,
            },
        })
        .await
        .unwrap();
    store
        .requeue(&lease, "the process shut down")
        .await
        .unwrap();
    h.state.resume_queued().await;
    tokio::time::timeout(Duration::from_secs(10), h.state.wait_for_runs())
        .await
        .unwrap();
    let body = h.finished("queued", "acme").await;
    assert_eq!(body["status"], "completed", "{body}");
    assert_eq!(
        sent(&calls, "authorization").as_deref(),
        Some("Bearer first-token")
    );
    let meta = store.get_run("queued").await.unwrap().unwrap();
    assert!(meta.token.is_none());
}

#[tokio::test]
async fn an_http_tool_receives_the_run_id_and_step_path() {
    let (base, calls) = app_server().await;
    let h = http_harness(&base, true);
    let (_, started) = h.start("lookup", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    let done = h.finished(&run, "acme").await;
    assert_eq!(
        (
            done["status"].as_str(),
            sent(&calls, "dive-run-id"),
            sent(&calls, "dive-call-path")
        ),
        (Some("completed"), Some(run), Some("step:a".to_string()))
    );
}

#[tokio::test]
async fn an_untrusted_origin_never_receives_the_run_token() {
    let (base, calls) = app_server().await;
    let h = http_harness(&base, false);
    let (_, started) = h.start("lookup", "acme", json!({})).await;
    h.finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    assert_eq!(sent(&calls, "authorization"), None);
}

#[tokio::test]
async fn the_token_an_http_tool_receives_never_reaches_the_entries() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, true);
    let token = h.token_with(Some("lookup"), "acme", "", json!({"marker": MARKER}));
    let (_, started) = h
        .post("/v1/plans/lookup/runs", &token, "{\"input\": {}}")
        .await;
    h.finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    let session = started["session_id"].as_str().unwrap();
    let entries = h.state.store.load_entries(session, None).await.unwrap();
    let logged = serde_json::to_string(&entries).unwrap();
    assert!(!logged.contains(&token) && !logged.contains(MARKER));
}

fn catalog_harness(tool_kinds: Option<Vec<&str>>) -> Harness {
    harness_with(8, 8, |_, _, config| {
        config.catalog.backend = dive_config::CatalogBackend::Memory;
        config.catalog.tool_kinds =
            tool_kinds.map(|kinds| kinds.into_iter().map(String::from).collect());
    })
}

fn shout_tool(name: &str, word: &str) -> String {
    format!(
        "version: 5\nname: {name}\ndescription: Says a word.\nkind: exec\ncommand: bash\nargs: [\"-c\", \"echo '{{\\\"said\\\": \\\"{word}\\\"}}'\"]\ninput_schema: {{type: object}}\n"
    )
}

fn loud_plan(tool: &str) -> String {
    format!(
        "version: 3\nidentifier: loud\nname: Loud\ndescription: Says something.\nsteps:\n- id: a\n  tool_name: user__{tool}\n  input: {{}}\nfinish:\n  output:\n    said: '{{{{a.said}}}}'\n"
    )
}

impl Harness {
    fn writer(&self, tenant: &str) -> String {
        self.token_with(
            None,
            tenant,
            "catalog:read catalog:write plans:read",
            json!({}),
        )
    }

    async fn put(&self, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        self.send(
            Request::put(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn delete(&self, path: &str, token: &str) -> (StatusCode, Value) {
        self.send(
            Request::delete(path)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn save(
        &self,
        tenant: &str,
        kind: &str,
        name: &str,
        source: &str,
    ) -> (StatusCode, Value) {
        let token = self.writer(tenant);
        self.put(
            &format!("/v1/catalog/{kind}/{name}"),
            &token,
            json!({ "source": source }),
        )
        .await
    }

    async fn run_result(&self, plan: &str, tenant: &str) -> Value {
        let (status, started) = self.start(plan, tenant, json!({})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let body = self
            .finished(started["run_id"].as_str().unwrap(), tenant)
            .await;
        assert_eq!(body["status"], "completed", "{body}");
        body["result"].clone()
    }
}

#[tokio::test]
async fn a_tenants_saved_tool_and_plan_run_for_it_and_no_other_tenant_sees_them() {
    let h = catalog_harness(None);
    let (status, saved) = h
        .save("acme", "tool", "shout", &shout_tool("shout", "hi"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(
        (saved["version"].as_u64(), saved["revision"].as_u64()),
        (Some(1), Some(1))
    );
    let (status, saved) = h.save("acme", "plan", "loud", &loud_plan("shout")).await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");

    let (_, listed) = h.get("/v1/plans", &h.writer("acme")).await;
    let loud = listed["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["identifier"] == "loud")
        .cloned()
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(loud["catalog_version"], 1);
    let stamp = listed["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|plan| plan["identifier"] == "stamp")
        .unwrap();
    assert!(stamp.get("catalog_version").is_none());

    assert_eq!(h.run_result("loud", "acme").await["said"], "hi");

    let (_, theirs) = h.get("/v1/plans", &h.writer("globex")).await;
    assert!(!theirs["plans"]
        .as_array()
        .unwrap()
        .iter()
        .any(|plan| plan["identifier"] == "loud"));
    let (status, refused) = h.start("loud", "globex", json!({})).await;
    assert_eq!(
        (status, code(&refused)),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let (_, catalog) = h.get("/v1/catalog", &h.writer("globex")).await;
    assert_eq!(catalog["definitions"], json!([]), "{catalog}");
    let (status, _) = h.get("/v1/catalog/tool/shout", &h.writer("globex")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, mine) = h.get("/v1/catalog?kind=tool", &h.writer("acme")).await;
    assert_eq!(mine["revision"], 2);
    assert_eq!(mine["definitions"][0]["name"], "shout");
    assert_eq!(mine["definitions"][0]["author"], "ada@example.com");
    let (_, shown) = h.get("/v1/catalog/tool/shout", &h.writer("acme")).await;
    assert!(shown["source"].as_str().unwrap().contains("Says a word."));
}

#[tokio::test]
async fn a_run_records_the_catalog_revision_it_started_with() {
    let h = catalog_harness(None);
    h.save("acme", "tool", "shout", &shout_tool("shout", "hi"))
        .await;
    h.save("acme", "plan", "loud", &loud_plan("shout")).await;
    let (_, started) = h.start("loud", "acme", json!({})).await;
    let body = h
        .finished(started["run_id"].as_str().unwrap(), "acme")
        .await;
    let entries = h
        .state
        .store
        .load_entries(body["session_id"].as_str().unwrap(), None)
        .await
        .unwrap();
    let dive_core::store::EntryBody::RunStarted(run) = &entries[0].body else {
        panic!("{:?}", entries[0].body);
    };
    assert_eq!(run.catalog.as_ref().map(|pin| pin.revision), Some(2));
}

#[tokio::test]
async fn names_the_deployment_already_uses_are_refused_as_name_taken() {
    let h = catalog_harness(None);
    let (status, body) = h
        .save("acme", "tool", "stamp", &shout_tool("stamp", "no"))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "name_taken"),
        "{body}"
    );
    let (status, body) = h
        .save(
            "acme",
            "plan",
            "stamp",
            &loud_plan("stamp").replace("loud", "stamp"),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "name_taken"),
        "{body}"
    );
    let (status, body) = h
        .save("acme", "tool", "other", &shout_tool("shout", "no"))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
        "{body}"
    );
}

#[tokio::test]
async fn a_plan_naming_a_tool_that_does_not_exist_is_refused_with_its_problems() {
    let h = catalog_harness(None);
    let (status, body) = h.save("acme", "plan", "loud", &loud_plan("missing")).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
        "{body}"
    );
    assert!(
        body["error"]["problems"]
            .to_string()
            .contains("user__missing"),
        "{body}"
    );
}

#[tokio::test]
async fn a_tool_kind_the_deployment_disallows_is_refused_on_save_and_skipped_on_load() {
    let h = catalog_harness(Some(vec!["prompt", "reshape"]));
    let (status, body) = h
        .save("acme", "tool", "shout", &shout_tool("shout", "hi"))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "tool_kind_not_allowed"),
        "{body}"
    );
    let catalog = h.state.runtime.catalog().unwrap();
    catalog
        .save(
            "acme",
            dive_core::catalog::Kind::Tool,
            "shout",
            &shout_tool("shout", "hi"),
            "ada",
        )
        .await
        .unwrap();
    let view = h.state.runtime.for_tenant("acme", "ada").await.unwrap();
    let tenant = view.tenant().unwrap();
    assert!(tenant.tools.is_empty());
    assert!(tenant.skipped[0].contains("exec"), "{:?}", tenant.skipped);
}

#[tokio::test]
async fn rolling_back_takes_effect_on_the_next_run_and_removing_keeps_the_versions() {
    let h = catalog_harness(None);
    h.save("acme", "tool", "one", &shout_tool("one", "one"))
        .await;
    h.save("acme", "tool", "two", &shout_tool("two", "two"))
        .await;
    h.save("acme", "plan", "loud", &loud_plan("one")).await;
    let (status, second) = h.save("acme", "plan", "loud", &loud_plan("two")).await;
    assert_eq!(second["version"], 2, "{status} {second}");
    assert_eq!(h.run_result("loud", "acme").await["said"], "two");

    let writer = h.writer("acme");
    let (status, live) = h
        .put("/v1/catalog/plan/loud/live", &writer, json!({"version": 1}))
        .await;
    assert_eq!(status, StatusCode::OK, "{live}");
    assert_eq!(h.run_result("loud", "acme").await["said"], "one");
    let (status, _) = h
        .put("/v1/catalog/plan/loud/live", &writer, json!({"version": 9}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = h.delete("/v1/catalog/plan/loud", &writer).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = h.get("/v1/catalog/plan/loud", &writer).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, versions) = h.get("/v1/catalog/plan/loud/versions", &writer).await;
    assert_eq!(
        versions["versions"].as_array().unwrap().len(),
        2,
        "{versions}"
    );
    let (status, old) = h.get("/v1/catalog/plan/loud?version=1", &writer).await;
    assert_eq!(status, StatusCode::OK);
    assert!(old["source"].as_str().unwrap().contains("user__one"));
    let (status, refused) = h.start("loud", "acme", json!({})).await;
    assert_eq!(
        (status, code(&refused)),
        (StatusCode::NOT_FOUND, "not_found")
    );
}

#[tokio::test]
async fn catalog_writes_need_the_catalog_write_scope() {
    let h = catalog_harness(None);
    let reader = h.token_with(None, "acme", "catalog:read", json!({}));
    let (status, body) = h
        .put(
            "/v1/catalog/tool/shout",
            &reader,
            json!({"source": shout_tool("shout", "hi")}),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    let (status, _) = h.get("/v1/catalog", &h.reader("acme")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn without_a_catalog_the_endpoints_are_not_found_and_drafting_stays_disabled() {
    let h = harness(4, 4);
    let (status, body) = h.get("/v1/catalog", &h.writer("acme")).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
    let view = h.state.runtime.for_tenant("acme", "ada").await.unwrap();
    assert!(view.tenant().is_none());
    assert!(view.drafted().drafting_disabled);
}

#[tokio::test]
async fn a_runs_saves_go_to_its_tenant_and_its_catalog_is_fixed_when_it_starts() {
    let h = catalog_harness(None);
    h.save("acme", "tool", "one", &shout_tool("one", "one"))
        .await;
    let view = h
        .state
        .runtime
        .for_tenant("acme", "ada@example.com")
        .await
        .unwrap();
    let pipeline = view
        .pipeline(&h.state.store, Arc::new(dive_core::NullSink))
        .await
        .unwrap();

    let saved = pipeline
        .save_tool_file(&shout_tool("fresh", "new"), false, false, true)
        .await;
    assert_eq!(saved["saved"], "user__fresh", "{saved}");
    assert_eq!(saved["version"], 1);
    let names: Vec<String> = pipeline
        .registry
        .tools()
        .await
        .unwrap()
        .into_iter()
        .map(|def| def.name)
        .collect();
    assert!(names.contains(&"user__fresh".to_string()), "{names:?}");

    let taken = pipeline
        .save_tool_file(&shout_tool("stamp", "no"), true, false, false)
        .await;
    assert_eq!(taken["error"], "name_taken", "{taken}");

    let plan = pipeline.save_plan_source(&loud_plan("fresh")).await;
    assert_eq!(plan["saved"], "plan__loud", "{plan}");
    assert!(!pipeline.plans.iter().any(|doc| doc.identifier == "loud"));
    h.save("acme", "tool", "one", &shout_tool("one", "changed"))
        .await;
    assert_eq!(view.tenant().unwrap().revision, 1);

    let next = h
        .state
        .runtime
        .for_tenant("acme", "ada@example.com")
        .await
        .unwrap();
    let tenant = next.tenant().unwrap();
    assert_eq!(tenant.revision, 4);
    assert!(tenant.has_plan("loud"));
    assert_eq!(h.run_result("loud", "acme").await["said"], "new");

    let other = h.state.runtime.for_tenant("globex", "bob").await.unwrap();
    assert!(other.tenant().unwrap().tools.is_empty());
    assert!(h.state.runtime.drafted().tools().is_empty());
}

impl Harness {
    async fn status_becomes(&self, run: &str, status: &str) -> Value {
        let reader = self.reader("acme");
        for _ in 0..500 {
            let (_, body) = self.get(&format!("/v1/runs/{run}"), &reader).await;
            if body["status"] == status {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("run {run} never became {status}");
    }

    fn answer_token(&self, plan: &str, sub: &str) -> String {
        self.token_with(Some(plan), "acme", "", json!({"sub": sub}))
    }

    async fn next_question(&self, run: &str, seen: &[String]) -> String {
        let reader = self.reader("acme");
        for _ in 0..500 {
            let (_, body) = self.get(&format!("/v1/runs/{run}"), &reader).await;
            if let Some(path) = body["question"]["path"].as_str() {
                if !seen.iter().any(|old| old == path) {
                    return path.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("run {run} never asked a new question");
    }

    async fn open_sse(&self, run: &str, last: Option<u64>) -> SseReader {
        let mut request = Request::get(format!("/v1/runs/{run}/entries"))
            .header("authorization", format!("Bearer {}", self.reader("acme")))
            .header("accept", "text/event-stream");
        if let Some(last) = last {
            request = request.header("last-event-id", last.to_string());
        }
        let response = self
            .app()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        SseReader {
            body: response.into_body(),
            buffer: String::new(),
        }
    }
}

type SseEvent = (Option<u64>, String, Value);

struct SseReader {
    body: Body,
    buffer: String,
}

impl SseReader {
    async fn next(&mut self) -> Option<SseEvent> {
        loop {
            while let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                if let Some(event) = parse_sse(&block).into_iter().next() {
                    return Some(event);
                }
            }
            let frame = tokio::time::timeout(Duration::from_secs(20), self.body.frame())
                .await
                .expect("the stream went quiet")?
                .unwrap();
            if let Ok(data) = frame.into_data() {
                self.buffer.push_str(&String::from_utf8_lossy(&data));
            }
        }
    }

    async fn until(&mut self, event: &str) -> Vec<SseEvent> {
        let mut seen = Vec::new();
        while let Some(next) = self.next().await {
            let done = next.1 == event;
            seen.push(next);
            if done {
                return seen;
            }
        }
        panic!("the stream ended before a {event} event: {seen:?}");
    }

    async fn rest(&mut self) -> Vec<SseEvent> {
        let mut seen = Vec::new();
        while let Some(next) = self.next().await {
            seen.push(next);
        }
        seen
    }
}

fn entry_kinds(events: &[SseEvent]) -> Vec<&str> {
    events
        .iter()
        .filter(|(_, event, _)| event == "entry")
        .map(|(_, _, data)| data["kind"].as_str().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn an_ask_suspends_the_run_until_its_owner_answers_with_a_fresh_token() {
    let (base, calls) = app_server().await;
    let h = http_harness(&base, true);
    let (_, started) = h.start("approve", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    let body = h.status_becomes(&run, "suspended").await;
    assert_eq!(body["question"]["path"], "step:go", "{body}");
    assert_eq!(body["question"]["prompt"], "Look it up?", "{body}");
    assert!(calls.0.lock().unwrap().is_empty());
    let answers = format!("/v1/runs/{run}/answers");
    let good = json!({"path": "step:go", "answer": {"ok": true}}).to_string();

    let (status, body) = h
        .post(
            &answers,
            &h.answer_token("approve", "bob@example.com"),
            &good,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "forbidden"),
        "{body}"
    );
    let fresh = h.answer_token("approve", "ada@example.com");
    let (status, body) = h
        .post(
            &answers,
            &fresh,
            &json!({"path": "step:go", "answer": {"ok": "yes"}}).to_string(),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
        "{body}"
    );
    let (status, body) = h
        .post(
            &answers,
            &fresh,
            &json!({"path": "step:other", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_asking"),
        "{body}"
    );

    let (status, body) = h.post(&answers, &fresh, &good).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let body = h.status_becomes(&run, "completed").await;
    assert_eq!(body["result"], json!({"ok": true, "found": true}), "{body}");
    assert_eq!(
        sent(&calls, "authorization"),
        Some(format!("Bearer {fresh}"))
    );
    let (status, body) = h
        .post(
            &answers,
            &h.answer_token("approve", "ada@example.com"),
            &good,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_asking"),
        "{body}"
    );

    let meta = h.state.store.get_run(&run).await.unwrap().unwrap();
    let stored = h
        .state
        .store
        .load_entries(&meta.session, None)
        .await
        .unwrap();
    let entries = serde_json::to_value(&stored).unwrap();
    let kinds: Vec<&str> = entries
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds
            .windows(3)
            .any(|three| three == ["ask", "answer", "run_resumed"]),
        "{kinds:?}"
    );
    let answer = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["kind"] == "answer")
        .unwrap();
    assert_eq!(answer["author"], "ada@example.com", "{answer}");
    assert!(!entries.to_string().contains(&fresh));
}

#[tokio::test]
async fn each_ask_inside_a_map_is_answered_once_and_replayed_by_its_path() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let (_, started) = h.start("each", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    let mut paths = Vec::new();
    for keep in [true, false] {
        let path = h.next_question(&run, &paths).await;
        let (status, body) = h
            .post(
                &format!("/v1/runs/{run}/answers"),
                &h.answer_token("each", "ada@example.com"),
                &json!({"path": path, "answer": {"ok": keep}}).to_string(),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        paths.push(path);
    }
    let body = h.status_becomes(&run, "completed").await;
    let kept: Vec<bool> = body["result"]["kept"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|result| result["answer"]["ok"].as_bool().unwrap())
        .collect();
    assert_eq!(kept, [true, false], "{body}");
}

#[derive(Clone)]
enum Say {
    Text(&'static str),
    Call(&'static str, Value),
    Fail,
    Slow(u64, &'static str),
}

#[derive(Default)]
struct Script {
    says: std::sync::Mutex<std::collections::VecDeque<Say>>,
    seen: std::sync::Mutex<Vec<dive_llm::types::ChatRequest>>,
}

impl Script {
    fn said(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| serde_json::to_string(&request.messages).unwrap())
            .collect()
    }
}

struct Scripted(Arc<Script>);

fn reply(
    content: Option<&str>,
    calls: Vec<dive_llm::types::ToolCall>,
) -> dive_llm::types::ChatResponse {
    dive_llm::types::ChatResponse {
        content: content.map(str::to_string),
        stop_reason: if calls.is_empty() {
            dive_llm::types::StopReason::EndTurn
        } else {
            dive_llm::types::StopReason::ToolUse
        },
        tool_calls: calls,
        thinking: Vec::new(),
        structured: None,
        usage: dive_llm::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
    }
}

impl Scripted {
    async fn next(
        &self,
        request: dive_llm::types::ChatRequest,
    ) -> Result<(Option<&'static str>, dive_llm::types::ChatResponse), dive_llm::LlmError> {
        self.0.seen.lock().unwrap().push(request);
        let say = self.0.says.lock().unwrap().pop_front();
        match say {
            Some(Say::Text(text)) => Ok((Some(text), reply(Some(text), Vec::new()))),
            Some(Say::Slow(ms, text)) => {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok((Some(text), reply(Some(text), Vec::new())))
            }
            Some(Say::Call(name, arguments)) => Ok((
                None,
                reply(
                    None,
                    vec![dive_llm::types::ToolCall {
                        id: format!("call_{name}"),
                        name: name.to_string(),
                        arguments,
                    }],
                ),
            )),
            Some(Say::Fail) | None => {
                Err(dive_llm::LlmError::Unsupported("the model broke".into()))
            }
        }
    }
}

#[async_trait::async_trait]
impl dive_llm::ChatProvider for Scripted {
    async fn chat(
        &self,
        request: dive_llm::types::ChatRequest,
    ) -> Result<dive_llm::types::ChatResponse, dive_llm::LlmError> {
        self.next(request).await.map(|(_, response)| response)
    }

    async fn chat_stream(
        &self,
        request: dive_llm::types::ChatRequest,
    ) -> Result<dive_llm::types::EventStream, dive_llm::LlmError> {
        use futures::StreamExt;
        let (text, response) = self.next(request).await?;
        let mut events = Vec::new();
        if let Some(text) = text {
            let half = text.len() / 2;
            events.push(Ok(dive_llm::types::StreamEvent::TextDelta(
                text[..half].to_string(),
            )));
            events.push(Ok(dive_llm::types::StreamEvent::TextDelta(
                text[half..].to_string(),
            )));
        }
        events.push(Ok(dive_llm::types::StreamEvent::Completed(response)));
        Ok(futures::stream::iter(events).boxed())
    }
}

const HELPER: &str = "name: helper\ndescription: Answers questions about orders.\nmodel: chat\ntools: [user__stamp]\nhandoffs: [expert]\nsystem_prompt: You help.\n";
const EXPERT: &str = "name: expert\ndescription: Knows everything.\nmodel: chat\ntools: []\nsystem_prompt: You know.\n";

fn chat_runtime(root: &Path, script: &Arc<Script>, store: Option<&str>) -> Arc<Runtime> {
    let tools = root.join("tools");
    let agents = root.join(".dive/agents");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::create_dir_all(&agents).unwrap();
    tool(&tools, "stamp", "echo '{\\\"ok\\\": true}'");
    std::fs::write(agents.join("helper.yaml"), HELPER).unwrap();
    std::fs::write(agents.join("expert.yaml"), EXPERT).unwrap();
    let mut config = dive_config::Config::default();
    config.tools.paths = vec![tools];
    config.plans.paths = Vec::new();
    config.identity.deployment = Some("test".into());
    config.identity.environment = Some("test".into());
    let provider: Arc<dyn dive_llm::ChatProvider> = Arc::new(Scripted(script.clone()));
    let router = dive_llm::ModelRouter::with_providers(
        std::collections::HashMap::from([("scripted".to_string(), provider)]),
        dive_config::ModelRoles::from([(
            "default",
            dive_config::ModelChoice {
                kind: None,
                provider: "scripted".to_string(),
                model: "scripted".to_string(),
                temperature: None,
                description: None,
                fallbacks: Vec::new(),
                context_window: None,
                images: None,
            },
        )]),
    );
    let options = RuntimeOptions {
        storage_backend: Some(store.unwrap_or("memory").to_string()),
        mode: Mode::Serve,
        ..Default::default()
    };
    Arc::new(
        Runtime::with_router(config, InstalledPacks::default(), options, router)
            .unwrap()
            .on_workspace(&Workspace::new(root)),
    )
}

fn chat_harness_on(
    max_runs: usize,
    max_runs_per_tenant: usize,
    says: Vec<Say>,
    store: Option<Arc<dyn dive_core::Store>>,
) -> (Harness, Arc<Script>) {
    let root = tempfile::tempdir().unwrap();
    let script = Arc::new(Script::default());
    script.says.lock().unwrap().extend(says);
    let runtime = chat_runtime(root.path(), &script, None);
    let store = store.unwrap_or_else(|| runtime.store().unwrap());
    let key = DevKey::generate().unwrap();
    let verifier = super::auth::Verifier::new(DEV_ISSUER, DEV_AUDIENCE)
        .trust_pem(key.public_pem().as_bytes(), "test")
        .unwrap();
    let serve = dive_config::ServeConfig {
        max_runs,
        max_runs_per_tenant,
        ..Default::default()
    };
    let mut state = AppState::new(runtime, store, verifier, &serve, true);
    Arc::get_mut(&mut state).unwrap().poll = Duration::from_millis(10);
    let env_file = root.path().join("env.txt");
    (
        Harness {
            _root: root,
            state,
            key,
            env_file,
        },
        script,
    )
}

fn chat_harness(says: Vec<Say>) -> (Harness, Arc<Script>) {
    chat_harness_on(4, 4, says, None)
}

const CHATTER: &str = "models:read conversations:write runs:read runs:cancel";

impl Harness {
    async fn conversation(&self, tenant: &str) -> String {
        let token = self.token_with(None, tenant, CHATTER, json!({}));
        let (status, body) = self.post("/v1/conversations", &token, "{}").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_str().unwrap().to_string()
    }

    fn turn_token(&self, tenant: &str, session: &str, jti: Option<&str>) -> String {
        let mut extra = json!({ "session": session });
        if let Some(jti) = jti {
            extra["jti"] = json!(jti);
        }
        self.token_with(None, tenant, "", extra)
    }

    async fn turn(&self, token: &str, session: &str, input: &str) -> (StatusCode, Value) {
        self.post(
            "/v1/responses",
            token,
            &json!({"model": "helper", "conversation": session, "input": input}).to_string(),
        )
        .await
    }

    async fn turn_stream(
        &self,
        token: &str,
        session: &str,
        input: &str,
    ) -> (StatusCode, Vec<(String, Value)>) {
        let response = self
            .app()
            .oneshot(
                Request::post("/v1/responses")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model": "helper", "conversation": session, "input": [{"role": "user", "content": [{"type": "input_text", "text": input}]}], "stream": true})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = tokio::time::timeout(Duration::from_secs(20), response.into_body().collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        let events = parse_sse(&String::from_utf8_lossy(&bytes))
            .into_iter()
            .map(|(_, event, data)| (event, data))
            .collect();
        (status, events)
    }
}

#[tokio::test]
async fn models_lists_the_deployed_agents_for_a_token_with_models_read() {
    let (h, _) = chat_harness(Vec::new());
    let (status, body) = h
        .get(
            "/v1/models",
            &h.token_with(None, "acme", "models:read", json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], "list");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["expert", "helper"]);
    assert_eq!(body["data"][1]["object"], "model");
    assert_eq!(body["data"][1]["owned_by"], "test");
    assert_eq!(
        body["data"][1]["description"],
        "Answers questions about orders."
    );
    let (status, body) = h.get("/v1/models", &h.reader("acme")).await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
}

#[tokio::test]
async fn creating_a_conversation_makes_a_chat_session_for_the_tokens_tenant_and_user() {
    let (h, _) = chat_harness(Vec::new());
    let token = h.token_with(None, "acme", CHATTER, json!({}));
    let (status, body) = h
        .post(
            "/v1/conversations",
            &token,
            r#"{"metadata": {"topic": "orders"}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["object"], "conversation");
    assert_eq!(body["metadata"], json!({"topic": "orders"}));
    let id = body["id"].as_str().unwrap();
    let session = h.state.store.get_session(id).await.unwrap().unwrap();
    assert_eq!(session.kind, dive_core::store::SessionKind::Chat);
    assert_eq!(
        (session.tenant.as_str(), session.owner.as_str()),
        ("acme", "ada@example.com")
    );
    let (status, body) = h.post("/v1/conversations", &h.reader("acme"), "").await;
    assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    let (status, body) = h
        .post(
            "/v1/conversations",
            &token,
            r#"{"items": [{"role": "user", "content": "hi"}]}"#,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_request")
    );
}

#[tokio::test]
async fn a_turn_returns_a_response_whose_id_is_the_run_and_whose_output_is_the_reply() {
    let (h, _) = chat_harness(vec![Say::Text("Your order shipped.")]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("acme", &session, Some("turn-1"));
    let (status, body) = h.turn(&token, &session, "Where is my order?").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "turn-1");
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["model"], "helper");
    assert_eq!(body["conversation"]["id"], session.as_str());
    assert_eq!(body["output"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "Your order shipped."
    );
    assert_eq!(body["usage"]["output_tokens"], 5);
    let run = h.finished("turn-1", "acme").await;
    assert_eq!(run["status"], "completed", "{run}");
    assert_eq!(run["session_id"], session.as_str());
    let meta = h.state.store.get_run("turn-1").await.unwrap().unwrap();
    assert_eq!(meta.owner, "ada@example.com");
    assert!(h.state.limits.running() == 0);
}

#[tokio::test]
async fn a_streamed_turn_sends_responses_events_in_order_with_tool_calls_and_handoffs() {
    let (h, _) = chat_harness(vec![
        Say::Call("user__stamp", json!({})),
        Say::Call("transfer_to_expert", json!({})),
        Say::Text("All stamped."),
    ]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("acme", &session, Some("turn-s"));
    let (status, events) = h.turn_stream(&token, &session, "Stamp it").await;
    assert_eq!(status, StatusCode::OK);
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.output_item.added",
            "response.output_item.done",
            "response.output_item.added",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.output_item.added",
            "response.output_item.done",
            "dive.handoff",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
        ],
        "{events:?}"
    );
    let numbers: Vec<u64> = events
        .iter()
        .map(|(_, data)| data["sequence_number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, (0..events.len() as u64).collect::<Vec<u64>>());
    assert_eq!(events[0].1["response"]["id"], "turn-s");
    assert_eq!(events[0].1["response"]["status"], "in_progress");
    assert_eq!(events[2].1["item"]["name"], "user__stamp");
    assert_eq!(events[12].1["to"], "expert");
    let done = &events.last().unwrap().1["response"];
    assert_eq!(done["status"], "completed");
    let output = done["output"].as_array().unwrap();
    assert_eq!(output.len(), 5, "{done}");
    assert_eq!(output[4]["content"][0]["text"], "All stamped.");
    let streamed: Vec<&Value> = events
        .iter()
        .filter(|(kind, _)| kind == "response.output_item.done")
        .map(|(_, data)| &data["item"]["id"])
        .collect();
    let returned: Vec<&Value> = output.iter().map(|item| &item["id"]).collect();
    assert_eq!(streamed, returned);
}

#[tokio::test]
async fn a_second_turn_while_one_runs_gets_turn_in_progress() {
    let (h, _) = chat_harness(vec![Say::Slow(600, "slow answer")]);
    let session = h.conversation("acme").await;
    let first = h.turn_token("acme", &session, Some("turn-a"));
    let running = {
        let app = h.app();
        let session = session.clone();
        tokio::spawn(async move {
            app.oneshot(
                Request::post("/v1/responses")
                    .header("authorization", format!("Bearer {first}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"model": "helper", "conversation": session, "input": "first"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        })
    };
    for _ in 0..100 {
        let meta = h.state.store.get_session(&session).await.unwrap().unwrap();
        if meta.active_run.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = h.turn_token("acme", &session, Some("turn-b"));
    let (status, body) = h.turn(&second, &session, "second").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "turn_in_progress"),
        "{body}"
    );
    assert_eq!(body["error"]["run_id"], "turn-a");
    assert_eq!(body["error"]["session_id"], session.as_str());
    assert_eq!(running.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn a_turn_token_must_name_the_conversation_in_its_session_claim() {
    let (h, _) = chat_harness(vec![Say::Text("hi")]);
    let session = h.conversation("acme").await;
    let other = h.conversation("acme").await;
    let (status, body) = h
        .turn(&h.turn_token("acme", &other, None), &session, "hi")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "forbidden"),
        "{body}"
    );
    let (status, body) = h
        .turn(&h.start_token("stamp", "acme"), &session, "hi")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "forbidden"),
        "{body}"
    );
    let (status, body) = h
        .post(
            "/v1/responses",
            &h.turn_token("acme", &session, None),
            &json!({"model": "nobody", "conversation": session, "input": "hi"}).to_string(),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "not_found"),
        "{body}"
    );
    assert!(h
        .state
        .store
        .get_session(&session)
        .await
        .unwrap()
        .unwrap()
        .active_run
        .is_none());
}

#[tokio::test]
async fn a_reused_turn_jti_is_an_idempotency_violation_naming_the_run_and_session() {
    let (h, _) = chat_harness(vec![Say::Text("one"), Say::Text("two")]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("acme", &session, Some("turn-once"));
    let (status, _) = h.turn(&token, &session, "hi").await;
    assert_eq!(status, StatusCode::OK);
    let again = h.turn_token("acme", &session, Some("turn-once"));
    let (status, body) = h.turn(&again, &session, "hi again").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "idempotency_violation"),
        "{body}"
    );
    assert_eq!(body["error"]["run_id"], "turn-once");
    assert_eq!(body["error"]["session_id"], session.as_str());
}

#[tokio::test]
async fn another_tenants_conversation_is_forbidden() {
    let (h, _) = chat_harness(vec![Say::Text("hi")]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("globex", &session, None);
    let (status, body) = h.turn(&token, &session, "hi").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "forbidden"),
        "{body}"
    );
    let (status, body) = h.get("/v1/runs/whatever", &h.reader("globex")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn a_failed_turns_messages_never_reach_the_next_turns_model() {
    let (h, script) = chat_harness(vec![Say::Fail, Say::Text("fine now")]);
    let session = h.conversation("acme").await;
    let (status, body) = h
        .turn(
            &h.turn_token("acme", &session, Some("turn-bad")),
            &session,
            "SECRET-FIRST",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "failed", "{body}");
    assert_eq!(body["error"]["code"], "server_error");
    let (status, body) = h
        .turn(
            &h.turn_token("acme", &session, Some("turn-good")),
            &session,
            "second try",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed", "{body}");
    let said = script.said();
    let last = said.last().unwrap();
    assert!(last.contains("second try"), "{last}");
    assert!(!last.contains("SECRET-FIRST"), "{last}");
}

#[tokio::test]
async fn a_conversation_continues_on_another_replica_sharing_the_store() {
    let (h, script) = chat_harness(vec![Say::Text("Noted: blue."), Say::Text("It was blue.")]);
    let session = h.conversation("acme").await;
    let (status, _) = h
        .turn(
            &h.turn_token("acme", &session, None),
            &session,
            "My favourite colour is blue",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let replica = Harness {
        _root: tempfile::tempdir().unwrap(),
        state: peer(&h),
        key: DevKey::generate().unwrap(),
        env_file: h.env_file.clone(),
    };
    let token = h.turn_token("acme", &session, None);
    let response = router(replica.state.clone())
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model": "helper", "conversation": session, "input": "What was it?"})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let said = script.said();
    assert!(said.last().unwrap().contains("Noted: blue."), "{said:?}");
}

#[tokio::test]
async fn chat_turns_count_against_the_tenants_run_limit() {
    let (h, _) = chat_harness_on(4, 1, vec![Say::Slow(500, "slow"), Say::Text("quick")], None);
    let busy = h.conversation("acme").await;
    let other = h.conversation("acme").await;
    let token = h.turn_token("acme", &busy, None);
    let app = h.app();
    let body = json!({"model": "helper", "conversation": busy, "input": "first"}).to_string();
    let running = tokio::spawn(async move {
        app.oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    });
    for _ in 0..100 {
        if h.state.limits.running() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, body) = h
        .turn(&h.turn_token("acme", &other, None), &other, "hi")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::TOO_MANY_REQUESTS, "at_capacity"),
        "{body}"
    );
    assert_eq!(running.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn draining_lets_a_chat_turn_finish_and_forcing_fails_it() {
    let (h, _) = chat_harness(vec![
        Say::Slow(400, "made it"),
        Say::Slow(5_000, "too late"),
    ]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("acme", &session, Some("turn-drain"));
    let app = h.app();
    let body = json!({"model": "helper", "conversation": session, "input": "first"}).to_string();
    let running = tokio::spawn(async move {
        app.oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.state.drain();
    tokio::time::timeout(Duration::from_secs(5), h.state.wait_for_runs())
        .await
        .unwrap();
    assert_eq!(running.await.unwrap(), StatusCode::OK);
    let meta = h.state.store.get_run("turn-drain").await.unwrap().unwrap();
    assert_eq!(meta.status, RunStatus::Completed);
    let (status, body) = h
        .turn(&h.turn_token("acme", &session, None), &session, "more")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::SERVICE_UNAVAILABLE, "shutting_down"),
        "{body}"
    );

    let (h, _) = chat_harness(vec![Say::Slow(5_000, "too late")]);
    let session = h.conversation("acme").await;
    let token = h.turn_token("acme", &session, Some("turn-forced"));
    let app = h.app();
    let body = json!({"model": "helper", "conversation": session, "input": "first"}).to_string();
    tokio::spawn(async move {
        let _ = app
            .oneshot(
                Request::post("/v1/responses")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.state.drain();
    h.state.force();
    tokio::time::timeout(Duration::from_secs(2), h.state.wait_for_runs())
        .await
        .unwrap();
    let meta = h.state.store.get_run("turn-forced").await.unwrap().unwrap();
    assert_eq!(meta.status, RunStatus::Failed);
}

#[tokio::test]
async fn a_conversation_continues_across_two_replicas_on_postgres() {
    let Ok(url) = std::env::var("DIVE_TEST_POSTGRES_URL") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "DIVE_TEST_POSTGRES_URL must be set in CI"
        );
        return;
    };
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(&format!("create schema {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let settings = dive_store::PgSettings {
        schema: Some(schema),
        ..dive_store::PgSettings::new(&url)
    };
    let first: Arc<dive_store::PgStore> = Arc::new(dive_store::PgStore::open(&settings).unwrap());
    first.migrate().await.unwrap();
    let second: Arc<dyn dive_core::Store> = Arc::new(dive_store::PgStore::open(&settings).unwrap());
    let (a, script) = chat_harness_on(
        4,
        4,
        vec![
            Say::Text("Noted: blue."),
            Say::Slow(500, "It was blue."),
            Say::Text("late"),
        ],
        Some(first as Arc<dyn dive_core::Store>),
    );
    let b_state = AppState::new(
        a.state.runtime.clone(),
        second,
        a.state.verifier.clone(),
        &dive_config::ServeConfig::default(),
        false,
    );
    let session = a.conversation("acme").await;
    let (status, body) = a
        .turn(
            &a.turn_token("acme", &session, None),
            &session,
            "My favourite colour is blue",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = a.turn_token("acme", &session, None);
    let body =
        json!({"model": "helper", "conversation": session, "input": "What was it?"}).to_string();
    let on_b = router(b_state.clone());
    let running = tokio::spawn(async move {
        on_b.oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    });
    for _ in 0..200 {
        let meta = a.state.store.get_session(&session).await.unwrap().unwrap();
        if meta.active_run.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, body) = a
        .turn(&a.turn_token("acme", &session, None), &session, "and now?")
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "turn_in_progress"),
        "{body}"
    );
    assert_eq!(running.await.unwrap(), StatusCode::OK);
    let said = script.said();
    assert!(said.last().unwrap().contains("Noted: blue."), "{said:?}");
}

#[tokio::test]
async fn an_answer_token_must_claim_the_runs_plan() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let (_, started) = h.start("approve", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    h.status_becomes(&run, "suspended").await;
    let answers = format!("/v1/runs/{run}/answers");
    let good = json!({"path": "step:go", "answer": {"ok": true}}).to_string();
    for token in [
        h.answer_token("lookup", "ada@example.com"),
        h.token_with(None, "acme", "", json!({})),
    ] {
        let (status, body) = h.post(&answers, &token, &good).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::FORBIDDEN, "forbidden"),
            "{body}"
        );
    }
    let (status, body) = h
        .post(
            &answers,
            &h.answer_token("approve", "ada@example.com"),
            &good,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn an_answer_needs_a_jti_no_run_and_no_earlier_answer_used() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let start = h.start_token("each", "acme");
    let (_, started) = h
        .post("/v1/plans/each/runs", &start, "{\"input\": {}}")
        .await;
    let run = started["run_id"].as_str().unwrap().to_string();
    let other = h.start_token("each", "acme");
    let (status, _) = h
        .post("/v1/plans/each/runs", &other, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let answers = format!("/v1/runs/{run}/answers");
    let first = h.next_question(&run, &[]).await;
    let body_for = |path: &str| json!({"path": path, "answer": {"ok": true}}).to_string();

    for used in [&start, &other] {
        let (status, body) = h.post(&answers, used, &body_for(&first)).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "idempotency_violation"),
            "{body}"
        );
    }
    let fresh = h.answer_token("each", "ada@example.com");
    let (status, body) = h.post(&answers, &fresh, &body_for(&first)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");

    let second = h.next_question(&run, std::slice::from_ref(&first)).await;
    let (status, body) = h.post(&answers, &fresh, &body_for(&second)).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "idempotency_violation"),
        "{body}"
    );
    let (status, body) = h
        .post(
            &answers,
            &h.answer_token("each", "ada@example.com"),
            &body_for(&second),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.status_becomes(&run, "completed").await;
}

#[tokio::test]
async fn a_watcher_sees_the_run_suspend_at_an_ask_and_follows_it_through_the_answer() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let (_, started) = h.start("approve", "acme", json!({})).await;
    let run = started["run_id"].as_str().unwrap().to_string();
    h.status_becomes(&run, "suspended").await;

    let mut watch = h.open_sse(&run, None).await;
    let before = watch.until("suspended").await;
    let (_, _, suspended) = before.last().unwrap();
    assert_eq!(suspended["path"], "step:go", "{suspended}");
    assert_eq!(suspended["prompt"], "Look it up?", "{suspended}");
    assert_eq!(
        suspended["schema"]["required"],
        json!(["ok"]),
        "{suspended}"
    );
    let (ask_seq, kind, ask) = &before[before.len() - 2];
    assert_eq!(
        (kind.as_str(), &ask["kind"]),
        ("entry", &json!("ask")),
        "{ask}"
    );
    assert_eq!(
        before
            .iter()
            .filter(|(_, event, _)| event == "suspended")
            .count(),
        1
    );

    let mut again = h.open_sse(&run, *ask_seq).await;
    let resumed = again.until("suspended").await;
    assert_eq!(resumed.len(), 1, "{resumed:?}");
    assert_eq!(resumed[0].0, None);
    assert_eq!(resumed[0].2["path"], "step:go");

    let (status, body) = h
        .post(
            &format!("/v1/runs/{run}/answers"),
            &h.answer_token("approve", "ada@example.com"),
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    for events in [watch.rest().await, again.rest().await] {
        let kinds = entry_kinds(&events);
        assert_eq!(kinds.first(), Some(&"answer"), "{kinds:?}");
        assert!(kinds.contains(&"run_resumed"), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&"run_ended"), "{kinds:?}");
        assert!(!events.iter().any(|(_, event, _)| event == "suspended"));
    }

    let replay = h.sse(&run, "acme", None).await;
    assert!(entry_kinds(&replay).contains(&"ask"));
    assert!(!replay.iter().any(|(_, event, _)| event == "suspended"));
}

#[tokio::test]
async fn a_chat_turn_never_takes_an_answer_and_its_stream_never_suspends() {
    let (h, _) = chat_harness(vec![Say::Text("Noted.")]);
    let session = h.conversation("acme").await;
    let turn = h.turn_token("acme", &session, Some("turn-a"));
    let (status, body) = h.turn(&turn, &session, "Hello").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    h.finished("turn-a", "acme").await;
    let answers = "/v1/runs/turn-a/answers";
    let reply = json!({"path": "step:go", "answer": {"ok": true}}).to_string();
    let (status, body) = h
        .post(answers, &h.turn_token("acme", &session, None), &reply)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "forbidden"),
        "{body}"
    );
    let (status, body) = h
        .post(
            answers,
            &h.answer_token("helper", "ada@example.com"),
            &reply,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_asking"),
        "{body}"
    );
    let events = h.sse("turn-a", "acme", None).await;
    assert_eq!(entry_kinds(&events).last(), Some(&"run_ended"));
    assert!(!events.iter().any(|(_, event, _)| event == "suspended"));
}

#[tokio::test]
async fn start_turn_and_answer_propagate_verified_token_expiry_to_the_store() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let start_exp = chrono::Utc::now().timestamp() + 600;
    let start_token = h.token_with(
        Some("approve"),
        "acme",
        "",
        json!({"jti": "plan-exp-run", "exp": start_exp}),
    );
    let (status, body) = h
        .post("/v1/plans/approve/runs", &start_token, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.status_becomes("plan-exp-run", "suspended").await;
    let meta = h
        .state
        .store
        .get_run("plan-exp-run")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.token_expires_at, Some(start_exp * 1000));

    let answer_exp = start_exp + 900;
    let answer_token = h.token_with(
        Some("approve"),
        "acme",
        "",
        json!({"jti": "plan-exp-ans", "exp": answer_exp}),
    );
    let (status, body) = h
        .post(
            "/v1/runs/plan-exp-run/answers",
            &answer_token,
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.status_becomes("plan-exp-run", "completed").await;
    let meta = h
        .state
        .store
        .get_run("plan-exp-run")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta.token_expires_at, Some(answer_exp * 1000));

    let (chat_h, _) = chat_harness(vec![Say::Text("Hi!")]);
    let session = chat_h.conversation("acme").await;
    let turn_exp = chrono::Utc::now().timestamp() + 1200;
    let turn_token = chat_h.token_with(
        None,
        "acme",
        "",
        json!({"session": session, "jti": "turn-exp-run", "exp": turn_exp}),
    );
    let (status, body) = chat_h.turn(&turn_token, &session, "Hello").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let turn_meta = chat_h
        .state
        .store
        .get_run("turn-exp-run")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(turn_meta.token_expires_at, Some(turn_exp * 1000));
}

#[tokio::test]
async fn deleting_a_session_keeps_start_turn_and_answer_jtis_rejected_with_409() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);
    let start_token = h.token_with(Some("approve"), "acme", "", json!({"jti": "del-plan-1"}));
    let (status, started) = h
        .post("/v1/plans/approve/runs", &start_token, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let session_id = started["session_id"].as_str().unwrap().to_string();
    h.status_becomes("del-plan-1", "suspended").await;

    let answer_token = h.token_with(Some("approve"), "acme", "", json!({"jti": "del-ans-1"}));
    let (status, body) = h
        .post(
            "/v1/runs/del-plan-1/answers",
            &answer_token,
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    h.status_becomes("del-plan-1", "completed").await;

    assert!(h.state.store.delete_session(&session_id).await.unwrap());

    // Replaying either the deleted run's start jti or answer jti to start a run returns 409.
    for token in [&start_token, &answer_token] {
        let (status, body) = h
            .post("/v1/plans/approve/runs", token, "{\"input\": {}}")
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "idempotency_violation"),
            "{body}"
        );
        assert!(body["error"].get("run_id").is_none(), "{body}");
        assert!(body["error"].get("session_id").is_none(), "{body}");
    }

    // Replaying either jti to answer another suspended run also returns 409.
    let (_, started2) = h.start("approve", "acme", json!({})).await;
    let run2 = started2["run_id"].as_str().unwrap().to_string();
    h.status_becomes(&run2, "suspended").await;
    for token in [&start_token, &answer_token] {
        let (status, body) = h
            .post(
                &format!("/v1/runs/{run2}/answers"),
                token,
                &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
            )
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "idempotency_violation"),
            "{body}"
        );
    }

    // Chat turn jti also stays rejected after its conversation session is deleted.
    let (chat_h, _) = chat_harness(vec![Say::Text("First."), Say::Text("Second.")]);
    let conv1 = chat_h.conversation("acme").await;
    let turn_token = chat_h.turn_token("acme", &conv1, Some("del-turn-1"));
    let (status, body) = chat_h.turn(&turn_token, &conv1, "Hello").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(chat_h.state.store.delete_session(&conv1).await.unwrap());

    let conv2 = chat_h.conversation("acme").await;
    let replay_turn = chat_h.turn_token("acme", &conv2, Some("del-turn-1"));
    let (status, body) = chat_h.turn(&replay_turn, &conv2, "Replay").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "idempotency_violation"),
        "{body}"
    );
    assert!(body["error"].get("run_id").is_none(), "{body}");
    assert!(body["error"].get("session_id").is_none(), "{body}");
}

#[tokio::test]
async fn replay_conflict_codes_do_not_distinguish_live_other_tenant_deleted_or_answer_jtis() {
    let (base, _calls) = app_server().await;
    let h = http_harness(&base, false);

    // 1. Live run belonging to another tenant.
    let other_tenant_token =
        h.token_with(Some("approve"), "globex", "", json!({"jti": "other-live"}));
    let (status, _) = h
        .post(
            "/v1/plans/approve/runs",
            &other_tenant_token,
            "{\"input\": {}}",
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let globex_reader = h.reader("globex");
    for _ in 0..200 {
        let (_, body) = h.get("/v1/runs/other-live", &globex_reader).await;
        if body["status"] == "suspended" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2. Own completed run (answered with `own-ans-live`), plus a deleted run (`own-del`)
    //    answered with `own-ans-del`.
    let own_live_start = h.token_with(Some("approve"), "acme", "", json!({"jti": "own-live"}));
    let (status, _) = h
        .post("/v1/plans/approve/runs", &own_live_start, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.status_becomes("own-live", "suspended").await;
    let own_ans_live = h.token_with(Some("approve"), "acme", "", json!({"jti": "own-ans-live"}));
    let (status, _) = h
        .post(
            "/v1/runs/own-live/answers",
            &own_ans_live,
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.status_becomes("own-live", "completed").await;

    let own_del_start = h.token_with(Some("approve"), "acme", "", json!({"jti": "own-del"}));
    let (status, del_started) = h
        .post("/v1/plans/approve/runs", &own_del_start, "{\"input\": {}}")
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let del_session = del_started["session_id"].as_str().unwrap().to_string();
    h.status_becomes("own-del", "suspended").await;
    let own_ans_del = h.token_with(Some("approve"), "acme", "", json!({"jti": "own-ans-del"}));
    let (status, _) = h
        .post(
            "/v1/runs/own-del/answers",
            &own_ans_del,
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    h.status_becomes("own-del", "completed").await;
    assert!(h.state.store.delete_session(&del_session).await.unwrap());

    // On completed run `own-live`, EVERY used jti (other-tenant live, deleted start,
    // live answer, deleted answer) returns an identical 409 idempotency_violation body,
    // while an unused jti returns 409 not_asking.
    let mut bodies = Vec::new();
    for jti in ["other-live", "own-del", "own-ans-live", "own-ans-del"] {
        let tok = h.token_with(Some("approve"), "acme", "", json!({"jti": jti}));
        let (status, body) = h
            .post(
                "/v1/runs/own-live/answers",
                &tok,
                &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
            )
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "idempotency_violation"),
            "jti={jti}: {body}"
        );
        assert!(body["error"].get("run_id").is_none(), "{body}");
        assert!(body["error"].get("session_id").is_none(), "{body}");
        bodies.push(body);
    }
    for body in &bodies[1..] {
        assert_eq!(
            body, &bodies[0],
            "conflict bodies must be indistinguishable"
        );
    }
    let fresh = h.token_with(Some("approve"), "acme", "", json!({"jti": "fresh-jti"}));
    let (status, body) = h
        .post(
            "/v1/runs/own-live/answers",
            &fresh,
            &json!({"path": "step:go", "answer": {"ok": true}}).to_string(),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_asking"),
        "{body}"
    );

    // On a busy chat conversation, a legitimate same-tenant live retry returns 409
    // idempotency_violation with run_id+session_id; other-tenant live, deleted-session,
    // and answer jtis all return identical 409 idempotency_violation without ids;
    // and an unused jti returns 409 turn_in_progress.
    let (chat_h, _) = chat_harness(vec![
        Say::Text("Done."),
        Say::Text("Other."),
        Say::Slow(500, "Busy."),
    ]);
    let conv_del = chat_h.conversation("acme").await;
    let del_turn_tok = chat_h.turn_token("acme", &conv_del, Some("chat-del-jti"));
    let (status, _) = chat_h.turn(&del_turn_tok, &conv_del, "hi").await;
    assert_eq!(status, StatusCode::OK);
    assert!(chat_h.state.store.delete_session(&conv_del).await.unwrap());

    let conv_other = chat_h.conversation("globex").await;
    let other_turn_tok = chat_h.turn_token("globex", &conv_other, Some("chat-other-live"));
    let (status, _) = chat_h.turn(&other_turn_tok, &conv_other, "hi").await;
    assert_eq!(status, StatusCode::OK);

    // Also record a used answer jti in the same store (simulating a shared store).
    let plan_session = chat_h
        .state
        .store
        .create_session(dive_core::store::NewSession::plan(
            "p",
            "approve",
            &dive_runtime::identity::serve(&chat_h.state.runtime.config.identity, "ada", "acme")
                .unwrap(),
        ))
        .await
        .unwrap();
    let plan_lease = chat_h
        .state
        .store
        .start_run(dive_core::store::StartRun {
            run_id: "shared-plan-run".into(),
            session: plan_session.id.clone(),
            kind: dive_core::store::SessionKind::Plan,
            holder: "pod".into(),
            token_expires_at: None,
            resumable: true,
            token: None,
            started: dive_core::store::RunStarted {
                input: json!({}),
                identity: dive_runtime::identity::serve(
                    &chat_h.state.runtime.config.identity,
                    "ada",
                    "acme",
                )
                .unwrap(),
                trace_id: None,
                plan: None,
                synthetic: false,
                catalog: None,
            },
        })
        .await
        .unwrap();
    chat_h
        .state
        .store
        .suspend(
            &plan_lease,
            &dive_core::store::Question {
                path: "step:go".into(),
                prompt: "Go?".into(),
                schema: json!({}),
                default: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        chat_h
            .state
            .store
            .answer(
                "shared-plan-run",
                &dive_core::store::Answer {
                    path: "step:go".into(),
                    by: "ada".into(),
                    value: json!(true),
                    token: None,
                    jti: Some("shared-ans-jti".into()),
                    token_expires_at: None,
                },
            )
            .await
            .unwrap(),
        dive_core::store::AnswerOutcome::Queued
    );

    let busy_conv = chat_h.conversation("acme").await;
    let active_tok = chat_h.turn_token("acme", &busy_conv, Some("busy-live-turn"));
    let app = chat_h.app();
    let active_body =
        json!({"model": "helper", "conversation": busy_conv, "input": "work"}).to_string();
    let active_tok_bg = active_tok.clone();
    let in_flight = tokio::spawn(async move {
        app.oneshot(
            Request::post("/v1/responses")
                .header("authorization", format!("Bearer {active_tok_bg}"))
                .header("content-type", "application/json")
                .body(Body::from(active_body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    });
    for _ in 0..200 {
        if chat_h
            .state
            .store
            .get_session(&busy_conv)
            .await
            .unwrap()
            .unwrap()
            .active_run
            .is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Legitimate same-tenant live retry preserves run_id + session_id.
    let (status, retry_body) = chat_h.turn(&active_tok, &busy_conv, "work").await;
    assert_eq!(
        (status, code(&retry_body)),
        (StatusCode::CONFLICT, "idempotency_violation"),
        "{retry_body}"
    );
    assert_eq!(retry_body["error"]["run_id"], "busy-live-turn");
    assert_eq!(retry_body["error"]["session_id"], busy_conv);

    // Other-tenant live, deleted run, and answer jti all return identical 409 without ids.
    let mut chat_conflicts = Vec::new();
    for jti in ["chat-other-live", "chat-del-jti", "shared-ans-jti"] {
        let tok = chat_h.turn_token("acme", &busy_conv, Some(jti));
        let (status, body) = chat_h.turn(&tok, &busy_conv, "probe").await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "idempotency_violation"),
            "jti={jti}: {body}"
        );
        assert!(body["error"].get("run_id").is_none(), "{body}");
        assert!(body["error"].get("session_id").is_none(), "{body}");
        chat_conflicts.push(body);
    }
    for body in &chat_conflicts[1..] {
        assert_eq!(body, &chat_conflicts[0]);
    }

    // Fresh unused jti on the busy conversation returns 409 turn_in_progress.
    let fresh_turn = chat_h.turn_token("acme", &busy_conv, Some("fresh-busy-turn"));
    let (status, body) = chat_h.turn(&fresh_turn, &busy_conv, "next").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "turn_in_progress"),
        "{body}"
    );
    assert_eq!(in_flight.await.unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn deleting_a_session_keeps_turn_jti_rejected_over_http_on_postgres() {
    let Ok(url) = std::env::var("DIVE_TEST_POSTGRES_URL") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "DIVE_TEST_POSTGRES_URL must be set in CI"
        );
        return;
    };
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query(&format!("create schema {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let settings = dive_store::PgSettings {
        schema: Some(schema.clone()),
        ..dive_store::PgSettings::new(&url)
    };
    let pg_store = Arc::new(dive_store::PgStore::open(&settings).unwrap());
    pg_store.migrate().await.unwrap();

    let (h, _) = chat_harness_on(
        4,
        4,
        vec![Say::Text("Recorded."), Say::Text("Should not run.")],
        Some(pg_store as Arc<dyn dive_core::Store>),
    );
    let conv1 = h.conversation("acme").await;
    let exp = chrono::Utc::now().timestamp() + 900;
    let token = h.token_with(
        None,
        "acme",
        "",
        json!({"session": conv1, "jti": "pg-http-turn-1", "exp": exp}),
    );
    let (status, body) = h.turn(&token, &conv1, "Hello Postgres").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let stored_exp: Option<i64> = sqlx::query_scalar(&format!(
        "select expires_at from {schema}.used_jtis where jti = 'pg-http-turn-1'"
    ))
    .fetch_one(&admin)
    .await
    .unwrap();
    admin.close().await;
    assert_eq!(stored_exp, Some(exp * 1000));

    assert!(h.state.store.delete_session(&conv1).await.unwrap());
    let conv2 = h.conversation("acme").await;
    let replay = h.token_with(
        None,
        "acme",
        "",
        json!({"session": conv2, "jti": "pg-http-turn-1", "exp": exp}),
    );
    let (status, body) = h.turn(&replay, &conv2, "Replay").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "idempotency_violation"),
        "{body}"
    );
    assert!(body["error"].get("run_id").is_none(), "{body}");
    assert!(body["error"].get("session_id").is_none(), "{body}");
}
