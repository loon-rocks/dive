#[path = "common/pg.rs"]
mod pg;

use dive_core::run::Identity;
use dive_core::store::{
    Answer, AnswerOutcome, EntryBody, NewSession, Page, Question, RunEnded, RunStarted, RunStatus,
    SessionFilter, SessionKind, StartError, StartRun, Store,
};
use dive_store::{PgSettings, PgStore, POSTGRES_SCHEMA, POSTGRES_SCHEMA_FLOOR};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

fn ada() -> Identity {
    Identity {
        user: "ada".into(),
        tenant: "local".into(),
        deployment: "serve".into(),
        environment: "production".into(),
    }
}

fn start(run: &str, session: &str, holder: &str, kind: SessionKind) -> StartRun {
    StartRun {
        run_id: run.to_string(),
        session: session.to_string(),
        kind,
        holder: holder.to_string(),
        token_expires_at: None,
        resumable: false,
        token: None,
        started: RunStarted {
            input: json!({}),
            identity: ada(),
            trace_id: None,
            plan: None,
            synthetic: false,
            catalog: None,
        },
    }
}

async fn migrated() -> Option<(PgSettings, Arc<PgStore>)> {
    let settings = pg::fresh_schema().await?;
    let store = PgStore::open(&settings).unwrap();
    store.migrate().await.unwrap();
    Some((settings, Arc::new(store)))
}

async fn session(store: &PgStore) -> String {
    store
        .create_session(NewSession::chat("t", "chat", &ada()))
        .await
        .unwrap()
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_concurrent_starts_on_one_session_give_one_lease() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let stores: Vec<Arc<PgStore>> = (0..4)
        .map(|_| Arc::new(PgStore::open(&settings).unwrap()))
        .collect();
    let id = session(&stores[0]).await;
    let starts = (0..20).map(|n| {
        let store = stores[n % stores.len()].clone();
        let id = id.clone();
        tokio::spawn(async move {
            store
                .start_run(start(
                    &format!("run-{n}"),
                    &id,
                    &format!("pod-{n}"),
                    SessionKind::Chat,
                ))
                .await
        })
    });
    let results = futures::future::join_all(starts).await;
    let leases = results
        .iter()
        .filter(|r| r.as_ref().unwrap().is_ok())
        .count();
    let busy = results
        .iter()
        .filter(|r| matches!(r.as_ref().unwrap(), Err(StartError::Busy { .. })))
        .count();
    assert_eq!((leases, busy), (1, 19));
    let entries = stores[0].load_entries(&id, None).await.unwrap();
    assert_eq!(entries.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn writers_racing_a_reused_run_id_make_one_run() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let mut sessions = Vec::new();
    for _ in 0..4 {
        sessions.push(session(&store).await);
    }
    let starts = sessions.iter().enumerate().map(|(n, id)| {
        let store = Arc::new(PgStore::open(&settings).unwrap());
        let id = id.clone();
        tokio::spawn(async move {
            store
                .start_run(start(
                    "run-shared",
                    &id,
                    &format!("pod-{n}"),
                    SessionKind::Chat,
                ))
                .await
        })
    });
    let results = futures::future::join_all(starts).await;
    let won: Vec<_> = results
        .iter()
        .filter_map(|r| r.as_ref().unwrap().as_ref().ok())
        .collect();
    assert_eq!(won.len(), 1);
    for result in &results {
        if let Err(StartError::Duplicate { run, session }) = result.as_ref().unwrap() {
            assert_eq!(run, "run-shared");
            assert_eq!(session, &won[0].session);
        }
    }
    let run = store.get_run("run-shared").await.unwrap().unwrap();
    assert_eq!(run.session, won[0].session);
    for id in sessions.iter().filter(|id| **id != won[0].session) {
        let meta = store.get_session(id).await.unwrap().unwrap();
        assert_eq!(meta.active_run, None);
        assert!(store.load_entries(id, None).await.unwrap().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_expires_by_the_database_clock_and_two_reapers_take_it_once() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let long_ago = PgStore::open(&settings)
        .unwrap()
        .with_clock(Arc::new(|| 1_000_000));
    let id = session(&long_ago).await;
    long_ago
        .start_run(start("run-old", &id, "gone", SessionKind::Plan))
        .await
        .unwrap();
    let one = Arc::new(PgStore::open(&settings).unwrap());
    let two = Arc::new(PgStore::open(&settings).unwrap());
    let (a, b) = tokio::join!(one.reap_expired(10), two.reap_expired(10));
    let reaped: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].status, RunStatus::Interrupted);
    let entries = one.load_entries(&id, None).await.unwrap();
    let ends = entries
        .iter()
        .filter(|entry| matches!(entry.body, EntryBody::RunEnded(_)))
        .count();
    assert_eq!(ends, 1);
    assert!(one.reap_expired(10).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_lease_is_not_reaped_by_the_database_clock() {
    let Some((_, store)) = migrated().await else {
        return;
    };
    let id = session(&store).await;
    store
        .start_run(start("run-live", &id, "pod", SessionKind::Chat))
        .await
        .unwrap();
    assert!(store.reap_expired(10).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_processes_migrating_at_once_apply_each_migration_once() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let one = PgStore::open(&settings).unwrap();
    let two = PgStore::open(&settings).unwrap();
    let (a, b) = tokio::join!(one.migrate(), two.migrate());
    a.unwrap();
    b.unwrap();
    session(&one).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unmigrated_database_is_refused_naming_the_command() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let store = PgStore::open(&settings).unwrap();
    let err = store.check().await.unwrap_err().to_string();
    assert!(err.contains("no Dive schema"), "{err}");
    assert!(err.contains("dive store migrate"), "{err}");
}

async fn admin(settings: &PgSettings) -> sqlx::PgPool {
    sqlx::PgPool::connect_with(
        settings
            .url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .unwrap()
            .options([("search_path", settings.schema.as_deref().unwrap())]),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_at_the_floor_is_accepted() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let admin = admin(&settings).await;
    sqlx::query("delete from _sqlx_migrations where version > $1")
        .bind(POSTGRES_SCHEMA_FLOOR)
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let store = PgStore::open(&settings).unwrap();
    assert_eq!(store.check().await.unwrap(), POSTGRES_SCHEMA_FLOOR);
    session(&store).await;
}

async fn apply_future_schema(settings: &PgSettings) {
    let admin = admin(settings).await;
    for statement in [
        "alter table sessions add column added_later text",
        "alter table runs add column added_later bigint not null default 0",
        "create table added_later (id text primary key)",
        "insert into _sqlx_migrations (version, description, success, checksum, execution_time) values (99, 'future', true, '\\x00', 0)",
    ] {
        sqlx::query(statement).execute(&admin).await.unwrap();
    }
    admin.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_a_newer_dive_migrated_opens_runs_and_migrates_unchanged() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    apply_future_schema(&settings).await;
    let store = PgStore::open(&settings).unwrap();
    let id = session(&store).await;
    let lease = store
        .start_run(start("r1", &id, "older", SessionKind::Chat))
        .await
        .unwrap();
    store
        .end_run(&lease, dive_core::store::RunEnded::completed(None))
        .await
        .unwrap();
    assert_eq!(
        store.get_run("r1").await.unwrap().unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(store.migrate().await.unwrap(), 99);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_below_the_floor_is_refused_naming_the_versions() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let admin = admin(&settings).await;
    sqlx::query("delete from _sqlx_migrations where version >= $1")
        .bind(POSTGRES_SCHEMA_FLOOR)
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let store = PgStore::open(&settings).unwrap();
    let err = store
        .create_session(NewSession::chat("t", "chat", &ada()))
        .await
        .unwrap_err()
        .to_string();
    let below = POSTGRES_SCHEMA_FLOOR - 1;
    assert!(err.contains(&format!("schema {below} ")), "{err}");
    assert!(
        err.contains(&format!("needs {POSTGRES_SCHEMA_FLOOR} or later")),
        "{err}"
    );
    assert!(err.contains("dive store migrate"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_schema_reads_none_before_migrating_and_the_current_version_after() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let store = PgStore::open(&settings).unwrap();
    assert_eq!(store.schema().await.unwrap(), None);
    store.migrate().await.unwrap();
    assert_eq!(store.schema().await.unwrap(), Some(POSTGRES_SCHEMA));
}

async fn list_count(store: &PgStore) -> usize {
    store
        .list_sessions(&SessionFilter::default(), Page::ALL)
        .await
        .unwrap()
        .sessions
        .len()
}

async fn list_err(store: &PgStore) -> String {
    store
        .list_sessions(&SessionFilter::default(), Page::ALL)
        .await
        .unwrap_err()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_schema_check_recovers_after_migration() {
    // External handle migrates after original handle sees "no Dive schema".
    let Some(external_settings) = pg::fresh_schema().await else {
        return;
    };
    let original = PgStore::open(&external_settings).unwrap();
    let err = list_err(&original).await;
    assert!(err.contains("no Dive schema"), "{err}");

    PgStore::open(&external_settings)
        .unwrap()
        .migrate()
        .await
        .unwrap();

    assert_eq!(list_count(&original).await, 0);
    let id = session(&original).await;
    assert_eq!(list_count(&original).await, 1);
    assert!(original.get_session(&id).await.unwrap().is_some());

    // Same handle migrates after seeing "no Dive schema".
    let same_settings = pg::fresh_schema().await.unwrap();
    let same = PgStore::open(&same_settings).unwrap();
    let err = list_err(&same).await;
    assert!(err.contains("no Dive schema"), "{err}");

    same.migrate().await.unwrap();

    assert_eq!(list_count(&same).await, 0);
    let id = session(&same).await;
    assert_eq!(list_count(&same).await, 1);
    assert!(same.get_session(&id).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_below_floor_schema_check_recovers_after_migration() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let pool = admin(&settings).await;
    // Mark migrations at/above the floor unapplied without touching DDL so the test stays
    // independent of whichever migration sits at POSTGRES_SCHEMA_FLOOR.
    sqlx::query("update _sqlx_migrations set success = false where version >= $1")
        .bind(POSTGRES_SCHEMA_FLOOR)
        .execute(&pool)
        .await
        .unwrap();

    let below = POSTGRES_SCHEMA_FLOOR - 1;
    let supported_handle = PgStore::open(&settings).unwrap();
    let future_handle = PgStore::open(&settings).unwrap();
    for handle in [&supported_handle, &future_handle] {
        let err = list_err(handle).await;
        assert!(err.contains(&format!("schema {below} ")), "{err}");
        assert!(
            err.contains(&format!("needs {POSTGRES_SCHEMA_FLOOR} or later")),
            "{err}"
        );
    }

    // Bring the database back to supported schema (>= POSTGRES_SCHEMA_FLOOR): first handle recovers.
    sqlx::query("update _sqlx_migrations set success = true where version >= $1")
        .bind(POSTGRES_SCHEMA_FLOOR)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    PgStore::open(&settings).unwrap().migrate().await.unwrap();

    assert_eq!(list_count(&supported_handle).await, 0);
    let first_id = session(&supported_handle).await;
    assert!(supported_handle
        .get_session(&first_id)
        .await
        .unwrap()
        .is_some());

    // Advance to future schema 99 (reusing #324's future-schema setup):
    // both the already-recovered handle and the handle that only saw below-floor succeed.
    apply_future_schema(&settings).await;

    let second_id = session(&supported_handle).await;
    assert_eq!(list_count(&supported_handle).await, 2);
    assert!(supported_handle
        .get_session(&second_id)
        .await
        .unwrap()
        .is_some());

    assert_eq!(list_count(&future_handle).await, 2);
    let third_id = session(&future_handle).await;
    assert_eq!(list_count(&future_handle).await, 3);
    assert!(future_handle
        .get_session(&third_id)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unmigrated_schema_check_recovers_after_external_migration_to_future_schema() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let original = PgStore::open(&settings).unwrap();
    let err = list_err(&original).await;
    assert!(err.contains("no Dive schema"), "{err}");

    let external = PgStore::open(&settings).unwrap();
    external.migrate().await.unwrap();
    apply_future_schema(&settings).await;
    assert_eq!(external.schema().await.unwrap(), Some(99));

    assert_eq!(list_count(&original).await, 0);
    let id = session(&original).await;
    let lease = original
        .start_run(start("r-future", &id, "older", SessionKind::Chat))
        .await
        .unwrap();
    original
        .end_run(&lease, RunEnded::completed(None))
        .await
        .unwrap();
    assert_eq!(
        original.get_run("r-future").await.unwrap().unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(list_count(&original).await, 1);
}

struct TcpProxy {
    addr: SocketAddr,
    online: Arc<AtomicBool>,
    cutoff: Arc<Notify>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl TcpProxy {
    async fn start_offline(upstream: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let online = Arc::new(AtomicBool::new(false));
        let cutoff = Arc::new(Notify::new());
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let accept_online = online.clone();
        let accept_cutoff = cutoff.clone();
        let accept_conns = conns.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    break;
                };
                let mut guard = accept_conns.lock().unwrap();
                if !accept_online.load(Ordering::SeqCst) {
                    drop(guard);
                    drop(inbound);
                    continue;
                }
                let upstream = upstream.clone();
                let online = accept_online.clone();
                let cutoff = accept_cutoff.clone();
                let handle = tokio::spawn(async move {
                    let notified = cutoff.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if !online.load(Ordering::SeqCst) {
                        return;
                    }
                    let connected = tokio::select! {
                        _ = &mut notified => return,
                        connected = TcpStream::connect(&upstream) => connected,
                    };
                    let Ok(mut outbound) = connected else {
                        return;
                    };
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                    }
                });
                guard.push(handle);
            }
        });

        Self {
            addr,
            online,
            cutoff,
            conns,
            accept,
        }
    }

    fn set_online(&self) {
        self.online.store(true, Ordering::SeqCst);
    }

    async fn set_offline(&self) {
        let handles = {
            let mut guard = self.conns.lock().unwrap();
            self.online.store(false, Ordering::SeqCst);
            self.cutoff.notify_waiters();
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

impl Drop for TcpProxy {
    fn drop(&mut self) {
        self.online.store(false, Ordering::SeqCst);
        self.cutoff.notify_waiters();
        self.accept.abort();
        if let Ok(mut guard) = self.conns.lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_schema_check_on_connection_error_recovers_when_postgres_becomes_reachable() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let mut url = reqwest::Url::parse(&settings.url).unwrap();
    let upstream = format!(
        "{}:{}",
        url.host_str().unwrap_or("127.0.0.1"),
        url.port().unwrap_or(5432)
    );
    let proxy = TcpProxy::start_offline(upstream).await;
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(proxy.addr.port())).unwrap();
    let proxied = PgSettings {
        url: url.to_string(),
        ..settings
    };

    let store = PgStore::open(&proxied).unwrap();

    // Offline before first schema check: fails with "postgres:" and does not stick.
    for _ in 0..2 {
        let err = list_err(&store).await;
        assert!(err.contains("postgres:"), "{err}");
    }

    // Online: original handle completes schema check and read/write.
    proxy.set_online();
    assert_eq!(list_count(&store).await, 0);
    let first_id = session(&store).await;
    assert!(store.get_session(&first_id).await.unwrap().is_some());

    // Repeated post-success offline/online toggles fail and recover via PgPool.
    for expected in [1usize, 2usize] {
        proxy.set_offline().await;
        let read_err = list_err(&store).await;
        assert!(read_err.contains("postgres:"), "{read_err}");
        let write_err = store
            .create_session(NewSession::chat("t", "chat", &ada()))
            .await
            .unwrap_err()
            .to_string();
        assert!(write_err.contains("postgres:"), "{write_err}");

        proxy.set_online();
        assert_eq!(list_count(&store).await, expected);
        let id = session(&store).await;
        assert!(store.get_session(&id).await.unwrap().is_some());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_grants_names_each_privilege_the_role_lacks() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    assert!(store.missing_grants().await.unwrap().grants.is_empty());
    let schema = settings.schema.clone().unwrap();
    let role = format!("r_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&settings.url).await.unwrap();
    for statement in [
        format!("create role {role} nologin"),
        format!("grant {role} to current_user"),
        format!("grant usage on schema {schema} to {role}"),
        format!("grant all on all tables in schema {schema} to {role}"),
        format!("grant all on all sequences in schema {schema} to {role}"),
        format!("revoke insert on {schema}.entries from {role}"),
        format!("revoke delete on {schema}.sessions from {role}"),
        format!("revoke usage on sequence {schema}.spans_ord_seq from {role}"),
    ] {
        sqlx::query(&statement).execute(&admin).await.unwrap();
    }
    let separator = if settings.url.contains('?') { '&' } else { '?' };
    let restricted = PgStore::open(&PgSettings {
        url: format!("{}{separator}options=-c%20role%3D{role}", settings.url),
        ..settings.clone()
    })
    .unwrap();
    let missing = restricted.missing_grants().await.unwrap();
    drop(restricted);
    for statement in [format!("drop owned by {role}"), format!("drop role {role}")] {
        let _ = sqlx::query(&statement).execute(&admin).await;
    }
    admin.close().await;
    assert_eq!(missing.role, role);
    assert_eq!(
        missing.grants,
        vec![
            ("sessions", "DELETE"),
            ("entries", "INSERT"),
            ("spans_ord_seq", "USAGE"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_role_with_the_documented_grants_runs_a_session_and_its_delete_takes_the_runs_and_entries(
) {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let schema = settings.schema.clone().unwrap();
    let role = format!("r_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::PgPool::connect(&settings.url).await.unwrap();
    let mut setup = vec![
        format!("create role {role} nologin"),
        format!("grant {role} to current_user"),
        format!("grant usage on schema {schema} to {role}"),
        format!("grant select on {schema}._sqlx_migrations to {role}"),
    ];
    for (table, privileges) in dive_store::SESSION_GRANTS {
        setup.push(format!(
            "grant {} on {schema}.{table} to {role}",
            privileges.join(", ")
        ));
    }
    for statement in setup {
        sqlx::query(&statement).execute(&admin).await.unwrap();
    }
    let separator = if settings.url.contains('?') { '&' } else { '?' };
    let restricted = PgStore::open(&PgSettings {
        url: format!("{}{separator}options=-c%20role%3D{role}", settings.url),
        ..settings.clone()
    })
    .unwrap();
    let outcome = async {
        assert_eq!(
            restricted.missing_grants().await?.grants,
            vec![("spans_ord_seq", "USAGE")]
        );
        let id = session(&restricted).await;
        let span: dive_core::store::Span = serde_json::from_value(json!({
            "trace_id": "t",
            "span_id": "s1",
            "kind": "turn",
            "name": "chat",
            "start_time_unix_nano": 1
        }))
        .unwrap();
        let err = restricted
            .append_spans(&id, std::slice::from_ref(&span))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("spans_ord_seq"), "{err}");

        for (sequence, privileges) in dive_store::SESSION_SEQUENCE_GRANTS {
            sqlx::query(&format!(
                "grant {} on sequence {schema}.{sequence} to {role}",
                privileges.join(", ")
            ))
            .execute(&admin)
            .await
            .unwrap();
        }
        assert!(restricted.missing_grants().await?.grants.is_empty());

        let mut lease = restricted
            .start_run(start("r1", &id, "laptop", SessionKind::Chat))
            .await
            .unwrap();
        let entry = dive_core::store::NewEntry::message(
            "user",
            dive_llm::types::ChatMessage::user("hello"),
        )
        .into_entry(lease.next_seq, &lease.run, 0);
        lease.next_seq += 1;
        restricted.append(&lease, &[entry]).await.unwrap();
        restricted
            .append_spans(&id, std::slice::from_ref(&span))
            .await?;
        assert_eq!(restricted.load_spans(&id).await?.len(), 1);
        restricted.renew(&lease).await.unwrap();
        restricted
            .end_run(&lease, dive_core::store::RunEnded::completed(None))
            .await
            .unwrap();
        assert!(restricted.delete_session(&id).await?);
        Ok::<String, dive_core::StoreError>(id)
    }
    .await;
    drop(restricted);
    let id = outcome.unwrap();
    let mut left = Vec::new();
    for table in ["sessions", "runs", "entries", "spans"] {
        let column = if table == "sessions" {
            "id"
        } else {
            "session_id"
        };
        let count: i64 = sqlx::query_scalar(&format!(
            "select count(*) from {schema}.{table} where {column} = $1"
        ))
        .bind(&id)
        .fetch_one(&admin)
        .await
        .unwrap();
        left.push((table, count));
    }
    for statement in [format!("drop owned by {role}"), format!("drop role {role}")] {
        let _ = sqlx::query(&statement).execute(&admin).await;
    }
    admin.close().await;
    drop(store);
    assert_eq!(
        left,
        vec![("sessions", 0), ("runs", 0), ("entries", 0), ("spans", 0)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_replaces_nul_characters_across_text_and_jsonb_columns() {
    let Some((_, store)) = migrated().await else {
        return;
    };
    let created = store
        .create_session(
            NewSession::chat("title\0nul", "chat", &ada()).in_project(Some("/work/\0dir")),
        )
        .await
        .unwrap();
    let meta = store.get_session(&created.id).await.unwrap().unwrap();
    assert_eq!(meta.title, "title\u{FFFD}nul");
    assert_eq!(meta.project.as_deref(), Some("/work/\u{FFFD}dir"));

    let mut run_start = start("run-pg-nul", &created.id, "pod", SessionKind::Chat);
    run_start.started.trace_id = Some("trace\0id".into());
    run_start.started.input = json!({"k\0": "v\0", "literal": "\\u0000"});
    let lease = store.start_run(run_start).await.unwrap();
    let run = store.get_run("run-pg-nul").await.unwrap().unwrap();
    assert_eq!(run.trace_id.as_deref(), Some("trace\u{FFFD}id"));

    store
        .end_run(&lease, dive_core::store::RunEnded::failed("err\0msg"))
        .await
        .unwrap();
    let entries = store.load_entries(&created.id, None).await.unwrap();
    match &entries[0].body {
        EntryBody::RunStarted(started) => {
            assert_eq!(
                started.input,
                json!({"k\u{FFFD}": "v\u{FFFD}", "literal": "\\u0000"})
            );
        }
        other => panic!("unexpected entry body: {other:?}"),
    }
    match &entries[1].body {
        EntryBody::RunEnded(ended) => {
            assert_eq!(ended.error.as_deref(), Some("err\u{FFFD}msg"));
        }
        other => panic!("unexpected entry body: {other:?}"),
    }

    store
        .record_tool_shape(
            "tool\0name",
            &json!({"type": "object", "k\0s": "v\0s"}),
            &json!({"out": "a\0\0b"}),
        )
        .await
        .unwrap();
    let shapes = store.tool_shapes().await.unwrap();
    assert_eq!(shapes.len(), 1);
    assert_eq!(shapes[0].tool, "tool\u{FFFD}name");
    assert_eq!(
        shapes[0].schema,
        json!({"type": "object", "k\u{FFFD}s": "v\u{FFFD}s"})
    );
    assert_eq!(shapes[0].example, json!({"out": "a\u{FFFD}\u{FFFD}b"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nul_in_a_tenant_or_user_is_refused_instead_of_becoming_another_identity() {
    let Some((_, store)) = migrated().await else {
        return;
    };
    for identity in [
        Identity {
            tenant: "acme\0".into(),
            ..ada()
        },
        Identity {
            user: "ada\0".into(),
            ..ada()
        },
    ] {
        let created = store
            .create_session(NewSession::chat("t", "chat", &identity))
            .await;
        assert!(created.is_err(), "{identity:?}");
    }
    let replaced = SessionFilter {
        tenant: Some("acme\u{FFFD}".into()),
        ..SessionFilter::default()
    };
    let page = store.list_sessions(&replaced, Page::ALL).await.unwrap();
    assert!(page.sessions.is_empty());
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Lines {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_writer(self.clone())
                .with_ansi(false)
                .finish(),
        )
    }

    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

impl std::io::Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Lines {
    type Writer = Lines;

    fn make_writer(&'a self) -> Lines {
        self.clone()
    }
}

const UNREADABLE_SESSION: &str =
    "update sessions set meta = jsonb_set(meta, '{kind}', '\"future\"') where id = $1";
const UNREADABLE_RUN: &str =
    "update runs set meta = jsonb_set(meta, '{kind}', '\"future\"') where session_id = $1";

async fn corrupt(settings: &PgSettings, statement: &str, session: &str) {
    let pool = admin(settings).await;
    let done = sqlx::query(statement)
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(done.rows_affected(), 1);
}

async fn metas(settings: &PgSettings, session: &str) -> (serde_json::Value, serde_json::Value) {
    let pool = admin(settings).await;
    let metas = sqlx::query_as(
        "select s.meta, r.meta from sessions s join runs r on r.session_id = s.id where s.id = $1",
    )
    .bind(session)
    .fetch_one(&pool)
    .await
    .unwrap();
    pool.close().await;
    metas
}

async fn expired_runs(settings: &PgSettings, resumable: bool) -> Vec<String> {
    let mut sessions = Vec::new();
    for n in 0..4 {
        let store = PgStore::open(settings)
            .unwrap()
            .with_clock(Arc::new(move || 1_000_000 + n));
        let id = session(&store).await;
        store
            .start_run(StartRun {
                resumable,
                ..start(&format!("run-{n}"), &id, "gone", SessionKind::Plan)
            })
            .await
            .unwrap();
        sessions.push(id);
    }
    sessions
}

fn assert_skips_logged(logs: &str, sessions: &[String]) {
    let session_line = format!(
        "skipping a session row this Dive can't read session={}",
        sessions[0]
    );
    let run_line = format!(
        "skipping a run row this Dive can't read session={} run=run-1",
        sessions[1]
    );
    assert!(logs.contains(&session_line), "{logs}");
    assert!(logs.contains(&run_line), "{logs}");
    assert_eq!(logs.matches("skipping a").count(), 2, "{logs}");
}

#[tokio::test]
async fn reaping_skips_and_logs_unreadable_rows_even_when_they_fill_the_batch() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let sessions = expired_runs(&settings, false).await;
    corrupt(&settings, UNREADABLE_SESSION, &sessions[0]).await;
    corrupt(&settings, UNREADABLE_RUN, &sessions[1]).await;
    let before = (
        metas(&settings, &sessions[0]).await,
        metas(&settings, &sessions[1]).await,
    );

    let logs = Lines::default();
    let _guard = logs.capture();
    for run in ["run-2", "run-3"] {
        let reaped = store.reap_expired(1).await.unwrap();
        let runs: Vec<_> = reaped.iter().map(|done| done.run.as_str()).collect();
        assert_eq!(runs, [run]);
        assert_skips_logged(&logs.take(), &sessions);
    }
    assert!(store.reap_expired(10).await.unwrap().is_empty());
    assert_skips_logged(&logs.take(), &sessions);
    let after = (
        metas(&settings, &sessions[0]).await,
        metas(&settings, &sessions[1]).await,
    );
    assert_eq!(before, after);
}

#[tokio::test]
async fn claiming_skips_and_logs_unreadable_rows_even_when_they_fill_the_batch() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let sessions = expired_runs(&settings, true).await;
    let requeued = PgStore::open(&settings)
        .unwrap()
        .with_clock(Arc::new(|| 2_000_000))
        .reap_expired(10)
        .await
        .unwrap();
    assert_eq!(requeued.len(), 4);
    for (n, id) in sessions.iter().enumerate() {
        let pool = admin(&settings).await;
        sqlx::query("update sessions set updated_at = $2 where id = $1")
            .bind(id)
            .bind(n as i64)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
    corrupt(&settings, UNREADABLE_SESSION, &sessions[0]).await;
    corrupt(&settings, UNREADABLE_RUN, &sessions[1]).await;
    let before = (
        metas(&settings, &sessions[0]).await,
        metas(&settings, &sessions[1]).await,
    );

    let logs = Lines::default();
    let _guard = logs.capture();
    for run in ["run-2", "run-3"] {
        let claimed = store.claim_queued("pod", 1, &[]).await.unwrap();
        let runs: Vec<_> = claimed.iter().map(|claim| claim.run.id.as_str()).collect();
        assert_eq!(runs, [run]);
        assert_skips_logged(&logs.take(), &sessions);
    }
    assert!(store.claim_queued("pod", 10, &[]).await.unwrap().is_empty());
    assert_skips_logged(&logs.take(), &sessions);
    let after = (
        metas(&settings, &sessions[0]).await,
        metas(&settings, &sessions[1]).await,
    );
    assert_eq!(before, after);
}

async fn raw_pool(settings: &PgSettings) -> sqlx::PgPool {
    sqlx::PgPool::connect_with(
        settings
            .url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .unwrap()
            .options([("search_path", settings.schema.as_deref().unwrap())]),
    )
    .await
    .unwrap()
}

async fn add_unknown_fields(raw: &sqlx::PgPool, session: &str, run: &str) {
    for (table, id) in [("sessions", session), ("runs", run)] {
        sqlx::query(&format!(
            "update {table} set meta = meta || $2 where id = $1"
        ))
        .bind(id)
        .bind(unknown_fields())
        .execute(raw)
        .await
        .unwrap();
    }
}

fn unknown_fields() -> serde_json::Value {
    json!({"from_newer_dive": {"nested": [1, "two"]}, "newer_null": null})
}

async fn meta_of(raw: &sqlx::PgPool, table: &str, id: &str) -> serde_json::Value {
    sqlx::query_scalar(&format!("select meta from {table} where id = $1"))
        .bind(id)
        .fetch_one(raw)
        .await
        .unwrap()
}

async fn assert_unknown_fields_kept(raw: &sqlx::PgPool, session: &str, run: &str, after: &str) {
    for (table, id) in [("sessions", session), ("runs", run)] {
        let meta = meta_of(raw, table, id).await;
        for (key, value) in unknown_fields().as_object().unwrap() {
            assert_eq!(meta.get(key), Some(value), "{table}.{key} after {after}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_this_dive_does_not_know_survive_every_update() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let raw = raw_pool(&settings).await;
    let id = session(&store).await;
    let mut starting = start("run-kept", &id, "pod", SessionKind::Plan);
    starting.resumable = true;
    let lease = store.start_run(starting).await.unwrap();
    add_unknown_fields(&raw, &id, &lease.run).await;

    store.renew(&lease).await.unwrap();
    store.set_active_agent(&lease, "other").await.unwrap();
    store.set_attachments(&id, &[]).await.unwrap();
    assert_unknown_fields_kept(&raw, &id, &lease.run, "renew").await;

    let question = Question {
        path: "E1".into(),
        prompt: "ship?".into(),
        schema: json!({}),
        default: None,
    };
    store.suspend(&lease, &question).await.unwrap();
    assert_unknown_fields_kept(&raw, &id, &lease.run, "suspend").await;
    let suspended = meta_of(&raw, "sessions", &id).await;
    assert_eq!(suspended.get("lease_holder"), None);
    assert_eq!(suspended.get("lease_expires_at"), None);
    let columns: (Option<String>, Option<String>, Option<i64>, i64) = sqlx::query_as(
        "select active_run, lease_holder, lease_expires_at, updated_at from sessions where id = $1",
    )
    .bind(&id)
    .fetch_one(&raw)
    .await
    .unwrap();
    assert_eq!(
        columns,
        (
            Some(lease.run.clone()),
            None,
            None,
            suspended["updated_at"].as_i64().unwrap()
        )
    );

    let answered = store
        .answer(
            &lease.run,
            &Answer {
                path: "E1".into(),
                by: "ada".into(),
                value: json!(true),
                token: None,
                jti: Some("jti-1".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(answered, AnswerOutcome::Queued);
    assert_unknown_fields_kept(&raw, &id, &lease.run, "answer").await;
    assert_eq!(meta_of(&raw, "runs", &lease.run).await.get("asking"), None);

    let claimed = store.claim_queued("pod-2", 1, &[]).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_unknown_fields_kept(&raw, &id, &lease.run, "claim").await;

    store.requeue(&claimed[0].lease, "drain").await.unwrap();
    assert_unknown_fields_kept(&raw, &id, &lease.run, "requeue").await;

    let claimed = store.claim_queued("pod-3", 1, &[]).await.unwrap();
    store.request_cancel(&lease.run, "ada").await.unwrap();
    store
        .end_run(&claimed[0].lease, RunEnded::completed(None))
        .await
        .unwrap();
    assert_unknown_fields_kept(&raw, &id, &lease.run, "end").await;
    let run = store.get_run(&lease.run).await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!(run.answer_jtis, vec!["jti-1".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn fields_this_dive_does_not_know_survive_a_reap() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let raw = raw_pool(&settings).await;
    let long_ago = PgStore::open(&settings)
        .unwrap()
        .with_clock(Arc::new(|| 1_000_000));
    let id = session(&long_ago).await;
    long_ago
        .start_run(start("run-reaped", &id, "gone", SessionKind::Plan))
        .await
        .unwrap();
    add_unknown_fields(&raw, &id, "run-reaped").await;
    assert_eq!(store.reap_expired(10).await.unwrap().len(), 1);
    assert_unknown_fields_kept(&raw, &id, "run-reaped", "reap").await;
}
