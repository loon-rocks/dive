#[path = "common/pg.rs"]
mod pg;

use dive_core::run::Identity;
use dive_core::store::{
    EntryBody, NewSession, RunStarted, RunStatus, SessionKind, StartError, StartRun, Store,
};
use dive_store::{PgSettings, PgStore, POSTGRES_SCHEMA, POSTGRES_SCHEMA_FLOOR};
use serde_json::json;
use std::sync::Arc;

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

#[tokio::test(flavor = "multi_thread")]
async fn a_database_a_newer_dive_migrated_opens_runs_and_migrates_unchanged() {
    let Some((settings, _)) = migrated().await else {
        return;
    };
    let admin = admin(&settings).await;
    for statement in [
        "alter table sessions add column added_later text",
        "alter table runs add column added_later bigint not null default 0",
        "create table added_later (id text primary key)",
        "insert into _sqlx_migrations (version, description, success, checksum, execution_time) values (99, 'future', true, '\\x00', 0)",
    ] {
        sqlx::query(statement).execute(&admin).await.unwrap();
    }
    admin.close().await;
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
