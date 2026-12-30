//! Postgres-backed `Store` shared by `dive serve` replicas and clients.
//!
//! # Replay protection (`used_jtis`)
//!
//! `used_jtis (jti primary key, run_id, expires_at)` has no foreign key to
//! `sessions` or `runs`, so deleting a session cascades to its runs, entries
//! and spans without releasing any used `jti`. Start/turn runs and answers
//! reserve their `jti` atomically inside the operation transaction via
//! `insert ... on conflict (jti) do nothing`; a rolled-back transaction never
//! leaves a reservation behind. Only the `jti`, `run_id` and token expiry
//! (epoch milliseconds, nullable for local runs and legacy rows migrated from
//! schema <= 3) are stored — never raw tokens. During a schema-3/4 rolling
//! deploy, `jti_taken` also checks live `runs.meta->'answer_jtis'` (via the
//! partial GIN index `runs_answer_jtis`) so answer `jti`s written by older
//! schema-3 replicas are still rejected on schema-4 replicas while their runs
//! exist, and `delete_session` locks the session and its runs before
//! backfilling any missing `runs` and `answer_jtis` into `used_jtis` prior to
//! cascading so schema-3-written runs/answers stay rejected even if deleted
//! after the rollout finishes.
//!
//! # Deferred retention and partitioning
//!
//! Automatic session retention and `used_jtis` cleanup are intentionally not
//! built yet, and `entries` remains keyed by `(session_id, seq)` without
//! monthly partitioning (decision recorded in issue #309). When retention is
//! added later, plan on batched deletes rather than rebuilding `entries` for
//! month partitioning unless load testing warrants partitioning, and retain
//! `used_jtis` rows at least until `expires_at` + JWT leeway (30s) + clock skew
//! has passed.

use crate::session::{self as ops, Clock};
use dive_core::store::{
    check_batch, messages_in, Answer, AnswerOutcome, Attachment, CancelOutcome, Claimed, Entry,
    FenceError, Lease, NewSession, Page, Question, Reaped, Renewal, RunEnded, RunMeta,
    SessionFilter, SessionKind, SessionMeta, SessionOrigin, SessionPage, Span, StartError,
    StartRun, Store, StoreError, ToolShape,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};
use std::borrow::Cow;
use std::ops::{Deref, DerefMut};
use std::str::FromStr;
use std::sync::LazyLock;
use tokio::sync::OnceCell;

static MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator
});

pub const POSTGRES_SCHEMA: i64 = 4;

pub const POSTGRES_SCHEMA_FLOOR: i64 = 4;

type Tx = Transaction<'static, Postgres>;

pub const SESSION_GRANTS: [(&str, &[&str]); 6] = [
    ("sessions", &["SELECT", "INSERT", "UPDATE", "DELETE"]),
    ("runs", &["SELECT", "INSERT", "UPDATE"]),
    ("used_jtis", &["SELECT", "INSERT"]),
    ("entries", &["SELECT", "INSERT"]),
    ("spans", &["SELECT", "INSERT"]),
    ("tool_shapes", &["SELECT", "INSERT", "UPDATE"]),
];

pub const SESSION_SEQUENCE_GRANTS: [(&str, &[&str]); 1] = [("spans_ord_seq", &["USAGE"])];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    pub role: String,
    pub grants: Vec<(&'static str, &'static str)>,
}

pub struct PgStore {
    pool: PgPool,
    clock: Option<Clock>,
    checked: OnceCell<Result<(), String>>,
}

#[derive(Debug, Clone)]
pub struct PgSettings {
    pub url: String,
    pub max_connections: u32,
    pub schema: Option<String>,
}

impl PgSettings {
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            max_connections: 10,
            schema: None,
        }
    }

    pub async fn ping(&self) -> Result<(), StoreError> {
        use sqlx::Connection;
        let connection = sqlx::PgConnection::connect_with(&self.options()?)
            .await
            .map_err(db)?;
        connection.close().await.map_err(db)
    }

    fn options(&self) -> Result<PgConnectOptions, StoreError> {
        let options = PgConnectOptions::from_str(&self.url)
            .map_err(|e| StoreError(format!("invalid postgres url: {e}")))?;
        Ok(match &self.schema {
            Some(schema) => options.options([("search_path", schema.as_str())]),
            None => options,
        })
    }
}

fn db(error: sqlx::Error) -> StoreError {
    StoreError(format!("postgres: {error}"))
}

fn json(error: serde_json::Error) -> StoreError {
    StoreError(format!("postgres row: {error}"))
}

const NUL_REPLACEMENT: &str = "\u{FFFD}";

fn sanitize_text(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', NUL_REPLACEMENT))
    } else {
        Cow::Borrowed(text)
    }
}

fn sanitize_string(text: &mut String) {
    if text.contains('\0') {
        *text = text.replace('\0', NUL_REPLACEMENT);
    }
}

fn sanitize_json(value: &mut Value) {
    match value {
        Value::String(text) => sanitize_string(text),
        Value::Array(items) => {
            for item in items {
                sanitize_json(item);
            }
        }
        Value::Object(map) => {
            if map.keys().any(|key| key.contains('\0')) {
                for (mut key, mut value) in std::mem::take(map) {
                    sanitize_string(&mut key);
                    sanitize_json(&mut value);
                    map.insert(key, value);
                }
            } else {
                for value in map.values_mut() {
                    sanitize_json(value);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn jsonb<T: Serialize>(value: &T) -> Result<Value, StoreError> {
    let mut value = serde_json::to_value(value).map_err(json)?;
    sanitize_json(&mut value);
    Ok(value)
}

fn no_session(id: &str) -> StoreError {
    StoreError(format!("no session {id}"))
}

fn no_run(id: &str) -> StoreError {
    StoreError(format!("no run {id}"))
}

fn bound(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl PgStore {
    pub fn open(settings: &PgSettings) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(settings.max_connections.max(1))
            .connect_lazy_with(settings.options()?);
        Ok(Self {
            pool,
            clock: None,
            checked: OnceCell::new(),
        })
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = Some(clock);
        self
    }

    pub async fn migrate(&self) -> Result<i64, StoreError> {
        MIGRATOR
            .run(&self.pool)
            .await
            .map_err(|e| StoreError(format!("postgres migration failed: {e}")))?;
        self.check().await
    }

    pub async fn schema(&self) -> Result<Option<i64>, StoreError> {
        sqlx::query_scalar("select max(version) from _sqlx_migrations where success")
            .fetch_one(&self.pool)
            .await
            .or_else(|e| match &e {
                sqlx::Error::Database(inner) if inner.code().as_deref() == Some("42P01") => {
                    Ok(None)
                }
                _ => Err(e),
            })
            .map_err(db)
    }

    pub async fn missing_grants(&self) -> Result<Missing, StoreError> {
        let role: String = sqlx::query_scalar("select current_user::text")
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        let mut grants = self
            .missing_privileges("select has_table_privilege($1, $2)", &SESSION_GRANTS)
            .await?;
        grants.extend(
            self.missing_privileges(
                "select has_sequence_privilege($1, $2)",
                &SESSION_SEQUENCE_GRANTS,
            )
            .await?,
        );
        Ok(Missing { role, grants })
    }

    async fn missing_privileges(
        &self,
        check_sql: &str,
        required: &[(&'static str, &[&'static str])],
    ) -> Result<Vec<(&'static str, &'static str)>, StoreError> {
        let mut missing = Vec::new();
        for &(object, privileges) in required {
            for &privilege in privileges {
                let granted: bool = sqlx::query_scalar(check_sql)
                    .bind(object)
                    .bind(privilege)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(db)?;
                if !granted {
                    missing.push((object, privilege));
                }
            }
        }
        Ok(missing)
    }

    pub async fn check(&self) -> Result<i64, StoreError> {
        match self.schema().await? {
            Some(found) if found >= POSTGRES_SCHEMA_FLOOR => Ok(found),
            None => Err(StoreError(format!(
                "the postgres database has no Dive schema; run `dive store migrate` or start `dive serve`, which migrate to schema {POSTGRES_SCHEMA}"
            ))),
            Some(found) => Err(StoreError(format!(
                "the postgres database is at Dive schema {found} and this Dive needs {POSTGRES_SCHEMA_FLOOR} or later; run `dive store migrate`"
            ))),
        }
    }

    async fn ready(&self) -> Result<(), StoreError> {
        self.checked
            .get_or_init(|| async { self.check().await.map(drop).map_err(|e| e.0) })
            .await
            .clone()
            .map_err(StoreError)
    }

    pub(crate) async fn begin(&self) -> Result<Tx, StoreError> {
        self.ready().await?;
        self.pool.begin().await.map_err(db)
    }

    pub(crate) async fn now(&self, tx: &mut Tx) -> Result<i64, StoreError> {
        if let Some(clock) = &self.clock {
            return Ok(clock());
        }
        sqlx::query_scalar("select (extract(epoch from clock_timestamp()) * 1000)::bigint")
            .fetch_one(&mut **tx)
            .await
            .map_err(db)
    }
}

struct Stored<T> {
    value: T,
    read: Map<String, Value>,
}

#[derive(Debug, PartialEq)]
struct Changes {
    set: Map<String, Value>,
    unset: Vec<String>,
}

impl Changes {
    fn touches(&self, key: &str) -> bool {
        self.set.contains_key(key) || self.unset.iter().any(|unset| unset == key)
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty()
    }
}

fn fields<T: Serialize>(value: &T) -> Result<Map<String, Value>, StoreError> {
    match jsonb(value)? {
        Value::Object(fields) => Ok(fields),
        other => Err(StoreError(format!(
            "postgres row: expected an object, got {other}"
        ))),
    }
}

impl<T: Serialize + DeserializeOwned> Stored<T> {
    fn read(row: Value) -> Result<Self, StoreError> {
        let value: T = serde_json::from_value(row).map_err(json)?;
        let read = fields(&value)?;
        Ok(Self { value, read })
    }

    fn changes(&self) -> Result<Changes, StoreError> {
        let mut set = fields(&self.value)?;
        let unset = self
            .read
            .keys()
            .filter(|key| !set.contains_key(*key))
            .cloned()
            .collect();
        set.retain(|key, value| self.read.get(key) != Some(value));
        Ok(Changes { set, unset })
    }
}

impl<T> Deref for Stored<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Stored<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

async fn session_for(
    tx: &mut Tx,
    id: &str,
    lock: &str,
) -> Result<Option<Stored<SessionMeta>>, StoreError> {
    let row: Option<Value> = sqlx::query_scalar(&format!(
        "select meta from sessions where id = $1 for {lock}"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    row.map(Stored::read).transpose()
}

async fn run_row(tx: &mut Tx, id: &str) -> Result<Option<Value>, StoreError> {
    sqlx::query_scalar("select meta from runs where id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)
}

async fn run_in(tx: &mut Tx, id: &str) -> Result<Option<Stored<RunMeta>>, StoreError> {
    run_row(tx, id).await?.map(Stored::read).transpose()
}

async fn readable_active_run(
    tx: &mut Tx,
    id: &str,
    meta: Value,
) -> Result<Option<(Stored<SessionMeta>, Stored<RunMeta>)>, StoreError> {
    let session: Stored<SessionMeta> = match Stored::read(meta) {
        Ok(session) => session,
        Err(error) => {
            tracing::warn!(session = %id, error = %error, "skipping a session row this Dive can't read");
            return Ok(None);
        }
    };
    let Some(run_id) = session.active_run.as_deref() else {
        return Ok(None);
    };
    let Some(meta) = run_row(tx, run_id).await? else {
        return Ok(None);
    };
    match Stored::read(meta) {
        Ok(run) => Ok(Some((session, run))),
        Err(error) => {
            tracing::warn!(session = %id, run = %run_id, error = %error, "skipping a run row this Dive can't read");
            Ok(None)
        }
    }
}

async fn last_seq(tx: &mut Tx, session: &str) -> Result<u64, StoreError> {
    let last: Option<i64> =
        sqlx::query_scalar("select max(seq) from entries where session_id = $1")
            .bind(session)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    Ok(last.unwrap_or(0) as u64)
}

async fn messages_of(tx: &mut Tx, run: &str) -> Result<u64, StoreError> {
    let count: i64 =
        sqlx::query_scalar("select count(*) from entries where run_id = $1 and message")
            .bind(run)
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
    Ok(count as u64)
}

fn kind_text(meta: &SessionMeta) -> Result<String, StoreError> {
    match serde_json::to_value(meta.kind).map_err(json)? {
        Value::String(kind) => Ok(kind),
        other => Ok(other.to_string()),
    }
}

async fn insert_session(tx: &mut Tx, meta: &SessionMeta) -> Result<(), StoreError> {
    sqlx::query(
        "insert into sessions (id, tenant, owner, kind, deployment, environment, project, active_run, lease_holder, lease_expires_at, updated_at, meta) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(&meta.id)
    .bind(&meta.tenant)
    .bind(&meta.owner)
    .bind(kind_text(meta)?)
    .bind(sanitize_text(&meta.deployment))
    .bind(sanitize_text(&meta.environment))
    .bind(meta.project.as_deref().map(sanitize_text))
    .bind(meta.active_run.as_deref().map(sanitize_text))
    .bind(meta.lease_holder.as_deref().map(sanitize_text))
    .bind(meta.lease_expires_at)
    .bind(meta.updated_at)
    .bind(jsonb(meta)?)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

fn update_meta<'a>(table: &str, changes: &'a Changes) -> QueryBuilder<'a, Postgres> {
    let mut update = QueryBuilder::new(format!("update {table} set meta = (meta - "));
    update
        .push_bind(&changes.unset)
        .push("::text[]) || ")
        .push_bind(Json(&changes.set));
    update
}

async fn write_session(tx: &mut Tx, session: &Stored<SessionMeta>) -> Result<(), StoreError> {
    let changes = session.changes()?;
    if changes.is_empty() {
        return Ok(());
    }
    let mut update = update_meta("sessions", &changes);
    if changes.touches("active_run") {
        update
            .push(", active_run = ")
            .push_bind(&session.active_run);
    }
    if changes.touches("lease_holder") {
        update
            .push(", lease_holder = ")
            .push_bind(&session.lease_holder);
    }
    if changes.touches("lease_expires_at") {
        update
            .push(", lease_expires_at = ")
            .push_bind(session.lease_expires_at);
    }
    if changes.touches("updated_at") {
        update.push(", updated_at = ").push_bind(session.updated_at);
    }
    update.push(" where id = ").push_bind(&session.id);
    update.build().execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

async fn write_run(tx: &mut Tx, run: &Stored<RunMeta>) -> Result<(), StoreError> {
    let changes = run.changes()?;
    if changes.is_empty() {
        return Ok(());
    }
    let mut update = update_meta("runs", &changes);
    update.push(" where id = ").push_bind(&run.id);
    update.build().execute(&mut **tx).await.map_err(db)?;
    Ok(())
}

async fn insert_entries(tx: &mut Tx, session: &str, entries: &[Entry]) -> Result<(), StoreError> {
    if entries.is_empty() {
        return Ok(());
    }
    let rows = entries
        .iter()
        .map(|entry| {
            Ok((
                entry.seq as i64,
                entry.run_id.clone(),
                messages_in(std::iter::once(entry)) == 1,
                jsonb(entry)?,
            ))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let mut insert = QueryBuilder::<Postgres>::new(
        "insert into entries (session_id, seq, run_id, message, entry) ",
    );
    insert.push_values(rows, |mut row, (seq, run, message, entry)| {
        row.push_bind(session)
            .push_bind(seq)
            .push_bind(run)
            .push_bind(message)
            .push_bind(entry);
    });
    insert
        .build()
        .execute(&mut **tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(inner) if inner.is_unique_violation() => {
                StoreError(format!("duplicate seq in session {session}"))
            }
            _ => db(e),
        })?;
    Ok(())
}

async fn jti_taken<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    jti: &str,
) -> Result<Option<StartError>, StoreError> {
    let row: (Option<String>, bool) = sqlx::query_as(
        "select \
            (select session_id from runs where id = $1), \
            exists(select 1 from used_jtis where jti = $1) \
                or exists(select 1 from runs where jsonb_typeof(meta->'answer_jtis') = 'array' and (meta->'answer_jtis') ? $1)",
    )
    .bind(jti)
    .fetch_one(executor)
    .await
    .map_err(db)?;
    Ok(match row {
        (Some(session), _) => Some(StartError::Duplicate {
            run: jti.to_string(),
            session,
        }),
        (None, true) => Some(StartError::JtiUsed {
            jti: jti.to_string(),
        }),
        (None, false) => None,
    })
}

async fn reserve_jti(
    tx: &mut Tx,
    jti: &str,
    run_id: &str,
    expires_at: Option<i64>,
) -> Result<bool, StoreError> {
    let inserted = sqlx::query(
        "insert into used_jtis (jti, run_id, expires_at) values ($1, $2, $3) on conflict (jti) do nothing",
    )
    .bind(jti)
    .bind(run_id)
    .bind(expires_at)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(inserted.rows_affected() == 1)
}

async fn backfill_session_jtis(tx: &mut Tx, session_id: &str) -> Result<(), StoreError> {
    sqlx::query(
        "insert into used_jtis (jti, run_id, expires_at) \
         select \
             id, \
             id, \
             case \
                 when jsonb_typeof(meta->'token_expires_at') = 'number' then \
                     case \
                         when (meta->>'token_expires_at') ~ '^-?[0-9]+$' then \
                             case \
                                 when (meta->>'token_expires_at')::numeric between -9223372036854775808 and 9223372036854775807 \
                                 then (meta->>'token_expires_at')::bigint \
                                 else null \
                             end \
                         else null \
                     end \
                 else null \
             end \
         from runs \
         where session_id = $1 \
         on conflict (jti) do nothing",
    )
    .bind(session_id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    sqlx::query(
        "insert into used_jtis (jti, run_id, expires_at) \
         select \
             elem #>> '{}', \
             runs.id, \
             null \
         from runs \
         cross join lateral jsonb_array_elements( \
             case \
                 when jsonb_typeof(runs.meta->'answer_jtis') = 'array' then runs.meta->'answer_jtis' \
                 else '[]'::jsonb \
             end \
         ) as elem \
         where runs.session_id = $1 \
           and jsonb_typeof(elem) = 'string' \
           and length(elem #>> '{}') > 0 \
         on conflict (jti) do nothing",
    )
    .bind(session_id)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn commit(tx: Tx) -> Result<(), StoreError> {
    tx.commit().await.map_err(db)
}

impl PgStore {
    async fn leased(
        &self,
        lease: &Lease,
    ) -> Result<(Tx, Stored<SessionMeta>, Stored<RunMeta>, i64), FenceError> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let session = session_for(&mut tx, &lease.session, "update")
            .await?
            .ok_or(FenceError::LeaseLost)?;
        let run = run_in(&mut tx, &lease.run).await?;
        let fenced = match run {
            Some(run) => ops::fence(&session, lease).map(|()| run),
            None => Err(FenceError::LeaseLost),
        };
        match fenced {
            Ok(run) => Ok((tx, session, run, now)),
            Err(error) => {
                tx.rollback().await.map_err(db)?;
                Err(error)
            }
        }
    }

    async fn existing_run(&self, id: &str) -> Result<Option<String>, StoreError> {
        self.ready().await?;
        sqlx::query_scalar("select session_id from runs where id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)
    }

    async fn jti_taken(&self, jti: &str) -> Result<Option<StartError>, StoreError> {
        self.ready().await?;
        jti_taken(&self.pool, jti).await
    }

    async fn duplicate_or_used(&self, jti: &str) -> Result<StartError, StoreError> {
        Ok(self
            .jti_taken(jti)
            .await?
            .unwrap_or_else(|| StartError::JtiUsed {
                jti: jti.to_string(),
            }))
    }
}

#[async_trait::async_trait]
impl Store for PgStore {
    async fn create_session(&self, new: NewSession) -> Result<SessionMeta, StoreError> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let meta = new.meta(ops::new_session_id(), now);
        insert_session(&mut tx, &meta).await?;
        commit(tx).await?;
        Ok(meta)
    }

    async fn get_session(&self, id: &str) -> Result<Option<SessionMeta>, StoreError> {
        self.ready().await?;
        let row: Option<Value> = sqlx::query_scalar("select meta from sessions where id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.map(|meta| serde_json::from_value(meta).map_err(json))
            .transpose()
    }

    async fn list_sessions(
        &self,
        filter: &SessionFilter,
        page: Page,
    ) -> Result<SessionPage, StoreError> {
        self.ready().await?;
        let mut query = QueryBuilder::<Postgres>::new("select meta from sessions where true");
        let mut text = |column: &str, value: &Option<String>| {
            if let Some(value) = value {
                query.push(format!(" and {column} = "));
                query.push_bind(value.clone());
            }
        };
        text("tenant", &filter.tenant);
        text("owner", &filter.owner);
        text("deployment", &filter.deployment);
        text("environment", &filter.environment);
        if let Some(kind) = filter.kind {
            let kind = match serde_json::to_value(kind).map_err(json)? {
                Value::String(kind) => kind,
                other => other.to_string(),
            };
            query.push(" and kind = ");
            query.push_bind(kind);
        }
        match &filter.project {
            Some(Some(project)) => {
                query.push(" and project = ");
                query.push_bind(project.clone());
            }
            Some(None) => {
                query.push(" and project is null");
            }
            None => {}
        }
        query.push(" order by updated_at desc, id asc offset ");
        query.push_bind(bound(page.offset));
        query.push(" limit ");
        query.push_bind(bound(page.limit.saturating_add(1)));
        let rows: Vec<Value> = query
            .build_query_scalar()
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        let mut sessions = rows
            .into_iter()
            .map(|meta| serde_json::from_value(meta).map_err(json))
            .collect::<Result<Vec<SessionMeta>, _>>()?;
        let more = sessions.len() > page.limit;
        sessions.truncate(page.limit);
        Ok(SessionPage { sessions, more })
    }

    async fn session_origins(
        &self,
        tenant: &str,
        kind: Option<SessionKind>,
    ) -> Result<Vec<SessionOrigin>, StoreError> {
        self.ready().await?;
        let rows = sqlx::query(
            "select deployment, environment, max(updated_at) as last_used from sessions \
             where tenant = $1 and ($2::text is null or kind = $2) \
             group by deployment, environment \
             order by last_used desc, deployment collate \"C\", environment collate \"C\"",
        )
        .bind(tenant)
        .bind(kind.map(SessionKind::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|row| {
                Ok(SessionOrigin {
                    deployment: row.try_get("deployment").map_err(db)?,
                    environment: row.try_get("environment").map_err(db)?,
                    last_used: row.try_get("last_used").map_err(db)?,
                })
            })
            .collect()
    }

    async fn delete_session(&self, id: &str) -> Result<bool, StoreError> {
        let mut tx = self.begin().await?;
        let exists: Option<String> =
            sqlx::query_scalar("select id from sessions where id = $1 for update")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if exists.is_none() {
            tx.rollback().await.map_err(db)?;
            return Ok(false);
        }
        sqlx::query("select id from runs where session_id = $1 order by id for update")
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
        backfill_session_jtis(&mut tx, id).await?;
        let deleted = sqlx::query("delete from sessions where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        commit(tx).await?;
        Ok(deleted.rows_affected() > 0)
    }

    async fn set_active_agent(&self, lease: &Lease, agent: &str) -> Result<(), FenceError> {
        let (mut tx, mut session, _, now) = self.leased(lease).await?;
        session.active_agent = agent.to_string();
        session.updated_at = session.updated_at.max(now);
        write_session(&mut tx, &session).await?;
        Ok(commit(tx).await?)
    }

    async fn set_attachments(
        &self,
        id: &str,
        attachments: &[Attachment],
    ) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut session = session_for(&mut tx, id, "update")
            .await?
            .ok_or_else(|| no_session(id))?;
        session.attachments = attachments.to_vec();
        session.updated_at = session.updated_at.max(now);
        write_session(&mut tx, &session).await?;
        commit(tx).await
    }

    async fn start_run(&self, start: StartRun) -> Result<Lease, StartError> {
        if let Some(error) = self.jti_taken(&start.run_id).await? {
            return Err(error);
        }
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut session = session_for(&mut tx, &start.session, "update")
            .await?
            .ok_or_else(|| no_session(&start.session))?;
        if session.active_run.is_some() {
            if let Some(error) = jti_taken(&mut *tx, &start.run_id).await? {
                tx.rollback().await.map_err(db)?;
                return Err(error);
            }
        }
        let last = last_seq(&mut tx, &start.session).await?;
        let started = ops::start(&mut session, last, &start, now)?;
        if !reserve_jti(
            &mut tx,
            &started.run.id,
            &started.run.id,
            started.run.token_expires_at,
        )
        .await?
        {
            tx.rollback().await.map_err(db)?;
            return Err(self.duplicate_or_used(&start.run_id).await?);
        }
        let inserted = sqlx::query(
            "insert into runs (id, session_id, meta) values ($1, $2, $3) on conflict (id) do nothing",
        )
        .bind(&started.run.id)
        .bind(&started.run.session)
        .bind(jsonb(&started.run)?)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if inserted.rows_affected() == 0 {
            tx.rollback().await.map_err(db)?;
            return Err(self.duplicate_or_used(&start.run_id).await?);
        }
        write_session(&mut tx, &session).await?;
        insert_entries(
            &mut tx,
            &start.session,
            std::slice::from_ref(&started.entry),
        )
        .await?;
        commit(tx).await?;
        Ok(started.lease)
    }

    async fn append(&self, lease: &Lease, entries: &[Entry]) -> Result<(), FenceError> {
        let mut tx = self.begin().await?;
        let session = session_for(&mut tx, &lease.session, "share")
            .await?
            .ok_or(FenceError::LeaseLost)?;
        ops::fence(&session, lease)?;
        let last = last_seq(&mut tx, &lease.session).await?;
        check_batch(lease, last, entries)?;
        insert_entries(&mut tx, &lease.session, entries).await?;
        Ok(commit(tx).await?)
    }

    async fn renew(&self, lease: &Lease) -> Result<Renewal, FenceError> {
        let (mut tx, mut session, run, now) = self.leased(lease).await?;
        let renewal = ops::renew(&mut session, &run, lease, now)?;
        write_session(&mut tx, &session).await?;
        commit(tx).await?;
        Ok(renewal)
    }

    async fn end_run(&self, lease: &Lease, ended: RunEnded) -> Result<(), FenceError> {
        let (mut tx, mut session, mut run, now) = self.leased(lease).await?;
        let messages = messages_of(&mut tx, &run.id).await?;
        let last = last_seq(&mut tx, &lease.session).await?;
        let entry = ops::finish(&mut session, &mut run, last, messages, ended, now);
        write_session(&mut tx, &session).await?;
        write_run(&mut tx, &run).await?;
        insert_entries(&mut tx, &lease.session, &[entry]).await?;
        Ok(commit(tx).await?)
    }

    async fn request_cancel(&self, run: &str, by: &str) -> Result<CancelOutcome, StoreError> {
        let session_id = self.existing_run(run).await?.ok_or_else(|| no_run(run))?;
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut session = session_for(&mut tx, &session_id, "update")
            .await?
            .ok_or_else(|| no_session(&session_id))?;
        let mut meta = run_in(&mut tx, run).await?.ok_or_else(|| no_run(run))?;
        let messages = messages_of(&mut tx, run).await?;
        let last = last_seq(&mut tx, &session_id).await?;
        let cancel = ops::cancel(&mut session, &mut meta, last, messages, by, now);
        let outcome = cancel.outcome();
        match cancel {
            ops::Cancel::NotRunning => {}
            ops::Cancel::Flag => write_run(&mut tx, &meta).await?,
            ops::Cancel::End(entries) => {
                write_run(&mut tx, &meta).await?;
                write_session(&mut tx, &session).await?;
                insert_entries(&mut tx, &session_id, &entries).await?;
            }
        }
        commit(tx).await?;
        Ok(outcome)
    }

    async fn reap_expired(&self, limit: usize) -> Result<Vec<Reaped>, StoreError> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut reaped = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        while reaped.len() < limit {
            let skipped = seen.len() - reaped.len();
            let wanted = (limit - reaped.len()).max(skipped);
            let rows: Vec<(String, Value)> = sqlx::query_as(
                "select id, meta from sessions where active_run is not null and lease_holder is not null and (lease_expires_at is null or lease_expires_at <= $1) and not (id = any($3)) order by lease_expires_at nulls first, id limit $2 for update skip locked",
            )
            .bind(now)
            .bind(bound(wanted))
            .bind(&seen)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
            let full = rows.len() >= wanted;
            for (id, meta) in rows {
                if reaped.len() == limit {
                    break;
                }
                let active = readable_active_run(&mut tx, &id, meta).await?;
                seen.push(id);
                let Some((mut session, mut run)) = active else {
                    continue;
                };
                let messages = messages_of(&mut tx, &run.id).await?;
                let last = last_seq(&mut tx, &session.id).await?;
                if let Some((entry, done)) = ops::reap(&mut session, &mut run, last, messages, now)
                {
                    write_session(&mut tx, &session).await?;
                    write_run(&mut tx, &run).await?;
                    insert_entries(&mut tx, &session.id, &[entry]).await?;
                    reaped.push(done);
                }
            }
            if !full {
                break;
            }
        }
        commit(tx).await?;
        Ok(reaped)
    }

    async fn requeue(&self, lease: &Lease, reason: &str) -> Result<(), FenceError> {
        let (mut tx, mut session, mut run, now) = self.leased(lease).await?;
        let last = last_seq(&mut tx, &lease.session).await?;
        let entry = ops::requeue(&mut session, &mut run, last, reason, false, now);
        write_session(&mut tx, &session).await?;
        write_run(&mut tx, &run).await?;
        insert_entries(&mut tx, &lease.session, &[entry]).await?;
        Ok(commit(tx).await?)
    }

    async fn suspend(&self, lease: &Lease, question: &Question) -> Result<(), FenceError> {
        let (mut tx, mut session, mut run, now) = self.leased(lease).await?;
        let last = last_seq(&mut tx, &lease.session).await?;
        let entry = ops::suspend(&mut session, &mut run, last, question, now);
        write_session(&mut tx, &session).await?;
        write_run(&mut tx, &run).await?;
        insert_entries(&mut tx, &lease.session, &[entry]).await?;
        Ok(commit(tx).await?)
    }

    async fn answer(&self, run: &str, answer: &Answer) -> Result<AnswerOutcome, StoreError> {
        let session_id = self.existing_run(run).await?.ok_or_else(|| no_run(run))?;
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut session = session_for(&mut tx, &session_id, "update")
            .await?
            .ok_or_else(|| no_session(&session_id))?;
        let mut meta = run_in(&mut tx, run).await?.ok_or_else(|| no_run(run))?;
        if let Some(jti) = &answer.jti {
            if jti_taken(&mut *tx, jti).await?.is_some() {
                tx.rollback().await.map_err(db)?;
                return Ok(AnswerOutcome::JtiUsed);
            }
        }
        let last = last_seq(&mut tx, &session_id).await?;
        let entry = match ops::answer(&mut session, &mut meta, last, answer, now) {
            Ok(entry) => entry,
            Err(outcome) => {
                tx.rollback().await.map_err(db)?;
                return Ok(outcome);
            }
        };
        if let Some(jti) = &answer.jti {
            if !reserve_jti(&mut tx, jti, &meta.id, answer.token_expires_at).await? {
                tx.rollback().await.map_err(db)?;
                return Ok(AnswerOutcome::JtiUsed);
            }
        }
        write_run(&mut tx, &meta).await?;
        write_session(&mut tx, &session).await?;
        insert_entries(&mut tx, &session_id, &[entry]).await?;
        commit(tx).await?;
        Ok(AnswerOutcome::Queued)
    }

    async fn claim_queued(
        &self,
        holder: &str,
        limit: usize,
        skip_tenants: &[String],
    ) -> Result<Vec<Claimed>, StoreError> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        let mut claimed = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        while claimed.len() < limit {
            let skipped = seen.len() - claimed.len();
            let wanted = (limit - claimed.len()).max(skipped);
            let rows: Vec<(String, Value)> = sqlx::query_as(
                "select s.id, s.meta from runs r join sessions s on s.id = r.session_id and s.active_run = r.id where r.meta->>'status' = 'queued' and s.lease_holder is null and not (s.tenant = any($1)) and not (s.id = any($3)) order by s.updated_at, s.id limit $2 for update of s skip locked",
            )
            .bind(skip_tenants)
            .bind(bound(wanted))
            .bind(&seen)
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
            let full = rows.len() >= wanted;
            for (id, meta) in rows {
                if claimed.len() == limit {
                    break;
                }
                let active = readable_active_run(&mut tx, &id, meta).await?;
                seen.push(id);
                let Some((mut session, mut run)) = active else {
                    continue;
                };
                let last = last_seq(&mut tx, &session.id).await?;
                if let Some((entry, lease)) = ops::resume(&mut session, &mut run, last, holder, now)
                {
                    write_session(&mut tx, &session).await?;
                    write_run(&mut tx, &run).await?;
                    insert_entries(&mut tx, &session.id, &[entry]).await?;
                    claimed.push(Claimed {
                        lease,
                        run: run.value,
                    });
                }
            }
            if !full {
                break;
            }
        }
        commit(tx).await?;
        Ok(claimed)
    }

    async fn get_run(&self, id: &str) -> Result<Option<RunMeta>, StoreError> {
        self.ready().await?;
        let row: Option<Value> = sqlx::query_scalar("select meta from runs where id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.map(|meta| serde_json::from_value(meta).map_err(json))
            .transpose()
    }

    async fn jti_used(&self, jti: &str) -> Result<bool, StoreError> {
        Ok(self.jti_taken(jti).await?.is_some())
    }

    async fn load_entries(
        &self,
        session: &str,
        after: Option<u64>,
    ) -> Result<Vec<Entry>, StoreError> {
        self.ready().await?;
        let rows: Vec<Value> = sqlx::query_scalar(
            "select entry from entries where session_id = $1 and seq > $2 order by seq",
        )
        .bind(session)
        .bind(after.unwrap_or(0) as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|entry| serde_json::from_value(entry).map_err(json))
            .collect()
    }

    async fn append_spans(&self, session: &str, spans: &[Span]) -> Result<(), StoreError> {
        let mut tx = self.begin().await?;
        session_for(&mut tx, session, "share")
            .await?
            .ok_or_else(|| no_session(session))?;
        if !spans.is_empty() {
            let rows = spans.iter().map(jsonb).collect::<Result<Vec<_>, _>>()?;
            let mut insert = QueryBuilder::<Postgres>::new("insert into spans (session_id, span) ");
            insert.push_values(rows, |mut row, span| {
                row.push_bind(session).push_bind(span);
            });
            insert.build().execute(&mut *tx).await.map_err(db)?;
        }
        commit(tx).await
    }

    async fn load_spans(&self, session: &str) -> Result<Vec<Span>, StoreError> {
        self.ready().await?;
        let rows: Vec<Value> =
            sqlx::query_scalar("select span from spans where session_id = $1 order by ord")
                .bind(session)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        rows.into_iter()
            .map(|span| serde_json::from_value(span).map_err(json))
            .collect()
    }

    async fn record_tool_shape(
        &self,
        tool: &str,
        schema: &Value,
        example: &Value,
    ) -> Result<(), StoreError> {
        self.ready().await?;
        sqlx::query(
            "insert into tool_shapes (tool, schema, example, seen_count) values ($1, $2, $3, 1) on conflict (tool) do update set schema = excluded.schema, example = excluded.example, seen_count = tool_shapes.seen_count + 1",
        )
        .bind(sanitize_text(tool))
        .bind(jsonb(schema)?)
        .bind(jsonb(example)?)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn tool_shapes(&self) -> Result<Vec<ToolShape>, StoreError> {
        self.ready().await?;
        let rows = sqlx::query("select tool, schema, example, seen_count from tool_shapes")
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        rows.into_iter()
            .map(|row| {
                Ok(ToolShape {
                    tool: row.try_get("tool").map_err(db)?,
                    schema: row.try_get("schema").map_err(db)?,
                    example: row.try_get("example").map_err(db)?,
                    seen_count: row.try_get("seen_count").map_err(db)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{jsonb, sanitize_text};
    use serde_json::json;

    #[test]
    fn sanitize_text_replaces_nul_with_replacement_char() {
        assert_eq!(sanitize_text("plain").as_ref(), "plain");
        assert_eq!(
            sanitize_text("a\0b\0\0c").as_ref(),
            "a\u{FFFD}b\u{FFFD}\u{FFFD}c"
        );
        assert_eq!(sanitize_text("\\u0000").as_ref(), "\\u0000");
    }

    #[test]
    fn jsonb_replaces_nul_in_nested_strings_arrays_and_object_keys() {
        let input = json!({
            "plain": "ok",
            "literal_escape": "\\u0000",
            "num": 42,
            "flag": true,
            "empty": null,
            "bad\0key": {
                "nested": ["a\0b", {"inner\0": "x\0\0y"}]
            }
        });
        let sanitized = jsonb(&input).unwrap();
        assert_eq!(
            sanitized,
            json!({
                "plain": "ok",
                "literal_escape": "\\u0000",
                "num": 42,
                "flag": true,
                "empty": null,
                "bad\u{FFFD}key": {
                    "nested": ["a\u{FFFD}b", {"inner\u{FFFD}": "x\u{FFFD}\u{FFFD}y"}]
                }
            })
        );
    }
}
