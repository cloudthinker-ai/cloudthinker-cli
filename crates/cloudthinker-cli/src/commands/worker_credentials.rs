use cloudthinker_client::auth::worker_store::{
    WORKER_TOKEN_ENV, WorkerCredential, WorkerStore, validate_worker_token,
};
use cloudthinker_client::{CtError, CtResult, worker_api::WorkerClient, worker_types as api};
use uuid::Uuid;

use super::{StartArgs, select_credential, usable_token};

pub(super) const UNNAMED_OUTPOST: &str = "outpost";
const ROTATION_UNUSABLE: &str = "the renewal returned a credential this machine cannot use. If it keeps failing, enroll this self-hosted sandbox again with a new command from Settings > Sandboxes";

#[derive(Debug, PartialEq, Eq)]
enum CredentialSource {
    Register(String),
    Stored(String),
    Env { target_id: Uuid, token: String },
}

fn credential_source(
    outpost: Option<&str>,
    register: Option<String>,
    stored_credential: bool,
    env_token: Option<String>,
) -> CtResult<CredentialSource> {
    if stored_credential && register.is_some() {
        return Err(CtError::Usage(
            "--stored-credential cannot be combined with --register".into(),
        ));
    }
    if let Some(reference) = register {
        return Ok(CredentialSource::Register(reference));
    }
    if stored_credential {
        return Ok(CredentialSource::Stored(
            outpost
                .ok_or_else(|| CtError::Usage("--stored-credential requires --outpost".into()))?
                .to_owned(),
        ));
    }
    if let Some(token) = env_token {
        let target_id = outpost
            .and_then(|selector| Uuid::parse_str(selector).ok())
            .ok_or_else(|| {
                CtError::Usage(
                    "CLOUDTHINKER_WORKER_TOKEN works only with --outpost <self-hosted sandbox id>. List ids with `cloudthinker worker outpost ls --json`.".into(),
                )
            })?;
        if let Err(error) = validate_worker_token(&token) {
            if token.trim().is_empty() {
                return Err(CtError::Auth(
                    "CLOUDTHINKER_WORKER_TOKEN is empty; set it to this self-hosted sandbox's credential, or unset it to use the credential saved on this machine".into(),
                ));
            }
            return Err(error);
        }
        return Ok(CredentialSource::Env { target_id, token });
    }
    Ok(CredentialSource::Stored(
        outpost
            .ok_or_else(|| CtError::Usage(
                "choose a self-hosted sandbox with --outpost <name>, or pass a registration reference with --register <reference>. To create a self-hosted sandbox, run `cloudthinker worker outpost create <name>`.".into(),
            ))?
            .to_owned(),
    ))
}

fn registered_credential(
    outpost: Option<&str>,
    boot: api::WorkerBootstrap,
) -> CtResult<WorkerCredential> {
    if let Some(id) = outpost
        .and_then(|selector| Uuid::parse_str(selector).ok())
        .filter(|id| *id != boot.target_id)
    {
        return Err(CtError::Usage(format!(
            "this registration reference belongs to self-hosted sandbox {}, not {id}. Re-run with `--outpost {}` (or update or unset CLOUDTHINKER_OUTPOST_ID).",
            boot.target_id, boot.target_id
        )));
    }
    let token = usable_token(boot.credential)?;
    Ok(WorkerCredential {
        target_id: boot.target_id,
        name: outpost.unwrap_or(UNNAMED_OUTPOST).to_owned(),
        token,
    })
}

pub(super) async fn resolve_credential(
    base_url: &str,
    store: &WorkerStore,
    args: &StartArgs,
) -> CtResult<(WorkerCredential, crate::worker::runtime::CredentialOrigin)> {
    use crate::worker::runtime::CredentialOrigin;
    let source = credential_source(
        args.outpost.as_deref(),
        args.register.clone(),
        args.stored_credential,
        std::env::var(WORKER_TOKEN_ENV).ok(),
    )?;
    match source {
        CredentialSource::Register(reference) => {
            let boot = WorkerClient::exchange(base_url, &reference, super::CLI_VERSION).await?;
            let credential = registered_credential(args.outpost.as_deref(), boot)?;
            store.save(&credential)?;
            Ok((credential, CredentialOrigin::Register))
        }
        CredentialSource::Stored(selector) => Ok((
            select_credential(store, &selector)?,
            CredentialOrigin::Stored,
        )),
        CredentialSource::Env { target_id, token } => Ok((
            WorkerCredential {
                target_id,
                name: UNNAMED_OUTPOST.into(),
                token,
            },
            CredentialOrigin::Env,
        )),
    }
}

struct RotationState {
    current: String,
    seen_digests: std::collections::HashSet<[u8; 32]>,
}

impl RotationState {
    fn new(initial_token: String) -> Self {
        let mut seen_digests = std::collections::HashSet::new();
        seen_digests.insert(token_digest(&initial_token));
        Self {
            current: initial_token,
            seen_digests,
        }
    }

    fn record_adopted(&mut self, token: String) {
        self.seen_digests.insert(token_digest(&token));
        self.current = token;
    }

    fn mark_seen(&mut self, token: &str) {
        self.seen_digests.insert(token_digest(token));
    }

    fn should_adopt_disk_token(&self, candidate: &str) -> bool {
        candidate != self.current && !self.seen_digests.contains(&token_digest(candidate))
    }
}

fn token_digest(token: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(token.as_bytes()).into()
}

pub(super) struct Rotator {
    store: WorkerStore,
    client: WorkerClient,
    executor: std::sync::Arc<crate::worker::executor::WorkdirExecutor>,
    target_id: Uuid,
    name: String,
    rotate_lock: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<RotationState>,
}

impl Rotator {
    pub(super) fn new(
        store: WorkerStore,
        client: WorkerClient,
        executor: std::sync::Arc<crate::worker::executor::WorkdirExecutor>,
        target_id: Uuid,
        name: String,
        initial_token: String,
    ) -> Self {
        Self {
            store,
            client,
            executor,
            target_id,
            name,
            rotate_lock: tokio::sync::Mutex::new(()),
            state: std::sync::Mutex::new(RotationState::new(initial_token)),
        }
    }

    pub(super) async fn rotate(&self) -> CtResult<()> {
        let _rotate_guard = self.rotate_lock.lock().await;
        if let Ok(stored) = self.store.load(&self.target_id.to_string())
            && self.should_adopt_disk_token(&stored.token)
        {
            return self.switch(stored.token);
        }
        let boot = self.client.rotate().await?;
        if boot.target_id != self.target_id {
            return Err(CtError::Protocol(ROTATION_UNUSABLE.into()));
        }
        validate_worker_token(&boot.credential)
            .map_err(|_| CtError::Protocol(ROTATION_UNUSABLE.into()))?;
        let saved = self.store.save(&WorkerCredential {
            target_id: self.target_id,
            name: self.name.clone(),
            token: boot.credential.clone(),
        });
        self.switch(boot.credential)?;
        if saved.is_err() {
            crate::engine::output::warn(
                "Could not save the rotated Worker credential. After a restart, enroll this Worker again with the command from Settings > Sandboxes.",
            );
        }
        Ok(())
    }

    fn should_adopt_disk_token(&self, candidate: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .should_adopt_disk_token(candidate)
    }

    fn switch(&self, token: String) -> CtResult<()> {
        self.executor.add_secret(token.clone());
        if let Err(error) = self.client.adopt(&token) {
            if matches!(error, CtError::Auth(_)) {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_seen(&token);
            }
            return Err(error);
        }
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_adopted(token);
        Ok(())
    }

    #[cfg(test)]
    fn current_token(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bootstrap(target_id: Uuid) -> api::WorkerBootstrap {
        api::WorkerBootstrap {
            credential: "worker-token".into(),
            credential_generation: 1,
            expires_at: chrono::Utc::now(),
            target_id,
        }
    }

    #[test]
    fn ca_wo_05_environment_token_requires_an_outpost_uuid() {
        let id = Uuid::from_u128(7);
        assert_eq!(
            credential_source(Some(&id.to_string()), None, false, Some("env-token".into()))
                .unwrap(),
            CredentialSource::Env {
                target_id: id,
                token: "env-token".into()
            }
        );
        assert!(matches!(
            credential_source(Some("build"), None, false, Some("env-token".into())),
            Err(CtError::Usage(_))
        ));
    }

    #[test]
    fn ca_wo_05_an_empty_environment_token_is_an_auth_error() {
        let id = Uuid::from_u128(7);
        let error = credential_source(Some(&id.to_string()), None, false, Some("  ".into()))
            .expect_err("an empty credential cannot authenticate");
        assert!(matches!(error, CtError::Auth(_)), "got {error:?}");
    }

    #[test]
    fn ca_wo_06_registration_for_another_outpost_is_a_usage_error() {
        let actual = Uuid::from_u128(10);
        let Err(error) =
            registered_credential(Some(&Uuid::from_u128(9).to_string()), bootstrap(actual))
        else {
            panic!("the exchanged target must match --outpost");
        };
        assert!(
            matches!(&error, CtError::Usage(message) if message.contains(&actual.to_string())),
            "got {error:?}"
        );
    }

    #[test]
    fn credential_validation_rejects_empty_and_control_chars() {
        let id = Uuid::from_u128(7);
        for bad in ["tok\nen", "tok\ren", "tok\0en", "tok en"] {
            assert!(matches!(
                credential_source(Some(&id.to_string()), None, false, Some(bad.into())),
                Err(CtError::Auth(_))
            ));
            let mut boot = bootstrap(id);
            boot.credential = bad.into();
            assert!(matches!(
                registered_credential(Some(&id.to_string()), boot),
                Err(CtError::WorkerEnrollment(_))
            ));
        }
        let mut empty_boot = bootstrap(id);
        empty_boot.credential = "  ".into();
        assert!(matches!(
            registered_credential(Some(&id.to_string()), empty_boot),
            Err(CtError::WorkerEnrollment(_))
        ));
    }

    async fn rotator_fixture(
        server_uri: &str,
        target_id: Uuid,
        initial_token: &str,
    ) -> (tempfile::TempDir, Rotator) {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use crate::worker::background::ShimImage;
        use crate::worker::config::WorkdirIdentity;
        use crate::worker::executor::WorkdirExecutor;
        use crate::worker::sandbox::SandboxContext;
        use cloudthinker_client::auth::worker_store::private_directory;

        let temp = tempfile::tempdir().unwrap();
        let store = WorkerStore::open(&temp.path().join("store"), server_uri).unwrap();
        store
            .save(&WorkerCredential {
                target_id,
                name: "build".into(),
                token: initial_token.into(),
            })
            .unwrap();
        let work = temp.path().join("project");
        std::fs::create_dir(&work).unwrap();
        let state = temp.path().join("state");
        private_directory(&state).unwrap();
        let identity = Arc::new(WorkdirIdentity::open(&work, &state, target_id).unwrap());
        let shim = ShimImage::open("/bin/true".into(), &BTreeMap::new())
            .await
            .unwrap();
        let executor = Arc::new(WorkdirExecutor::new(
            identity,
            BTreeMap::new(),
            vec![initial_token.into()],
            shim,
            SandboxContext::unavailable("tests run without the sandbox"),
        ));
        let client = WorkerClient::new(server_uri, initial_token, "0.13.20").unwrap();
        let rotator = Rotator::new(
            store,
            client,
            executor,
            target_id,
            "build".into(),
            initial_token.into(),
        );
        (temp, rotator)
    }

    #[tokio::test]
    async fn rotator_does_not_revert_to_stale_disk_token_after_failed_save() {
        use std::os::unix::fs::PermissionsExt;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let target_id = Uuid::from_u128(42);
        let (temp, rotator) = rotator_fixture(&server.uri(), target_id, "tok-1").await;
        let state_root = rotator.store.state_root().to_path_buf();

        Mock::given(method("POST"))
            .and(path("/api/v1/executor-workers/credential/rotate"))
            .and(header("authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "credential": "tok-2",
                "credential_generation": 2,
                "expires_at": chrono::Utc::now(),
                "target_id": target_id,
            })))
            .expect(1)
            .mount(&server)
            .await;
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o500)).unwrap();
        rotator.rotate().await.unwrap();
        std::fs::set_permissions(&state_root, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(rotator.current_token(), "tok-2");
        assert!(rotator.executor.contains_secret("tok-2"));
        assert_eq!(
            rotator.store.load(&target_id.to_string()).unwrap().token,
            "tok-1"
        );

        Mock::given(method("POST"))
            .and(path("/api/v1/executor-workers/credential/rotate"))
            .and(header("authorization", "Bearer tok-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "credential": "tok-3",
                "credential_generation": 3,
                "expires_at": chrono::Utc::now(),
                "target_id": target_id,
            })))
            .expect(1)
            .mount(&server)
            .await;

        rotator.rotate().await.unwrap();
        assert_eq!(rotator.current_token(), "tok-3");
        assert!(rotator.executor.contains_secret("tok-3"));
        assert_eq!(
            rotator.store.load(&target_id.to_string()).unwrap().token,
            "tok-3"
        );
        drop(temp);
    }

    #[tokio::test]
    async fn rotator_adopts_genuinely_new_disk_token_without_calling_server() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let target_id = Uuid::from_u128(43);
        let (_temp, rotator) = rotator_fixture(&server.uri(), target_id, "tok-1").await;

        Mock::given(method("POST"))
            .and(path("/api/v1/executor-workers/credential/rotate"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        rotator
            .store
            .save(&WorkerCredential {
                target_id,
                name: "build".into(),
                token: "tok-external".into(),
            })
            .unwrap();

        rotator.rotate().await.unwrap();
        assert_eq!(rotator.current_token(), "tok-external");
        assert!(rotator.executor.contains_secret("tok-external"));
    }

    #[tokio::test]
    async fn rotator_serializes_concurrent_rotations_without_divergence() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        struct SequentialRotate {
            target_id: Uuid,
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
            calls: Arc<AtomicUsize>,
        }

        impl Respond for SequentialRotate {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(active, Ordering::SeqCst);
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                let expected_auth = format!("Bearer tok-{call}");
                let actual_auth = request
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                assert_eq!(actual_auth, expected_auth);
                std::thread::sleep(std::time::Duration::from_millis(50));
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                let next = format!("tok-{}", call + 1);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "credential": next,
                    "credential_generation": call + 1,
                    "expires_at": chrono::Utc::now(),
                    "target_id": self.target_id,
                }))
            }
        }

        let server = MockServer::start().await;
        let target_id = Uuid::from_u128(44);
        let (_temp, rotator) = rotator_fixture(&server.uri(), target_id, "tok-1").await;
        let rotator = Arc::new(rotator);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));

        Mock::given(method("POST"))
            .and(path("/api/v1/executor-workers/credential/rotate"))
            .respond_with(SequentialRotate {
                target_id,
                in_flight: in_flight.clone(),
                max_in_flight: max_in_flight.clone(),
                calls: calls.clone(),
            })
            .expect(2)
            .mount(&server)
            .await;

        let first = rotator.clone();
        let second = rotator.clone();
        let (r1, r2) = tokio::join!(first.rotate(), second.rotate());
        r1.unwrap();
        r2.unwrap();

        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(rotator.current_token(), "tok-3");
        assert_eq!(
            rotator.store.load(&target_id.to_string()).unwrap().token,
            "tok-3"
        );
        assert!(rotator.executor.contains_secret("tok-2"));
        assert!(rotator.executor.contains_secret("tok-3"));
    }

    #[tokio::test]
    async fn rotator_rejects_invalid_rotated_credential_without_updating_state() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let target_id = Uuid::from_u128(45);
        let (_temp, rotator) = rotator_fixture(&server.uri(), target_id, "tok-1").await;

        Mock::given(method("POST"))
            .and(path("/api/v1/executor-workers/credential/rotate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "credential": "bad\ntoken",
                "credential_generation": 2,
                "expires_at": chrono::Utc::now(),
                "target_id": target_id,
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert!(matches!(rotator.rotate().await, Err(CtError::Protocol(_))));
        assert_eq!(rotator.current_token(), "tok-1");
        assert_eq!(
            rotator.store.load(&target_id.to_string()).unwrap().token,
            "tok-1"
        );
    }

    #[tokio::test]
    async fn rotator_marks_unadoptable_token_seen_without_updating_current() {
        let server = wiremock::MockServer::start().await;
        let target_id = Uuid::from_u128(46);
        let (_temp, rotator) = rotator_fixture(&server.uri(), target_id, "tok-1").await;

        let bad_token = "tok-\n-bad".to_owned();
        assert!(matches!(
            rotator.switch(bad_token.clone()),
            Err(CtError::Auth(_))
        ));
        assert_eq!(rotator.current_token(), "tok-1");
        assert!(!rotator.should_adopt_disk_token(&bad_token));
        assert!(rotator.executor.contains_secret(&bad_token));
    }
}
