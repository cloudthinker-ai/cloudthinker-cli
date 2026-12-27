use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use chrono::Utc;
use cloudthinker_client::{worker_api::WorkerClient, worker_types as api};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{config::WorkdirIdentity, files};

const UPLOAD_CONCURRENCY: usize = 4;

struct UploadLease {
    assignment_id: Uuid,
    operation_id: Uuid,
    fence_token: i64,
    lease_token: String,
    deadline_at: chrono::DateTime<Utc>,
}

impl UploadLease {
    fn of(envelope: &api::OperationEnvelope) -> Self {
        Self {
            assignment_id: envelope.assignment_id,
            operation_id: envelope.operation_id,
            fence_token: envelope.fence_token,
            lease_token: envelope.lease_token.clone(),
            deadline_at: envelope.deadline_at,
        }
    }
}

pub async fn flush(
    client: &WorkerClient,
    identity: Arc<WorkdirIdentity>,
    envelope: &api::OperationEnvelope,
    worker: Uuid,
    cancel: CancellationToken,
) -> Result<Value, &'static str> {
    let scanning = identity.clone();
    let paths = tokio::task::spawn_blocking(move || {
        files::artifact_paths(&scanning.root, &scanning.output_baseline)
    })
    .await
    .map_err(|_| "EXECUTOR_ARTIFACT_SCAN_FAILED")??;
    let batch_cancel = cancel.child_token();
    let lease = Arc::new(UploadLease::of(envelope));
    let total = Arc::new(AtomicUsize::new(0));
    let mut queued = paths.into_iter();
    let mut running = JoinSet::new();
    let mut uploaded = Vec::new();
    let mut failure = None;
    loop {
        while failure.is_none() && running.len() < UPLOAD_CONCURRENCY {
            let Some(path) = queued.next() else { break };
            running.spawn(upload(
                client.clone(),
                identity.clone(),
                lease.clone(),
                worker,
                batch_cancel.clone(),
                total.clone(),
                path,
            ));
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        match joined.map_err(|_| "EXECUTOR_ARTIFACT_READ_FAILED") {
            Ok(Ok(path)) => {
                if failure.is_none() {
                    uploaded.push(path);
                }
            }
            Ok(Err(error)) | Err(error) => {
                if failure.is_none() {
                    failure = Some(error);
                    batch_cancel.cancel();
                    running.abort_all();
                }
            }
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    uploaded.sort();
    Ok(json!({"status":"synced", "count":uploaded.len(), "uploaded":uploaded}))
}

fn reserve_budget(total: &AtomicUsize, len: usize, limit: usize) -> Result<(), &'static str> {
    let mut current = total.load(Ordering::SeqCst);
    loop {
        let next = current
            .checked_add(len)
            .filter(|&next| next <= limit)
            .ok_or("EXECUTOR_ARTIFACT_LIMIT_EXCEEDED")?;
        match total.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(()),
            Err(observed) => current = observed,
        }
    }
}

async fn run_before_deadline<T, E>(
    future: impl std::future::Future<Output = Result<T, E>>,
    cancel: &CancellationToken,
    deadline_at: chrono::DateTime<Utc>,
    on_error: &'static str,
) -> Result<T, &'static str> {
    if cancel.is_cancelled() {
        return Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED");
    }
    let remaining = deadline_at
        .signed_duration_since(Utc::now())
        .to_std()
        .map_err(|_| "EXECUTOR_ARTIFACT_UPLOAD_CANCELLED")?;
    if remaining.is_zero() {
        return Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED");
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED"),
        () = tokio::time::sleep(remaining) => Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED"),
        result = future => result.map_err(|_| on_error),
    }
}

async fn upload(
    client: WorkerClient,
    identity: Arc<WorkdirIdentity>,
    lease: Arc<UploadLease>,
    worker: Uuid,
    cancel: CancellationToken,
    total: Arc<AtomicUsize>,
    path: PathBuf,
) -> Result<String, &'static str> {
    if cancel.is_cancelled() || Utc::now() >= lease.deadline_at {
        return Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED");
    }
    let path = path.to_string_lossy().into_owned();
    let reading = identity.clone();
    let reading_path = path.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        reading.revalidate().map_err(|_| "TRUSTED_ROOT_REJECTED")?;
        files::read(&reading.root, &reading_path, files::MAX_BYTES)
    })
    .await
    .map_err(|_| "EXECUTOR_ARTIFACT_READ_FAILED")??;
    if cancel.is_cancelled() || Utc::now() >= lease.deadline_at {
        return Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED");
    }
    reserve_budget(&total, bytes.len(), files::MAX_ARTIFACT_BYTES)?;
    let size = i64::try_from(bytes.len()).map_err(|_| "EXECUTOR_ARTIFACT_LIMIT_EXCEEDED")?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let fence = u64::try_from(lease.fence_token)
        .ok()
        .and_then(std::num::NonZeroU64::new)
        .ok_or("EXECUTOR_ARTIFACT_LEASE_INVALID")?;
    let grant_request = api::IssueArtifactGrantRequest {
        worker_id: worker,
        fence_token: fence,
        lease_token: lease.lease_token.clone(),
        operation_id: lease.operation_id,
        path: path.parse().map_err(|_| "EXECUTOR_ARTIFACT_PATH_INVALID")?,
        digest: digest
            .parse()
            .map_err(|_| "EXECUTOR_ARTIFACT_DIGEST_INVALID")?,
        size,
    };
    let grant = run_before_deadline(
        client.artifact_grant(lease.assignment_id, &grant_request),
        &cancel,
        lease.deadline_at,
        "EXECUTOR_ARTIFACT_GRANT_REJECTED",
    )
    .await?;
    let body = api::UploadWorkerArtifactRequest {
        worker_id: worker,
        fence_token: fence,
        lease_token: lease.lease_token.clone(),
        token: grant.token,
        content_base64: base64::engine::general_purpose::STANDARD
            .encode(&bytes)
            .parse()
            .map_err(|_| "EXECUTOR_ARTIFACT_LIMIT_EXCEEDED")?,
    };
    let receipt = run_before_deadline(
        client.upload_artifact(lease.assignment_id, grant.grant_id, &body),
        &cancel,
        lease.deadline_at,
        "EXECUTOR_ARTIFACT_UPLOAD_UNCONFIRMED",
    )
    .await?;
    if receipt.path != path || receipt.digest != digest || receipt.size != size {
        return Err("EXECUTOR_ARTIFACT_RECEIPT_INVALID");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use cloudthinker_client::auth::worker_store::private_directory;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    struct Stub {
        address: std::net::SocketAddr,
        peak: Arc<AtomicUsize>,
        uploads: Arc<AtomicUsize>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Receipt {
        Honest,
        WrongDigest,
    }

    fn body_of(request: &str) -> Value {
        let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        serde_json::from_str(body).unwrap()
    }

    async fn stub(receipt: Receipt, delay: Duration) -> Stub {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let grants: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let uploads = Arc::new(AtomicUsize::new(0));
        let stub = Stub {
            address,
            peak: peak.clone(),
            uploads: uploads.clone(),
        };
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let grants = grants.clone();
                let live = live.clone();
                let peak = peak.clone();
                let uploads = uploads.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    loop {
                        let mut buffer = [0_u8; 65536];
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = head
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length: ")
                                    .or_else(|| line.strip_prefix("Content-Length: "))
                            })
                            .and_then(|value| value.trim().parse().ok())
                            .unwrap_or(0);
                        if body.len() < length {
                            continue;
                        }
                        let target = head
                            .lines()
                            .next()
                            .and_then(|line| line.split(' ').nth(1))
                            .unwrap_or_default()
                            .to_owned();
                        let last = target.rsplit('/').next().unwrap_or_default().to_owned();
                        let body = body_of(&text);
                        let payload = if last == "artifact-grants" {
                            let grant_id = Uuid::new_v4();
                            grants
                                .lock()
                                .unwrap()
                                .insert(grant_id.to_string(), body.clone());
                            json!({
                                "expires_at": "2030-01-01T00:00:00Z",
                                "grant_id": grant_id,
                                "token": "grant-token",
                            })
                        } else {
                            let inflight = live.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(inflight, Ordering::SeqCst);
                            uploads.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(delay).await;
                            live.fetch_sub(1, Ordering::SeqCst);
                            let granted = grants.lock().unwrap().get(&last).cloned().unwrap();
                            json!({
                                "digest": if receipt == Receipt::WrongDigest {
                                    json!("f".repeat(64))
                                } else {
                                    granted["digest"].clone()
                                },
                                "path": granted["path"],
                                "size": granted["size"],
                            })
                        };
                        let payload = payload.to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                });
            }
        });
        stub
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        identity: Arc<WorkdirIdentity>,
    }

    fn fixture() -> Fixture {
        let temporary = tempfile::tempdir().unwrap();
        let work = temporary.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let state = temporary.path().join("state");
        private_directory(&state).unwrap();
        let identity = Arc::new(WorkdirIdentity::open(&work, &state, Uuid::new_v4()).unwrap());
        Fixture {
            _temporary: temporary,
            identity,
        }
    }

    fn deliverable(fixture: &Fixture, name: &str, content: &[u8]) {
        let path = fixture.identity.path.join("output");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(name), content).unwrap();
    }

    fn envelope(deadline: chrono::DateTime<Utc>) -> api::OperationEnvelope {
        serde_json::from_value(json!({
            "target_id": Uuid::new_v4(),
            "session_id": Uuid::new_v4(),
            "assignment_id": Uuid::new_v4(),
            "operation_id": Uuid::new_v4(),
            "operation_sequence": 1,
            "fence_token": 1,
            "lease_token": "lease",
            "nonce": "nonce",
            "deadline_at": deadline.to_rfc3339(),
            "effect": "mutation",
            "payload": {"kind": "flush_output"},
            "request_digest": "a".repeat(64),
        }))
        .unwrap()
    }

    fn client(stub: &Stub) -> WorkerClient {
        WorkerClient::new(&format!("http://{}", stub.address), "test-token", "0.8.0").unwrap()
    }

    fn later() -> chrono::DateTime<Utc> {
        Utc::now() + chrono::Duration::seconds(60)
    }

    #[tokio::test]
    async fn flush_reports_nothing_to_upload_for_an_empty_workdir() {
        let fixture = fixture();
        let stub = stub(Receipt::Honest, Duration::ZERO).await;
        let result = flush(
            &client(&stub),
            fixture.identity.clone(),
            &envelope(later()),
            Uuid::new_v4(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result, json!({"status":"synced","count":0,"uploaded":[]}));
        assert_eq!(stub.uploads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ca_wo_19_flush_posts_every_deliverable_to_its_own_grant() {
        let fixture = fixture();
        for index in 0..8 {
            deliverable(&fixture, &format!("file-{index}.txt"), b"payload");
        }
        let stub = stub(Receipt::Honest, Duration::ZERO).await;
        let result = flush(
            &client(&stub),
            fixture.identity.clone(),
            &envelope(later()),
            Uuid::new_v4(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["count"], 8);
        let uploaded: Vec<&str> = result["uploaded"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(uploaded[0], "output/file-0.txt");
        assert!(uploaded.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(stub.uploads.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn flush_uploads_several_artifacts_at_once_under_a_bound() {
        let fixture = fixture();
        for index in 0..8 {
            deliverable(&fixture, &format!("file-{index}.txt"), b"payload");
        }
        let stub = stub(Receipt::Honest, Duration::from_millis(150)).await;
        let result = flush(
            &client(&stub),
            fixture.identity.clone(),
            &envelope(later()),
            Uuid::new_v4(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["count"], 8);
        let peak = stub.peak.load(Ordering::SeqCst);
        assert!(peak > 1, "uploads never overlapped");
        assert!(peak <= UPLOAD_CONCURRENCY, "unbounded fan-out: {peak}");
    }

    #[tokio::test]
    async fn flush_refuses_a_negative_fence_before_requesting_a_grant() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let stub = stub(Receipt::Honest, Duration::ZERO).await;
        let mut envelope = envelope(later());
        envelope.fence_token = -1;
        assert_eq!(
            flush(
                &client(&stub),
                fixture.identity.clone(),
                &envelope,
                Uuid::new_v4(),
                CancellationToken::new(),
            )
            .await,
            Err("EXECUTOR_ARTIFACT_LEASE_INVALID")
        );
        assert_eq!(stub.uploads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ca_wo_19_flush_rejects_a_receipt_whose_digest_differs_from_what_was_sent() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let stub = stub(Receipt::WrongDigest, Duration::ZERO).await;
        assert_eq!(
            flush(
                &client(&stub),
                fixture.identity.clone(),
                &envelope(later()),
                Uuid::new_v4(),
                CancellationToken::new(),
            )
            .await,
            Err("EXECUTOR_ARTIFACT_RECEIPT_INVALID")
        );
    }

    #[tokio::test]
    async fn flush_stops_before_the_first_upload_when_cancelled_or_past_the_deadline() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let stub = stub(Receipt::Honest, Duration::ZERO).await;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            flush(
                &client(&stub),
                fixture.identity.clone(),
                &envelope(later()),
                Uuid::new_v4(),
                cancelled,
            )
            .await,
            Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED")
        );
        assert_eq!(
            flush(
                &client(&stub),
                fixture.identity.clone(),
                &envelope(Utc::now() - chrono::Duration::seconds(1)),
                Uuid::new_v4(),
                CancellationToken::new(),
            )
            .await,
            Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED")
        );
        assert_eq!(stub.uploads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn flush_refuses_a_workdir_that_was_replaced_under_it() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let stub = stub(Receipt::Honest, Duration::ZERO).await;
        let moved = fixture.identity.path.with_extension("moved");
        std::fs::rename(&fixture.identity.path, &moved).unwrap();
        std::fs::create_dir(&fixture.identity.path).unwrap();
        assert_eq!(
            flush(
                &client(&stub),
                fixture.identity.clone(),
                &envelope(later()),
                Uuid::new_v4(),
                CancellationToken::new(),
            )
            .await,
            Err("TRUSTED_ROOT_REJECTED")
        );
        assert_eq!(stub.uploads.load(Ordering::SeqCst), 0);
    }

    async fn timed_stub(
        grant_delay: Duration,
        upload_delay: Duration,
        fail_path: Option<&'static str>,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let grants: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let grant_hits = Arc::new(AtomicUsize::new(0));
        let completed_uploads = Arc::new(AtomicUsize::new(0));
        let gh = grant_hits.clone();
        let cu = completed_uploads.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let grants = grants.clone();
                let gh = gh.clone();
                let cu = cu.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    loop {
                        let mut buffer = [0_u8; 65536];
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = head
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length: ")
                                    .or_else(|| line.strip_prefix("Content-Length: "))
                            })
                            .and_then(|value| value.trim().parse().ok())
                            .unwrap_or(0);
                        if body.len() < length {
                            continue;
                        }
                        let target = head
                            .lines()
                            .next()
                            .and_then(|line| line.split(' ').nth(1))
                            .unwrap_or_default()
                            .to_owned();
                        let last = target.rsplit('/').next().unwrap_or_default().to_owned();
                        let body = body_of(&text);
                        let payload = if last == "artifact-grants" {
                            gh.fetch_add(1, Ordering::SeqCst);
                            let path_str = body["path"].as_str().unwrap_or_default();
                            if fail_path == Some(path_str) {
                                let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = stream.write_all(response.as_bytes()).await;
                                let _ = stream.shutdown().await;
                                return;
                            }
                            if !grant_delay.is_zero() {
                                tokio::time::sleep(grant_delay).await;
                            }
                            let grant_id = Uuid::new_v4();
                            grants
                                .lock()
                                .unwrap()
                                .insert(grant_id.to_string(), body.clone());
                            json!({
                                "expires_at": "2030-01-01T00:00:00Z",
                                "grant_id": grant_id,
                                "token": "grant-token",
                            })
                        } else {
                            if !upload_delay.is_zero() {
                                tokio::time::sleep(upload_delay).await;
                            }
                            let granted = grants.lock().unwrap().get(&last).cloned().unwrap();
                            cu.fetch_add(1, Ordering::SeqCst);
                            json!({
                                "digest": granted["digest"],
                                "path": granted["path"],
                                "size": granted["size"],
                            })
                        };
                        let payload = payload.to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                });
            }
        });
        (address, grant_hits, completed_uploads)
    }

    #[tokio::test]
    async fn flush_cancels_sibling_uploads_on_first_failure() {
        let fixture = fixture();
        deliverable(&fixture, "a-fail.txt", b"fail");
        deliverable(&fixture, "b-slow.txt", b"slow-1");
        deliverable(&fixture, "c-slow.txt", b"slow-2");
        deliverable(&fixture, "d-slow.txt", b"slow-3");
        let (addr, _grants, completed) = timed_stub(
            Duration::ZERO,
            Duration::from_secs(5),
            Some("output/a-fail.txt"),
        )
        .await;
        let client = WorkerClient::new(&format!("http://{addr}"), "test-token", "0.8.0").unwrap();
        let parent_cancel = CancellationToken::new();
        let started = std::time::Instant::now();
        let result = flush(
            &client,
            fixture.identity.clone(),
            &envelope(later()),
            Uuid::new_v4(),
            parent_cancel.clone(),
        )
        .await;
        assert_eq!(result, Err("EXECUTOR_ARTIFACT_GRANT_REJECTED"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "flush waited for slow sibling uploads: {:?}",
            started.elapsed()
        );
        assert!(!parent_cancel.is_cancelled());
        assert_eq!(completed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn flush_enforces_deadline_and_cancel_during_artifact_grant() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let (addr, grants, completed) =
            timed_stub(Duration::from_secs(5), Duration::ZERO, None).await;
        let client = WorkerClient::new(&format!("http://{addr}"), "test-token", "0.8.0").unwrap();

        let started = std::time::Instant::now();
        let deadline_result = flush(
            &client,
            fixture.identity.clone(),
            &envelope(Utc::now() + chrono::Duration::milliseconds(150)),
            Uuid::new_v4(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(deadline_result, Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "artifact_grant ignored deadline: {:?}",
            started.elapsed()
        );
        assert!(grants.load(Ordering::SeqCst) >= 1);
        assert_eq!(completed.load(Ordering::SeqCst), 0);

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let cancel_result = flush(
            &client,
            fixture.identity.clone(),
            &envelope(later()),
            Uuid::new_v4(),
            cancel,
        )
        .await;
        assert_eq!(cancel_result, Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "artifact_grant ignored cancellation: {:?}",
            started.elapsed()
        );
        assert_eq!(completed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn flush_enforces_deadline_during_upload_artifact() {
        let fixture = fixture();
        deliverable(&fixture, "report.txt", b"payload");
        let (addr, grants, completed) =
            timed_stub(Duration::ZERO, Duration::from_secs(5), None).await;
        let client = WorkerClient::new(&format!("http://{addr}"), "test-token", "0.8.0").unwrap();
        let started = std::time::Instant::now();
        let result = flush(
            &client,
            fixture.identity.clone(),
            &envelope(Utc::now() + chrono::Duration::milliseconds(200)),
            Uuid::new_v4(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(result, Err("EXECUTOR_ARTIFACT_UPLOAD_CANCELLED"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "upload_artifact ignored deadline: {:?}",
            started.elapsed()
        );
        assert_eq!(grants.load(Ordering::SeqCst), 1);
        assert_eq!(completed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reserve_budget_is_atomic_and_overflow_safe() {
        let total = AtomicUsize::new(0);
        assert_eq!(reserve_budget(&total, 60, 100), Ok(()));
        assert_eq!(total.load(Ordering::SeqCst), 60);
        assert_eq!(
            reserve_budget(&total, 50, 100),
            Err("EXECUTOR_ARTIFACT_LIMIT_EXCEEDED")
        );
        assert_eq!(total.load(Ordering::SeqCst), 60);
        assert_eq!(
            reserve_budget(&total, usize::MAX, 100),
            Err("EXECUTOR_ARTIFACT_LIMIT_EXCEEDED")
        );
        assert_eq!(total.load(Ordering::SeqCst), 60);
        assert_eq!(reserve_budget(&total, 40, 100), Ok(()));
        assert_eq!(total.load(Ordering::SeqCst), 100);
        assert_eq!(reserve_budget(&total, 0, 100), Ok(()));
        assert_eq!(total.load(Ordering::SeqCst), 100);

        let shared = Arc::new(AtomicUsize::new(0));
        let limit = 10;
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let shared = shared.clone();
                std::thread::spawn(move || reserve_budget(&shared, 4, limit).is_ok())
            })
            .collect();
        let granted = threads
            .into_iter()
            .filter_map(|t| t.join().unwrap().then_some(()))
            .count();
        assert_eq!(granted, 2);
        assert_eq!(shared.load(Ordering::SeqCst), 8);
    }
}
