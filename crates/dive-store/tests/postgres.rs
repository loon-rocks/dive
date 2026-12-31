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
        format!("revoke insert on {schema}.used_jtis from {role}"),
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
            ("used_jtis", "INSERT"),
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
        let id2 = session(&restricted).await;
        assert!(matches!(
            restricted
                .start_run(start("r1", &id2, "laptop", SessionKind::Chat))
                .await,
            Err(StartError::JtiUsed { .. })
        ));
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
                token_expires_at: None,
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

fn go_question() -> Question {
    Question {
        path: "step:go".into(),
        prompt: "Go?".into(),
        schema: json!({}),
        default: None,
    }
}

fn go_answer(jti: &str, token_expires_at: Option<i64>) -> Answer {
    Answer {
        path: "step:go".into(),
        by: "ada".into(),
        value: json!(true),
        token: None,
        jti: Some(jti.into()),
        token_expires_at,
    }
}

async fn suspended_plan_run(
    store: &PgStore,
    run_id: &str,
    token_expires_at: Option<i64>,
) -> String {
    let sid = store
        .create_session(NewSession::plan("p", "approve", &ada()))
        .await
        .unwrap()
        .id;
    let lease = store
        .start_run(StartRun {
            resumable: true,
            token_expires_at,
            ..start(run_id, &sid, "pod", SessionKind::Plan)
        })
        .await
        .unwrap();
    store.suspend(&lease, &go_question()).await.unwrap();
    sid
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_session_still_rejects_its_start_and_answer_jtis() {
    let Some((_, store)) = migrated().await else {
        return;
    };
    let s1 = suspended_plan_run(&store, "jti-start-del", Some(1_800_000_000_000)).await;
    assert_eq!(
        store
            .answer(
                "jti-start-del",
                &go_answer("jti-ans-del", Some(1_800_000_900_000)),
            )
            .await
            .unwrap(),
        AnswerOutcome::Queued
    );
    assert!(store.delete_session(&s1).await.unwrap());
    assert!(store.get_run("jti-start-del").await.unwrap().is_none());

    let s2 = store
        .create_session(NewSession::plan("p2", "approve", &ada()))
        .await
        .unwrap()
        .id;
    assert!(matches!(
        store
            .start_run(start("jti-start-del", &s2, "pod", SessionKind::Plan))
            .await,
        Err(StartError::JtiUsed { ref jti }) if jti == "jti-start-del"
    ));
    assert!(matches!(
        store
            .start_run(start("jti-ans-del", &s2, "pod", SessionKind::Plan))
            .await,
        Err(StartError::JtiUsed { ref jti }) if jti == "jti-ans-del"
    ));

    let lease2 = store
        .start_run(StartRun {
            resumable: true,
            ..start("jti-live", &s2, "pod", SessionKind::Plan)
        })
        .await
        .unwrap();
    store.suspend(&lease2, &go_question()).await.unwrap();
    for replayed in ["jti-start-del", "jti-ans-del"] {
        assert_eq!(
            store
                .answer("jti-live", &go_answer(replayed, Some(1_800_001_000_000)))
                .await
                .unwrap(),
            AnswerOutcome::JtiUsed
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_answers_racing_the_same_jti_across_runs_accept_only_one() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let mut runs = Vec::new();
    for n in 0..4 {
        let run_id = format!("run-race-{n}");
        suspended_plan_run(&store, &run_id, None).await;
        runs.push(run_id);
    }

    let attempts = runs.iter().map(|run_id| {
        let store = Arc::new(PgStore::open(&settings).unwrap());
        let run_id = run_id.clone();
        tokio::spawn(async move {
            store
                .answer(
                    &run_id,
                    &go_answer("shared-answer-jti", Some(1_800_002_000_000)),
                )
                .await
                .unwrap()
        })
    });
    let outcomes: Vec<AnswerOutcome> = futures::future::join_all(attempts)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let queued = outcomes
        .iter()
        .filter(|outcome| **outcome == AnswerOutcome::Queued)
        .count();
    let used = outcomes
        .iter()
        .filter(|outcome| **outcome == AnswerOutcome::JtiUsed)
        .count();
    assert_eq!((queued, used), (1, 3), "{outcomes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_start_and_answer_racing_the_same_jti_accept_only_one() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    suspended_plan_run(&store, "run-waiting", None).await;
    let s2 = session(&store).await;

    let starter = Arc::new(PgStore::open(&settings).unwrap());
    let answerer = Arc::new(PgStore::open(&settings).unwrap());
    let reply = go_answer("contested-jti", Some(1_800_003_000_000));
    let (started, answered) = tokio::join!(
        starter.start_run(start("contested-jti", &s2, "pod-a", SessionKind::Chat)),
        answerer.answer("run-waiting", &reply)
    );
    match (started, answered.unwrap()) {
        (Ok(_), AnswerOutcome::JtiUsed) => {
            assert_eq!(
                store.get_run("run-waiting").await.unwrap().unwrap().status,
                RunStatus::Suspended
            );
        }
        (Err(StartError::JtiUsed { jti }), AnswerOutcome::Queued) => {
            assert_eq!(jti, "contested-jti");
            assert_eq!(
                store.get_session(&s2).await.unwrap().unwrap().active_run,
                None
            );
        }
        other => panic!("expected exactly one winner, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_starts_with_the_same_jti_on_one_session_preserve_duplicate_retry_semantics() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let sid = session(&store).await;
    let attempts = (0..6).map(|n| {
        let store = Arc::new(PgStore::open(&settings).unwrap());
        let sid = sid.clone();
        tokio::spawn(async move {
            store
                .start_run(start(
                    "retry-jti",
                    &sid,
                    &format!("pod-{n}"),
                    SessionKind::Chat,
                ))
                .await
        })
    });
    let results = futures::future::join_all(attempts).await;
    let won = results
        .iter()
        .filter(|r| r.as_ref().unwrap().is_ok())
        .count();
    let dup = results
        .iter()
        .filter(|r| {
            matches!(
                r.as_ref().unwrap(),
                Err(StartError::Duplicate { run, session }) if run == "retry-jti" && session == &sid
            )
        })
        .count();
    assert_eq!((won, dup), (1, 5), "{results:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn rolled_back_start_and_answer_do_not_reserve_their_jti() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let sid = store
        .create_session(NewSession::plan("p", "approve", &ada()))
        .await
        .unwrap()
        .id;
    let lease = store
        .start_run(StartRun {
            resumable: true,
            ..start("holder-run", &sid, "pod", SessionKind::Plan)
        })
        .await
        .unwrap();

    // Busy session rejects without burning the fresh jti.
    assert!(matches!(
        store
            .start_run(start("fresh-after-busy", &sid, "pod", SessionKind::Plan))
            .await,
        Err(StartError::Busy { .. })
    ));
    let other_sid = session(&store).await;
    let after_busy = store
        .start_run(start(
            "fresh-after-busy",
            &other_sid,
            "pod",
            SessionKind::Chat,
        ))
        .await
        .unwrap();
    store
        .end_run(&after_busy, RunEnded::completed(None))
        .await
        .unwrap();

    // DB failure after reserve_jti rolls back the reservation on start_run.
    let pool = admin(&settings).await;
    sqlx::query(
        "create function fail_entry_insert() returns trigger language plpgsql as $$ \
         begin \
           if new.run_id in ('rollback-start-jti', 'holder-run') then \
             raise exception 'forced rollback'; \
           end if; \
           return new; \
         end; $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create trigger trg_fail_entry_insert before insert on entries \
         for each row execute function fail_entry_insert()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let s_rb = session(&store).await;
    assert!(matches!(
        store
            .start_run(start("rollback-start-jti", &s_rb, "pod", SessionKind::Chat))
            .await,
        Err(StartError::Store(_))
    ));
    let reserved: Option<String> =
        sqlx::query_scalar("select jti from used_jtis where jti = 'rollback-start-jti'")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, None);

    // Suspend holder-run (needs trigger temporarily disabled for the ask entry).
    sqlx::query("alter table entries disable trigger trg_fail_entry_insert")
        .execute(&pool)
        .await
        .unwrap();
    store
        .suspend(
            &lease,
            &Question {
                path: "step:go".into(),
                prompt: "Go?".into(),
                schema: json!({}),
                default: None,
            },
        )
        .await
        .unwrap();

    // OtherQuestion rejects without burning a fresh jti.
    assert_eq!(
        store
            .answer(
                "holder-run",
                &Answer {
                    path: "step:wrong".into(),
                    by: "ada".into(),
                    value: json!(true),
                    token: None,
                    jti: Some("fresh-after-wrong-path".into()),
                    token_expires_at: Some(1_800_004_000_000),
                },
            )
            .await
            .unwrap(),
        AnswerOutcome::OtherQuestion("step:go".into())
    );
    let reserved: Option<String> =
        sqlx::query_scalar("select jti from used_jtis where jti = 'fresh-after-wrong-path'")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, None);

    // DB failure after reserve_jti rolls back the reservation on answer.
    sqlx::query("alter table entries enable trigger trg_fail_entry_insert")
        .execute(&pool)
        .await
        .unwrap();
    assert!(store
        .answer(
            "holder-run",
            &Answer {
                path: "step:go".into(),
                by: "ada".into(),
                value: json!(true),
                token: None,
                jti: Some("rollback-answer-jti".into()),
                token_expires_at: Some(1_800_004_000_000),
            },
        )
        .await
        .is_err());
    let reserved: Option<String> =
        sqlx::query_scalar("select jti from used_jtis where jti = 'rollback-answer-jti'")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, None);

    // Drop the trigger and confirm both previously rolled-back jtis now succeed.
    sqlx::query("drop trigger trg_fail_entry_insert on entries")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("drop function fail_entry_insert()")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    store
        .start_run(start("rollback-start-jti", &s_rb, "pod", SessionKind::Chat))
        .await
        .unwrap();
    assert_eq!(
        store
            .answer(
                "holder-run",
                &Answer {
                    path: "step:go".into(),
                    by: "ada".into(),
                    value: json!(true),
                    token: None,
                    jti: Some("rollback-answer-jti".into()),
                    token_expires_at: Some(1_800_004_000_000),
                },
            )
            .await
            .unwrap(),
        AnswerOutcome::Queued
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn migration_0004_backfills_existing_runs_and_answer_jtis_with_nullable_legacy_expiry() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let pool = admin(&settings).await;
    // Apply only pre-0004 schema (migrations 1..=3) directly via sqlx::migrate! isn't partial,
    // so run the shipped 0001..0003 SQL and record them in _sqlx_migrations, then let PgStore::migrate
    // apply 0004_used_jtis.sql over pre-existing legacy rows.
    let m1 = include_str!("../migrations/0001_sessions.sql");
    let m2 = include_str!("../migrations/0002_catalog.sql");
    let m3 = include_str!("../migrations/0003_queued_runs.sql");
    let migrator = sqlx::migrate!("./migrations");
    sqlx::query(
        "create table _sqlx_migrations ( \
            version bigint primary key, \
            description text not null, \
            installed_on timestamptz not null default now(), \
            success boolean not null, \
            checksum bytea not null, \
            execution_time bigint not null \
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (version, sql) in [(1_i64, m1), (2_i64, m2), (3_i64, m3)] {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        let migration = migrator
            .iter()
            .find(|m| m.version == version)
            .expect("migration 1..=3 exists");
        sqlx::query(
            "insert into _sqlx_migrations (version, description, success, checksum, execution_time) \
             values ($1, $2, true, $3, 0)",
        )
        .bind(migration.version)
        .bind(migration.description.as_ref())
        .bind(migration.checksum.as_ref())
        .execute(&pool)
        .await
        .unwrap();
    }

    // Seed legacy sessions and runs: one with expiry + answer_jtis, one missing expiry,
    // and one with malformed/non-string legacy JSON values to verify defensive migration.
    for sid in ["s-exp", "s-no-exp", "s-odd"] {
        let meta = json!({
            "id": sid, "kind": "plan", "title": "t", "tenant": "local", "owner": "ada",
            "deployment": "serve", "environment": "production", "agent": "", "active_agent": "",
            "created_at": 1, "updated_at": 1
        });
        sqlx::query(
            "insert into sessions (id, tenant, owner, kind, deployment, environment, updated_at, meta) \
             values ($1, 'local', 'ada', 'plan', 'serve', 'production', 1, $2)",
        )
        .bind(sid)
        .bind(meta)
        .execute(&pool)
        .await
        .unwrap();
    }
    let runs = [
        (
            "legacy-run-exp",
            "s-exp",
            json!({
                "id": "legacy-run-exp", "session": "s-exp", "kind": "plan", "status": "completed",
                "first_seq": 1, "tenant": "local", "owner": "ada", "deployment": "serve",
                "environment": "production", "started_at": 1,
                "token_expires_at": 1_800_000_000_000_i64,
                "answer_jtis": ["legacy-ans-1", "legacy-ans-2"]
            }),
        ),
        (
            "legacy-run-no-exp",
            "s-no-exp",
            json!({
                "id": "legacy-run-no-exp", "session": "s-no-exp", "kind": "plan", "status": "completed",
                "first_seq": 1, "tenant": "local", "owner": "ada", "deployment": "serve",
                "environment": "production", "started_at": 1
            }),
        ),
        (
            "legacy-run-odd",
            "s-odd",
            json!({
                "id": "legacy-run-odd", "session": "s-odd", "kind": "plan", "status": "completed",
                "first_seq": 1, "tenant": "local", "owner": "ada", "deployment": "serve",
                "environment": "production", "started_at": 1,
                "token_expires_at": "not-a-number",
                "answer_jtis": [null, "", 42, "legacy-ans-3"]
            }),
        ),
    ];
    for (id, sid, meta) in runs {
        sqlx::query("insert into runs (id, session_id, meta) values ($1, $2, $3)")
            .bind(id)
            .bind(sid)
            .bind(meta)
            .execute(&pool)
            .await
            .unwrap();
    }

    let store = PgStore::open(&settings).unwrap();
    assert_eq!(store.migrate().await.unwrap(), POSTGRES_SCHEMA);

    let rows: Vec<(String, String, Option<i64>)> =
        sqlx::query_as("select jti, run_id, expires_at from used_jtis order by jti")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(
        rows,
        vec![
            ("legacy-ans-1".into(), "legacy-run-exp".into(), None),
            ("legacy-ans-2".into(), "legacy-run-exp".into(), None),
            ("legacy-ans-3".into(), "legacy-run-odd".into(), None),
            (
                "legacy-run-exp".into(),
                "legacy-run-exp".into(),
                Some(1_800_000_000_000)
            ),
            ("legacy-run-no-exp".into(), "legacy-run-no-exp".into(), None),
            ("legacy-run-odd".into(), "legacy-run-odd".into(), None),
        ]
    );

    // Deleting every migrated session keeps all migrated run and answer jtis rejected.
    for sid in ["s-exp", "s-no-exp", "s-odd"] {
        assert!(store.delete_session(sid).await.unwrap());
    }
    let fresh = session(&store).await;
    for jti in [
        "legacy-run-exp",
        "legacy-run-no-exp",
        "legacy-run-odd",
        "legacy-ans-1",
        "legacy-ans-2",
        "legacy-ans-3",
    ] {
        assert!(matches!(
            store
                .start_run(start(jti, &fresh, "pod", SessionKind::Chat))
                .await,
            Err(StartError::JtiUsed { .. })
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn used_jtis_records_expiry_for_starts_and_answers_and_never_stores_raw_tokens() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let sid = store
        .create_session(NewSession::plan("p", "approve", &ada()))
        .await
        .unwrap()
        .id;
    let start_exp = 1_800_010_000_000_i64;
    let answer_exp = 1_800_020_000_000_i64;
    let lease = store
        .start_run(StartRun {
            resumable: true,
            token_expires_at: Some(start_exp),
            token: Some(dive_core::store::SealedToken::new("raw-start-jwt-secret")),
            ..start("run-exp-pg", &sid, "pod", SessionKind::Plan)
        })
        .await
        .unwrap();
    store
        .suspend(
            &lease,
            &Question {
                path: "step:go".into(),
                prompt: "Go?".into(),
                schema: json!({}),
                default: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .answer(
                "run-exp-pg",
                &Answer {
                    path: "step:go".into(),
                    by: "ada".into(),
                    value: json!(true),
                    token: Some(dive_core::store::SealedToken::new("raw-answer-jwt-secret")),
                    jti: Some("ans-exp-pg".into()),
                    token_expires_at: Some(answer_exp),
                },
            )
            .await
            .unwrap(),
        AnswerOutcome::Queued
    );

    let run = store.get_run("run-exp-pg").await.unwrap().unwrap();
    assert_eq!(run.token_expires_at, Some(answer_exp));

    let pool = admin(&settings).await;
    let rows: Vec<(String, String, Option<i64>)> =
        sqlx::query_as("select jti, run_id, expires_at from used_jtis order by jti")
            .fetch_all(&pool)
            .await
            .unwrap();
    let columns: Vec<String> = sqlx::query_scalar(
        "select column_name from information_schema.columns \
         where table_schema = current_schema() and table_name = 'used_jtis' \
         order by ordinal_position",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;

    assert_eq!(columns, vec!["jti", "run_id", "expires_at"]);
    assert_eq!(
        rows,
        vec![
            ("ans-exp-pg".into(), "run-exp-pg".into(), Some(answer_exp)),
            ("run-exp-pg".into(), "run-exp-pg".into(), Some(start_exp)),
        ]
    );
    let dumped = format!("{rows:?}");
    assert!(!dumped.contains("raw-start-jwt-secret"));
    assert!(!dumped.contains("raw-answer-jwt-secret"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_with_earlier_expiry_preserves_the_runs_high_water_token_expires_at() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let start_exp = 1_800_050_000_000_i64;
    let answer_exp = 1_800_010_000_000_i64;
    suspended_plan_run(&store, "run-hwm", Some(start_exp)).await;
    assert_eq!(
        store
            .answer("run-hwm", &go_answer("ans-shorter", Some(answer_exp)))
            .await
            .unwrap(),
        AnswerOutcome::Queued
    );
    let run = store.get_run("run-hwm").await.unwrap().unwrap();
    assert_eq!(run.token_expires_at, Some(start_exp));

    let pool = admin(&settings).await;
    let ans_recorded: Option<i64> =
        sqlx::query_scalar("select expires_at from used_jtis where jti = 'ans-shorter'")
            .fetch_one(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(ans_recorded, Some(answer_exp));
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_4_rejects_answer_jti_written_by_schema_3_replica_into_runs_meta() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let s_old = store
        .create_session(NewSession::plan("old", "approve", &ada()))
        .await
        .unwrap()
        .id;
    // Simulate an older schema-3 replica writing a run and an answer_jti directly into `runs`
    // without touching `used_jtis`.
    let known_exp = 1_800_099_000_000_i64;
    let pool = admin(&settings).await;
    sqlx::query("insert into runs (id, session_id, meta) values ($1, $2, $3)")
        .bind("s3-run")
        .bind(&s_old)
        .bind(json!({
            "id": "s3-run",
            "session": s_old,
            "kind": "plan",
            "status": "completed",
            "first_seq": 1,
            "tenant": "local",
            "owner": "ada",
            "deployment": "serve",
            "environment": "production",
            "started_at": 1,
            "token_expires_at": known_exp,
            "answer_jtis": ["s3-ans-jti"]
        }))
        .execute(&pool)
        .await
        .unwrap();

    assert!(store.jti_used("s3-run").await.unwrap());
    assert!(store.jti_used("s3-ans-jti").await.unwrap());

    let s_new = session(&store).await;
    assert!(matches!(
        store
            .start_run(start("s3-run", &s_new, "pod", SessionKind::Chat))
            .await,
        Err(StartError::Duplicate { ref run, .. }) if run == "s3-run"
    ));
    assert!(matches!(
        store
            .start_run(start("s3-ans-jti", &s_new, "pod", SessionKind::Chat))
            .await,
        Err(StartError::JtiUsed { ref jti }) if jti == "s3-ans-jti"
    ));

    suspended_plan_run(&store, "s4-live", None).await;
    for s3_jti in ["s3-run", "s3-ans-jti"] {
        assert_eq!(
            store
                .answer("s4-live", &go_answer(s3_jti, Some(1_800_005_000_000)))
                .await
                .unwrap(),
            AnswerOutcome::JtiUsed
        );
    }

    // Deleting the schema-3-written session after upgrading to schema 4 must backfill
    // both its run id (preserving known token_expires_at) and answer_jtis into used_jtis
    // before cascading, so both remain rejected afterwards.
    assert!(store.delete_session(&s_old).await.unwrap());
    let backfilled: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "select jti, run_id, expires_at from used_jtis where jti in ('s3-run', 's3-ans-jti') order by jti",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(
        backfilled,
        vec![
            ("s3-ans-jti".into(), "s3-run".into(), None),
            ("s3-run".into(), "s3-run".into(), Some(known_exp)),
        ]
    );
    for s3_jti in ["s3-run", "s3-ans-jti"] {
        assert!(store.jti_used(s3_jti).await.unwrap());
        assert!(matches!(
            store
                .start_run(start(s3_jti, &s_new, "pod", SessionKind::Chat))
                .await,
            Err(StartError::JtiUsed { .. })
        ));
        assert_eq!(
            store
                .answer("s4-live", &go_answer(s3_jti, Some(1_800_005_000_000)))
                .await
                .unwrap(),
            AnswerOutcome::JtiUsed
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_session_locks_and_backfills_concurrent_schema_3_run_and_answer_writes() {
    let Some((settings, store)) = migrated().await else {
        return;
    };
    let s_old = store
        .create_session(NewSession::plan("old-conc", "approve", &ada()))
        .await
        .unwrap()
        .id;
    let known_exp = 1_800_088_000_000_i64;
    let pool = admin(&settings).await;
    sqlx::query("insert into runs (id, session_id, meta) values ($1, $2, $3)")
        .bind("s3-conc-run")
        .bind(&s_old)
        .bind(json!({
            "id": "s3-conc-run",
            "session": s_old,
            "kind": "plan",
            "status": "suspended",
            "first_seq": 1,
            "tenant": "local",
            "owner": "ada",
            "deployment": "serve",
            "environment": "production",
            "started_at": 1,
            "token_expires_at": known_exp,
            "answer_jtis": []
        }))
        .execute(&pool)
        .await
        .unwrap();

    // Open a concurrent transaction simulating a schema-3 replica holding the
    // session and run rows while appending a new answer_jti to runs.meta.
    let mut s3_tx = pool.begin().await.unwrap();
    sqlx::query("select id from sessions where id = $1 for update")
        .bind(&s_old)
        .fetch_one(&mut *s3_tx)
        .await
        .unwrap();
    sqlx::query(
        "update runs set meta = jsonb_set(meta, '{answer_jtis}', '[\"s3-conc-ans\"]'::jsonb) \
         where id = 's3-conc-run'",
    )
    .execute(&mut *s3_tx)
    .await
    .unwrap();

    // Start schema-4 delete_session concurrently; it must block until s3_tx commits
    // and then preserve both the run id and the newly committed answer_jti.
    let deleting = {
        let store = Arc::clone(&store);
        let s_old = s_old.clone();
        tokio::spawn(async move { store.delete_session(&s_old).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !deleting.is_finished(),
        "delete_session must wait on the locked session/run before cascading"
    );
    s3_tx.commit().await.unwrap();
    assert!(deleting.await.unwrap().unwrap());

    let backfilled: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "select jti, run_id, expires_at from used_jtis where jti in ('s3-conc-run', 's3-conc-ans') order by jti",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(
        backfilled,
        vec![
            ("s3-conc-ans".into(), "s3-conc-run".into(), None),
            ("s3-conc-run".into(), "s3-conc-run".into(), Some(known_exp)),
        ]
    );

    let fresh = session(&store).await;
    suspended_plan_run(&store, "s4-conc-live", None).await;
    for jti in ["s3-conc-run", "s3-conc-ans"] {
        assert!(store.jti_used(jti).await.unwrap());
        assert!(matches!(
            store
                .start_run(start(jti, &fresh, "pod", SessionKind::Chat))
                .await,
            Err(StartError::JtiUsed { .. })
        ));
        assert_eq!(
            store
                .answer("s4-conc-live", &go_answer(jti, Some(1_800_005_000_000)))
                .await
                .unwrap(),
            AnswerOutcome::JtiUsed
        );
    }
}
