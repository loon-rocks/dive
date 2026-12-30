use crate::cancel::CancelHandle;
use dive_core::store::{
    EntryBody, EntryHook, FenceError, Lease, NewEntry, RunEnded, StartError, StartRun, Store,
    LEASE_RENEW_EVERY, LEASE_SELF_STOP_AFTER, RUN_AUTHOR,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub const BATCH_WINDOW: Duration = Duration::from_millis(15);

pub const BATCH_MAX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batching {
    pub window: Duration,
    pub max: usize,
}

impl Batching {
    pub const IMMEDIATE: Batching = Batching {
        window: Duration::ZERO,
        max: BATCH_MAX,
    };

    pub const POOLED: Batching = Batching {
        window: BATCH_WINDOW,
        max: BATCH_MAX,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseTiming {
    pub renew_every: Duration,
    pub self_stop_after: Duration,
}

impl LeaseTiming {
    pub const STANDARD: LeaseTiming = LeaseTiming {
        renew_every: LEASE_RENEW_EVERY,
        self_stop_after: LEASE_SELF_STOP_AFTER,
    };
}

pub fn holder() -> &'static str {
    static HOLDER: OnceLock<String> = OnceLock::new();
    HOLDER.get_or_init(|| {
        let host = crate::identity::hostname().unwrap_or_else(|| "localhost".to_string());
        let tag = uuid::Uuid::new_v4().simple().to_string();
        format!("{host}:{}:{}", std::process::id(), &tag[..8])
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "lost connection to the shared store ({reason}); the run was stopped after entry {last_seq}"
)]
pub struct StoreLost {
    pub run: String,
    pub session: String,
    pub last_seq: u64,
    pub reason: String,
}

enum End {
    Ended(RunEnded),
    Requeued(String),
    Suspended(Box<dive_core::store::Question>),
}

enum Op {
    Entry(Box<dive_core::store::Entry>),
    Agent(String),
    Finish(End, oneshot::Sender<Result<(), FenceError>>),
}

struct Shared {
    run: String,
    session: String,
    stopped: AtomicBool,
    written: AtomicU64,
    lost: Mutex<Option<String>>,
    next: Mutex<u64>,
    tx: mpsc::UnboundedSender<Op>,
    cancel: Option<CancelHandle>,
    saw_cancel: AtomicBool,
    cancel_by: Mutex<Option<String>>,
}

impl Shared {
    fn push(&self, entry: NewEntry) -> Option<u64> {
        if self.stopped.load(Ordering::SeqCst) {
            return None;
        }
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let seq = *next;
        let at = chrono::Utc::now().timestamp_millis();
        self.tx
            .send(Op::Entry(Box::new(entry.into_entry(seq, &self.run, at))))
            .ok()?;
        *next += 1;
        Some(seq)
    }

    fn stop(&self, why: &str) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            tracing::warn!(run = %self.run, "stopping the run: {why}");
            *self.lost.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.to_string());
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
        }
    }

    fn lost(&self) -> Option<StoreLost> {
        let reason = self
            .lost
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        Some(StoreLost {
            run: self.run.clone(),
            session: self.session.clone(),
            last_seq: self.written.load(Ordering::SeqCst),
            reason,
        })
    }

    fn cancel_seen(&self, by: Option<String>) {
        if self.saw_cancel.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.cancel_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(by.unwrap_or_default());
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    fn record_cancel(&self) {
        let by = self
            .cancel_by
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(by) = by {
            self.push(NewEntry::new(RUN_AUTHOR, EntryBody::CancelRequested { by }));
        }
    }
}

pub struct RunWriter {
    shared: Arc<Shared>,
    session: String,
    renewer: JoinHandle<()>,
}

impl RunWriter {
    pub async fn start(
        store: Arc<dyn Store>,
        start: StartRun,
        cancel: Option<CancelHandle>,
    ) -> Result<Self, StartError> {
        Self::start_with(
            store,
            start,
            cancel,
            Batching::IMMEDIATE,
            LeaseTiming::STANDARD,
        )
        .await
    }

    pub async fn start_with(
        store: Arc<dyn Store>,
        start: StartRun,
        cancel: Option<CancelHandle>,
        batching: Batching,
        timing: LeaseTiming,
    ) -> Result<Self, StartError> {
        let acquired = tokio::time::Instant::now();
        let lease = store.start_run(start).await?;
        Ok(Self::holding(
            store, lease, acquired, cancel, batching, timing,
        ))
    }

    pub fn resume(
        store: Arc<dyn Store>,
        lease: Lease,
        acquired: tokio::time::Instant,
        cancel: Option<CancelHandle>,
    ) -> Self {
        Self::holding(
            store,
            lease,
            acquired,
            cancel,
            Batching::IMMEDIATE,
            LeaseTiming::STANDARD,
        )
    }

    fn holding(
        store: Arc<dyn Store>,
        lease: Lease,
        acquired: tokio::time::Instant,
        cancel: Option<CancelHandle>,
        batching: Batching,
        timing: LeaseTiming,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            run: lease.run.clone(),
            session: lease.session.clone(),
            stopped: AtomicBool::new(false),
            written: AtomicU64::new(lease.next_seq.saturating_sub(1)),
            lost: Mutex::new(None),
            next: Mutex::new(lease.next_seq),
            tx,
            cancel,
            saw_cancel: AtomicBool::new(false),
            cancel_by: Mutex::new(None),
        });
        if tokio::time::Instant::now() >= acquired + timing.self_stop_after {
            shared.stop("no renewal succeeded in time");
        }
        tokio::spawn(flush(
            Arc::clone(&store),
            lease.clone(),
            Arc::clone(&shared),
            rx,
            batching,
        ));
        let renewer = tokio::spawn(renew(
            store,
            lease.clone(),
            Arc::clone(&shared),
            timing,
            acquired,
        ));
        Self {
            shared,
            session: lease.session,
            renewer,
        }
    }

    pub fn run_id(&self) -> &str {
        &self.shared.run
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn stopped(&self) -> bool {
        self.shared.stopped.load(Ordering::SeqCst)
    }

    pub fn lost(&self) -> Option<StoreLost> {
        self.shared.lost()
    }

    pub fn cancel_requested(&self) -> bool {
        self.shared.saw_cancel.load(Ordering::SeqCst)
    }

    pub fn push(&self, entry: NewEntry) -> Option<u64> {
        self.shared.push(entry)
    }

    pub fn hook(&self) -> EntryHook {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |entry| shared.push(entry))
    }

    pub fn set_agent(&self, agent: &str) {
        if !self.stopped() {
            let _ = self.shared.tx.send(Op::Agent(agent.to_string()));
        }
    }

    pub async fn finish(self, ended: RunEnded) -> Result<(), FenceError> {
        self.close(End::Ended(ended)).await
    }

    pub async fn requeue(self, reason: &str) -> Result<(), FenceError> {
        self.close(End::Requeued(reason.to_string())).await
    }

    pub async fn suspend(self, question: dive_core::store::Question) -> Result<(), FenceError> {
        self.close(End::Suspended(Box::new(question))).await
    }

    async fn close(self, end: End) -> Result<(), FenceError> {
        self.renewer.abort();
        if self.stopped() {
            return Err(FenceError::LeaseLost);
        }
        self.shared.record_cancel();
        let (reply, done) = oneshot::channel();
        self.shared
            .tx
            .send(Op::Finish(end, reply))
            .map_err(|_| FenceError::LeaseLost)?;
        done.await.unwrap_or(Err(FenceError::LeaseLost))
    }
}

impl Drop for RunWriter {
    fn drop(&mut self) {
        self.renewer.abort();
    }
}

async fn flush(
    store: Arc<dyn Store>,
    lease: Lease,
    shared: Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<Op>,
    batching: Batching,
) {
    let mut pending: Option<Op> = None;
    loop {
        let op = match pending.take() {
            Some(op) => op,
            None => match rx.recv().await {
                Some(op) => op,
                None => return,
            },
        };
        match op {
            Op::Entry(entry) => {
                let mut batch = vec![*entry];
                if !batching.window.is_zero() {
                    tokio::time::sleep(batching.window).await;
                }
                while batch.len() < batching.max {
                    match rx.try_recv() {
                        Ok(Op::Entry(entry)) => batch.push(*entry),
                        Ok(other) => {
                            pending = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if shared.stopped.load(Ordering::SeqCst) {
                    continue;
                }
                match store.append(&lease, &batch).await {
                    Ok(()) => {
                        if let Some(last) = batch.last() {
                            shared.written.fetch_max(last.seq, Ordering::SeqCst);
                        }
                    }
                    Err(FenceError::LeaseLost) => shared.stop("its lease was lost"),
                    Err(FenceError::Store(e)) => {
                        shared.stop(&format!("an append failed: {e}"));
                    }
                }
            }
            Op::Agent(agent) => {
                if shared.stopped.load(Ordering::SeqCst) {
                    continue;
                }
                match store.set_active_agent(&lease, &agent).await {
                    Ok(()) => {}
                    Err(FenceError::LeaseLost) => shared.stop("its lease was lost"),
                    Err(FenceError::Store(e)) => {
                        tracing::warn!(error = %e, "couldn't record the active agent");
                    }
                }
            }
            Op::Finish(end, reply) => {
                let result = if shared.stopped.load(Ordering::SeqCst) {
                    Err(FenceError::LeaseLost)
                } else {
                    match end {
                        End::Ended(ended) => store.end_run(&lease, ended).await,
                        End::Requeued(reason) => store.requeue(&lease, &reason).await,
                        End::Suspended(question) => store.suspend(&lease, &question).await,
                    }
                };
                shared.stopped.store(true, Ordering::SeqCst);
                let _ = reply.send(result);
                return;
            }
        }
    }
}

async fn renew(
    store: Arc<dyn Store>,
    lease: Lease,
    shared: Arc<Shared>,
    timing: LeaseTiming,
    acquired: tokio::time::Instant,
) {
    let mut last_ok = acquired;
    let mut next_attempt = acquired + timing.renew_every;
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let deadline = last_ok + timing.self_stop_after;
        tokio::time::sleep_until(next_attempt.min(deadline)).await;
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let attempt = tokio::time::Instant::now();
        if attempt >= deadline {
            shared.stop("no renewal succeeded in time");
            return;
        }
        match tokio::time::timeout_at(deadline, store.renew(&lease)).await {
            Ok(Ok(renewal)) => {
                last_ok = attempt;
                next_attempt = attempt + timing.renew_every;
                if renewal.cancel_requested {
                    shared.cancel_seen(renewal.cancel_by);
                }
            }
            Ok(Err(FenceError::LeaseLost)) => {
                shared.stop("its lease was lost");
                return;
            }
            Ok(Err(FenceError::Store(e))) => {
                tracing::warn!(error = %e, "couldn't renew the run's lease");
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    shared.stop("no renewal succeeded in time");
                    return;
                }
                next_attempt = now + timing.renew_every;
            }
            Err(_) => {
                shared.stop("no renewal succeeded in time");
                return;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use dive_core::run::Identity;
    use dive_core::store::*;
    use dive_llm::types::ChatMessage;
    use dive_store::MemoryStore;
    use serde_json::{json, Value};

    fn identity() -> Identity {
        Identity {
            user: "ada".into(),
            tenant: "local".into(),
            deployment: "cli".into(),
            environment: "local".into(),
        }
    }

    pub(crate) fn starting(run: &str, session: &str) -> StartRun {
        StartRun {
            run_id: run.to_string(),
            session: session.to_string(),
            kind: SessionKind::Chat,
            holder: holder().to_string(),
            token_expires_at: None,
            resumable: false,
            token: None,
            started: RunStarted {
                input: json!("hi"),
                identity: identity(),
                trace_id: None,
                plan: None,
                synthetic: false,
                catalog: None,
            },
        }
    }

    async fn session(store: &dyn Store) -> String {
        store
            .create_session(NewSession::chat("t", "chat", &identity()))
            .await
            .unwrap()
            .id
    }

    fn kind(entry: &Entry) -> String {
        serde_json::to_value(entry).unwrap()["kind"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_writer_numbers_entries_in_arrival_order_and_writes_each_at_once() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let id = session(store.as_ref()).await;
        let writer = RunWriter::start(store.clone(), starting("r1", &id), None)
            .await
            .unwrap();
        let hook = writer.hook();
        assert_eq!(
            hook(NewEntry::message("user", ChatMessage::user("one"))),
            Some(2)
        );
        assert_eq!(
            writer.push(NewEntry::message("chat", ChatMessage::user("two"))),
            Some(3)
        );
        settle().await;
        let written = store.load_entries(&id, None).await.unwrap();
        assert_eq!(written.len(), 3);
        writer.finish(RunEnded::completed(None)).await.unwrap();
        let written = store.load_entries(&id, None).await.unwrap();
        let summary: Vec<(u64, String)> = written
            .iter()
            .map(|entry| (entry.seq, kind(entry)))
            .collect();
        assert_eq!(
            summary,
            [
                (1, "run_started".to_string()),
                (2, "message".to_string()),
                (3, "message".to_string()),
                (4, "run_ended".to_string())
            ]
        );
    }

    pub(crate) struct Flaky {
        inner: MemoryStore,
        cut: AtomicBool,
        appends_left: std::sync::atomic::AtomicUsize,
        load_failures: std::sync::atomic::AtomicUsize,
        start_delay: Mutex<Duration>,
        renew_delay: Mutex<Duration>,
        claim_delay: Mutex<Duration>,
        renews: std::sync::atomic::AtomicUsize,
    }

    impl Flaky {
        pub(crate) fn new() -> Self {
            Self::refusing_after(usize::MAX)
        }

        pub(crate) fn refusing_after(appends: usize) -> Self {
            Self::wrapping(MemoryStore::new(), appends)
        }

        fn timed(origin: tokio::time::Instant) -> Self {
            let store = MemoryStore::with_clock(Arc::new(move || {
                1_000_000 + origin.elapsed().as_millis() as i64
            }));
            Self::wrapping(store, usize::MAX)
        }

        fn wrapping(inner: MemoryStore, appends: usize) -> Self {
            Self {
                inner,
                cut: AtomicBool::new(false),
                appends_left: std::sync::atomic::AtomicUsize::new(appends),
                load_failures: std::sync::atomic::AtomicUsize::new(0),
                start_delay: Mutex::new(Duration::ZERO),
                renew_delay: Mutex::new(Duration::ZERO),
                claim_delay: Mutex::new(Duration::ZERO),
                renews: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        pub(crate) fn fail_loads(&self, count: usize) {
            self.load_failures.store(count, Ordering::SeqCst);
        }

        fn set_start_delay(&self, delay: Duration) {
            *self.start_delay.lock().unwrap_or_else(|e| e.into_inner()) = delay;
        }

        fn set_renew_delay(&self, delay: Duration) {
            *self.renew_delay.lock().unwrap_or_else(|e| e.into_inner()) = delay;
        }

        fn set_claim_delay(&self, delay: Duration) {
            *self.claim_delay.lock().unwrap_or_else(|e| e.into_inner()) = delay;
        }

        fn refusing(&self) -> bool {
            self.appends_left.load(Ordering::SeqCst) == 0
        }
    }

    #[async_trait]
    impl Store for Flaky {
        async fn create_session(&self, new: NewSession) -> Result<SessionMeta, StoreError> {
            self.inner.create_session(new).await
        }
        async fn get_session(&self, id: &str) -> Result<Option<SessionMeta>, StoreError> {
            self.inner.get_session(id).await
        }
        async fn list_sessions(
            &self,
            filter: &SessionFilter,
            page: Page,
        ) -> Result<SessionPage, StoreError> {
            self.inner.list_sessions(filter, page).await
        }
        async fn session_origins(
            &self,
            tenant: &str,
            kind: Option<SessionKind>,
        ) -> Result<Vec<SessionOrigin>, StoreError> {
            self.inner.session_origins(tenant, kind).await
        }
        async fn delete_session(&self, id: &str) -> Result<bool, StoreError> {
            self.inner.delete_session(id).await
        }
        async fn set_active_agent(&self, lease: &Lease, agent: &str) -> Result<(), FenceError> {
            self.inner.set_active_agent(lease, agent).await
        }
        async fn set_attachments(
            &self,
            id: &str,
            attachments: &[Attachment],
        ) -> Result<(), StoreError> {
            self.inner.set_attachments(id, attachments).await
        }
        async fn start_run(&self, start: StartRun) -> Result<Lease, StartError> {
            let result = self.inner.start_run(start).await;
            let delay = *self.start_delay.lock().unwrap_or_else(|e| e.into_inner());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            result
        }
        async fn append(&self, lease: &Lease, entries: &[Entry]) -> Result<(), FenceError> {
            if self.cut.load(Ordering::SeqCst) {
                return std::future::pending().await;
            }
            let spent =
                self.appends_left
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        if left == usize::MAX {
                            Some(left)
                        } else {
                            left.checked_sub(1)
                        }
                    });
            if spent.is_err() {
                return Err(FenceError::LeaseLost);
            }
            self.inner.append(lease, entries).await
        }
        async fn renew(&self, lease: &Lease) -> Result<Renewal, FenceError> {
            if self.cut.load(Ordering::SeqCst) {
                return std::future::pending().await;
            }
            if self.refusing() {
                return Err(FenceError::LeaseLost);
            }
            let result = self.inner.renew(lease).await;
            let delay = *self.renew_delay.lock().unwrap_or_else(|e| e.into_inner());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if result.is_ok() {
                self.renews.fetch_add(1, Ordering::SeqCst);
            }
            result
        }
        async fn end_run(&self, lease: &Lease, ended: RunEnded) -> Result<(), FenceError> {
            self.inner.end_run(lease, ended).await
        }
        async fn request_cancel(&self, run: &str, by: &str) -> Result<CancelOutcome, StoreError> {
            self.inner.request_cancel(run, by).await
        }
        async fn reap_expired(&self, limit: usize) -> Result<Vec<Reaped>, StoreError> {
            self.inner.reap_expired(limit).await
        }
        async fn requeue(&self, lease: &Lease, reason: &str) -> Result<(), FenceError> {
            self.inner.requeue(lease, reason).await
        }
        async fn suspend(
            &self,
            lease: &Lease,
            question: &dive_core::store::Question,
        ) -> Result<(), FenceError> {
            self.inner.suspend(lease, question).await
        }
        async fn answer(
            &self,
            run: &str,
            answer: &dive_core::store::Answer,
        ) -> Result<dive_core::store::AnswerOutcome, StoreError> {
            self.inner.answer(run, answer).await
        }
        async fn claim_queued(
            &self,
            holder: &str,
            limit: usize,
            skip_tenants: &[String],
        ) -> Result<Vec<Claimed>, StoreError> {
            let result = self.inner.claim_queued(holder, limit, skip_tenants).await;
            let delay = *self.claim_delay.lock().unwrap_or_else(|e| e.into_inner());
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            result
        }
        async fn get_run(&self, id: &str) -> Result<Option<RunMeta>, StoreError> {
            self.inner.get_run(id).await
        }
        async fn jti_used(&self, jti: &str) -> Result<bool, StoreError> {
            self.inner.jti_used(jti).await
        }
        async fn load_entries(
            &self,
            session: &str,
            after: Option<u64>,
        ) -> Result<Vec<Entry>, StoreError> {
            let failed =
                self.load_failures
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    });
            if failed.is_ok() {
                return Err(StoreError("transient read error".to_string()));
            }
            self.inner.load_entries(session, after).await
        }
        async fn append_spans(&self, session: &str, spans: &[Span]) -> Result<(), StoreError> {
            self.inner.append_spans(session, spans).await
        }
        async fn load_spans(&self, session: &str) -> Result<Vec<Span>, StoreError> {
            self.inner.load_spans(session).await
        }
        async fn record_tool_shape(
            &self,
            tool: &str,
            schema: &Value,
            example: &Value,
        ) -> Result<(), StoreError> {
            self.inner.record_tool_shape(tool, schema, example).await
        }
        async fn tool_shapes(&self) -> Result<Vec<ToolShape>, StoreError> {
            self.inner.tool_shapes().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_writer_cut_off_from_the_store_stops_its_run_within_25_seconds_and_writes_nothing_more(
    ) {
        let store = Arc::new(Flaky::new());
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        writer.push(NewEntry::message("user", ChatMessage::user("before")));
        settle().await;
        let started = tokio::time::Instant::now();
        store.cut.store(true, Ordering::SeqCst);
        writer.push(NewEntry::message("chat", ChatMessage::user("stuck")));
        while !cancel.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(started.elapsed() <= Duration::from_secs(26));
        }
        assert!(started.elapsed() <= LEASE_SELF_STOP_AFTER + Duration::from_secs(1));
        assert!(writer.stopped());
        let lost = writer
            .lost()
            .expect("the writer records that it lost the store");
        assert_eq!(lost.last_seq, 2);
        assert_eq!(lost.reason, "no renewal succeeded in time");
        store.cut.store(false, Ordering::SeqCst);
        assert_eq!(
            writer.push(NewEntry::message("chat", ChatMessage::user("after"))),
            None
        );
        settle().await;
        assert!(matches!(
            writer.finish(RunEnded::completed(None)).await,
            Err(FenceError::LeaseLost)
        ));
        let written = store.load_entries(&id, None).await.unwrap();
        assert_eq!(written.len(), 2);
    }

    #[tokio::test]
    async fn an_append_that_loses_the_lease_stops_the_run() {
        let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000));
        let clock_now = Arc::clone(&now);
        let store: Arc<dyn Store> = Arc::new(MemoryStore::with_clock(Arc::new(move || {
            clock_now.load(Ordering::SeqCst)
        })));
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        now.fetch_add(LEASE_EXPIRES_AFTER.as_millis() as i64 + 1, Ordering::SeqCst);
        assert_eq!(store.reap_expired(10).await.unwrap().len(), 1);
        writer.push(NewEntry::message("user", ChatMessage::user("late")));
        for _ in 0..100 {
            if cancel.is_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(cancel.is_cancelled());
        assert!(writer.stopped());
        let kinds: Vec<String> = store
            .load_entries(&id, None)
            .await
            .unwrap()
            .iter()
            .map(kind)
            .collect();
        assert_eq!(kinds, ["run_started", "run_ended"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stored_cancel_reaches_the_holder_on_its_next_renewal() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        assert_eq!(
            store.request_cancel("r1", "grace").await.unwrap(),
            CancelOutcome::Signalled
        );
        assert!(!cancel.is_cancelled());
        tokio::time::sleep(LEASE_RENEW_EVERY + Duration::from_millis(10)).await;
        settle().await;
        assert!(cancel.is_cancelled());
        assert!(writer.cancel_requested());
        assert_eq!(writer.lost(), None);
        writer
            .finish(RunEnded::new(RunStatus::Cancelled))
            .await
            .unwrap();
        let entries = store.load_entries(&id, None).await.unwrap();
        let kinds: Vec<String> = entries.iter().map(kind).collect();
        assert_eq!(kinds, ["run_started", "cancel_requested", "run_ended"]);
        assert!(matches!(
            &entries[1].body,
            EntryBody::CancelRequested { by } if by == "grace"
        ));
    }

    #[tokio::test]
    async fn a_refused_append_stops_the_run_and_names_the_last_entry_that_was_written() {
        let store = Arc::new(Flaky::refusing_after(1));
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        assert_eq!(writer.lost(), None);
        writer.push(NewEntry::message("user", ChatMessage::user("kept")));
        settle().await;
        writer.push(NewEntry::message("chat", ChatMessage::user("refused")));
        for _ in 0..100 {
            if cancel.is_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(cancel.is_cancelled());
        let lost = writer
            .lost()
            .expect("the writer records that it lost the store");
        assert_eq!(
            lost,
            StoreLost {
                run: "r1".to_string(),
                session: id.clone(),
                last_seq: 2,
                reason: "its lease was lost".to_string(),
            }
        );
        let written = store.load_entries(&id, None).await.unwrap();
        assert_eq!(written.last().unwrap().seq, lost.last_seq);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_renewal_response_is_timed_from_send_and_stops_before_the_lease_expires() {
        let origin = tokio::time::Instant::now();
        let store = Arc::new(Flaky::timed(origin));
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();

        // Renewal runs in the store at t=10s (setting DB expiry to t=40s),
        // then the response is delayed 8s (> the 5s self-stop margin), arriving at t=18s.
        store.set_renew_delay(Duration::from_secs(8));
        while store.renews.load(Ordering::SeqCst) < 1 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        settle().await;
        assert!(origin.elapsed() >= LEASE_RENEW_EVERY + Duration::from_secs(8));
        assert!(!writer.stopped());

        // Cut off subsequent renewals; the writer must self-stop at t=35s (10s + 25s),
        // 5s before the store's lease expires at t=40s, never overlapping an expired lease.
        store.cut.store(true, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            assert!(
                store.reap_expired(10).await.unwrap().is_empty(),
                "lease expired at {:?} before the writer stopped",
                origin.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(origin.elapsed() <= LEASE_RENEW_EVERY + LEASE_EXPIRES_AFTER);
        }
        assert!(
            origin.elapsed()
                <= LEASE_RENEW_EVERY + LEASE_SELF_STOP_AFTER + Duration::from_millis(200),
            "writer stopped too late at {:?}",
            origin.elapsed()
        );
        assert!(store.reap_expired(10).await.unwrap().is_empty());
        assert!(writer.stopped());
        assert_eq!(
            writer.lost().expect("lost reason recorded").reason,
            "no renewal succeeded in time"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_start_run_response_is_timed_from_send_and_stops_before_the_lease_expires() {
        let origin = tokio::time::Instant::now();
        let store = Arc::new(Flaky::timed(origin));
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();

        // start_run sets the 30s DB lease at t=0s, then the response arrives at t=8s.
        store.set_start_delay(Duration::from_secs(8));
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        assert!(origin.elapsed() >= Duration::from_secs(8));
        assert!(!writer.stopped());

        // Cut off renewals; self-stop must fire at t=25s (not t=33s), before DB expiry at t=30s.
        store.cut.store(true, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            assert!(
                store.reap_expired(10).await.unwrap().is_empty(),
                "lease expired at {:?} before the writer stopped",
                origin.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(origin.elapsed() <= LEASE_EXPIRES_AFTER);
        }
        assert!(
            origin.elapsed() <= LEASE_SELF_STOP_AFTER + Duration::from_millis(200),
            "writer stopped too late at {:?}",
            origin.elapsed()
        );
        assert!(store.reap_expired(10).await.unwrap().is_empty());
        assert!(writer.stopped());
        assert_eq!(
            writer.lost().expect("lost reason recorded").reason,
            "no renewal succeeded in time"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_claim_queued_response_is_timed_from_send_and_stops_before_the_lease_expires() {
        let origin = tokio::time::Instant::now();
        let store = Arc::new(Flaky::timed(origin));
        let id = store
            .create_session(NewSession::plan("p", "plan", &identity()))
            .await
            .unwrap()
            .id;
        let mut start = starting("r1", &id);
        start.kind = SessionKind::Plan;
        start.resumable = true;
        let initial = RunWriter::start(store.clone(), start, None).await.unwrap();
        initial.requeue("draining").await.unwrap();

        // claim_queued sets the 30s DB lease when handled, then the response arrives 8s later.
        store.set_claim_delay(Duration::from_secs(8));
        let claimed_at = tokio::time::Instant::now();
        let claimed = store
            .claim_queued("next-holder", 1, &[])
            .await
            .unwrap()
            .remove(0);
        assert!(claimed_at.elapsed() >= Duration::from_secs(8));

        let cancel = CancelHandle::new();
        let writer = RunWriter::resume(
            store.clone(),
            claimed.lease,
            claimed_at,
            Some(cancel.clone()),
        );
        assert!(!writer.stopped());

        store.cut.store(true, Ordering::SeqCst);
        while !cancel.is_cancelled() {
            assert!(
                store.reap_expired(10).await.unwrap().is_empty(),
                "lease expired at {:?} before the writer stopped",
                claimed_at.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(claimed_at.elapsed() <= LEASE_EXPIRES_AFTER);
        }
        assert!(
            claimed_at.elapsed() <= LEASE_SELF_STOP_AFTER + Duration::from_millis(200),
            "writer stopped too late at {:?}",
            claimed_at.elapsed()
        );
        assert!(store.reap_expired(10).await.unwrap().is_empty());
        assert!(writer.stopped());
        assert_eq!(
            writer.lost().expect("lost reason recorded").reason,
            "no renewal succeeded in time"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_run_slower_than_self_stop_after_stops_immediately() {
        let origin = tokio::time::Instant::now();
        let store = Arc::new(Flaky::timed(origin));
        let id = session(store.as_ref()).await;
        let cancel = CancelHandle::new();

        store.set_start_delay(LEASE_SELF_STOP_AFTER + Duration::from_secs(1));
        let writer = RunWriter::start(store.clone(), starting("r1", &id), Some(cancel.clone()))
            .await
            .unwrap();
        assert!(cancel.is_cancelled());
        assert!(writer.stopped());
        assert_eq!(
            writer.lost().expect("lost reason recorded").reason,
            "no renewal succeeded in time"
        );
        assert_eq!(
            writer.push(NewEntry::message("user", ChatMessage::user("too late"))),
            None
        );
    }
}
