use dive_core::run::Identity;
use dive_core::store::{
    lost_too_often, Answer, AnswerOutcome, CancelOutcome, Entry, EntryBody, FenceError, Lease,
    NewEntry, NewSession, Page, Question, RunEnded, RunStarted, RunStatus, SealedToken,
    SessionFilter, SessionKind, SessionOrigin, Span, StartError, StartRun, Store,
    LEASE_EXPIRES_AFTER, MAX_LOST,
};
use dive_llm::types::ChatMessage;
use dive_store::Clock;
use serde_json::json;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

pub struct Time(Arc<AtomicI64>);

impl Time {
    pub fn new() -> Self {
        Self(Arc::new(AtomicI64::new(1_767_225_600_000)))
    }

    pub fn clock(&self) -> Clock {
        let now = Arc::clone(&self.0);
        Arc::new(move || now.load(Ordering::SeqCst))
    }

    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn past_expiry(&self) {
        self.advance(LEASE_EXPIRES_AFTER.as_millis() as i64 + 1);
    }
}

pub struct Handles {
    pub name: &'static str,
    pub one: Arc<dyn Store>,
    pub two: Arc<dyn Store>,
    pub time: Time,
}

pub fn ada() -> Identity {
    Identity {
        user: "ada".into(),
        tenant: "local".into(),
        deployment: "cli".into(),
        environment: "local".into(),
    }
}

pub fn start(run: &str, session: &str, holder: &str) -> StartRun {
    StartRun {
        run_id: run.to_string(),
        session: session.to_string(),
        kind: SessionKind::Chat,
        holder: holder.to_string(),
        token_expires_at: None,
        resumable: false,
        token: None,
        started: RunStarted {
            input: json!("hi"),
            identity: ada(),
            trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736".into()),
            plan: None,
            synthetic: false,
            catalog: None,
        },
    }
}

pub fn said(lease: &mut Lease, text: &str) -> Entry {
    let entry = NewEntry::message("user", ChatMessage::user(text)).into_entry(
        lease.next_seq,
        &lease.run,
        0,
    );
    lease.next_seq += 1;
    entry
}

async fn chat(store: &dyn Store) -> String {
    store
        .create_session(NewSession::chat("t", "chat", &ada()))
        .await
        .unwrap()
        .id
}

fn kinds(entries: &[Entry]) -> Vec<&'static str> {
    entries
        .iter()
        .map(|entry| match &entry.body {
            EntryBody::RunStarted(_) => "run_started",
            EntryBody::RunEnded(_) => "run_ended",
            EntryBody::Message { .. } => "message",
            EntryBody::CancelRequested { .. } => "cancel_requested",
            EntryBody::RunRequeued { .. } => "run_requeued",
            EntryBody::RunResumed { .. } => "run_resumed",
            EntryBody::Ask { .. } => "ask",
            EntryBody::Answer { .. } => "answer",
            _ => "other",
        })
        .collect()
}

fn ended(entries: &[Entry]) -> Option<&RunEnded> {
    entries.iter().rev().find_map(|entry| match &entry.body {
        EntryBody::RunEnded(ended) => Some(ended),
        _ => None,
    })
}

pub async fn sessions_are_created_listed_filtered_paged_and_deleted(h: &Handles) {
    let name = h.name;
    let store = h.one.as_ref();
    let first = store
        .create_session(NewSession::chat("first", "front", &ada()).in_project(Some("/work")))
        .await
        .unwrap();
    assert_eq!(
        (
            first.tenant.as_str(),
            first.owner.as_str(),
            first.deployment.as_str(),
            first.environment.as_str()
        ),
        ("local", "ada", "cli", "local"),
        "{name}"
    );
    assert_eq!(
        (first.agent.as_str(), first.active_agent.as_str()),
        ("front", "front")
    );
    assert_eq!(first.active_run, None, "{name}");
    h.time.advance(5);
    let plan = store
        .create_session(NewSession::plan("digest", "daily_digest", &ada()))
        .await
        .unwrap();
    assert_eq!(plan.kind, SessionKind::Plan, "{name}");
    assert!(store
        .load_entries(&first.id, None)
        .await
        .unwrap()
        .is_empty());

    let all = store
        .list_sessions(&SessionFilter::default(), Page::ALL)
        .await
        .unwrap();
    let ids: Vec<&str> = all.sessions.iter().map(|meta| meta.id.as_str()).collect();
    assert_eq!(ids, [plan.id.as_str(), first.id.as_str()], "{name}");
    let one = store
        .list_sessions(&SessionFilter::default(), Page::first(1))
        .await
        .unwrap();
    assert_eq!((one.sessions.len(), one.more), (1, true), "{name}");
    let plans = SessionFilter {
        kind: Some(SessionKind::Plan),
        ..SessionFilter::default()
    };
    let listed = store.list_sessions(&plans, Page::ALL).await.unwrap();
    assert_eq!(listed.sessions, std::slice::from_ref(&plan), "{name}");
    let elsewhere = SessionFilter {
        tenant: Some("acme".into()),
        ..SessionFilter::default()
    };
    assert!(store
        .list_sessions(&elsewhere, Page::ALL)
        .await
        .unwrap()
        .sessions
        .is_empty());
    let in_work = SessionFilter {
        project: Some(Some("/work".into())),
        ..SessionFilter::default()
    };
    let listed = store.list_sessions(&in_work, Page::ALL).await.unwrap();
    assert_eq!(listed.sessions.len(), 1, "{name}");

    assert!(store.delete_session(&first.id).await.unwrap(), "{name}");
    assert!(!store.delete_session(&first.id).await.unwrap(), "{name}");
    assert!(store.get_session(&first.id).await.unwrap().is_none());
}

fn from(tenant: &str, deployment: &str, environment: &str) -> Identity {
    Identity {
        user: "ada".into(),
        tenant: tenant.into(),
        deployment: deployment.into(),
        environment: environment.into(),
    }
}

fn origin(deployment: &str, environment: &str, last_used: i64) -> SessionOrigin {
    SessionOrigin {
        deployment: deployment.into(),
        environment: environment.into(),
        last_used,
    }
}

pub async fn a_tenant_s_session_origins_are_distinct_and_newest_first(h: &Handles) {
    let name = h.name;
    let store = h.one.as_ref();
    assert!(store
        .session_origins("acme", None)
        .await
        .unwrap()
        .is_empty());
    let mut made = Vec::new();
    for (title, identity, plan) in [
        ("old api", from("acme", "api", "production"), false),
        ("desk", from("acme", "desktop", "local"), false),
        ("other tenant", from("globex", "worker", "staging"), false),
        ("staging plan", from("acme", "api", "staging"), true),
        ("new api", from("acme", "api", "production"), false),
    ] {
        h.time.advance(10);
        let new = if plan {
            NewSession::plan(title, "digest", &identity)
        } else {
            NewSession::chat(title, "chat", &identity)
        };
        made.push(store.create_session(new).await.unwrap().updated_at);
    }

    assert_eq!(
        store.session_origins("acme", None).await.unwrap(),
        [
            origin("api", "production", made[4]),
            origin("api", "staging", made[3]),
            origin("desktop", "local", made[1]),
        ],
        "{name}"
    );
    assert_eq!(
        store
            .session_origins("acme", Some(SessionKind::Chat))
            .await
            .unwrap(),
        [
            origin("api", "production", made[4]),
            origin("desktop", "local", made[1]),
        ],
        "{name}"
    );
    assert_eq!(
        h.two
            .session_origins("acme", Some(SessionKind::Plan))
            .await
            .unwrap(),
        [origin("api", "staging", made[3])],
        "{name}"
    );
    assert_eq!(
        store.session_origins("globex", None).await.unwrap(),
        [origin("worker", "staging", made[2])],
        "{name}"
    );
    assert!(store
        .session_origins("initech", None)
        .await
        .unwrap()
        .is_empty());
}

pub async fn two_concurrent_starts_on_one_session_get_one_lease_and_one_busy(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let (a, b) = tokio::join!(
        h.one.start_run(start("run-a", &id, "one")),
        h.two.start_run(start("run-b", &id, "two"))
    );
    let (lease, busy, loser) = match (a, b) {
        (Ok(lease), Err(busy)) => (lease, busy, "run-b"),
        (Err(busy), Ok(lease)) => (lease, busy, "run-a"),
        other => panic!("{}: expected one lease and one busy, got {other:?}", h.name),
    };
    match busy {
        StartError::Busy { active_run } => assert_eq!(active_run, lease.run, "{}", h.name),
        other => panic!("{}: {other:?}", h.name),
    }
    assert!(h.one.get_run(loser).await.unwrap().is_none(), "{}", h.name);
    let meta = h.one.get_session(&id).await.unwrap().unwrap();
    assert_eq!(meta.active_run.as_deref(), Some(lease.run.as_str()));
    assert_eq!(meta.lease_generation, lease.generation);
    let entries = h.one.load_entries(&id, None).await.unwrap();
    assert_eq!(kinds(&entries), ["run_started"], "{}", h.name);
    assert_eq!(entries[0].seq, 1);
    assert_eq!(lease.next_seq, 2);
}

pub async fn a_reused_run_id_is_refused_naming_its_run_and_session(h: &Handles) {
    let first = chat(h.one.as_ref()).await;
    let second = chat(h.one.as_ref()).await;
    let lease = h
        .one
        .start_run(start("jti-1", &first, "one"))
        .await
        .unwrap();
    h.one
        .end_run(&lease, RunEnded::completed(None))
        .await
        .unwrap();
    match h.two.start_run(start("jti-1", &second, "two")).await {
        Err(StartError::Duplicate { run, session }) => {
            assert_eq!((run.as_str(), session.as_str()), ("jti-1", first.as_str()));
        }
        other => panic!("{}: {other:?}", h.name),
    }
    assert!(h
        .one
        .get_session(&second)
        .await
        .unwrap()
        .unwrap()
        .active_run
        .is_none());
}

pub async fn a_stale_generation_loses_its_lease_and_nothing_it_sent_lands(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let mut lease = h.one.start_run(start("run-a", &id, "one")).await.unwrap();
    let mut stale = lease.clone();
    stale.generation -= 1;
    let ghost = said(&mut stale, "ghost");
    let lost = h.two.append(&stale, &[ghost]).await;
    assert!(matches!(lost, Err(FenceError::LeaseLost)), "{}", h.name);
    assert!(matches!(
        h.two.renew(&stale).await,
        Err(FenceError::LeaseLost)
    ));
    assert!(matches!(
        h.two.end_run(&stale, RunEnded::completed(None)).await,
        Err(FenceError::LeaseLost)
    ));
    let first = said(&mut lease, "one");
    let second = said(&mut lease, "two");
    h.one
        .append(&lease, &[first.clone(), second])
        .await
        .unwrap();
    let duplicate = h.one.append(&lease, &[first]).await;
    assert!(matches!(duplicate, Err(FenceError::Store(_))), "{}", h.name);
    let entries = h.one.load_entries(&id, None).await.unwrap();
    assert_eq!(kinds(&entries), ["run_started", "message", "message"]);
    let seqs: Vec<u64> = entries.iter().map(|entry| entry.seq).collect();
    assert_eq!(seqs, [1, 2, 3], "{}", h.name);
    assert_eq!(
        h.one.load_entries(&id, Some(2)).await.unwrap().len(),
        1,
        "{}",
        h.name
    );
}

pub async fn ending_a_run_closes_it_and_frees_the_session(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let mut lease = h.one.start_run(start("run-a", &id, "one")).await.unwrap();
    let busy = h.two.start_run(start("run-b", &id, "two")).await;
    assert!(matches!(busy, Err(StartError::Busy { .. })), "{}", h.name);
    h.one.set_active_agent(&lease, "back").await.unwrap();
    let entry = said(&mut lease, "hello");
    h.one.append(&lease, &[entry]).await.unwrap();
    h.time.advance(10);
    h.one
        .end_run(&lease, RunEnded::completed(Some(json!("done"))))
        .await
        .unwrap();
    let run = h.one.get_run("run-a").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{}", h.name);
    assert_eq!((run.first_seq, run.last_seq), (1, Some(3)), "{}", h.name);
    assert!(run.ended_at.is_some());
    assert_eq!(run.owner, "ada");
    let meta = h.one.get_session(&id).await.unwrap().unwrap();
    assert_eq!(meta.active_run, None, "{}", h.name);
    assert_eq!(meta.lease_holder, None, "{}", h.name);
    assert_eq!(meta.active_agent, "back", "{}", h.name);
    assert_eq!(meta.message_count, 1, "{}", h.name);
    assert!(matches!(
        h.one.set_active_agent(&lease, "front").await,
        Err(FenceError::LeaseLost)
    ));
    let entries = h.one.load_entries(&id, None).await.unwrap();
    assert_eq!(kinds(&entries), ["run_started", "message", "run_ended"]);
    assert!(entries.iter().all(|entry| entry.run_id == "run-a"));
    h.two.start_run(start("run-b", &id, "two")).await.unwrap();
}

pub async fn a_held_run_sees_a_cancel_on_its_next_renewal(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let lease = h.one.start_run(start("run-a", &id, "one")).await.unwrap();
    let renewal = h.one.renew(&lease).await.unwrap();
    assert!(!renewal.cancel_requested, "{}", h.name);
    h.time.advance(1000);
    let renewed = h.one.renew(&lease).await.unwrap();
    assert!(renewed.expires_at > renewal.expires_at, "{}", h.name);
    assert_eq!(
        h.two.request_cancel("run-a", "ada").await.unwrap(),
        CancelOutcome::Signalled,
        "{}",
        h.name
    );
    assert!(h.one.renew(&lease).await.unwrap().cancel_requested);
    let entries = h.one.load_entries(&id, None).await.unwrap();
    assert_eq!(kinds(&entries), ["run_started"], "{}", h.name);
}

pub async fn a_cancel_of_a_run_no_one_holds_ends_it(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let lease = h.one.start_run(start("run-a", &id, "one")).await.unwrap();
    h.time.past_expiry();
    assert_eq!(
        h.two.request_cancel("run-a", "ada").await.unwrap(),
        CancelOutcome::Ended,
        "{}",
        h.name
    );
    let entries = h.one.load_entries(&id, None).await.unwrap();
    assert_eq!(
        kinds(&entries),
        ["run_started", "cancel_requested", "run_ended"]
    );
    let seqs: Vec<u64> = entries.iter().map(|entry| entry.seq).collect();
    assert_eq!(seqs, [1, 2, 3], "{}", h.name);
    assert_eq!(ended(&entries).unwrap().status, RunStatus::Cancelled);
    assert_eq!(
        h.one.get_run("run-a").await.unwrap().unwrap().status,
        RunStatus::Cancelled
    );
    assert!(h
        .one
        .get_session(&id)
        .await
        .unwrap()
        .unwrap()
        .active_run
        .is_none());
    assert!(matches!(
        h.one.renew(&lease).await,
        Err(FenceError::LeaseLost)
    ));
    assert_eq!(
        h.two.request_cancel("run-a", "ada").await.unwrap(),
        CancelOutcome::NotRunning
    );
    assert!(h.one.request_cancel("missing", "ada").await.is_err());
}

pub async fn the_reaper_fails_chat_runs_and_interrupts_plan_runs_once(h: &Handles) {
    let chat_id = chat(h.one.as_ref()).await;
    let plan_id = h
        .one
        .create_session(NewSession::plan("p", "digest", &ada()))
        .await
        .unwrap()
        .id;
    let chat_lease = h
        .one
        .start_run(start("chat-run", &chat_id, "one"))
        .await
        .unwrap();
    let plan_lease = h
        .one
        .start_run(StartRun {
            kind: SessionKind::Plan,
            ..start("plan-run", &plan_id, "one")
        })
        .await
        .unwrap();
    assert!(
        h.two.reap_expired(10).await.unwrap().is_empty(),
        "{}",
        h.name
    );
    h.time.past_expiry();
    let (a, b) = tokio::join!(h.one.reap_expired(10), h.two.reap_expired(10));
    let mut reaped: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    reaped.sort_by(|x, y| x.run.cmp(&y.run));
    let summary: Vec<(&str, RunStatus)> = reaped
        .iter()
        .map(|done| (done.run.as_str(), done.status))
        .collect();
    assert_eq!(
        summary,
        [
            ("chat-run", RunStatus::Failed),
            ("plan-run", RunStatus::Interrupted)
        ],
        "{}",
        h.name
    );
    assert!(h.one.reap_expired(10).await.unwrap().is_empty());
    let chat_meta = h.one.get_session(&chat_id).await.unwrap().unwrap();
    assert_eq!(chat_meta.active_run, None, "{}", h.name);
    let plan_meta = h.one.get_session(&plan_id).await.unwrap().unwrap();
    assert_eq!(
        plan_meta.active_run.as_deref(),
        Some("plan-run"),
        "{}",
        h.name
    );
    assert_eq!(plan_meta.lease_holder, None, "{}", h.name);
    assert!(
        h.one.claim_queued("one", 10, &[]).await.unwrap().is_empty(),
        "{}",
        h.name
    );
    let entries = h.one.load_entries(&chat_id, None).await.unwrap();
    assert_eq!(kinds(&entries), ["run_started", "run_ended"], "{}", h.name);
    assert_eq!(ended(&entries).unwrap().status, RunStatus::Failed);
    let entries = h.one.load_entries(&plan_id, None).await.unwrap();
    assert_eq!(ended(&entries).unwrap().status, RunStatus::Interrupted);
    for lease in [&chat_lease, &plan_lease] {
        assert!(matches!(
            h.one.append(lease, &[]).await,
            Ok(()) | Err(FenceError::LeaseLost)
        ));
        assert!(matches!(
            h.one.renew(lease).await,
            Err(FenceError::LeaseLost)
        ));
    }
    assert!(matches!(
        h.one.start_run(start("again", &plan_id, "one")).await,
        Err(StartError::Busy { .. })
    ));
    h.one
        .start_run(start("again", &chat_id, "one"))
        .await
        .unwrap();
}

fn resumable(run: &str, session: &str, holder: &str) -> StartRun {
    StartRun {
        kind: SessionKind::Plan,
        resumable: true,
        token: Some(SealedToken::new("run-token")),
        ..start(run, session, holder)
    }
}

async fn plan(store: &dyn Store) -> String {
    store
        .create_session(NewSession::plan("p", "digest", &ada()))
        .await
        .unwrap()
        .id
}

fn question(path: &str) -> Question {
    Question {
        path: path.to_string(),
        prompt: "Ship it?".to_string(),
        schema: serde_json::json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
        default: None,
    }
}

fn answer(path: &str, token: Option<&str>) -> Answer {
    Answer {
        path: path.to_string(),
        by: "ada".to_string(),
        value: serde_json::json!({"ok": true}),
        token: token.map(SealedToken::new),
        jti: None,
        token_expires_at: None,
    }
}

pub async fn a_suspended_run_waits_for_its_answer_then_queues_once_with_the_new_token(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    let lease = h
        .one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    h.one
        .suspend(&lease, &question("step:approve"))
        .await
        .unwrap();
    let run = h.one.get_run("r").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Suspended, "{}", h.name);
    assert_eq!(run.asking, Some(question("step:approve")), "{}", h.name);
    assert!(matches!(
        h.one.renew(&lease).await,
        Err(FenceError::LeaseLost)
    ));
    assert!(h.two.claim_queued("two", 5, &[]).await.unwrap().is_empty());
    assert_eq!(h.two.reap_expired(5).await.unwrap().len(), 0, "{}", h.name);
    assert_eq!(
        h.two
            .answer("r", &answer("step:other", Some("fresh")))
            .await
            .unwrap(),
        AnswerOutcome::OtherQuestion("step:approve".to_string()),
        "{}",
        h.name
    );
    let reply = answer("step:approve", Some("fresh"));
    let (a, b) = tokio::join!(h.one.answer("r", &reply), h.two.answer("r", &reply));
    let mut outcomes = vec![a.unwrap(), b.unwrap()];
    outcomes.sort_by_key(|outcome| outcome != &AnswerOutcome::Queued);
    assert_eq!(
        outcomes,
        vec![AnswerOutcome::Queued, AnswerOutcome::NotAsking],
        "{}",
        h.name
    );
    let claim = h.two.claim_queued("two", 5, &[]).await.unwrap().remove(0);
    assert_eq!(claim.run.asking, None, "{}", h.name);
    assert_eq!(
        claim.run.token.as_ref().map(SealedToken::expose),
        Some("fresh"),
        "{}",
        h.name
    );
    h.two
        .end_run(&claim.lease, RunEnded::completed(None))
        .await
        .unwrap();
    let entries = h.one.load_entries(&session, None).await.unwrap();
    assert_eq!(
        kinds(&entries),
        ["run_started", "ask", "answer", "run_resumed", "run_ended"],
        "{}",
        h.name
    );
    assert_eq!(entries[1].path, "step:approve", "{}", h.name);
    assert_eq!(entries[2].author, "ada", "{}", h.name);
    assert_eq!(entries[2].path, "step:approve", "{}", h.name);
}

pub async fn an_answer_jti_is_used_once_per_run(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    let lease = h
        .one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    h.one
        .suspend(&lease, &question("step:approve"))
        .await
        .unwrap();
    let reply = Answer {
        jti: Some("answer-1".to_string()),
        ..answer("step:approve", Some("fresh"))
    };
    assert_eq!(
        h.one.answer("r", &reply).await.unwrap(),
        AnswerOutcome::Queued,
        "{}",
        h.name
    );
    assert_eq!(
        h.two.get_run("r").await.unwrap().unwrap().answer_jtis,
        ["answer-1"],
        "{}",
        h.name
    );
    let claim = h.two.claim_queued("two", 5, &[]).await.unwrap().remove(0);
    h.two
        .suspend(&claim.lease, &question("step:again"))
        .await
        .unwrap();
    let replay = Answer {
        path: "step:again".to_string(),
        ..reply.clone()
    };
    assert_eq!(
        h.two.answer("r", &replay).await.unwrap(),
        AnswerOutcome::JtiUsed,
        "{}",
        h.name
    );
    let fresh = Answer {
        jti: Some("answer-2".to_string()),
        ..replay
    };
    assert_eq!(
        h.one.answer("r", &fresh).await.unwrap(),
        AnswerOutcome::Queued,
        "{}",
        h.name
    );
}

pub async fn a_cancel_ends_a_suspended_run_and_a_late_answer_finds_nothing_to_answer(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    let lease = h
        .one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    h.one
        .suspend(&lease, &question("step:approve"))
        .await
        .unwrap();
    assert_eq!(
        h.two.request_cancel("r", "ada").await.unwrap(),
        CancelOutcome::Ended,
        "{}",
        h.name
    );
    let run = h.one.get_run("r").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled, "{}", h.name);
    assert_eq!(run.asking, None, "{}", h.name);
    assert_eq!(run.token, None, "{}", h.name);
    assert_eq!(
        h.one
            .answer("r", &answer("step:approve", None))
            .await
            .unwrap(),
        AnswerOutcome::NotAsking,
        "{}",
        h.name
    );
}

pub async fn a_requeued_run_is_claimed_once_and_its_old_lease_is_fenced(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    let old = h
        .one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    h.one.requeue(&old, "the process shut down").await.unwrap();
    let run = h.one.get_run("r").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Queued, "{}", h.name);
    assert_eq!(run.lost, 0, "{}", h.name);
    let meta = h.one.get_session(&session).await.unwrap().unwrap();
    assert_eq!(meta.active_run.as_deref(), Some("r"), "{}", h.name);
    assert_eq!(meta.lease_holder, None, "{}", h.name);
    assert!(matches!(
        h.one.renew(&old).await,
        Err(FenceError::LeaseLost)
    ));
    let (a, b) = tokio::join!(
        h.one.claim_queued("one", 5, &[]),
        h.two.claim_queued("two", 5, &[])
    );
    let mut claimed: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(claimed.len(), 1, "{}", h.name);
    let claim = claimed.remove(0);
    assert_eq!(claim.run.status, RunStatus::Running, "{}", h.name);
    assert_eq!(
        claim.run.token.as_ref().map(SealedToken::expose),
        Some("run-token"),
        "{}",
        h.name
    );
    assert!(claim.lease.generation > old.generation, "{}", h.name);
    let mut lease = claim.lease;
    let message = said(&mut lease, "carry on");
    h.one.append(&lease, &[message]).await.unwrap();
    assert!(matches!(
        h.one.append(&old, &[]).await,
        Ok(()) | Err(FenceError::LeaseLost)
    ));
    assert!(h.two.claim_queued("two", 5, &[]).await.unwrap().is_empty());
    h.one
        .end_run(&lease, RunEnded::completed(None))
        .await
        .unwrap();
    let entries = h.one.load_entries(&session, None).await.unwrap();
    assert_eq!(
        kinds(&entries),
        [
            "run_started",
            "run_requeued",
            "run_resumed",
            "message",
            "run_ended"
        ],
        "{}",
        h.name
    );
    let run = h.one.get_run("r").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Completed, "{}", h.name);
    assert!(run.token.is_none(), "{}", h.name);
}

pub async fn the_reaper_requeues_a_resumable_plan_run_until_it_has_lost_too_often(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    h.one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    for lost in 1..=MAX_LOST {
        h.time.past_expiry();
        let reaped = h.two.reap_expired(10).await.unwrap();
        assert_eq!(reaped.len(), 1, "{}", h.name);
        assert_eq!(reaped[0].status, RunStatus::Queued, "{}", h.name);
        assert_eq!(
            h.one.get_run("r").await.unwrap().unwrap().lost,
            lost,
            "{}",
            h.name
        );
        let claimed = h.two.claim_queued("two", 5, &[]).await.unwrap();
        assert_eq!(claimed.len(), 1, "{}", h.name);
    }
    h.time.past_expiry();
    let reaped = h.two.reap_expired(10).await.unwrap();
    assert_eq!(reaped[0].status, RunStatus::Failed, "{}", h.name);
    let entries = h.one.load_entries(&session, None).await.unwrap();
    assert_eq!(
        ended(&entries).unwrap().error.as_deref(),
        Some(lost_too_often().as_str()),
        "{}",
        h.name
    );
    let meta = h.one.get_session(&session).await.unwrap().unwrap();
    assert_eq!(meta.active_run, None, "{}", h.name);
    assert!(h.two.claim_queued("two", 5, &[]).await.unwrap().is_empty());
}

pub async fn claims_skip_full_tenants_and_a_cancel_ends_a_queued_run(h: &Handles) {
    let session = plan(h.one.as_ref()).await;
    let lease = h
        .one
        .start_run(resumable("r", &session, "one"))
        .await
        .unwrap();
    h.one
        .requeue(&lease, "the process shut down")
        .await
        .unwrap();
    assert!(h
        .two
        .claim_queued("two", 5, &["local".to_string()])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        h.two.request_cancel("r", "ada").await.unwrap(),
        CancelOutcome::Ended,
        "{}",
        h.name
    );
    let run = h.one.get_run("r").await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled, "{}", h.name);
    assert!(h.two.claim_queued("two", 5, &[]).await.unwrap().is_empty());
    let meta = h.one.get_session(&session).await.unwrap().unwrap();
    assert_eq!(meta.active_run, None, "{}", h.name);
}

pub async fn spans_and_attachments_live_on_the_session(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let span: Span = serde_json::from_value(json!({
        "trace_id": "t", "span_id": "s1", "kind": "turn", "name": "chat",
        "start_time_unix_nano": 1
    }))
    .unwrap();
    h.one
        .append_spans(&id, std::slice::from_ref(&span))
        .await
        .unwrap();
    assert_eq!(h.two.load_spans(&id).await.unwrap().len(), 1, "{}", h.name);
    let attachment = dive_core::store::Attachment::new("network").with("state", "open");
    h.one
        .set_attachments(&id, std::slice::from_ref(&attachment))
        .await
        .unwrap();
    assert_eq!(
        h.two.get_session(&id).await.unwrap().unwrap().attachments,
        [attachment]
    );
    assert!(h.one.set_attachments("missing", &[]).await.is_err());
}

pub async fn tool_shapes_upsert_and_count(h: &Handles) {
    let first = json!({"values": [{"id": "x"}]});
    for _ in 0..2 {
        h.one
            .record_tool_shape("linear__search", &json!({"type": "object"}), &first)
            .await
            .unwrap();
    }
    let shapes = h.two.tool_shapes().await.unwrap();
    assert_eq!(shapes.len(), 1, "{}", h.name);
    assert_eq!(shapes[0].tool, "linear__search", "{}", h.name);
    assert_eq!(shapes[0].seen_count, 2, "{}", h.name);
    assert_eq!(shapes[0].example, first, "{}", h.name);
    h.one
        .record_tool_shape("weird/tool:name", &json!({}), &json!({}))
        .await
        .unwrap();
    assert!(h
        .two
        .tool_shapes()
        .await
        .unwrap()
        .iter()
        .any(|shape| shape.tool == "weird/tool:name"));
}

pub async fn entries_keep_every_kind_their_stamps_and_their_envelope(h: &Handles) {
    let id = chat(h.one.as_ref()).await;
    let mut lease = h.one.start_run(start("run-a", &id, "one")).await.unwrap();
    let usage = dive_core::store::EntryUsage {
        model: "claude-sonnet-4-5".into(),
        input_tokens: 1200,
        output_tokens: 48,
        output_image_tokens: 0,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 3100,
    };
    let reply = NewEntry::message(
        "orchestrator",
        ChatMessage::Assistant {
            content: Some("ok".into()),
            thinking: Vec::new(),
            tool_calls: Vec::new(),
        },
    )
    .stamped(dive_core::store::Stamp {
        ms: Some(1840),
        usage: Some(usage.clone()),
        span: Some("00f067aa0ba902b7".into()),
    });
    let handoff = NewEntry::new(
        "orchestrator",
        EntryBody::Handoff {
            from: "orchestrator".into(),
            to: "plan_author".into(),
            message: "the user wants a plan".into(),
            via: Some("transfer_to_plan_author".into()),
        },
    );
    let started = NewEntry::new(
        "plan_author",
        EntryBody::AgentStarted {
            agent: "plan_verifier".into(),
            caller: "plan_author".into(),
            input: json!({"goal": "g"}),
        },
    );
    let mut entries = Vec::new();
    for entry in [reply, handoff, started] {
        entries.push(entry.into_entry(lease.next_seq, &lease.run, 7));
        lease.next_seq += 1;
    }
    let inside = NewEntry::message("plan_verifier", ChatMessage::user("g"))
        .at_path("agent:plan_verifier", Some(4))
        .into_entry(lease.next_seq, &lease.run, 7);
    entries.push(inside);
    h.one.append(&lease, &entries).await.unwrap();
    let loaded = h.two.load_entries(&id, None).await.unwrap();
    assert_eq!(loaded.len(), 5, "{}", h.name);
    assert_eq!(loaded[1].ms, Some(1840), "{}", h.name);
    assert_eq!(loaded[1].usage.as_ref(), Some(&usage), "{}", h.name);
    assert_eq!(loaded[1].span_id.as_deref(), Some("00f067aa0ba902b7"));
    assert!(matches!(loaded[2].body, EntryBody::Handoff { .. }));
    assert!(matches!(loaded[3].body, EntryBody::AgentStarted { .. }));
    assert_eq!(loaded[4].path, "agent:plan_verifier", "{}", h.name);
    assert_eq!(loaded[4].parent, Some(4), "{}", h.name);
    assert!(loaded.iter().all(|entry| entry.run_id == "run-a"));
}

pub async fn a_nul_character_in_stored_values_does_not_fail_writes(h: &Handles) {
    let expected = |text: &str| {
        if h.name == "postgres" {
            text.replace('\0', "\u{FFFD}")
        } else {
            text.to_string()
        }
    };

    let created = h
        .one
        .create_session(NewSession::plan("title\0nul", "digest", &ada()))
        .await
        .unwrap();
    let id = created.id;
    let attachment = dive_core::store::Attachment::new("network").with("key\0a", "val\0b");
    h.one
        .set_attachments(&id, std::slice::from_ref(&attachment))
        .await
        .unwrap();
    let meta = h.two.get_session(&id).await.unwrap().unwrap();
    assert_eq!(meta.title, expected("title\0nul"), "{}", h.name);
    assert_eq!(
        meta.attachments[0].field(&expected("key\0a")),
        Some(expected("val\0b").as_str()),
        "{}",
        h.name
    );

    let mut run_start = resumable("run-nul", &id, "one");
    run_start.started.input = json!({"cmd": "printf 'a\\0b'", "k\0in": "v\0in"});
    let mut lease = h.one.start_run(run_start).await.unwrap();

    let tool_output = NewEntry::message(
        "user",
        ChatMessage::ToolResult {
            tool_call_id: "call-1".into(),
            content: json!({
                "stdout": "before\0after",
                "bad\0key": ["one\0two", "\\u0000"],
            }),
            is_error: false,
        },
    )
    .into_entry(lease.next_seq, &lease.run, 1);
    lease.next_seq += 1;
    let user_msg = said(&mut lease, "hello\0world");
    h.one
        .append(&lease, &[tool_output, user_msg])
        .await
        .unwrap();

    let ask = Question {
        path: "step:approve".to_string(),
        prompt: "ship\0it?".to_string(),
        schema: json!({"type": "object", "title": "ask\0schema"}),
        default: Some(json!({"note": "def\0ault"})),
    };
    h.one.suspend(&lease, &ask).await.unwrap();
    let run = h.two.get_run("run-nul").await.unwrap().unwrap();
    let asking = run.asking.unwrap();
    assert_eq!(asking.prompt, expected("ship\0it?"), "{}", h.name);
    assert_eq!(
        asking.schema,
        json!({"type": "object", "title": expected("ask\0schema")}),
        "{}",
        h.name
    );
    assert_eq!(
        asking.default,
        Some(json!({"note": expected("def\0ault")})),
        "{}",
        h.name
    );

    let reply = Answer {
        value: json!({"reply": "yes\0please"}),
        ..answer("step:approve", Some("fresh"))
    };
    assert_eq!(
        h.one.answer("run-nul", &reply).await.unwrap(),
        AnswerOutcome::Queued,
        "{}",
        h.name
    );
    let claim = h.two.claim_queued("two", 5, &[]).await.unwrap().remove(0);
    h.two
        .end_run(
            &claim.lease,
            RunEnded::completed(Some(json!({"out": "done\0ok"}))),
        )
        .await
        .unwrap();

    let loaded = h.two.load_entries(&id, None).await.unwrap();
    match &loaded[1].body {
        EntryBody::Message {
            message: ChatMessage::ToolResult { content, .. },
        } => {
            assert_eq!(
                content,
                &json!({
                    "stdout": expected("before\0after"),
                    expected("bad\0key"): [expected("one\0two"), "\\u0000"],
                }),
                "{}",
                h.name
            );
        }
        other => panic!("{}: unexpected entry body {other:?}", h.name),
    }
    match &loaded[2].body {
        EntryBody::Message {
            message: ChatMessage::User { content, .. },
        } => assert_eq!(content, &expected("hello\0world"), "{}", h.name),
        other => panic!("{}: unexpected entry body {other:?}", h.name),
    }

    let span: Span = serde_json::from_value(json!({
        "trace_id": "t",
        "span_id": "s-nul",
        "kind": "tool",
        "name": "exec\0tool",
        "start_time_unix_nano": 1,
        "attributes": {"attr\0k": "attr\0v"},
        "output": {"stdout": "span\0out"}
    }))
    .unwrap();
    h.one
        .append_spans(&id, std::slice::from_ref(&span))
        .await
        .unwrap();
    let spans = h.two.load_spans(&id).await.unwrap();
    assert_eq!(spans.len(), 1, "{}", h.name);
    assert_eq!(spans[0].name, expected("exec\0tool"), "{}", h.name);
    assert_eq!(
        spans[0].attribute(&expected("attr\0k")),
        Some(&json!(expected("attr\0v"))),
        "{}",
        h.name
    );
    assert_eq!(
        spans[0].output,
        Some(json!({"stdout": expected("span\0out")})),
        "{}",
        h.name
    );

    h.one
        .record_tool_shape(
            "exec__run",
            &json!({"type": "object", "title": "shape\0schema"}),
            &json!({"stdout": "shape\0example", "ex\0k": "ex\0v"}),
        )
        .await
        .unwrap();
    let shapes = h.two.tool_shapes().await.unwrap();
    let shape = shapes
        .iter()
        .find(|shape| shape.tool == "exec__run")
        .unwrap();
    assert_eq!(
        shape.schema,
        json!({"type": "object", "title": expected("shape\0schema")}),
        "{}",
        h.name
    );
    assert_eq!(
        shape.example,
        json!({
            "stdout": expected("shape\0example"),
            expected("ex\0k"): expected("ex\0v"),
        }),
        "{}",
        h.name
    );
}
