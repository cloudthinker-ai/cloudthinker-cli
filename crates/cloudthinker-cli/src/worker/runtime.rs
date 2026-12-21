use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::Utc;
use cloudthinker_client::{
    CtError, CtResult,
    worker_api::{
        OperationIssuance, WorkerClient, isolation_unavailable_message, lease_refused,
        outposts_disabled_message,
    },
    worker_types as api,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::background;
use super::executor::WorkdirExecutor;
use super::journal::{self, Delivery, Journal, JournalState, OperationRecord};
use super::telemetry::{self, Fields, Level, WorkerState};
use super::worktree::{self, Workspace};
use crate::engine::output::{self, CheckResult};
use crate::engine::watch::{Poll, WatchConfig, watch};

const WORKER_TRANSPORT_RETRY_TIMEOUT: Duration = Duration::from_secs(60);
const WORKER_HEARTBEAT_RETRY_TIMEOUT: Duration = Duration::from_secs(30);
const WORKER_LEASE_SAFETY_MARGIN: Duration = Duration::from_secs(5);
const GC_EVERY_HEARTBEATS: u32 = 4;
const RECONNECT_MIN_DELAY: Duration = Duration::from_secs(1);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);
const OUTPOSTS_DISABLED_POLL: Duration = Duration::from_secs(60);
const RECONNECT_STABLE_AFTER: Duration = Duration::from_secs(300);
const ABANDONED_JOURNAL_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const OPERATION_UNAVAILABLE_CODE: &str = "EXECUTOR_OPERATION_UNAVAILABLE";
const SAVED_RESULT_RETRY_EVERY: Duration = Duration::from_secs(60);
const SAVED_RESULT_JOURNAL_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const ASSIGNMENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub struct Signals {
    pub drain: CancellationToken,
    pub abort: CancellationToken,
}

pub type RotationFuture = Pin<Box<dyn Future<Output = CtResult<()>> + Send>>;
pub type RotationHook = Arc<dyn Fn() -> RotationFuture + Send + Sync>;

#[derive(Default)]
struct SessionFlags {
    verified: std::sync::atomic::AtomicBool,
    paused: std::sync::atomic::AtomicBool,
}

pub async fn run(
    client: WorkerClient,
    executor: Arc<WorkdirExecutor>,
    registration: api::RegisterWorkerRequest,
    signals: Signals,
    expected_target_id: Uuid,
    rotation: Option<RotationHook>,
) -> CtResult<()> {
    let flags = SessionFlags::default();
    reconnect(
        &signals.drain,
        &flags.paused,
        OUTPOSTS_DISABLED_POLL,
        || {
            session(
                &client,
                &executor,
                &registration,
                &signals,
                expected_target_id,
                &flags,
                rotation.as_ref(),
            )
        },
    )
    .await
}

async fn reconnect<F, Fut>(
    drain: &CancellationToken,
    paused: &std::sync::atomic::AtomicBool,
    poll: Duration,
    mut connect: F,
) -> CtResult<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = CtResult<()>>,
{
    let mut delay = RECONNECT_MIN_DELAY;
    loop {
        let started = Instant::now();
        let error = match connect().await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if let Some(message) = outposts_disabled_message(&error) {
            if !paused.swap(true, std::sync::atomic::Ordering::SeqCst) {
                telemetry::emit(
                    Level::Info,
                    "workers_disabled",
                    Fields::default(),
                    &format!(
                        "Workers are turned off ({}). Waiting; checking every {}s.",
                        output::terminal_text(message),
                        poll.as_secs()
                    ),
                );
            }
            tokio::select! {
                _=drain.cancelled()=>return Ok(()),
                _=tokio::time::sleep(poll)=>{},
            }
            continue;
        }
        let reason = telemetry::poll_error(&error);
        if is_fatal(&error) {
            return Err(error);
        }
        if drain.is_cancelled() {
            return Ok(());
        }
        if started.elapsed() >= RECONNECT_STABLE_AFTER {
            delay = RECONNECT_MIN_DELAY;
        }
        telemetry::set_state(WorkerState::Reconnecting);
        telemetry::emit(
            Level::Info,
            "connection_lost",
            Fields {
                outcome: Some(reason),
                ..Fields::default()
            },
            &format!(
                "Lost the connection to CloudThinker ({error}); reconnecting in {}s.",
                delay.as_secs()
            ),
        );
        tokio::select! {
            _=drain.cancelled()=>return Ok(()),
            _=tokio::time::sleep(delay)=>{},
        }
        delay = (delay * 2).min(RECONNECT_MAX_DELAY);
    }
}

fn is_fatal(error: &CtError) -> bool {
    match error {
        error if lease_refused(error) => false,
        CtError::Api { status, .. } => (400..500).contains(status) && *status != 409,
        error => stops_worker(error),
    }
}

fn stops_worker(error: &CtError) -> bool {
    matches!(
        error,
        CtError::Auth(_)
            | CtError::ObsoleteCredentials { .. }
            | CtError::WorkspaceAccess(_)
            | CtError::WorkerAddress(_)
            | CtError::Usage(_)
            | CtError::Store(_)
    )
}

async fn session(
    client: &WorkerClient,
    executor: &Arc<WorkdirExecutor>,
    registration: &api::RegisterWorkerRequest,
    signals: &Signals,
    expected_target_id: Uuid,
    flags: &SessionFlags,
    rotation: Option<&RotationHook>,
) -> CtResult<()> {
    let shutdown = signals.drain.clone();
    let snapshot = repository_snapshot(executor).await;
    let registration = &api::RegisterWorkerRequest {
        repository: snapshot.clone(),
        ..registration.clone()
    };
    let Some(worker) = until_drained(
        &shutdown,
        retry_transport({
            let client = client.clone();
            let registration = registration.clone();
            move || {
                let client = client.clone();
                let registration = registration.clone();
                async move {
                    client.register(&registration).await.map_err(|error| {
                        match isolation_unavailable_message(&error) {
                            Some(message) => CtError::Usage(message.to_owned()),
                            None => error,
                        }
                    })
                }
            }
        }),
    )
    .await?
    else {
        return Ok(());
    };
    if flags
        .paused
        .swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        telemetry::emit(
            Level::Info,
            "workers_enabled",
            Fields::default(),
            "Workers are turned on again. Resuming.",
        );
    }
    validate_registration_target(expected_target_id, worker.target_id)?;
    let Some(mut deferred) = until_drained(
        &shutdown,
        deliver_saved_results(client, executor, worker.worker_id),
    )
    .await?
    else {
        return Ok(());
    };
    let mut redeliver_at = Instant::now() + SAVED_RESULT_RETRY_EVERY;
    maintain(executor).await;
    let mut check_session = None;
    let mut check_run = None;
    if !flags.verified.load(std::sync::atomic::Ordering::SeqCst) {
        let Some(check) = until_drained(&shutdown, client.conformance(worker.worker_id)).await?
        else {
            return Ok(());
        };
        if !check.complete {
            check_session = Some(check.session_id);
        }
        flags
            .verified
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    if until_drained(
        &shutdown,
        retry_heartbeat({
            let client = client.clone();
            let snapshot = snapshot.clone();
            move || {
                let client = client.clone();
                let snapshot = snapshot.clone();
                async move {
                    client
                        .worker_heartbeat(worker.worker_id, false, snapshot.as_ref(), false)
                        .await
                }
            }
        }),
    )
    .await?
    .is_none()
    {
        return Ok(());
    }
    telemetry::set_state(WorkerState::Online);
    telemetry::poll_ok();
    telemetry::emit(
        Level::Info,
        "worker_online",
        Fields::default(),
        &format!("Worker {} is online.", worker.worker_id),
    );
    let mut tasks = JoinSet::new();
    let permits = Arc::new(Semaphore::new(16));
    let heartbeat_client = client.clone();
    let heartbeat_shutdown = shutdown.clone();
    let heartbeat_executor = executor.clone();
    let heartbeat_rotation = rotation.cloned();
    let mut reported = snapshot
        .as_ref()
        .map(|summary| summary.digest.as_str().to_owned());
    let mut heartbeat = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut ticks: u32 = 0;
        loop {
            tokio::select! {
                _=heartbeat_shutdown.cancelled()=>return Ok(()),
                _=tokio::time::sleep(Duration::from_secs(15))=>{
                    let current = repository_snapshot(&heartbeat_executor).await;
                    let digest = current.as_ref().map(|summary| summary.digest.as_str().to_owned());
                    let full = digest != reported;
                    let retry_client = heartbeat_client.clone();
                    let retry_current = current.clone();
                    let result = retry_heartbeat(move || {
                        let client = retry_client.clone();
                        let current = retry_current.clone();
                        async move {
                            client
                                .worker_heartbeat(worker.worker_id, false, current.as_ref(), full)
                                .await
                        }
                    })
                    .await;
                    result?;
                    reported = digest;
                    if heartbeat_client.rotation_due()
                        && let Some(rotate) = &heartbeat_rotation
                        && let Err(error) = rotate().await
                    {
                        if stops_worker(&error) {
                            return Err(error);
                        }
                        output::warn(&format!(
                            "Could not rotate the Worker credential ({error}); it will be retried."
                        ));
                    }
                    ticks += 1;
                    if ticks.is_multiple_of(GC_EVERY_HEARTBEATS) {
                        maintain(&heartbeat_executor).await;
                    }
                }
            }
        }
    }));
    let stop = CancellationToken::new();
    let mut seen = HashSet::new();
    let outcome = async { 'serve: loop {
        if shutdown.is_cancelled() {break Ok(());}
        tokio::select! {
            _=shutdown.cancelled()=>break Ok(()),
            completed=tasks.join_next(), if !tasks.is_empty()=>{
                match completed {
                    Some(Ok((id,Ok(()))))=>{
                        seen.remove(&id);telemetry::set_active(tasks.len());telemetry::emit(Level::Info,"assignment_finished",Fields{assignment_id:Some(id),..Fields::default()},&format!("Assignment {id} finished."));
                        if check_run==Some(id) {
                            check_run=None;
                            let check=match until_drained(&shutdown, client.conformance(worker.worker_id)).await {
                                Ok(None)=>break Ok(()),
                                Err(error) if stops_worker(&error)=>break Err(error),
                                check=>check,
                            };
                            let result=match &check {
                                Ok(Some(check)) if check.complete=>CheckResult::Verified,
                                Ok(Some(api::WorkerConformancePublic{verification_error:Some(code),..}))=>CheckResult::Failed{code},
                                _=>CheckResult::Unknown,
                            };
                            telemetry::check_finished(id,result);
                        }
                    },
                    Some(Ok((id,Err(error))))=>{seen.remove(&id);telemetry::set_active(tasks.len()); check_run=check_run.filter(|run| *run!=id); if stops_worker(&error) {break Err(error);} telemetry::emit(Level::Warn,"assignment_stopped",Fields{assignment_id:Some(id),outcome:Some("error"),..Fields::default()},&error.to_string());},
                    _=>break Err(CtError::Protocol("worker assignment task stopped".into())),
                }
            }
            pending=retry_transport({
                let retry_client = client.clone();
                move || {
                    let client = retry_client.clone();
                    async move { client.pending(worker.worker_id).await }
                }
            }), if tasks.len()<registration.max_assignments.get() as usize=>{
                let pending=match pending {
                    Ok(pending)=>{telemetry::poll_ok();pending},
                    Err(error)=>break Err(error),
                };
                for assignment in pending {
                    if tasks.len()>=registration.max_assignments.get() as usize {break;}
                    if seen.contains(&assignment.assignment_id) {continue;}
                    match client.claim(worker.worker_id,assignment.assignment_id).await {
                        Ok(lease)=>{
                            seen.insert(lease.assignment_id);
                            if check_session.is_some_and(|session| session==lease.session_id) {
                                check_session=None;
                                check_run=Some(lease.assignment_id);
                                telemetry::check_started(lease.assignment_id);
                            }
                            telemetry::emit(Level::Info,"assignment_claimed",Fields{assignment_id:Some(lease.assignment_id),..Fields::default()},&format!("Assignment {} claimed for session {}.", lease.assignment_id, lease.session_id));
                            let client=client.clone();let executor=executor.clone();let tokens=(stop.child_token(),signals.abort.clone());let permits=permits.clone();
                            tasks.spawn(async move {(lease.assignment_id,serve(client,executor,lease,tokens,permits).await)});
                            telemetry::set_active(tasks.len());
                        }
                        Err(CtError::Api {status:409,detail})=>telemetry::emit(Level::Debug,"assignment_not_claimed",Fields{assignment_id:Some(assignment.assignment_id),..Fields::default()},&format!("Assignment {} was not claimed: {}.", assignment.assignment_id, detail.unwrap_or_default())),
                        Err(error) if error.is_transport()=>telemetry::emit(Level::Warn,"claim_retry",Fields{assignment_id:Some(assignment.assignment_id),..Fields::default()},"Could not pick up a new run; retrying."),
                        Err(error)=>break 'serve Err(error),
                    }
                }
            }
            _=tokio::time::sleep(redeliver_at.saturating_duration_since(Instant::now())), if deferred && tasks.is_empty()=>{
                deferred=match until_drained(&shutdown, deliver_saved_results(client, executor, worker.worker_id)).await {
                    Ok(Some(deferred))=>deferred,
                    Ok(None)=>break Ok(()),
                    Err(error)=>break Err(error),
                };
                redeliver_at=Instant::now()+SAVED_RESULT_RETRY_EVERY;
            }
            result=&mut heartbeat=>break if shutdown.is_cancelled() {Ok(())} else {result.unwrap_or_else(|_|Err(CtError::Protocol("worker heartbeat task stopped".into())))},
        }
    } }.await;
    let draining = shutdown.is_cancelled();
    if draining {
        telemetry::set_state(WorkerState::Draining);
        telemetry::emit(
            Level::Info,
            "worker_draining",
            Fields::default(),
            &format!(
                "Draining {} running operations; press Ctrl-C again to cancel them.",
                executor.running()
            ),
        );
        let _ = client
            .worker_heartbeat(worker.worker_id, true, None, false)
            .await;
    }
    stop.cancel();
    heartbeat.abort();
    let mut outcome = outcome;
    while let Some(result) = tasks.join_next().await {
        if outcome.is_ok() {
            outcome = result
                .map_err(|_| CtError::Protocol("worker drain interrupted".into()))
                .and_then(|(_, result)| result);
        }
    }
    outcome
}

async fn until_drained<T>(
    drain: &CancellationToken,
    work: impl Future<Output = CtResult<T>>,
) -> CtResult<Option<T>> {
    tokio::select! {
        _=drain.cancelled()=>Ok(None),
        result=work=>result.map(Some),
    }
}

async fn repository_snapshot(executor: &Arc<WorkdirExecutor>) -> Option<api::RepositorySummary> {
    if executor.is_drift_runner() {
        return None;
    }
    let path = executor.identity.path.clone();
    let state = tokio::task::spawn_blocking(move || worktree::repository_state(&path))
        .await
        .ok()?;
    Some(api::RepositorySummary {
        branches: state
            .branches
            .iter()
            .filter_map(|name| name.parse().ok())
            .collect(),
        digest: state.digest.parse().ok()?,
        head_branch: state.head_branch.and_then(|name| name.parse().ok()),
        is_git: state.is_git,
    })
}

async fn deliver_saved_results(
    client: &WorkerClient,
    executor: &Arc<WorkdirExecutor>,
    worker: Uuid,
) -> CtResult<bool> {
    let state = executor.identity.state.clone();
    let journals = tokio::task::spawn_blocking(move || journal::with_saved_results(&state))
        .await
        .unwrap_or_default();
    let deadline = Instant::now() + WORKER_TRANSPORT_RETRY_TIMEOUT;
    let mut deferred = false;
    for path in journals {
        let journal = match Journal::open(path.clone()).await {
            Ok(journal) => journal,
            Err(error) => {
                telemetry::emit(
                    Level::Warn,
                    "saved_result_journal_skipped",
                    Fields {
                        assignment_id: path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .and_then(|name| Uuid::parse_str(name).ok()),
                        ..Fields::default()
                    },
                    &format!(
                        "Skipped the receipt journal {} ({error}). Fix or remove it to send its saved result.",
                        path.join("journal.jsonl").display()
                    ),
                );
                continue;
            }
        };
        for record in journal.apply(|j| Ok(j.records())).await? {
            if record.state != JournalState::Terminal || record.issuance().is_none() {
                continue;
            }
            if Instant::now() >= deadline {
                telemetry::emit(
                    Level::Warn,
                    "saved_result_deferred",
                    Fields::default(),
                    "CloudThinker did not take every saved result in time; the Worker sends the rest a minute later while it has no run.",
                );
                return Ok(true);
            }
            let (assignment, operation) = (record.assignment_id, record.operation_id);
            match recover(client, &journal, worker, record, deadline).await {
                Ok(Recovery::Done) => {}
                Ok(Recovery::Gone(error)) => {
                    telemetry::emit(
                        Level::Warn,
                        "saved_result_dropped",
                        Fields {
                            assignment_id: Some(assignment),
                            ..Fields::default()
                        },
                        &format!(
                            "CloudThinker no longer accepts a saved result ({error}); the Worker removed it."
                        ),
                    );
                    journal.apply(move |j| j.acknowledge(operation)).await?;
                }
                Err(error) if !stops_worker(&error) => {
                    deferred = true;
                    telemetry::emit(
                        Level::Warn,
                        "saved_result_failed",
                        Fields {
                            assignment_id: Some(assignment),
                            ..Fields::default()
                        },
                        &format!("Could not send a saved result to CloudThinker ({error})."),
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(deferred)
}

async fn maintain(executor: &Arc<WorkdirExecutor>) {
    executor.containers.reap_idle().await;
    let executor = executor.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let now = SystemTime::now();
        background::gc(&executor.identity, now);
        journal::remove_abandoned(
            &executor.identity.state,
            now,
            ABANDONED_JOURNAL_AGE,
            SAVED_RESULT_JOURNAL_AGE,
        );
        worktree::prune(&executor.identity.state, now, worktree::MAX_IDLE);
    })
    .await;
}

fn validate_registration_target(expected: Uuid, actual: Uuid) -> CtResult<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(CtError::Auth("worker credential target mismatch".into()))
    }
}

async fn serve(
    client: WorkerClient,
    executor: Arc<WorkdirExecutor>,
    lease: api::AssignmentLease,
    tokens: (CancellationToken, CancellationToken),
    permits: Arc<Semaphore>,
) -> CtResult<()> {
    serve_with_idle_timeout(
        client,
        executor,
        lease,
        tokens,
        permits,
        ASSIGNMENT_IDLE_TIMEOUT,
    )
    .await
}

async fn serve_with_idle_timeout(
    client: WorkerClient,
    executor: Arc<WorkdirExecutor>,
    lease: api::AssignmentLease,
    tokens: (CancellationToken, CancellationToken),
    permits: Arc<Semaphore>,
    idle_timeout: Duration,
) -> CtResult<()> {
    let (drain, abort) = tokens;
    let Some(lease) = announce(
        &client,
        lease,
        &drain,
        api::HeartbeatAssignmentRequestState::Starting,
    )
    .await?
    else {
        return Ok(());
    };
    let Some(lease) = announce(
        &client,
        lease,
        &drain,
        api::HeartbeatAssignmentRequestState::Active,
    )
    .await?
    else {
        return Ok(());
    };
    let workspace = workspace_of(&lease);
    let sandboxed = lease_sandboxed(&lease);
    let cancel = abort.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let journal = Journal::open(
        executor
            .identity
            .state
            .join(lease.assignment_id.to_string()),
    )
    .await?;
    if !reconcile(&client, &journal, &lease, &drain).await? {
        return Ok(());
    }
    let Some(lease) = announce(
        &client,
        lease,
        &drain,
        api::HeartbeatAssignmentRequestState::Active,
    )
    .await?
    else {
        return Ok(());
    };
    let isolation = Arc::new(std::sync::RwLock::new(lease.isolation.clone()));
    let renew_client = client.clone();
    let renew_executor = executor.clone();
    let renew_isolation = isolation.clone();
    let initial_lease = lease.clone();
    let renew_cancel = cancel.clone();
    let heartbeat = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut renew_lease = initial_lease;
        loop {
            let renewal_wait = renewal_wait(&renew_lease);
            tokio::select! {
                _=renew_cancel.cancelled()=>return,
                _=tokio::time::sleep(renewal_wait)=>{
                    let retry_client = renew_client.clone();
                    let retry_lease = renew_lease.clone();
                    let result = tokio::select! {
                        _=renew_cancel.cancelled()=>return,
                        result=retry_transport_until(lease_retry_deadline(&renew_lease), move || {
                        let client = retry_client.clone();
                        let lease = retry_lease.clone();
                        async move {
                            client
                                .heartbeat(&lease,api::HeartbeatAssignmentRequestState::Active)
                                .await
                        }
                        })=>result,
                    };
                    match result {
                        Ok(lease) => {
                            if let Some(policy) = &lease.isolation {
                                renew_executor.containers.refresh_allowlist(lease.assignment_id, policy).await;
                            }
                            *renew_isolation.write().unwrap_or_else(std::sync::PoisonError::into_inner) = lease.isolation.clone();
                            renew_lease = lease;
                        }
                        Err(_) => {renew_cancel.cancel();return;}
                    }
                }
            }
        }
    }));
    let mut operations = JoinSet::new();
    let mut active = HashSet::new();
    let mut after = 0;
    let mut last_operation = std::time::Instant::now();
    let mut outcome=async { loop {
        if cancel.is_cancelled() {break stopped(&abort);}
        if drain.is_cancelled() && operations.is_empty() {break Ok(());}
        if operations.is_empty() && last_operation.elapsed() > idle_timeout {
            break Ok(());
        }
        let available = 4 - operations.len();
        tokio::select! {
            _=cancel.cancelled()=>break stopped(&abort),
            completed=operations.join_next(), if !operations.is_empty()=>{
                match completed {
                    Some(Ok((id,Ok(()))))=>{
                        active.remove(&id);
                        last_operation=std::time::Instant::now();
                    },
                    Some(Ok((_,Err(error))))=>break Err(error),
                    _=>break Err(CtError::Protocol("operation task stopped".into())),
                }
            }
            batch=retry_transport({
                let retry_client = client.clone();
                let retry_lease = lease.clone();
                let retry_after = after;
                let retry_batch_size = available as u64;
                move || {
                    let client = retry_client.clone();
                    let lease = retry_lease.clone();
                    async move {
                        client
                            .operations(&lease, retry_after, retry_batch_size)
                            .await
                    }
                }
            }), if !drain.is_cancelled() && operations.len()<4=>{
                let batch=match batch {Ok(batch)=>batch,Err(error)=>break Err(error)};
                if batch.len() > available { break Err(CtError::Protocol("operation batch exceeds available capacity".into())); }
                for envelope in batch {
                    validate(&lease,&envelope)?;
                    if active.contains(&envelope.operation_id) {continue;}
                    let delivery = Delivery::of(&envelope, lease.worker_id);
                    let state=journal.apply(move |j| j.received(delivery)).await?;
                    after=after.max(envelope.operation_sequence as u64);
                    if state==JournalState::Acknowledged {continue;}
                    last_operation=std::time::Instant::now();
                    active.insert(envelope.operation_id);
                    let client=client.clone();let executor=executor.clone();let journal=journal.clone();let cancel=cancel.child_token();let operation_drain=drain.clone();let permits=permits.clone();let workspace=workspace.clone();
                    let policy=isolation.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                    operations.spawn(async move {
                        let permit = tokio::select! {
                            _=cancel.cancelled()=>return (envelope.operation_id,Err(CtError::Protocol("assignment cancelled before dispatch".into()))),
                            permit=permits.acquire_owned()=>permit,
                        };
                        let permit=match permit {Ok(permit)=>permit,Err(_)=>return (envelope.operation_id,Err(CtError::Protocol("worker operation capacity unavailable".into())))};
                        (envelope.operation_id,execute(client,executor,journal,envelope,(lease.worker_id,workspace.as_ref(),sandboxed,policy.as_ref()),(cancel,operation_drain),(state,permit)).await)});
                }
                journal.apply(move |j| j.advance_cursor(j.cursor().max(after))).await?;
            }
            _=tokio::time::sleep(idle_timeout.saturating_sub(last_operation.elapsed())), if operations.is_empty()=>break Ok(()),
        }
    } }.await;
    if outcome.is_err() {
        cancel.cancel();
    }
    while let Some(result) = operations.join_next().await {
        if outcome.is_ok() {
            outcome = result
                .map_err(|_| CtError::Protocol("operation drain interrupted".into()))
                .and_then(|(_, result)| result);
            if outcome.is_err() {
                cancel.cancel();
            }
        }
    }
    cancel.cancel();
    heartbeat.abort();
    executor.containers.forget_assignment(lease.assignment_id);
    let release = client.release(&lease).await;
    settle(
        outcome,
        release,
        &journal,
        executor
            .identity
            .state
            .join(lease.assignment_id.to_string()),
    )
    .await
}

async fn settle(
    outcome: CtResult<()>,
    release: CtResult<()>,
    journal: &Journal,
    path: std::path::PathBuf,
) -> CtResult<()> {
    if outcome.is_err() || release.is_err() {
        return outcome.and(release);
    }
    journal.retire(path).await
}

fn stopped(abort: &CancellationToken) -> CtResult<()> {
    if abort.is_cancelled() {
        Ok(())
    } else {
        Err(CtError::Protocol(
            "assignment lease lost; effects stopped".into(),
        ))
    }
}

async fn announce(
    client: &WorkerClient,
    lease: api::AssignmentLease,
    drain: &CancellationToken,
    state: api::HeartbeatAssignmentRequestState,
) -> CtResult<Option<api::AssignmentLease>> {
    let heartbeat_client = client.clone();
    let heartbeat_lease = lease.clone();
    tokio::select! {
        _=drain.cancelled()=>client.release(&lease).await.map(|()| None),
        result=retry_transport_until(lease_retry_deadline(&lease), move || {
            let client = heartbeat_client.clone();
            let lease = heartbeat_lease.clone();
            async move { client.heartbeat(&lease, state).await }
        })=>result.map(Some),
    }
}

async fn reconcile(
    client: &WorkerClient,
    journal: &Journal,
    lease: &api::AssignmentLease,
    drain: &CancellationToken,
) -> CtResult<bool> {
    for record in journal.apply(|j| Ok(j.records())).await? {
        if record.state == JournalState::Acknowledged {
            continue;
        }
        tokio::select! {
            _=drain.cancelled()=>return client.release(lease).await.map(|()| false),
            result=recover(client, journal, lease.worker_id, record, lease_retry_deadline(lease))=>if let Recovery::Gone(error)=result? {return Err(error);},
        }
    }
    Ok(true)
}

enum Recovery {
    Done,
    Gone(CtError),
}

async fn recover(
    client: &WorkerClient,
    journal: &Journal,
    worker: Uuid,
    record: OperationRecord,
    deadline: Instant,
) -> CtResult<Recovery> {
    let (assignment, operation) = (record.assignment_id, record.operation_id);
    let receipt = match retry_transport_until(deadline, move || {
        client.receipt(worker, assignment, operation)
    })
    .await
    {
        Err(error) if receipt_gone(&error) => return Ok(Recovery::Gone(error)),
        receipt => receipt?,
    };
    if receipt.request_digest != record.digest || receipt.session_id != record.session_id {
        return Ok(Recovery::Gone(CtError::Protocol(
            "worker recovery identity mismatch".into(),
        )));
    }
    if record.state == JournalState::Terminal
        && awaits_result(&receipt)
        && let Some(issuance) = record.issuance()
    {
        return match resend(client, journal, &issuance, deadline).await {
            Err(error) if refused(&error) => {
                telemetry::emit(
                    Level::Warn,
                    "saved_result_refused",
                    Fields {
                        assignment_id: Some(assignment),
                        ..Fields::default()
                    },
                    &format!("CloudThinker did not accept a saved result ({error})."),
                );
                if receipt.state == api::OperationReceiptState::Unknown {
                    journal.apply(move |j| j.acknowledge(operation)).await?;
                }
                Ok(Recovery::Done)
            }
            result => result.map(|()| Recovery::Done),
        };
    }
    if matches!(
        receipt.state,
        api::OperationReceiptState::Succeeded
            | api::OperationReceiptState::Failed
            | api::OperationReceiptState::Cancelled
            | api::OperationReceiptState::Unknown
    ) {
        journal.apply(move |j| j.acknowledge(operation)).await?;
    }
    Ok(Recovery::Done)
}

fn awaits_result(receipt: &api::OperationReceiptPublic) -> bool {
    match receipt.state {
        api::OperationReceiptState::Delivered | api::OperationReceiptState::Running => true,
        api::OperationReceiptState::Unknown => {
            receipt.result.is_none() && receipt.resolution.is_none()
        }
        api::OperationReceiptState::Prepared
        | api::OperationReceiptState::Succeeded
        | api::OperationReceiptState::Failed
        | api::OperationReceiptState::Cancelled => false,
    }
}

async fn resend(
    client: &WorkerClient,
    journal: &Journal,
    issuance: &OperationIssuance<'_>,
    deadline: Instant,
) -> CtResult<()> {
    let operation = issuance.operation;
    let result = journal.apply(move |j| j.result(operation)).await?;
    let receipt = retry_transport_until(deadline, move || {
        client.complete_with_credential(issuance, result.clone())
    })
    .await?;
    if receipt.operation_id != operation || receipt.request_digest != issuance.request_digest {
        return Err(CtError::Protocol("receipt identity mismatch".into()));
    }
    telemetry::emit(
        Level::Debug,
        "saved_result_delivered",
        Fields {
            assignment_id: Some(issuance.assignment),
            operation_id: Some(operation),
            ..Fields::default()
        },
        &format!(
            "Sent a saved result for assignment {}.",
            issuance.assignment
        ),
    );
    journal.apply(move |j| j.acknowledge(operation)).await
}

fn receipt_gone(error: &CtError) -> bool {
    matches!(error, CtError::Api { detail: Some(detail), .. } if detail.starts_with(OPERATION_UNAVAILABLE_CODE))
}

fn refused(error: &CtError) -> bool {
    matches!(error, CtError::Api { status, .. } if (400..500).contains(status))
        && outposts_disabled_message(error).is_none()
}

async fn execute(
    client: WorkerClient,
    executor: Arc<WorkdirExecutor>,
    journal: Journal,
    envelope: api::OperationEnvelope,
    placement: (
        Uuid,
        Option<&Workspace>,
        bool,
        Option<&api::WorkerIsolationPolicy>,
    ),
    tokens: (CancellationToken, CancellationToken),
    admission: (JournalState, OwnedSemaphorePermit),
) -> CtResult<()> {
    let (worker, workspace, sandboxed, isolation) = placement;
    let (cancel, drain) = tokens;
    let (state, permit) = admission;
    let envelope = Arc::new(envelope);
    let operation_id = envelope.operation_id;
    let result = if state == JournalState::Terminal {
        let record = journal
            .apply(move |j| {
                j.records()
                    .into_iter()
                    .find(|r| r.operation_id == operation_id)
                    .ok_or_else(|| CtError::Store("worker receipt journal unavailable".into()))
            })
            .await?;
        if record.fence != envelope.fence_token {
            return Err(CtError::Protocol(
                "terminal receipt belongs to an earlier fence; reconciliation required".into(),
            ));
        }
        journal.apply(move |j| j.result(operation_id)).await?
    } else {
        if state != JournalState::Received {
            return Err(CtError::Protocol(
                "operation may already have executed; reconciliation required".into(),
            ));
        }
        executor.identity.revalidate()?;
        start_operation(&client, worker, &envelope).await?;
        journal.apply(move |j| j.started(operation_id)).await?;
        let result = if cancel.is_cancelled() {
            super::executor::cancelled()?
        } else {
            executor
                .execute(
                    &envelope,
                    cancel,
                    worker,
                    &client,
                    (workspace, sandboxed, isolation),
                )
                .await?
        };
        let durable_result = result.clone();
        journal
            .apply(move |j| j.terminal(operation_id, &durable_result))
            .await?;
        result
    };
    drop(permit);
    let issuance = OperationIssuance::of(worker, &envelope);
    let lease_lost = std::sync::atomic::AtomicBool::new(false);
    let deliver = {
        let (client, envelope, issuance, result, lease_lost) =
            (&client, &*envelope, &issuance, &result, &lease_lost);
        move || async move {
            if !lease_lost.load(std::sync::atomic::Ordering::Relaxed) {
                match client.complete(worker, envelope, result.clone()).await {
                    Err(error) if lease_refused(&error) => {
                        lease_lost.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    receipt => return receipt,
                }
            }
            client
                .complete_with_credential(issuance, result.clone())
                .await
        }
    };
    let receipt = tokio::select! {
        _=async { drain.cancelled().await; tokio::time::sleep(WORKER_TRANSPORT_RETRY_TIMEOUT).await; }=>return Ok(()),
        receipt=retry_transport_until(delivery_deadline(&envelope), deliver)=>receipt?,
    };
    if receipt.operation_id != envelope.operation_id
        || receipt.request_digest != envelope.request_digest
    {
        return Err(CtError::Protocol("receipt identity mismatch".into()));
    }
    journal.apply(move |j| j.acknowledge(operation_id)).await?;
    if receipt.assignment_complete {
        drain.cancel();
    }
    Ok(())
}

async fn start_operation(
    client: &WorkerClient,
    worker: Uuid,
    envelope: &api::OperationEnvelope,
) -> CtResult<()> {
    retry_transport_until(delivery_deadline(envelope), || {
        client.start(worker, envelope)
    })
    .await
}

fn delivery_deadline(envelope: &api::OperationEnvelope) -> Instant {
    let remaining = envelope
        .deadline_at
        .signed_duration_since(Utc::now())
        .to_std()
        .unwrap_or_default();
    Instant::now() + remaining.max(WORKER_TRANSPORT_RETRY_TIMEOUT)
}

fn workspace_of(lease: &api::AssignmentLease) -> Option<Workspace> {
    let mode = lease.workspace_mode.as_ref().filter(|mode| mode.worktree)?;
    Some(Workspace {
        filesystem_id: lease.filesystem_id?,
        base_branch: mode.base_branch.as_str().to_owned(),
    })
}

fn lease_sandboxed(lease: &api::AssignmentLease) -> bool {
    lease.sandbox == Some(true)
}

pub(super) fn script_outside_sandbox(script: &api::ScriptRun) -> bool {
    script.outside_sandbox == Some(true)
}

fn validate(lease: &api::AssignmentLease, envelope: &api::OperationEnvelope) -> CtResult<()> {
    if envelope.protocol_version != 1
        || envelope.assignment_id != lease.assignment_id
        || envelope.session_id != lease.session_id
        || envelope.target_id != lease.target_id
        || envelope.fence_token != lease.fence_token
        || envelope.lease_token != lease.lease_token
        || envelope.operation_sequence < 1
    {
        return Err(CtError::Protocol(
            "worker envelope failed lease validation".into(),
        ));
    }
    Ok(())
}

async fn retry_heartbeat<T, F, Fut>(fetch: F) -> CtResult<T>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = CtResult<T>> + Send + 'static,
    T: Send + 'static,
{
    retry_within(
        fetch,
        &worker_retry_config(WORKER_HEARTBEAT_RETRY_TIMEOUT),
        WORKER_HEARTBEAT_RETRY_TIMEOUT,
        "worker heartbeat retry deadline exceeded",
    )
    .await
}

fn lease_retry_deadline(lease: &api::AssignmentLease) -> Instant {
    let remaining = lease
        .lease_expires_at
        .signed_duration_since(Utc::now())
        .to_std()
        .unwrap_or_default();
    Instant::now() + remaining.saturating_sub(WORKER_LEASE_SAFETY_MARGIN)
}

fn renewal_wait(lease: &api::AssignmentLease) -> Duration {
    Duration::from_secs(15)
        .min(lease_retry_deadline(lease).saturating_duration_since(Instant::now()))
}

async fn retry_transport_until<T, F, Fut>(deadline: Instant, fetch: F) -> CtResult<T>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = CtResult<T>> + Send,
    T: Send,
{
    let remaining = deadline.saturating_duration_since(Instant::now());
    retry_within(
        fetch,
        &worker_retry_config(remaining),
        remaining,
        "worker lease retry deadline exceeded",
    )
    .await
}

async fn retry_transport<T, F, Fut>(fetch: F) -> CtResult<T>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = CtResult<T>> + Send + 'static,
    T: Send + 'static,
{
    retry_within(
        fetch,
        &worker_retry_config(WORKER_TRANSPORT_RETRY_TIMEOUT),
        WORKER_TRANSPORT_RETRY_TIMEOUT,
        "worker transport retry deadline exceeded",
    )
    .await
}

fn worker_retry_config(timeout: Duration) -> WatchConfig {
    WatchConfig {
        max_transport_errors: u32::MAX,
        ..WatchConfig::for_run(timeout)
    }
}

async fn retry_within<T, F, Fut>(
    fetch: F,
    config: &WatchConfig,
    timeout: Duration,
    expired: &'static str,
) -> CtResult<T>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = CtResult<T>> + Send,
    T: Send,
{
    if timeout.is_zero() {
        return Err(CtError::Transport(expired.into()));
    }
    let deadline = Instant::now() + timeout;
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            Err(CtError::Transport(expired.into()))
        }
        result = watch(|| async { fetch().await.map(Poll::Terminal) }, config) => {
            if Instant::now() >= deadline {
                Err(CtError::Transport(expired.into()))
            } else {
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_lost_connection_reconnects_until_the_session_ends_cleanly() {
        let attempts = AtomicUsize::new(0);
        let drain = CancellationToken::new();

        let result = reconnect(
            &drain,
            &AtomicBool::new(false),
            RECONNECT_MIN_DELAY,
            || async {
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => Err(CtError::Transport("connection reset".into())),
                    1 => Err(CtError::Api {
                        status: 503,
                        detail: None,
                    }),
                    2 => Err(CtError::Protocol("worker heartbeat task stopped".into())),
                    _ => Ok(()),
                }
            },
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_revoked_credential_or_replaced_folder_stops_the_worker() {
        for fatal in [
            CtError::Auth("worker credential expired or revoked".into()),
            CtError::WorkspaceAccess("You do not have access to this workspace.".into()),
            CtError::Usage("WORKDIR_IDENTITY_CHANGED".into()),
            CtError::Api {
                status: 404,
                detail: None,
            },
        ] {
            let attempts = AtomicUsize::new(0);
            let mut error = Some(fatal);
            let result = reconnect(
                &CancellationToken::new(),
                &AtomicBool::new(false),
                RECONNECT_MIN_DELAY,
                || {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    let error = error.take();
                    async move { Err(error.unwrap_or(CtError::Transport("again".into()))) }
                },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn turned_off_workers_keep_waiting_and_resume_without_a_restart() {
        let attempts = AtomicUsize::new(0);
        let paused = AtomicBool::new(false);
        let started = tokio::time::Instant::now();

        let result = reconnect(
            &CancellationToken::new(),
            &paused,
            OUTPOSTS_DISABLED_POLL,
            || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt < 3 {
                        Err(CtError::Api {
                            status: 403,
                            detail: Some("EXECUTOR_OUTPOSTS_DISABLED: Workers are off.".into()),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        assert!(paused.load(Ordering::SeqCst));
        assert_eq!(started.elapsed(), OUTPOSTS_DISABLED_POLL * 3);
    }

    #[tokio::test(start_paused = true)]
    async fn another_forbidden_response_still_stops_the_worker() {
        let attempts = AtomicUsize::new(0);
        let result = reconnect(
            &CancellationToken::new(),
            &AtomicBool::new(false),
            OUTPOSTS_DISABLED_POLL,
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(CtError::Api {
                        status: 403,
                        detail: Some("EXECUTOR_TARGET_PRIVATE: no".into()),
                    })
                }
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_request_ends_the_reconnect_wait() {
        let drain = CancellationToken::new();
        let stopping = drain.clone();
        let result = reconnect(&drain, &AtomicBool::new(false), RECONNECT_MIN_DELAY, || {
            stopping.cancel();
            async { Err(CtError::Transport("offline".into())) }
        })
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_failed_release_keeps_the_receipt_journal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state").join("assignment");
        let journal = Journal::open(path.clone()).await.unwrap();

        let result = settle(
            Ok(()),
            Err(CtError::Transport("release unavailable".into())),
            &journal,
            path.clone(),
        )
        .await;
        assert!(matches!(result, Err(CtError::Transport(_))));
        assert!(path.exists());

        let result = settle(
            Err(CtError::Protocol("operation failed".into())),
            Ok(()),
            &journal,
            path.clone(),
        )
        .await;
        assert!(matches!(result, Err(CtError::Protocol(_))));
        assert!(path.exists());

        settle(Ok(()), Ok(()), &journal, path.clone())
            .await
            .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_second_interrupt_ends_the_assignment_without_a_lease_error() {
        let abort = CancellationToken::new();
        assert!(matches!(stopped(&abort), Err(CtError::Protocol(_))));
        abort.cancel();
        assert!(stopped(&abort).is_ok());
    }

    #[tokio::test]
    async fn a_bad_gateway_on_lease_renewal_is_retried_within_the_lease() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let lease = api::AssignmentLease {
            assignment_id: Uuid::new_v4(),
            fence_token: 1,
            lease_expires_at: Utc::now() + chrono::Duration::seconds(60),
            lease_token: "lease".into(),
            session_id: Uuid::new_v4(),
            state: api::AssignmentState::Active,
            target_id: Uuid::new_v4(),
            worker_id: Uuid::new_v4(),
            filesystem_id: None,
            workspace_mode: None,
            sandbox: None,
            isolation: None,
        };
        let body = serde_json::to_string(&lease).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = attempts.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = stream.read(&mut request).await.unwrap();
                let response = if server_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client =
            WorkerClient::new(&format!("http://{address}"), "test-token", "0.8.0").unwrap();

        let renewed = retry_transport_until(lease_retry_deadline(&lease), {
            let lease = lease.clone();
            move || {
                let client = client.clone();
                let lease = lease.clone();
                async move {
                    client
                        .heartbeat(&lease, api::HeartbeatAssignmentRequestState::Active)
                        .await
                }
            }
        })
        .await
        .expect("the lease survives one bad gateway");

        assert_eq!(renewed.assignment_id, lease.assignment_id);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_retries_are_bounded_by_time_not_by_error_count() {
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let result = retry_transport({
            let attempts = attempts.clone();
            move || {
                let attempts = attempts.clone();
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) < 8 {
                        Err(CtError::Transport("offline".into()))
                    } else {
                        Ok(7)
                    }
                }
            }
        })
        .await;

        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn registration_target_must_match_the_saved_credential() {
        let target = Uuid::from_u128(1);
        assert!(validate_registration_target(target, target).is_ok());
        assert!(matches!(
            validate_registration_target(target, Uuid::from_u128(2)),
            Err(CtError::Auth(message)) if message == "worker credential target mismatch"
        ));
    }

    #[tokio::test]
    async fn retries_transport_error_before_returning_success() {
        let attempts = AtomicUsize::new(0);
        let config = WatchConfig {
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
            factor: 1.5,
            jitter: 0.0,
            max_transport_errors: 2,
            overall_timeout: Duration::from_secs(1),
        };
        let result: CtResult<u8> = retry_within(
            || async {
                if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(CtError::Transport("temporary disconnect".into()))
                } else {
                    Ok(42)
                }
            },
            &config,
            Duration::from_secs(1),
            "expired",
        )
        .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_transport_returns_non_transport_error_without_retrying() {
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let result = retry_transport({
            let attempts = attempts.clone();
            move || {
                let attempts = attempts.clone();
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(CtError::Auth("revoked".into()))
                }
            }
        })
        .await;

        assert!(matches!(result, Err(CtError::Auth(_))));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn heartbeat_retry_deadline_returns_transport_error() {
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let config = WatchConfig {
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
            factor: 1.5,
            jitter: 0.0,
            max_transport_errors: 5,
            overall_timeout: Duration::from_secs(1),
        };
        let result = retry_within(
            {
                let attempts = attempts.clone();
                move || {
                    let attempts = attempts.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        Err::<(), _>(CtError::Transport("temporary disconnect".into()))
                    }
                }
            },
            &config,
            Duration::from_millis(5),
            "worker heartbeat retry deadline exceeded",
        )
        .await;

        assert!(matches!(result, Err(CtError::Transport(_))));
        assert!(attempts.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn heartbeat_retries_a_dropped_http_connection() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = attempts.clone();
        let (stop, mut stopped) = oneshot::channel();
        let target_id = Uuid::new_v4();
        let worker_id = Uuid::new_v4();
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break; };
                        let mut request = [0_u8; 8192];
                        if stream.read(&mut request).await.is_err() { continue; }
                        let attempt = server_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt < 3 { continue; }
                        let body = format!(
                            r#"{{"max_assignments":2,"state":"online","target_id":"{target_id}","worker_id":"{worker_id}"}}"#
                        );
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(), body
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                }
            }
        });
        let client =
            WorkerClient::new(&format!("http://{address}"), "test-token", "0.8.0").unwrap();
        let config = WatchConfig {
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
            factor: 1.5,
            jitter: 0.0,
            max_transport_errors: 2,
            overall_timeout: Duration::from_secs(1),
        };
        let result = retry_within(
            {
                let client = client.clone();
                move || {
                    let client = client.clone();
                    async move { client.worker_heartbeat(worker_id, false, None, false).await }
                }
            },
            &config,
            Duration::from_secs(1),
            "worker heartbeat retry deadline exceeded",
        )
        .await;

        assert_eq!(result.unwrap().worker_id, worker_id);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        let _ = stop.send(());
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn start_retries_a_dropped_connection_before_the_job_runs() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = attempts.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut request = [0_u8; 8192];
                if stream.read(&mut request).await.is_err() {
                    continue;
                }
                if server_attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                    continue;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await;
                break;
            }
        });
        let client =
            WorkerClient::new(&format!("http://{address}"), "test-token", "0.8.0").unwrap();
        let envelope: api::OperationEnvelope = serde_json::from_value(serde_json::json!({
            "target_id": Uuid::new_v4(), "session_id": Uuid::new_v4(),
            "assignment_id": Uuid::new_v4(), "operation_id": Uuid::new_v4(),
            "operation_sequence": 1, "fence_token": 1, "lease_token": "lease", "nonce": "nonce",
            "deadline_at": "2030-01-01T00:00:00Z", "effect": "mutation",
            "payload": { "kind": "script", "script": "true" }, "request_digest": "a".repeat(64)
        }))
        .unwrap();

        start_operation(&client, Uuid::new_v4(), &envelope)
            .await
            .unwrap();

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn heartbeat_retry_stops_before_a_delayed_response_outlives_the_lease() {
        let lease = api::AssignmentLease {
            assignment_id: Uuid::new_v4(),
            fence_token: 1,
            lease_expires_at: Utc::now() + chrono::Duration::milliseconds(200),
            lease_token: "lease".into(),
            session_id: Uuid::new_v4(),
            state: api::AssignmentState::Active,
            target_id: Uuid::new_v4(),
            worker_id: Uuid::new_v4(),
            filesystem_id: None,
            workspace_mode: None,
            sandbox: None,
            isolation: None,
        };
        let deadline = lease_retry_deadline(&lease);
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(remaining < Duration::from_millis(200));

        let started = Instant::now();
        let result = retry_transport_until(deadline, || async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok::<(), CtError>(())
        })
        .await;

        assert!(matches!(result, Err(CtError::Transport(_))));
        assert!(started.elapsed() < Duration::from_millis(350));
    }

    #[test]
    fn renewal_wait_is_bounded_by_a_short_lease() {
        let lease = api::AssignmentLease {
            assignment_id: Uuid::new_v4(),
            fence_token: 1,
            lease_expires_at: Utc::now() + chrono::Duration::seconds(6),
            lease_token: "lease".into(),
            session_id: Uuid::new_v4(),
            state: api::AssignmentState::Active,
            target_id: Uuid::new_v4(),
            worker_id: Uuid::new_v4(),
            filesystem_id: None,
            workspace_mode: None,
            sandbox: None,
            isolation: None,
        };

        assert!(renewal_wait(&lease) < Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn transport_retry_deadline_includes_a_slow_fetch() {
        let config = WatchConfig {
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
            factor: 1.5,
            jitter: 0.0,
            max_transport_errors: 5,
            overall_timeout: Duration::from_secs(1),
        };
        let task = tokio::spawn(async move {
            retry_within(
                || async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok::<(), CtError>(())
                },
                &config,
                Duration::from_millis(5),
                "worker transport retry deadline exceeded",
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(60)).await;
        let result = task.await.expect("retry task");

        assert!(matches!(result, Err(CtError::Transport(_))));
    }

    #[tokio::test]
    async fn long_running_operation_resets_idle_timer_on_completion() {
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        use axum::{
            Router,
            extract::{Path, State},
            http::{StatusCode, header::CONTENT_TYPE},
            routing::{get, post},
        };
        use cloudthinker_client::auth::worker_store::private_directory;
        use serde_json::json;

        use super::super::config::WorkdirIdentity;
        use super::super::sandbox::SandboxContext;

        fn json_response<T: serde::Serialize>(
            value: &T,
        ) -> ([(axum::http::HeaderName, &'static str); 1], String) {
            (
                [(CONTENT_TYPE, "application/json")],
                serde_json::to_string(value).unwrap(),
            )
        }

        struct MockState {
            lease: api::AssignmentLease,
            op1: api::OperationEnvelope,
            op2: api::OperationEnvelope,
            completed: Mutex<Vec<Uuid>>,
            releases: AtomicUsize,
        }

        fn query_after(uri: &axum::http::Uri) -> u64 {
            uri.query()
                .and_then(|q| {
                    q.split('&')
                        .find_map(|pair| pair.strip_prefix("after="))
                        .and_then(|value| value.parse().ok())
                })
                .unwrap_or(0)
        }

        let target_id = Uuid::new_v4();
        let worker_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let assignment_id = Uuid::new_v4();
        let lease = api::AssignmentLease {
            assignment_id,
            fence_token: 1,
            lease_expires_at: Utc::now() + chrono::Duration::seconds(60),
            lease_token: "lease-token".into(),
            session_id,
            state: api::AssignmentState::Active,
            target_id,
            worker_id,
            filesystem_id: None,
            workspace_mode: None,
            sandbox: None,
            isolation: None,
        };
        let make_op = |seq: i64, script: &str| -> api::OperationEnvelope {
            serde_json::from_value(json!({
                "target_id": target_id,
                "session_id": session_id,
                "assignment_id": assignment_id,
                "operation_id": Uuid::new_v4(),
                "operation_sequence": seq,
                "fence_token": 1,
                "lease_token": "lease-token",
                "nonce": format!("nonce-{seq}"),
                "deadline_at": (Utc::now() + chrono::Duration::seconds(30)).to_rfc3339(),
                "effect": "mutation",
                "payload": {
                    "kind": "script",
                    "script": script,
                    "timeout": 10.0,
                },
                "request_digest": format!("{seq:064}"),
            }))
            .unwrap()
        };
        let op1 = make_op(1, "sleep 0.55");
        let op2 = make_op(2, "printf ok");
        let op1_id = op1.operation_id;
        let op2_id = op2.operation_id;
        let state = Arc::new(MockState {
            lease: lease.clone(),
            op1,
            op2,
            completed: Mutex::new(Vec::new()),
            releases: AtomicUsize::new(0),
        });

        let app = Router::new()
            .route(
                "/api/v1/executor-workers/assignments/{assignment_id}/heartbeat",
                post(|State(state): State<Arc<MockState>>| async move {
                    json_response(&state.lease)
                }),
            )
            .route(
                "/api/v1/executor-workers/assignments/{assignment_id}/operations",
                get(
                    |State(state): State<Arc<MockState>>, uri: axum::http::Uri| async move {
                        let after = query_after(&uri);
                        if after < 1 {
                            return json_response(&vec![state.op1.clone()]);
                        }
                        let op1_done = state
                            .completed
                            .lock()
                            .unwrap()
                            .contains(&state.op1.operation_id);
                        if after < 2 && op1_done {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            return json_response(&vec![state.op2.clone()]);
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        json_response(&Vec::<api::OperationEnvelope>::new())
                    },
                ),
            )
            .route(
                "/api/v1/executor-workers/assignments/{assignment_id}/operations/{operation_id}/start",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/api/v1/executor-workers/assignments/{assignment_id}/operations/{operation_id}/result",
                post(
                    |State(state): State<Arc<MockState>>,
                     Path((assignment_id, operation_id)): Path<(Uuid, Uuid)>| async move {
                        state.completed.lock().unwrap().push(operation_id);
                        let (seq, digest) = if operation_id == state.op1.operation_id {
                            (state.op1.operation_sequence, state.op1.request_digest.clone())
                        } else {
                            (state.op2.operation_sequence, state.op2.request_digest.clone())
                        };
                        json_response(&api::OperationReceiptPublic {
                            assignment_complete: false,
                            assignment_id,
                            operation_id,
                            operation_sequence: seq,
                            request_digest: digest,
                            resolution: None,
                            result: None,
                            session_id: state.lease.session_id,
                            state: api::OperationReceiptState::Succeeded,
                        })
                    },
                ),
            )
            .route(
                "/api/v1/executor-workers/assignments/{assignment_id}/release",
                post(|State(state): State<Arc<MockState>>| async move {
                    state.releases.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }),
            )
            .with_state(Arc::clone(&state));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));

        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let work_state = temporary.path().join("state");
        private_directory(&work_state).unwrap();
        let identity = Arc::new(WorkdirIdentity::open(&work, &work_state, target_id).unwrap());
        let shim = background::ShimImage::open("/bin/true".into(), &BTreeMap::new())
            .await
            .unwrap();
        let executor = Arc::new(WorkdirExecutor::new(
            identity,
            BTreeMap::new(),
            Vec::new(),
            shim,
            SandboxContext::unavailable("tests run without the sandbox"),
        ));
        let client =
            WorkerClient::new(&format!("http://{address}"), "test-token", "0.8.0").unwrap();
        let drain = CancellationToken::new();
        let abort = CancellationToken::new();
        let permits = Arc::new(Semaphore::new(4));

        serve_with_idle_timeout(
            client,
            executor,
            lease,
            (drain, abort),
            permits,
            Duration::from_millis(400),
        )
        .await
        .unwrap();

        let completed = state.completed.lock().unwrap().clone();
        assert_eq!(
            completed,
            vec![op1_id, op2_id],
            "second operation must run on the same assignment after a >idle_timeout command completes"
        );
        assert_eq!(state.releases.load(Ordering::SeqCst), 1);
        drop(server);
    }
}
