use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::client::{CtClient, CyberDiscoveryTarget, EvidenceFile};
use crate::error::{CtError, CtResult};

const MAX_DISCOVERY_EVIDENCE_FILE_BYTES: usize = 400 * 1024;
const MAX_DISCOVERY_EVIDENCE_BATCH_BYTES: usize = 512 * 1024;
const MAX_DISCOVERY_EVIDENCE_BATCH_FILES: usize = 100;
const MAX_DISCOVERY_CANDIDATE_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct CyberDiscoveryManifest {
    pub version: u64,
    pub run_id: Uuid,
    pub targets: Vec<CyberDiscoveryTarget>,
    pub frameworks: Vec<String>,
    pub mode: String,
    pub intensity: String,
    pub context_dir: String,
    pub workspace_dir: String,
    pub repository_roots: Vec<String>,
    pub identity_labels: Vec<String>,
    pub repository_available: bool,
}

impl CyberDiscoveryManifest {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| format!("discovery manifest: {error}"))
    }
}

pub fn cyber_discovery_identity_manifest(identities: &[(String, String)]) -> String {
    let identities: Vec<Value> = identities
        .iter()
        .map(|(label, auth_env)| json!({"label": label, "auth_env": auth_env}))
        .collect();
    json!({ "identities": identities }).to_string()
}

pub fn cyber_discovery_auth_value(header: &str) -> Result<String, String> {
    let malformed = || "configured Cyber identity header is malformed".to_string();
    let (name, value) = header.split_once(':').ok_or_else(malformed)?;
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        || value.is_empty()
        || value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
    {
        return Err(malformed());
    }
    Ok(json!({"headers": [format!("{name}: {value}")], "cookie": null}).to_string())
}

pub fn cyber_discovery_redact(stderr: &[u8], auth_values: &[String]) -> Vec<u8> {
    let mut text = String::from_utf8_lossy(stderr).into_owned();
    for auth in auth_values {
        let Ok(value) = serde_json::from_str::<Value>(auth) else {
            continue;
        };
        let headers = value["headers"].as_array().into_iter().flatten();
        for header in headers.filter_map(Value::as_str) {
            let Some((_, secret)) = header.split_once(':') else {
                continue;
            };
            let secret = secret.trim();
            let credential = secret
                .rsplit_once(' ')
                .map_or("", |(_, token)| token.trim());
            for part in [secret, credential] {
                if !part.is_empty() {
                    text = text.replace(part, "[redacted]");
                }
            }
        }
    }
    text.into_bytes()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CyberDiscoveryHealth {
    pub run_id: Uuid,
    pub overall_state: String,
    pub total_candidates: u64,
    pub usable_current_surface: bool,
    pub blind_spots: Vec<String>,
    pub collector_results: Vec<CyberDiscoveryCollectorHealth>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CyberDiscoveryCollectorHealth {
    pub collector: String,
    pub state: String,
    pub reason: String,
}

#[derive(Debug)]
pub struct CyberDiscoveryArtifacts {
    pub surfaces: Vec<EvidenceFile>,
    pub report: EvidenceFile,
}

pub fn cyber_discovery_artifacts(
    run_id: Uuid,
    discovery_dir: &Path,
) -> Result<(CyberDiscoveryHealth, CyberDiscoveryArtifacts), String> {
    let read_error =
        |path: &Path, error: std::io::Error| format!("cannot read {}: {error}", path.display());
    let report_path = discovery_dir.join("report.full.json");
    let report_bytes = std::fs::read(&report_path).map_err(|e| read_error(&report_path, e))?;
    if report_bytes.len() > MAX_DISCOVERY_EVIDENCE_BATCH_BYTES {
        return Err("discovery report exceeds the evidence batch limit".into());
    }
    let health: CyberDiscoveryHealth = serde_json::from_slice(&report_bytes)
        .map_err(|error| format!("invalid discovery report: {error}"))?;
    if health.run_id != run_id {
        return Err("discovery report belongs to a different run".into());
    }
    if !matches!(
        health.overall_state.as_str(),
        "COMPLETED" | "PARTIAL" | "FAILED"
    ) {
        return Err("discovery report has an unknown overall state".into());
    }

    let candidates_path = discovery_dir.join("candidates.ndjson");
    let candidates =
        std::fs::File::open(&candidates_path).map_err(|e| read_error(&candidates_path, e))?;
    let candidates_size = candidates
        .metadata()
        .map_err(|e| read_error(&candidates_path, e))?
        .len();
    if candidates_size > MAX_DISCOVERY_CANDIDATE_BYTES {
        return Err("discovery candidates exceed the local processing limit".into());
    }
    let mut surfaces = Vec::new();
    let mut candidate_count = 0u64;
    let mut chunks = BTreeMap::<String, (usize, String)>::new();
    for (line_index, line) in BufReader::new(candidates).lines().enumerate() {
        let line =
            line.map_err(|error| format!("cannot read discovery candidate line: {error}"))?;
        if line.trim().is_empty() {
            continue;
        }
        candidate_count += 1;
        let invalid = |what: &str| format!("discovery candidate line {} {what}", line_index + 1);
        let row: Value = serde_json::from_str(&line).map_err(|error| {
            format!(
                "invalid discovery candidate line {}: {error}",
                line_index + 1
            )
        })?;
        let object = row.as_object().ok_or_else(|| invalid("is not an object"))?;
        let asset_type = object
            .get("asset_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid("has no asset_type"))?;
        if !asset_type.bytes().all(|value| {
            value.is_ascii_lowercase() || value.is_ascii_digit() || b"_-".contains(&value)
        }) {
            return Err(invalid("has an unsafe asset_type"));
        }
        if object
            .get("locator")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
            || !object.get("properties").is_some_and(Value::is_object)
            || !object
                .get("source")
                .and_then(Value::as_str)
                .is_some_and(|value| matches!(value, "documented" | "shadow"))
        {
            return Err(invalid("is missing normalized surface fields"));
        }
        let serialized =
            serde_json::to_string(&row).map_err(|error| format!("discovery candidate: {error}"))?;
        if serialized.len() + 1 > MAX_DISCOVERY_EVIDENCE_FILE_BYTES {
            return Err(invalid("exceeds the surface evidence limit"));
        }
        let (chunk_index, content) = chunks
            .entry(asset_type.to_string())
            .or_insert_with(|| (1, String::new()));
        if content.len() + serialized.len() + 1 > MAX_DISCOVERY_EVIDENCE_FILE_BYTES {
            surfaces.push(surface_file(
                asset_type,
                *chunk_index,
                std::mem::take(content),
            ));
            *chunk_index += 1;
        }
        content.push_str(&serialized);
        content.push('\n');
    }
    for (asset_type, (chunk_index, content)) in chunks {
        if !content.is_empty() {
            surfaces.push(surface_file(&asset_type, chunk_index, content));
        }
    }
    if candidate_count != health.total_candidates {
        return Err("discovery candidate count does not match the canonical report".into());
    }
    let report = String::from_utf8(report_bytes)
        .map_err(|error| format!("discovery report is not UTF-8: {error}"))?;
    let report = EvidenceFile {
        path: "discovery/report.full.json".to_string(),
        size_bytes: report.len() as u64,
        content: Some(report),
        content_base64: None,
        mime_type: Some("application/json".to_string()),
    };
    Ok((health, CyberDiscoveryArtifacts { surfaces, report }))
}

fn surface_file(asset_type: &str, chunk: usize, content: String) -> EvidenceFile {
    EvidenceFile {
        path: format!("surface/{asset_type}-{chunk}.ndjson"),
        size_bytes: content.len() as u64,
        content: Some(content),
        content_base64: None,
        mime_type: Some("application/x-ndjson".to_string()),
    }
}

impl CtClient {
    pub async fn cyber_publish_discovery(
        &self,
        run_id: Uuid,
        artifacts: CyberDiscoveryArtifacts,
    ) -> CtResult<()> {
        let mut batches: Vec<(Vec<EvidenceFile>, usize)> = Vec::new();
        for file in artifacts.surfaces {
            let bytes = file.content.as_ref().map_or(0, String::len);
            if bytes > MAX_DISCOVERY_EVIDENCE_BATCH_BYTES {
                return Err(CtError::Usage(format!(
                    "discovery surface `{}` exceeds the upload batch limit",
                    file.path
                )));
            }
            match batches.last_mut() {
                Some((batch, size))
                    if batch.len() < MAX_DISCOVERY_EVIDENCE_BATCH_FILES
                        && *size + bytes <= MAX_DISCOVERY_EVIDENCE_BATCH_BYTES =>
                {
                    *size += bytes;
                    batch.push(file);
                }
                _ => batches.push((vec![file], bytes)),
            }
        }
        batches.push((vec![artifacts.report], 0));
        for (files, _) in batches {
            let expected: BTreeSet<String> = files.iter().map(|file| file.path.clone()).collect();
            let receipt = self.cyber_submit_evidence(run_id, files).await?;
            if !receipt.skipped.is_empty()
                || receipt.written.into_iter().collect::<BTreeSet<_>>() != expected
            {
                return Err(CtError::Usage(
                    "CloudThinker did not persist every discovery evidence file; the report completion marker was withheld".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockTokenStore, stored};
    use std::sync::Arc;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn publication_fixture() -> CyberDiscoveryArtifacts {
        let file = |path: &str, size: usize| EvidenceFile {
            path: path.to_string(),
            content: Some("a".repeat(size)),
            content_base64: None,
            mime_type: None,
            size_bytes: u64::try_from(size).unwrap(),
        };
        CyberDiscoveryArtifacts {
            surfaces: vec![
                file("surface/endpoint-1.ndjson", 300_000),
                file("surface/endpoint-2.ndjson", 300_000),
            ],
            report: file("discovery/report.full.json", 2),
        }
    }

    fn client(server: &MockServer) -> CtClient {
        CtClient::new(
            server.uri(),
            Arc::new(MockTokenStore::read_only(Some(stored(
                "test-access",
                "test-refresh",
            )))),
        )
        .unwrap()
    }

    fn body(request: &Request) -> Value {
        serde_json::from_slice(&request.body).unwrap()
    }

    #[tokio::test]
    async fn report_is_published_after_every_surface_batch() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let paths: Vec<_> = body(request)["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|file| file["path"].clone())
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({"written": paths, "skipped": []}))
            })
            .mount(&server)
            .await;
        client(&server)
            .cyber_publish_discovery(Uuid::from_u128(17), publication_fixture())
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<String> = requests
            .iter()
            .map(|request| {
                let body = body(request);
                assert_eq!(body["files"].as_array().unwrap().len(), 1);
                body["files"][0]["path"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            paths,
            [
                "surface/endpoint-1.ndjson",
                "surface/endpoint-2.ndjson",
                "discovery/report.full.json"
            ]
        );
    }

    #[tokio::test]
    async fn rejected_surface_batch_never_publishes_report() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"written": [], "skipped": []})),
            )
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .cyber_publish_discovery(Uuid::from_u128(17), publication_fixture())
                .await
                .is_err()
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            body(&requests[0])["files"][0]["path"],
            "surface/endpoint-1.ndjson"
        );
    }

    #[test]
    fn discovery_artifacts_preserve_properties_and_reject_wrong_run() {
        let directory = tempfile::tempdir().unwrap();
        let run_id = Uuid::from_u128(0x11);
        std::fs::write(
            directory.path().join("report.full.json"),
            format!(
                "{{\"run_id\":\"{run_id}\",\"overall_state\":\"PARTIAL\",\"total_candidates\":1,\"usable_current_surface\":true,\"blind_spots\":[\"bounded\"],\"collector_results\":[{{\"collector\":\"context\",\"state\":\"PARTIAL\",\"reason\":\"bounded\"}}]}}"
            ),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("candidates.ndjson"),
            "{\"asset_type\":\"endpoint\",\"locator\":\"GET /health\",\"properties\":{\"confidence\":\"declared\"},\"source\":\"documented\"}\n",
        )
        .unwrap();

        let (health, artifacts) = cyber_discovery_artifacts(run_id, directory.path()).unwrap();

        assert_eq!(health.overall_state, "PARTIAL");
        assert_eq!(artifacts.report.path, "discovery/report.full.json");
        assert_eq!(artifacts.surfaces[0].path, "surface/endpoint-1.ndjson");
        assert!(
            artifacts.surfaces[0]
                .content
                .as_deref()
                .is_some_and(|content| content.contains("\"properties\""))
        );
        assert!(matches!(
            cyber_discovery_artifacts(Uuid::from_u128(0x12), directory.path()),
            Err(message) if message.contains("different run")
        ));
    }
}
