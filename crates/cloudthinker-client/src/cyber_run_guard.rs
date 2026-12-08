use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use crate::{CtClient, CtError, CtResult, CyberRunResult};

const RUN_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_TRANSIENT_STATUS_FAILURES: u32 = 15;
const MAX_STATUS_OUTAGE: Duration = Duration::from_secs(60);

struct RunWatch<'a> {
    client: &'a CtClient,
    run_id: Uuid,
    interval: Duration,
    failures: u32,
    outage_started: Option<Instant>,
}

impl<'a> RunWatch<'a> {
    fn new(client: &'a CtClient, run_id: Uuid, interval: Duration) -> Self {
        Self {
            client,
            run_id,
            interval,
            failures: 0,
            outage_started: None,
        }
    }

    async fn poll(&mut self) -> CtResult<bool> {
        match self.client.cyber_get_run(self.run_id).await {
            Ok(run) if run.result == CyberRunResult::Running => {
                self.failures = 0;
                self.outage_started = None;
                Ok(true)
            }
            Ok(run) => Err(CtError::Protocol(format!(
                "local Cyber run is no longer running ({:?})",
                run.result
            ))),
            Err(error) if error.is_retryable() => {
                self.failures += 1;
                let started = *self.outage_started.get_or_insert_with(Instant::now);
                if self.failures > MAX_TRANSIENT_STATUS_FAILURES
                    || started.elapsed() > MAX_STATUS_OUTAGE
                {
                    Err(error)
                } else {
                    Ok(false)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn confirm(&mut self) -> CtResult<()> {
        while !self.poll().await? {
            tokio::time::sleep(self.interval).await;
        }
        Ok(())
    }
}

pub async fn ensure_run_running(client: &CtClient, run_id: Uuid) -> CtResult<()> {
    RunWatch::new(client, run_id, RUN_STATUS_POLL_INTERVAL)
        .confirm()
        .await
}

pub async fn while_run_running<T, F>(client: &CtClient, run_id: Uuid, operation: F) -> CtResult<T>
where
    F: Future<Output = CtResult<T>>,
{
    while_run_running_at_interval(client, run_id, operation, RUN_STATUS_POLL_INTERVAL).await
}

async fn while_run_running_at_interval<T, F>(
    client: &CtClient,
    run_id: Uuid,
    operation: F,
    interval: Duration,
) -> CtResult<T>
where
    F: Future<Output = CtResult<T>>,
{
    let mut watch = RunWatch::new(client, run_id, interval);
    watch.confirm().await?;
    tokio::pin!(operation);
    loop {
        tokio::select! {
            result = &mut operation => {
                let value = result?;
                watch.confirm().await?;
                return Ok(value);
            }
            _ = tokio::time::sleep(interval) => {
                watch.poll().await?;
            }
        }
    }
}

pub async fn wait_for_run_stop(client: &CtClient, run_id: Uuid) -> CtError {
    let mut watch = RunWatch::new(client, run_id, RUN_STATUS_POLL_INTERVAL);
    loop {
        if let Err(error) = watch.poll().await {
            return error;
        }
        tokio::time::sleep(RUN_STATUS_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::{MockTokenStore, stored};

    const RUN_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn run_body(result: &str) -> serde_json::Value {
        json!({
            "id": RUN_ID,
            "app_id": "22222222-2222-4222-8222-222222222222",
            "conversation_id": "33333333-3333-4333-8333-333333333333",
            "frameworks": ["owasp_api"],
            "mode": "white",
            "intensity": "full",
            "run_scope": {"include": [], "exclude": []},
            "scan_mode": "full",
            "selection": {"option_id": "default", "thinking_effort": null},
            "result": result,
            "auth_status": "not_required",
            "counts": {},
            "surface_delta": {},
            "started_at": "2026-09-27T00:00:00Z",
            "finished_at": null,
            "created_at": "2026-09-27T00:00:00Z",
            "execution_host": "local"
        })
    }

    async fn serve_statuses(
        respond: impl Fn(usize) -> ResponseTemplate + Send + Sync + 'static,
    ) -> (MockServer, CtClient) {
        let server = MockServer::start().await;
        let reads = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/cyber/runs/{RUN_ID}")))
            .respond_with(move |_: &wiremock::Request| {
                respond(reads.fetch_add(1, Ordering::SeqCst))
            })
            .mount(&server)
            .await;
        let client = CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::new(Some(stored("access", "refresh")))),
        )
        .unwrap();
        (server, client)
    }

    fn status(result: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(run_body(result))
    }

    fn running_then_cancelled(read: usize) -> ResponseTemplate {
        status(if read == 0 { "running" } else { "cancelled" })
    }

    fn run_id() -> Uuid {
        Uuid::parse_str(RUN_ID).unwrap()
    }

    async fn guard<T>(
        client: &CtClient,
        operation: impl Future<Output = CtResult<T>>,
    ) -> CtResult<T> {
        while_run_running_at_interval(client, run_id(), operation, Duration::from_millis(5)).await
    }

    #[tokio::test]
    async fn stopped_run_drops_operation_before_it_completes() {
        let (_server, client) = serve_statuses(|_| status("cancelled")).await;
        let completed = Arc::new(AtomicBool::new(false));
        let operation_completed = completed.clone();
        let error = guard(&client, async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            operation_completed.store(true, Ordering::SeqCst);
            Ok::<_, CtError>(())
        })
        .await
        .unwrap_err();

        assert!(matches!(error, CtError::Protocol(_)));
        assert!(!completed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn transient_status_failures_do_not_abort_the_operation() {
        let (_server, client) = serve_statuses(|read| match read {
            1..=3 => ResponseTemplate::new(503),
            _ => status("running"),
        })
        .await;

        let value = guard(&client, async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Ok::<_, CtError>("collected")
        })
        .await
        .unwrap();

        assert_eq!(value, "collected");
    }

    #[tokio::test]
    async fn persistent_status_failure_drops_operation_after_a_bounded_retry() {
        let (server, client) = serve_statuses(|_| ResponseTemplate::new(503)).await;
        let completed = Arc::new(AtomicBool::new(false));
        let operation_completed = completed.clone();
        let error = guard(&client, async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            operation_completed.store(true, Ordering::SeqCst);
            Ok::<_, CtError>(())
        })
        .await
        .unwrap_err();

        assert!(matches!(error, CtError::Api { status: 503, .. }));
        assert!(!completed.load(Ordering::SeqCst));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            MAX_TRANSIENT_STATUS_FAILURES as usize + 1
        );
    }

    #[tokio::test]
    async fn run_stop_watcher_returns_terminal_status_without_retrying() {
        let (server, client) = serve_statuses(|_| status("failed")).await;

        let error = wait_for_run_stop(&client, run_id()).await;

        assert!(matches!(error, CtError::Protocol(_)));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn successful_operation_checks_run_status_before_returning() {
        let (_server, client) = serve_statuses(running_then_cancelled).await;

        let error = while_run_running_at_interval(
            &client,
            run_id(),
            async { Ok::<_, CtError>("collected") },
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, CtError::Protocol(_)));
    }

    #[tokio::test]
    async fn backend_terminal_status_cancels_a_controlled_child() {
        let (_server, client) = serve_statuses(running_then_cancelled).await;
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let child_pid = child.id().unwrap().to_string();
        let operation = async move {
            child
                .wait()
                .await
                .map(|_| ())
                .map_err(|error| CtError::Transport(error.to_string()))
        };

        let error = guard(&client, operation).await.unwrap_err();

        assert!(matches!(error, CtError::Protocol(_)));
        let status = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &child_pid])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&status.stdout);
        let state = state.trim();
        assert!(
            state.is_empty() || state.starts_with('Z'),
            "cancelled child is still running with process state {state:?}"
        );
    }
}
