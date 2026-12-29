#[path = "common/pg.rs"]
mod pg;

use dive_core::run::Identity;
use dive_core::store::{
    EntryBody, NewSession, RunStarted, RunStatus, SessionKind, StartError, StartRun, Store,
};
use dive_store::{PgSettings, PgStore, POSTGRES_SCHEMA};
use serde_json::json;
use std::sync::{Arc, Mutex};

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
async fn an_unmigrated_or_newer_database_is_refused_naming_the_versions() {
    let Some(settings) = pg::fresh_schema().await else {
        return;
    };
    let store = PgStore::open(&settings).unwrap();
    let err = store.check().await.unwrap_err().to_string();
    assert!(err.contains("no Dive schema"), "{err}");
    assert!(err.contains("dive store migrate"), "{err}");

    store.migrate().await.unwrap();
    let admin = sqlx::PgPool::connect_with(
        settings
            .url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .unwrap()
            .options([("search_path", settings.schema.as_deref().unwrap())]),
    )
    .await
    .unwrap();
    sqlx::query("insert into _sqlx_migrations (version, description, success, checksum, execution_time) values (99, 'future', true, '\\x00', 0)")
        .execute(&admin)
        .await
        .unwrap();
    let fresh = PgStore::open(&settings).unwrap();
    let err = fresh
        .create_session(NewSession::chat("t", "chat", &ada()))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("schema 99"), "{err}");
    assert!(err.contains(&format!("({POSTGRES_SCHEMA})")), "{err}");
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
        format!("revoke insert on {schema}.entries from {role}"),
        format!("revoke delete on {schema}.sessions from {role}"),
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
        vec![("sessions", "DELETE"), ("entries", "INSERT")]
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
        assert!(restricted.missing_grants().await?.grants.is_empty());
        let id = session(&restricted).await;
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
