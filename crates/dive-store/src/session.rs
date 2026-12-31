use dive_core::store::{
    answer_entry, ask_entry, cancel_entry, ended_entry, lease_expiry, lost_too_often, messages_in,
    reaped_ending, requeued_entry, resumed_entry, Answer, AnswerOutcome, CancelOutcome, Entry,
    FenceError, Lease, Question, Reaped, Renewal, RunEnded, RunMeta, RunStatus, SessionKind,
    SessionMeta, StartError, StartRun, LOST_REASON, MAX_LOST,
};
use std::sync::Arc;

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn wall_clock() -> Clock {
    Arc::new(|| chrono::Utc::now().timestamp_millis())
}

pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub struct Started {
    pub run: RunMeta,
    pub entry: Entry,
    pub lease: Lease,
}

pub fn start(
    session: &mut SessionMeta,
    last_seq: u64,
    start: &StartRun,
    now: i64,
) -> Result<Started, StartError> {
    if let Some(active_run) = &session.active_run {
        return Err(StartError::Busy {
            active_run: active_run.clone(),
        });
    }
    let seq = last_seq + 1;
    session.active_run = Some(start.run_id.clone());
    session.lease_generation += 1;
    session.lease_holder = Some(start.holder.clone());
    session.lease_expires_at = Some(lease_expiry(now));
    session.updated_at = session.updated_at.max(now);
    Ok(Started {
        run: start.run_meta(seq, now),
        entry: start.first_entry(seq, now),
        lease: start.lease(session.lease_generation, seq),
    })
}

pub fn fence(session: &SessionMeta, lease: &Lease) -> Result<(), FenceError> {
    if session.fences(lease) {
        Ok(())
    } else {
        Err(FenceError::LeaseLost)
    }
}

pub fn renew(
    session: &mut SessionMeta,
    run: &RunMeta,
    lease: &Lease,
    now: i64,
) -> Result<Renewal, FenceError> {
    fence(session, lease)?;
    let expires_at = lease_expiry(now);
    session.lease_expires_at = Some(expires_at);
    Ok(Renewal {
        cancel_requested: run.cancel_requested,
        cancel_by: run.cancel_by.clone(),
        expires_at,
    })
}

pub fn finish(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    messages: u64,
    ended: RunEnded,
    now: i64,
) -> Entry {
    let seq = last_seq + 1;
    let keeps_claim = ended.status == RunStatus::Interrupted;
    run.status = ended.status;
    run.last_seq = Some(seq);
    run.ended_at = Some(now);
    run.token = None;
    run.asking = None;
    session.lease_holder = None;
    session.lease_expires_at = None;
    if keeps_claim {
        session.lease_generation += 1;
    } else {
        session.active_run = None;
    }
    session.message_count += messages;
    session.updated_at = session.updated_at.max(now);
    ended_entry(&run.id, seq, now, ended)
}

pub enum Cancel {
    Flag,
    End(Vec<Entry>),
    NotRunning,
}

impl Cancel {
    pub fn outcome(&self) -> CancelOutcome {
        match self {
            Self::Flag => CancelOutcome::Signalled,
            Self::End(_) => CancelOutcome::Ended,
            Self::NotRunning => CancelOutcome::NotRunning,
        }
    }
}

pub fn cancel(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    messages: u64,
    by: &str,
    now: i64,
) -> Cancel {
    let claimed = session.active_run.as_deref() == Some(run.id.as_str());
    if !claimed
        || !matches!(
            run.status,
            RunStatus::Running | RunStatus::Interrupted | RunStatus::Queued | RunStatus::Suspended
        )
    {
        return Cancel::NotRunning;
    }
    run.cancel_requested = true;
    run.cancel_by = Some(by.to_string());
    if session.held(now) {
        return Cancel::Flag;
    }
    let requested = cancel_entry(&run.id, last_seq + 1, now, by);
    let ended = finish(
        session,
        run,
        last_seq + 1,
        messages,
        RunEnded::new(RunStatus::Cancelled),
        now,
    );
    session.active_run = None;
    Cancel::End(vec![requested, ended])
}

pub fn reap(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    messages: u64,
    now: i64,
) -> Option<(Entry, Reaped)> {
    if !session.lease_expired(now) || session.active_run.as_deref() != Some(run.id.as_str()) {
        return None;
    }
    let resumable = run.resumable && run.kind == SessionKind::Plan;
    let (entry, status) = if resumable && run.lost < MAX_LOST {
        (
            requeue(session, run, last_seq, LOST_REASON, true, now),
            RunStatus::Queued,
        )
    } else {
        let ended = if resumable {
            RunEnded::failed(&lost_too_often())
        } else {
            reaped_ending(run.kind)
        };
        let status = ended.status;
        (finish(session, run, last_seq, messages, ended, now), status)
    };
    Some((
        entry,
        Reaped {
            run: run.id.clone(),
            session: session.id.clone(),
            kind: run.kind,
            status,
        },
    ))
}

pub fn requeue(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    reason: &str,
    lost: bool,
    now: i64,
) -> Entry {
    run.status = RunStatus::Queued;
    if lost {
        run.lost += 1;
    }
    session.lease_holder = None;
    session.lease_expires_at = None;
    session.lease_generation += 1;
    session.updated_at = session.updated_at.max(now);
    requeued_entry(&run.id, last_seq + 1, now, reason, lost)
}

pub fn suspend(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    question: &Question,
    now: i64,
) -> Entry {
    run.status = RunStatus::Suspended;
    run.asking = Some(question.clone());
    session.lease_holder = None;
    session.lease_expires_at = None;
    session.lease_generation += 1;
    session.updated_at = session.updated_at.max(now);
    ask_entry(&run.id, last_seq + 1, now, question)
}

pub fn answer(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    answer: &Answer,
    now: i64,
) -> Result<Entry, AnswerOutcome> {
    if answer
        .jti
        .as_ref()
        .is_some_and(|jti| run.answer_jtis.contains(jti))
    {
        return Err(AnswerOutcome::JtiUsed);
    }
    let waiting = run.status == RunStatus::Suspended
        && session.active_run.as_deref() == Some(run.id.as_str())
        && session.lease_holder.is_none();
    let Some(asking) = run.asking.as_ref().filter(|_| waiting) else {
        return Err(AnswerOutcome::NotAsking);
    };
    if asking.path != answer.path {
        return Err(AnswerOutcome::OtherQuestion(asking.path.clone()));
    }
    run.status = RunStatus::Queued;
    run.asking = None;
    if answer.token.is_some() {
        run.token = answer.token.clone();
    }
    if let Some(expires_at) = answer.token_expires_at {
        run.token_expires_at = Some(
            run.token_expires_at
                .map_or(expires_at, |existing| existing.max(expires_at)),
        );
    }
    if let Some(jti) = &answer.jti {
        run.answer_jtis.push(jti.clone());
    }
    session.updated_at = session.updated_at.max(now);
    Ok(answer_entry(&run.id, last_seq + 1, now, answer))
}

pub fn queued(session: &SessionMeta, run: &RunMeta) -> bool {
    run.status == RunStatus::Queued
        && session.active_run.as_deref() == Some(run.id.as_str())
        && session.lease_holder.is_none()
}

pub fn resume(
    session: &mut SessionMeta,
    run: &mut RunMeta,
    last_seq: u64,
    holder: &str,
    now: i64,
) -> Option<(Entry, Lease)> {
    if !queued(session, run) {
        return None;
    }
    let seq = last_seq + 1;
    run.status = RunStatus::Running;
    session.lease_generation += 1;
    session.lease_holder = Some(holder.to_string());
    session.lease_expires_at = Some(lease_expiry(now));
    session.updated_at = session.updated_at.max(now);
    let lease = Lease {
        session: session.id.clone(),
        run: run.id.clone(),
        generation: session.lease_generation,
        holder: holder.to_string(),
        next_seq: seq + 1,
    };
    Some((
        resumed_entry(&run.id, seq, now, session.lease_generation),
        lease,
    ))
}

pub fn messages_of(entries: &[Entry], run: &str) -> u64 {
    messages_in(entries.iter().filter(|entry| entry.run_id == run))
}
