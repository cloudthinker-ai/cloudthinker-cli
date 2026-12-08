use std::io;
use std::path::{Component, Path};

use cloudthinker_client::CyberMemorySnapshot;
use serde::Serialize;
use uuid::Uuid;

use crate::commands::{build_client, render_fetched};
use crate::engine::exit::{self, ExitCode};
use crate::engine::output;
use crate::engine::private_fs::{ensure_private_dir, write_private_file, write_private_json_file};

#[derive(Debug, Serialize)]
struct PullSummary {
    app_id: Uuid,
    findings: usize,
    surface_items: usize,
    context_sources: usize,
    downloaded_context_files: usize,
    output_dir: String,
}

pub async fn pull(
    base_url: &str,
    workspace: Option<&str>,
    app_id: Uuid,
    output_dir: &Path,
    include_context: bool,
    json: bool,
) -> ExitCode {
    let snapshot = match build_client(base_url, workspace) {
        Ok(client) => client.cyber_pull_memory(app_id, include_context).await,
        Err(error) => Err(error),
    };
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => return exit::report(&error),
    };
    let summary = match save_snapshot(output_dir, &snapshot) {
        Ok(summary) => summary,
        Err(error) => return exit::finish_output(Err(error.to_string())),
    };
    render_fetched(Ok(summary), json, |summary| {
        output::print_lines(&[format!(
            "Pulled {} findings, {} surface items, and {} context sources to {}",
            summary.findings,
            summary.surface_items,
            summary.context_sources,
            output::terminal_text(&summary.output_dir)
        )])
    })
}

fn save_snapshot(output_dir: &Path, snapshot: &CyberMemorySnapshot) -> io::Result<PullSummary> {
    let context_dir = output_dir.join("context");
    ensure_private_dir(output_dir)?;
    ensure_private_dir(&context_dir)?;
    write_private_json_file(&output_dir.join("findings.json"), &snapshot.findings)
        .and_then(|()| write_private_json_file(&output_dir.join("surface.json"), &snapshot.surface))
        .and_then(|()| {
            write_private_json_file(&context_dir.join("sources.json"), &snapshot.context_sources)
        })
        .map_err(io::Error::other)?;
    for file in &snapshot.context_files {
        let relative = Path::new(&file.relative_path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "context file path is not relative and normalized",
            ));
        }
        let mut directory = output_dir.to_path_buf();
        for component in relative.parent().into_iter().flat_map(Path::components) {
            directory.push(component);
            ensure_private_dir(&directory)?;
        }
        write_private_file(&output_dir.join(relative), &file.bytes).map_err(io::Error::other)?;
    }
    Ok(PullSummary {
        app_id: snapshot.app_id,
        findings: snapshot.findings.len(),
        surface_items: snapshot.surface.len(),
        context_sources: snapshot.context_sources.len(),
        downloaded_context_files: snapshot.context_files.len(),
        output_dir: output_dir.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use cloudthinker_client::{CyberMemoryContextSource, CyberMemoryFile};
    use std::fs;
    use tempfile::tempdir;

    fn snapshot() -> CyberMemorySnapshot {
        CyberMemorySnapshot {
            app_id: Uuid::new_v4(),
            findings: Vec::new(),
            surface: Vec::new(),
            context_sources: vec![CyberMemoryContextSource {
                source_id: Uuid::new_v4(),
                source_type: "openapi".into(),
                name: "schema.json".into(),
                status: "ready".into(),
                created_at: Utc::now(),
                local_file: Some("context/files/schema.json".into()),
                sha256: Some("abc".into()),
            }],
            context_files: vec![CyberMemoryFile {
                relative_path: "context/files/schema.json".into(),
                content_type: "application/json".into(),
                sha256: "abc".into(),
                bytes: b"{}".to_vec(),
            }],
        }
    }

    #[test]
    fn pull_snapshot_round_trips_context_and_metadata() {
        let temp = tempdir().unwrap();
        let output_dir = temp.path().join("memory");
        let snapshot = snapshot();
        let summary = save_snapshot(&output_dir, &snapshot).unwrap();
        assert_eq!(summary.context_sources, 1);
        assert_eq!(summary.downloaded_context_files, 1);
        assert_eq!(
            fs::read(output_dir.join("context/files/schema.json")).unwrap(),
            b"{}"
        );
        let sources: Vec<CyberMemoryContextSource> =
            serde_json::from_slice(&fs::read(output_dir.join("context/sources.json")).unwrap())
                .unwrap();
        assert_eq!(
            sources[0].local_file.as_deref(),
            Some("context/files/schema.json")
        );
        assert!(output_dir.join("findings.json").is_file());
        assert!(output_dir.join("surface.json").is_file());
        fs::write(output_dir.join("findings.json"), b"stale").unwrap();
        save_snapshot(&output_dir, &snapshot).unwrap();
        assert_eq!(fs::read(output_dir.join("findings.json")).unwrap(), b"[]");
    }

    #[cfg(unix)]
    #[test]
    fn pull_writes_private_files_and_refuses_an_intermediate_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempdir().unwrap();
        let output_dir = temp.path().join("memory");
        save_snapshot(&output_dir, &snapshot()).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&output_dir), 0o700);
        assert_eq!(mode(&output_dir.join("context/files")), 0o700);
        assert_eq!(mode(&output_dir.join("findings.json")), 0o600);
        assert_eq!(mode(&output_dir.join("context/files/schema.json")), 0o600);

        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_file(output_dir.join("context/files/schema.json")).unwrap();
        fs::remove_dir(output_dir.join("context/files")).unwrap();
        symlink(&elsewhere, output_dir.join("context/files")).unwrap();
        assert!(save_snapshot(&output_dir, &snapshot()).is_err());
        assert!(elsewhere.read_dir().unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn pull_rejects_symlink_output_directory() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let link = temp.path().join("link");
        symlink(&actual, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
        assert!(actual.read_dir().unwrap().next().is_none());
    }
}
