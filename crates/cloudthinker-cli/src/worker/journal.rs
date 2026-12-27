use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use cap_std::fs::{Dir, MetadataExt, OpenOptions, OpenOptionsExt, PermissionsExt};
use cloudthinker_client::auth::worker_store::{private_directory, read_private, write_private};
use cloudthinker_client::worker_api::OperationIssuance;
use cloudthinker_client::{CtError, CtResult, worker_types as api};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Received,
    Started,
    Terminal,
    Acknowledged,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationRecord {
    pub operation_id: Uuid,
    pub assignment_id: Uuid,
    pub session_id: Uuid,
    pub sequence: i64,
    pub fence: i64,
    pub digest: String,
    pub effect: api::OperationEffect,
    pub state: JournalState,
    pub result_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease_token: Option<String>,
}

impl OperationRecord {
    pub fn issuance(&self) -> Option<OperationIssuance<'_>> {
        Some(OperationIssuance {
            worker: self.worker_id?,
            assignment: self.assignment_id,
            operation: self.operation_id,
            session: self.session_id,
            fence: self.fence,
            sequence: self.sequence,
            request_digest: &self.digest,
            nonce: self.nonce.as_deref()?,
            lease_token: self.lease_token.as_deref()?,
        })
    }
}

pub struct Delivery {
    operation_id: Uuid,
    assignment_id: Uuid,
    session_id: Uuid,
    sequence: i64,
    fence: i64,
    digest: String,
    effect: api::OperationEffect,
    worker_id: Uuid,
    nonce: String,
    lease_token: String,
}

impl Delivery {
    pub fn of(envelope: &api::OperationEnvelope, worker: Uuid) -> Self {
        Self {
            operation_id: envelope.operation_id,
            assignment_id: envelope.assignment_id,
            session_id: envelope.session_id,
            sequence: envelope.operation_sequence,
            fence: envelope.fence_token,
            digest: envelope.request_digest.clone(),
            effect: envelope.effect,
            worker_id: worker,
            nonce: envelope.nonce.clone(),
            lease_token: envelope.lease_token.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Record<O = OperationRecord> {
    Operation(O),
    Cursor { sequence: u64 },
}

#[derive(PartialEq, Eq)]
enum RetireState {
    Open,
    Unlinked,
    Retired,
}

pub struct ReceiptJournal {
    dir: Dir,
    file: Option<cap_std::fs::File>,
    records: BTreeMap<Uuid, OperationRecord>,
    pending_result_removals: BTreeSet<Uuid>,
    cursor: u64,
    appended: usize,
    retire_state: RetireState,
    poisoned: bool,
}

enum AppendError {
    RolledBack,
    RollbackFailed,
}

trait JournalFile {
    fn len_bytes(&self) -> std::io::Result<u64>;
    fn write_all_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn sync_file_data(&self) -> std::io::Result<()>;
    fn set_file_len(&self, len: u64) -> std::io::Result<()>;
}

impl JournalFile for cap_std::fs::File {
    fn len_bytes(&self) -> std::io::Result<u64> {
        self.metadata().map(|metadata| metadata.len())
    }

    fn write_all_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_all(bytes)
    }

    fn sync_file_data(&self) -> std::io::Result<()> {
        self.sync_data()
    }

    fn set_file_len(&self, len: u64) -> std::io::Result<()> {
        self.set_len(len)
    }
}

fn append_with_rollback(file: &mut impl JournalFile, bytes: &[u8]) -> Result<(), AppendError> {
    let Ok(previous_len) = file.len_bytes() else {
        return Err(AppendError::RolledBack);
    };
    if file
        .write_all_bytes(bytes)
        .and_then(|()| file.sync_file_data())
        .is_ok()
    {
        return Ok(());
    }
    if file
        .set_file_len(previous_len)
        .and_then(|()| file.sync_file_data())
        .is_ok()
    {
        Err(AppendError::RolledBack)
    } else {
        Err(AppendError::RollbackFailed)
    }
}

#[derive(Clone)]
pub struct Journal(std::sync::Arc<std::sync::Mutex<ReceiptJournal>>);

pub fn remove_abandoned(
    state: &Path,
    now: std::time::SystemTime,
    max_age: std::time::Duration,
    saved_result_max_age: std::time::Duration,
) {
    let Ok(entries) = std::fs::read_dir(state) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if Uuid::parse_str(&name).is_err() {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = std::fs::symlink_metadata(path.join("journal.jsonl"))
            .and_then(|journal| journal.modified())
            .or_else(|_| metadata.modified());
        let Some(age) = modified
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
        else {
            continue;
        };
        if age >= max_age
            && (age >= saved_result_max_age || !holds_saved_result(&path))
            && let Err(error) = std::fs::remove_dir_all(&path)
        {
            super::telemetry::emit(
                super::telemetry::Level::Warn,
                "journal_cleanup_failed",
                super::telemetry::Fields::default(),
                &format!("Could not remove the abandoned receipt journal {name}: {error}"),
            );
        }
    }
}

pub fn with_saved_results(state: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(state) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| Uuid::parse_str(name).is_ok())
        })
        .map(|entry| entry.path())
        .filter(|path| holds_saved_result(path))
        .collect()
}

fn holds_saved_result(path: &Path) -> bool {
    let Ok(dir) = private_directory(path) else {
        return false;
    };
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    let Ok(file) = dir.open_with("journal.jsonl", &options) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut records = BTreeMap::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(count) = (&mut reader).take(16385).read_until(b'\n', &mut line) else {
            return false;
        };
        if count == 0 {
            break;
        }
        if count > 16384 {
            return false;
        }
        if line.last() != Some(&b'\n') {
            break;
        }
        match serde_json::from_slice::<Record>(&line) {
            Ok(Record::Operation(operation)) => {
                records.insert(operation.operation_id, operation);
            }
            Ok(Record::Cursor { .. }) => {}
            Err(_) => return false,
        }
    }
    records
        .values()
        .any(|record| record.state == JournalState::Terminal && record.issuance().is_some())
}

impl Journal {
    pub async fn open(path: std::path::PathBuf) -> CtResult<Self> {
        tokio::task::spawn_blocking(move || {
            ReceiptJournal::open(&path)
                .map(|journal| Self(std::sync::Arc::new(std::sync::Mutex::new(journal))))
        })
        .await
        .map_err(|_| journal_error())?
    }

    pub async fn apply<R: Send + 'static>(
        &self,
        action: impl FnOnce(&mut ReceiptJournal) -> CtResult<R> + Send + 'static,
    ) -> CtResult<R> {
        let journal = self.0.clone();
        tokio::task::spawn_blocking(move || {
            action(&mut *journal.lock().map_err(|_| journal_error())?)
        })
        .await
        .map_err(|_| journal_error())?
    }

    pub async fn retire(&self, path: std::path::PathBuf) -> CtResult<()> {
        self.apply(move |journal| {
            if journal.retire_state == RetireState::Retired {
                return Ok(());
            }
            let parent = private_directory(path.parent().ok_or_else(journal_error)?)?;
            let dir_name = path.file_name().ok_or_else(journal_error)?;
            if journal.retire_state == RetireState::Open {
                journal.ensure_open()?;
                if journal
                    .records
                    .values()
                    .any(|record| record.state != JournalState::Acknowledged)
                {
                    return Ok(());
                }
                journal.compact()?;
                let dir = private_directory(&path)?;
                let opened_meta = journal
                    .dir
                    .open(".")
                    .map_err(|_| journal_error())?
                    .metadata()
                    .map_err(|_| journal_error())?;
                let target_meta = dir
                    .open(".")
                    .map_err(|_| journal_error())?
                    .metadata()
                    .map_err(|_| journal_error())?;
                if opened_meta.dev() != target_meta.dev() || opened_meta.ino() != target_meta.ino()
                {
                    return Err(journal_error());
                }
                if journal
                    .dir
                    .entries()
                    .map_err(|_| journal_error())?
                    .take(2)
                    .count()
                    != 1
                {
                    return Ok(());
                }
                journal
                    .dir
                    .remove_file("journal.jsonl")
                    .map_err(|_| journal_error())?;
                // Close the unlinked file handle and move to Unlinked so later
                // mutations fail closed while retire() remains retryable for
                // directory sync and removal if a later step fails.
                journal.file = None;
                journal.retire_state = RetireState::Unlinked;
            }
            let dir_exists = match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    let dir = private_directory(&path)?;
                    let opened_meta = journal
                        .dir
                        .open(".")
                        .map_err(|_| journal_error())?
                        .metadata()
                        .map_err(|_| journal_error())?;
                    let target_meta = dir
                        .open(".")
                        .map_err(|_| journal_error())?
                        .metadata()
                        .map_err(|_| journal_error())?;
                    if opened_meta.dev() != target_meta.dev()
                        || opened_meta.ino() != target_meta.ino()
                    {
                        return Err(journal_error());
                    }
                    true
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => return Err(journal_error()),
            };
            if dir_exists {
                journal.sync_dir()?;
                match parent.remove_dir(dir_name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(journal_error()),
                }
            }
            parent
                .open(".")
                .map_err(|_| journal_error())?
                .sync_all()
                .map_err(|_| journal_error())?;
            journal.retire_state = RetireState::Retired;
            Ok(())
        })
        .await
    }
}

impl ReceiptJournal {
    pub fn open(path: &Path) -> CtResult<Self> {
        let dir = private_directory(path)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
        let file = dir
            .open_with("journal.jsonl", &options)
            .map_err(|_| journal_error())?;
        let metadata = file.metadata().map_err(|_| journal_error())?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(journal_error());
        }
        let reader_file = file.try_clone().map_err(|_| journal_error())?;
        let mut journal = Self {
            dir,
            file: Some(file),
            records: BTreeMap::new(),
            pending_result_removals: BTreeSet::new(),
            cursor: 0,
            appended: 0,
            retire_state: RetireState::Open,
            poisoned: false,
        };
        let mut reader = BufReader::new(reader_file);
        let mut line = Vec::new();
        let mut valid_length = 0;
        loop {
            line.clear();
            let count = (&mut reader)
                .take(16385)
                .read_until(b'\n', &mut line)
                .map_err(|_| journal_error())?;
            if count == 0 {
                break;
            }
            if count > 16384 {
                return Err(journal_error());
            }
            if line.last() != Some(&b'\n') {
                let file = journal.file.as_mut().ok_or_else(journal_error)?;
                file.set_len(valid_length).map_err(|_| journal_error())?;
                file.sync_all().map_err(|_| journal_error())?;
                break;
            }
            let record: Record = serde_json::from_slice(&line).map_err(|_| journal_error())?;
            match record {
                Record::Operation(operation) => {
                    if operation.state == JournalState::Acknowledged {
                        journal.remove_result(operation.operation_id)?;
                        journal.records.remove(&operation.operation_id);
                    } else {
                        journal.records.insert(operation.operation_id, operation);
                    }
                    if journal.records.len() > 4096 {
                        return Err(journal_error());
                    }
                }
                Record::Cursor { sequence } => {
                    journal.cursor = sequence;
                }
            }
            valid_length += count as u64;
        }
        journal.compact()?;
        Ok(journal)
    }

    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    pub fn records(&self) -> Vec<OperationRecord> {
        self.records.values().cloned().collect()
    }

    pub fn received(&mut self, delivery: Delivery) -> CtResult<JournalState> {
        self.ensure_open()?;
        if let Some(record) = self.records.get(&delivery.operation_id) {
            if record.digest != delivery.digest
                || record.sequence != delivery.sequence
                || record.session_id != delivery.session_id
                || record.assignment_id != delivery.assignment_id
            {
                return Err(journal_error());
            }
            if delivery.fence < record.fence {
                return Err(CtError::Protocol(
                    "stale fence token rejected; operation was already recorded under a newer fence".into(),
                ));
            }
            if record.fence != delivery.fence && record.state != JournalState::Acknowledged {
                let replayable = record.state == JournalState::Received
                    || matches!(
                        (&record.effect, &delivery.effect),
                        (api::OperationEffect::Read, api::OperationEffect::Read)
                            | (
                                api::OperationEffect::IdempotentMutation,
                                api::OperationEffect::IdempotentMutation,
                            )
                    );
                if !replayable {
                    return Err(CtError::Protocol(
                        "operation may already have executed; reconciliation required".into(),
                    ));
                }
                let redelivered = OperationRecord {
                    fence: delivery.fence,
                    state: JournalState::Received,
                    result_digest: None,
                    worker_id: Some(delivery.worker_id),
                    nonce: Some(delivery.nonce),
                    lease_token: Some(delivery.lease_token),
                    ..record.clone()
                };
                self.append(&Record::Operation(&redelivered))?;
                self.records.insert(delivery.operation_id, redelivered);
                if let Err(error) = self.remove_result_and_sync(delivery.operation_id) {
                    self.pending_result_removals.insert(delivery.operation_id);
                    return Err(error);
                }
                self.pending_result_removals.remove(&delivery.operation_id);
                return Ok(JournalState::Received);
            }
            let state = record.state.clone();
            if state == JournalState::Received
                && self
                    .pending_result_removals
                    .contains(&delivery.operation_id)
            {
                // Always sync the directory even when the file is already absent,
                // because an earlier attempt may have unlinked it before sync_dir failed.
                self.remove_result(delivery.operation_id)?;
                self.sync_dir()?;
                self.pending_result_removals.remove(&delivery.operation_id);
            }
            return Ok(state);
        }
        if self.records.len() >= 4096 {
            self.compact()?;
        }
        if self.records.len() >= 4096 {
            return Err(journal_error());
        }
        let record = OperationRecord {
            operation_id: delivery.operation_id,
            assignment_id: delivery.assignment_id,
            session_id: delivery.session_id,
            sequence: delivery.sequence,
            fence: delivery.fence,
            digest: delivery.digest,
            effect: delivery.effect,
            state: JournalState::Received,
            result_digest: None,
            worker_id: Some(delivery.worker_id),
            nonce: Some(delivery.nonce),
            lease_token: Some(delivery.lease_token),
        };
        self.append(&Record::Operation(&record))?;
        self.records.insert(delivery.operation_id, record);
        Ok(JournalState::Received)
    }

    pub fn advance_cursor(&mut self, sequence: u64) -> CtResult<()> {
        self.ensure_open()?;
        if sequence == self.cursor {
            return Ok(());
        }
        if sequence < self.cursor {
            return Err(journal_error());
        }
        self.append(&Record::Cursor { sequence })?;
        self.cursor = sequence;
        Ok(())
    }

    pub fn started(&mut self, operation: Uuid) -> CtResult<()> {
        self.ensure_open()?;
        self.transition(operation, JournalState::Started, None)
    }

    pub fn terminal(
        &mut self,
        operation: Uuid,
        result: &api::WorkerOperationResult,
    ) -> CtResult<()> {
        self.ensure_open()?;
        let previous = self.records.get(&operation).ok_or_else(journal_error)?;
        if previous.state != JournalState::Started {
            return Err(journal_error());
        }
        let bytes = serde_json::to_vec(result).map_err(|_| journal_error())?;
        if bytes.len() > 2_800_000 {
            return Err(journal_error());
        }
        let digest = format!("{:x}", Sha256::digest(&bytes));
        write_private(&self.dir, &format!("{operation}.result"), &bytes)?;
        if let Err(error) = self.transition(operation, JournalState::Terminal, Some(digest)) {
            if self
                .records
                .get(&operation)
                .is_none_or(|record| record.state != JournalState::Terminal)
            {
                let _ = self.remove_result_and_sync(operation);
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn result(&self, operation: Uuid) -> CtResult<api::WorkerOperationResult> {
        self.ensure_open()?;
        let record = self.records.get(&operation).ok_or_else(journal_error)?;
        let bytes = read_private(&self.dir, &format!("{operation}.result"), 2_800_000)?;
        if record.result_digest.as_deref() != Some(&format!("{:x}", Sha256::digest(&bytes))) {
            return Err(journal_error());
        }
        serde_json::from_slice(&bytes).map_err(|_| journal_error())
    }

    pub fn acknowledge(&mut self, operation: Uuid) -> CtResult<()> {
        self.ensure_open()?;
        self.transition(operation, JournalState::Acknowledged, None)?;
        self.remove_result_and_sync(operation)?;
        self.pending_result_removals.remove(&operation);
        Ok(())
    }

    fn ensure_open(&self) -> CtResult<()> {
        if self.retire_state != RetireState::Open || self.poisoned {
            return Err(journal_error());
        }
        Ok(())
    }

    fn sync_dir(&self) -> CtResult<()> {
        self.dir
            .open(".")
            .map_err(|_| journal_error())?
            .sync_all()
            .map_err(|_| journal_error())
    }

    fn remove_result_and_sync(&self, operation: Uuid) -> CtResult<()> {
        match self.dir.remove_file(format!("{operation}.result")) {
            Ok(()) => self.sync_dir(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(journal_error()),
        }
    }

    fn transition(
        &mut self,
        operation: Uuid,
        state: JournalState,
        result_digest: Option<String>,
    ) -> CtResult<()> {
        self.ensure_open()?;
        let previous = self.records.get(&operation).ok_or_else(journal_error)?;
        let allowed = matches!(
            (&previous.state, &state),
            (JournalState::Received, JournalState::Started)
                | (JournalState::Started, JournalState::Terminal)
                | (JournalState::Terminal, JournalState::Acknowledged)
                | (
                    JournalState::Received | JournalState::Started,
                    JournalState::Acknowledged
                )
        );
        if !allowed {
            return Err(journal_error());
        }
        let record = OperationRecord {
            state,
            result_digest: result_digest.or_else(|| previous.result_digest.clone()),
            ..previous.clone()
        };
        self.append(&Record::Operation(&record))?;
        self.records.insert(operation, record);
        if self.appended >= 1024 {
            self.compact()?;
        }
        Ok(())
    }

    fn remove_result(&self, operation: Uuid) -> CtResult<()> {
        match self.dir.remove_file(format!("{operation}.result")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(journal_error()),
        }
    }

    fn compact(&mut self) -> CtResult<()> {
        self.ensure_open()?;
        for record in self
            .records
            .values()
            .filter(|r| r.state == JournalState::Acknowledged)
        {
            self.remove_result(record.operation_id)?;
        }
        for operation in &self.pending_result_removals {
            self.remove_result(*operation)?;
        }
        let mut bytes = Vec::new();
        for record in self
            .records
            .values()
            .filter(|r| r.state != JournalState::Acknowledged)
        {
            serde_json::to_writer(&mut bytes, &Record::Operation(record))
                .map_err(|_| journal_error())?;
            bytes.push(b'\n');
        }
        serde_json::to_writer(
            &mut bytes,
            &Record::<&OperationRecord>::Cursor {
                sequence: self.cursor,
            },
        )
        .map_err(|_| journal_error())?;
        bytes.push(b'\n');
        write_private(&self.dir, "journal.jsonl", &bytes)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .append(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
        match self.dir.open_with("journal.jsonl", &options) {
            Ok(file) => self.file = Some(file),
            Err(_) => {
                self.file = None;
                self.poisoned = true;
                return Err(journal_error());
            }
        }
        self.records
            .retain(|_, r| r.state != JournalState::Acknowledged);
        self.pending_result_removals.clear();
        self.appended = 0;
        Ok(())
    }

    fn append(&mut self, record: &Record<&OperationRecord>) -> CtResult<()> {
        self.ensure_open()?;
        let mut bytes = serde_json::to_vec(record).map_err(|_| journal_error())?;
        bytes.push(b'\n');
        let file = self.file.as_mut().ok_or_else(journal_error)?;
        match append_with_rollback(file, &bytes) {
            Ok(()) => {
                self.appended += 1;
                Ok(())
            }
            Err(AppendError::RolledBack) => Err(journal_error()),
            Err(AppendError::RollbackFailed) => {
                self.poisoned = true;
                Err(journal_error())
            }
        }
    }
}

fn journal_error() -> CtError {
    CtError::Store(
        "worker receipt journal is unavailable or inconsistent; execution stopped".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKER: Uuid = Uuid::from_u128(7);

    #[test]
    fn an_abandoned_receipt_journal_is_removed_after_a_week() {
        let state = tempfile::tempdir().unwrap();
        let now = std::time::SystemTime::now();
        let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
        let old = state.path().join(Uuid::new_v4().to_string());
        let fresh = state.path().join(Uuid::new_v4().to_string());
        let other = state.path().join("skill-bundles");
        for dir in [&old, &fresh, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("journal.jsonl"), b"{}").unwrap();
        }
        for dir in [&old, &other] {
            std::fs::File::options()
                .write(true)
                .open(dir.join("journal.jsonl"))
                .unwrap()
                .set_modified(now - week - std::time::Duration::from_secs(60))
                .unwrap();
        }

        remove_abandoned(state.path(), now, week, week * 13);

        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    fn envelope() -> api::OperationEnvelope {
        serde_json::from_value(serde_json::json!({ "target_id": Uuid::new_v4(), "session_id": Uuid::new_v4(), "assignment_id": Uuid::new_v4(), "operation_id": Uuid::new_v4(), "operation_sequence": 1, "fence_token": 1, "lease_token": "private-lease", "nonce": "private-nonce", "deadline_at": "2030-01-01T00:00:00Z", "effect": "mutation", "payload": { "kind": "script", "script": "private-script" }, "request_digest": "a".repeat(64) })).unwrap()
    }

    #[test]
    fn open_makes_the_journal_file_durable_before_any_append() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let env = envelope();
        let mut journal = ReceiptJournal::open(&path).unwrap();
        assert!(path.join("journal.jsonl").is_file());
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.started(env.operation_id).unwrap();
        drop(journal);
        let recovered = ReceiptJournal::open(&path).unwrap();
        assert_eq!(recovered.records().len(), 1);
        assert!(recovered.records()[0].state == JournalState::Started);
    }

    #[test]
    fn compaction_preserves_uncertain_operations_and_bounds_completed_history() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        let uncertain = envelope();
        journal.received(Delivery::of(&uncertain, WORKER)).unwrap();
        journal.started(uncertain.operation_id).unwrap();
        for sequence in 2..1800 {
            let mut next = envelope();
            next.operation_sequence = sequence;
            journal.received(Delivery::of(&next, WORKER)).unwrap();
            journal.acknowledge(next.operation_id).unwrap();
            journal.advance_cursor(sequence as u64).unwrap();
        }
        drop(journal);
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        assert_eq!(journal.cursor(), 1799);
        assert!(
            journal.received(Delivery::of(&uncertain, WORKER)).unwrap() == JournalState::Started
        );
        assert_eq!(journal.records().len(), 1);
        assert!(
            std::fs::metadata(root.path().join("journal/journal.jsonl"))
                .unwrap()
                .len()
                < 2048
        );
    }

    #[test]
    fn ca_wo_30_started_survives_restart_and_32_no_payload_in_journal() {
        let root = tempfile::tempdir().unwrap();
        let env = envelope();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.advance_cursor(1).unwrap();
        journal.started(env.operation_id).unwrap();
        drop(journal);
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        assert!(journal.received(Delivery::of(&env, WORKER)).unwrap() == JournalState::Started);
        assert_eq!(journal.cursor(), 1);
        assert!(journal.started(env.operation_id).is_err());
        let text = std::fs::read_to_string(root.path().join("journal/journal.jsonl")).unwrap();
        assert!(!text.contains("script"));
    }

    #[test]
    fn ca_wo_30_torn_records_recover_only_the_last_durable_state() {
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("journal");
        let env = envelope();
        let mut journal = ReceiptJournal::open(&path).unwrap();
        let snapshot = || std::fs::read(path.join("journal.jsonl")).unwrap();
        let mut stages = vec![(snapshot(), None, 0)];
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        stages.push((snapshot(), Some(JournalState::Received), 0));
        journal.advance_cursor(1).unwrap();
        stages.push((snapshot(), Some(JournalState::Received), 1));
        journal.started(env.operation_id).unwrap();
        stages.push((snapshot(), Some(JournalState::Started), 1));
        let result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
        )
        .unwrap();
        journal.terminal(env.operation_id, &result).unwrap();
        stages.push((snapshot(), Some(JournalState::Terminal), 1));
        let result_name = format!("{}.result", env.operation_id);
        let result_bytes = std::fs::read(path.join(&result_name)).unwrap();
        drop(journal);

        for pair in stages.windows(2) {
            let before = &pair[0];
            let after = &pair[1];
            let record = &after.0[before.0.len()..];
            for retained in [0, 1, record.len() / 2, record.len() - 1, record.len()] {
                let root = tempfile::tempdir().unwrap();
                let recovered_path = root.path().join("journal");
                let dir = private_directory(&recovered_path).unwrap();
                let mut bytes = before.0.clone();
                bytes.extend_from_slice(&record[..retained]);
                write_private(&dir, "journal.jsonl", &bytes).unwrap();
                write_private(&dir, &result_name, &result_bytes).unwrap();
                let mut recovered = ReceiptJournal::open(&recovered_path).unwrap();
                let expected = if retained == record.len() {
                    after
                } else {
                    before
                };
                assert_eq!(recovered.cursor(), expected.2);
                let records = recovered.records();
                match &expected.1 {
                    Some(state) => {
                        assert_eq!(records.len(), 1);
                        assert_eq!(records[0].operation_id, env.operation_id);
                        assert_eq!(records[0].assignment_id, env.assignment_id);
                        assert_eq!(records[0].session_id, env.session_id);
                        assert_eq!(records[0].sequence, env.operation_sequence);
                        assert_eq!(records[0].fence, env.fence_token);
                        assert_eq!(records[0].digest, env.request_digest);
                        assert_eq!(records[0].effect, env.effect);
                        assert!(records[0].state == *state);
                        assert!(recovered.received(Delivery::of(&env, WORKER)).unwrap() == *state);
                        if *state == JournalState::Terminal {
                            assert_eq!(
                                records[0].result_digest,
                                Some(format!("{:x}", Sha256::digest(&result_bytes)))
                            );
                            assert_eq!(
                                recovered.result(env.operation_id).unwrap().content_base64,
                                result.content_base64
                            );
                        } else {
                            assert!(records[0].result_digest.is_none());
                            assert!(recovered.result(env.operation_id).is_err());
                        }
                        if *state != JournalState::Received {
                            assert!(recovered.started(env.operation_id).is_err());
                        }
                    }
                    None => assert!(records.is_empty()),
                }
                drop(recovered);
                let reopened = ReceiptJournal::open(&recovered_path).unwrap();
                assert_eq!(reopened.cursor(), expected.2);
                assert_eq!(reopened.records().len(), usize::from(expected.1.is_some()));
                assert_eq!(
                    std::fs::read(recovered_path.join(&result_name)).unwrap(),
                    result_bytes
                );
            }
        }
    }

    #[test]
    fn ca_wo_32_complete_corrupt_record_stops_recovery() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let env = envelope();
        let mut journal = ReceiptJournal::open(&path).unwrap();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.started(env.operation_id).unwrap();
        drop(journal);
        let file = path.join("journal.jsonl");
        let prefix = std::fs::read(&file).unwrap();
        for corrupt in [
            "{invalid-record}\n",
            "{\"kind\":\"unknown\"}\n",
            "{\"kind\":\"cursor\",\"sequence\":1,\"extra\":true}\n",
        ] {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(corrupt.as_bytes());
            std::fs::write(&file, &bytes).unwrap();
            assert!(ReceiptJournal::open(&path).is_err());
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
    }

    #[test]
    fn ca_wo_32_acknowledged_record_recovery_removes_result_spool() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let env = envelope();
        let mut journal = ReceiptJournal::open(&path).unwrap();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.started(env.operation_id).unwrap();
        let result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
        )
        .unwrap();
        journal.terminal(env.operation_id, &result).unwrap();
        let result_path = path.join(format!("{}.result", env.operation_id));
        assert!(result_path.is_file());

        journal
            .transition(env.operation_id, JournalState::Acknowledged, None)
            .unwrap();
        assert!(result_path.is_file());
        drop(journal);

        let recovered = ReceiptJournal::open(&path).unwrap();
        assert!(recovered.records().is_empty());
        assert!(!result_path.exists());
        drop(recovered);

        let reopened = ReceiptJournal::open(&path).unwrap();
        assert!(reopened.records().is_empty());
        assert!(!result_path.exists());
    }

    #[test]
    fn ca_wo_38_idempotent_mutation_redelivers_after_fence_but_mutation_does_not() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        let mut idempotent = envelope();
        idempotent.effect = api::OperationEffect::IdempotentMutation;
        journal.received(Delivery::of(&idempotent, WORKER)).unwrap();
        journal.started(idempotent.operation_id).unwrap();
        let mut replay = idempotent;
        replay.fence_token = 2;
        assert!(journal.received(Delivery::of(&replay, WORKER)).unwrap() == JournalState::Received);
        assert_eq!(journal.records()[0].fence, 2);

        let ordinary = envelope();
        journal.received(Delivery::of(&ordinary, WORKER)).unwrap();
        journal.started(ordinary.operation_id).unwrap();
        let mut ordinary_replay = ordinary;
        ordinary_replay.fence_token = 2;
        assert!(
            journal
                .received(Delivery::of(&ordinary_replay, WORKER))
                .is_err()
        );
    }

    #[test]
    fn a_never_started_mutation_is_delivered_again_under_a_newer_fence() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        let env = envelope();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        let mut replay = env;
        replay.fence_token = 2;
        assert!(journal.received(Delivery::of(&replay, WORKER)).unwrap() == JournalState::Received);
        assert_eq!(journal.records()[0].fence, 2);
    }

    #[test]
    fn a_refused_redelivery_does_not_read_as_a_corrupt_journal() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        let env = envelope();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.started(env.operation_id).unwrap();
        let mut replay = env;
        replay.fence_token = 2;
        let error = journal.received(Delivery::of(&replay, WORKER)).err();
        assert!(matches!(error, Some(CtError::Protocol(_))), "{error:?}");
        let mut forged = replay;
        forged.request_digest = "b".repeat(64);
        let error = journal.received(Delivery::of(&forged, WORKER)).err();
        assert!(matches!(error, Some(CtError::Store(_))), "{error:?}");
    }

    #[test]
    fn journal_records_and_compaction_keep_their_exact_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let file = path.join("journal.jsonl");
        let mut read_env = envelope();
        read_env.operation_id = Uuid::parse_str("a1111111-1111-4111-8111-111111111111").unwrap();
        read_env.assignment_id = Uuid::parse_str("b2222222-2222-4222-8222-222222222222").unwrap();
        read_env.session_id = Uuid::parse_str("c3333333-3333-4333-8333-333333333333").unwrap();
        read_env.effect = api::OperationEffect::Read;
        read_env.request_digest = "d".repeat(64);
        let mut write_env = read_env.clone();
        write_env.operation_id = Uuid::parse_str("e4444444-4444-4444-8444-444444444444").unwrap();
        write_env.operation_sequence = 2;
        write_env.effect = api::OperationEffect::Mutation;
        write_env.request_digest = "f".repeat(64);
        let mut journal = ReceiptJournal::open(&path).unwrap();
        journal.received(Delivery::of(&read_env, WORKER)).unwrap();
        journal.started(read_env.operation_id).unwrap();
        journal.advance_cursor(1).unwrap();
        let mut redelivery = read_env;
        redelivery.fence_token = 2;
        assert!(
            journal.received(Delivery::of(&redelivery, WORKER)).unwrap() == JournalState::Received
        );
        assert!(
            journal.received(Delivery::of(&redelivery, WORKER)).unwrap() == JournalState::Received
        );
        journal.received(Delivery::of(&write_env, WORKER)).unwrap();
        journal.started(write_env.operation_id).unwrap();
        journal.acknowledge(write_env.operation_id).unwrap();
        let op = |id: &str, sequence: u8, fence: u8, digest: &str, effect: &str, state: &str| {
            format!(
                concat!(
                    "{{\"kind\":\"operation\",\"operation_id\":\"{}\",",
                    "\"assignment_id\":\"b2222222-2222-4222-8222-222222222222\",",
                    "\"session_id\":\"c3333333-3333-4333-8333-333333333333\",",
                    "\"sequence\":{},\"fence\":{},\"digest\":\"{}\",\"effect\":\"{}\",",
                    "\"state\":\"{}\",\"result_digest\":null,",
                    "\"worker_id\":\"00000000-0000-0000-0000-000000000007\",",
                    "\"nonce\":\"private-nonce\",\"lease_token\":\"private-lease\"}}\n"
                ),
                id,
                sequence,
                fence,
                digest.repeat(64),
                effect,
                state
            )
        };
        let read_id = "a1111111-1111-4111-8111-111111111111";
        let write_id = "e4444444-4444-4444-8444-444444444444";
        let appended = [
            "{\"kind\":\"cursor\",\"sequence\":0}\n".to_owned(),
            op(read_id, 1, 1, "d", "read", "received"),
            op(read_id, 1, 1, "d", "read", "started"),
            "{\"kind\":\"cursor\",\"sequence\":1}\n".to_owned(),
            op(read_id, 1, 2, "d", "read", "received"),
            op(write_id, 2, 1, "f", "mutation", "received"),
            op(write_id, 2, 1, "f", "mutation", "started"),
            op(write_id, 2, 1, "f", "mutation", "acknowledged"),
        ]
        .concat();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), appended);
        drop(journal);
        let journal = ReceiptJournal::open(&path).unwrap();
        let compacted = [
            op(read_id, 1, 2, "d", "read", "received"),
            "{\"kind\":\"cursor\",\"sequence\":1}\n".to_owned(),
        ]
        .concat();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), compacted);
        drop(journal);
    }

    #[test]
    fn ca_wo_12_terminal_spool_replays_and_missing_spool_never_reexecutes() {
        let root = tempfile::tempdir().unwrap();
        let env = envelope();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        journal.started(env.operation_id).unwrap();
        let result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
        )
        .unwrap();
        journal.terminal(env.operation_id, &result).unwrap();
        drop(journal);
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        assert_eq!(
            journal
                .result(env.operation_id)
                .unwrap()
                .content_base64
                .to_string(),
            "e30="
        );
        std::fs::remove_file(
            root.path()
                .join("journal")
                .join(format!("{}.result", env.operation_id)),
        )
        .unwrap();
        assert!(journal.result(env.operation_id).is_err());
        assert!(journal.received(Delivery::of(&env, WORKER)).unwrap() == JournalState::Terminal);
    }

    #[tokio::test]
    async fn retire_is_idempotent_and_blocks_subsequent_mutations() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        private_directory(&state_dir).unwrap();
        let path = state_dir.join("journal");
        let env = envelope();
        let op_id = env.operation_id;
        let result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
        )
        .unwrap();
        let journal = Journal::open(path.clone()).await.unwrap();
        journal
            .apply(move |j| {
                j.received(Delivery::of(&env, WORKER))?;
                j.acknowledge(op_id)
            })
            .await
            .unwrap();

        journal.retire(path.clone()).await.unwrap();
        assert!(!path.exists());
        // Calling retire() again on an already-retired journal is idempotent.
        journal.retire(path.clone()).await.unwrap();
        assert!(!path.exists());

        let env_after = envelope();
        let result_after = result.clone();
        let outcome = journal
            .apply(move |j| {
                assert!(matches!(
                    j.received(Delivery::of(&env_after, WORKER)),
                    Err(CtError::Store(_))
                ));
                assert!(matches!(j.advance_cursor(1), Err(CtError::Store(_))));
                assert!(matches!(
                    j.started(env_after.operation_id),
                    Err(CtError::Store(_))
                ));
                assert!(matches!(
                    j.terminal(env_after.operation_id, &result_after),
                    Err(CtError::Store(_))
                ));
                assert!(matches!(
                    j.acknowledge(env_after.operation_id),
                    Err(CtError::Store(_))
                ));
                assert!(matches!(
                    j.result(env_after.operation_id),
                    Err(CtError::Store(_))
                ));
                assert!(matches!(j.compact(), Err(CtError::Store(_))));
                assert!(matches!(
                    j.append(&Record::Cursor { sequence: 1 }),
                    Err(CtError::Store(_))
                ));
                assert!(j.file.is_none());
                Ok(())
            })
            .await;
        assert!(outcome.is_ok());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn concurrent_retire_and_received_never_deletes_a_live_operation() {
        for _ in 0..50 {
            let root = tempfile::tempdir().unwrap();
            let state_dir = root.path().join("state");
            private_directory(&state_dir).unwrap();
            let path = state_dir.join("journal");
            let journal = Journal::open(path.clone()).await.unwrap();
            let env = envelope();
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

            let retire_journal = journal.clone();
            let retire_path = path.clone();
            let retire_barrier = barrier.clone();
            let retire_task = tokio::spawn(async move {
                retire_barrier.wait().await;
                retire_journal.retire(retire_path).await
            });

            let receive_journal = journal.clone();
            let receive_env = env.clone();
            let receive_barrier = barrier;
            let receive_task = tokio::spawn(async move {
                receive_barrier.wait().await;
                receive_journal
                    .apply(move |j| j.received(Delivery::of(&receive_env, WORKER)))
                    .await
            });

            let (retire_res, receive_res) = tokio::join!(retire_task, receive_task);
            retire_res.unwrap().unwrap();
            match receive_res.unwrap() {
                Ok(JournalState::Received) => {
                    assert!(
                        path.join("journal.jsonl").is_file(),
                        "retire() deleted a journal with a live unacknowledged operation"
                    );
                    let recovered = ReceiptJournal::open(&path).unwrap();
                    assert_eq!(recovered.records().len(), 1);
                    assert_eq!(recovered.records()[0].operation_id, env.operation_id);
                    assert!(recovered.records()[0].state == JournalState::Received);
                }
                Err(CtError::Store(_)) => {
                    assert!(!path.exists());
                }
                Ok(_) => panic!("unexpected receive state"),
                Err(error) => panic!("unexpected receive error: {error:?}"),
            }
        }
    }

    #[test]
    fn stale_fence_is_rejected_without_regressing_record_or_state() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = ReceiptJournal::open(&root.path().join("journal")).unwrap();
        let mut env = envelope();
        env.effect = api::OperationEffect::Read;
        env.fence_token = 2;
        let result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
        )
        .unwrap();

        let mut stale = env.clone();
        stale.fence_token = 1;

        // Received state rejects stale fence.
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        assert!(matches!(
            journal.received(Delivery::of(&stale, WORKER)),
            Err(CtError::Protocol(_))
        ));
        assert_eq!(journal.records()[0].fence, 2);
        assert!(journal.records()[0].state == JournalState::Received);

        // Started state rejects stale fence.
        journal.started(env.operation_id).unwrap();
        assert!(matches!(
            journal.received(Delivery::of(&stale, WORKER)),
            Err(CtError::Protocol(_))
        ));
        assert_eq!(journal.records()[0].fence, 2);
        assert!(journal.records()[0].state == JournalState::Started);

        // Terminal state rejects stale fence and keeps committed result intact.
        journal.terminal(env.operation_id, &result).unwrap();
        assert!(matches!(
            journal.received(Delivery::of(&stale, WORKER)),
            Err(CtError::Protocol(_))
        ));
        assert_eq!(journal.records()[0].fence, 2);
        assert!(journal.records()[0].state == JournalState::Terminal);
        assert_eq!(
            journal.result(env.operation_id).unwrap().content_base64,
            result.content_base64
        );

        // Acknowledged state (before compaction) also rejects stale fence.
        journal.acknowledge(env.operation_id).unwrap();
        assert!(matches!(
            journal.received(Delivery::of(&stale, WORKER)),
            Err(CtError::Protocol(_))
        ));
        assert_eq!(journal.records()[0].fence, 2);
        assert!(journal.records()[0].state == JournalState::Acknowledged);
    }

    #[tokio::test]
    async fn newer_fence_redelivery_removes_stale_result_so_retire_cleans_directory() {
        for effect in [
            api::OperationEffect::Read,
            api::OperationEffect::IdempotentMutation,
        ] {
            let root = tempfile::tempdir().unwrap();
            let state_dir = root.path().join("state");
            private_directory(&state_dir).unwrap();
            let path = state_dir.join("journal");
            let mut env = envelope();
            env.effect = effect;
            env.fence_token = 1;
            let op_id = env.operation_id;
            let result_path = path.join(format!("{op_id}.result"));
            let result: api::WorkerOperationResult = serde_json::from_value(
                serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "e30="}),
            )
            .unwrap();
            let journal = Journal::open(path.clone()).await.unwrap();
            let env_first = env.clone();
            let first_result = result.clone();
            journal
                .apply(move |j| {
                    j.received(Delivery::of(&env_first, WORKER))?;
                    j.started(op_id)?;
                    j.terminal(op_id, &first_result)
                })
                .await
                .unwrap();
            assert!(result_path.is_file());

            let mut redeliver = env;
            redeliver.fence_token = 2;
            let state = journal
                .apply(move |j| j.received(Delivery::of(&redeliver, WORKER)))
                .await
                .unwrap();
            assert!(state == JournalState::Received);
            assert!(
                !result_path.exists(),
                "stale result file remained after newer-fence redelivery"
            );

            journal
                .apply(move |j| {
                    assert!(j.result(op_id).is_err());
                    j.started(op_id)?;
                    j.terminal(op_id, &result)?;
                    j.acknowledge(op_id)
                })
                .await
                .unwrap();
            journal.retire(path.clone()).await.unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn terminal_rejects_non_started_states_without_overwriting_or_orphaning_result() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let mut journal = ReceiptJournal::open(&path).unwrap();
        let first_result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "Zmlyc3Q="}),
        )
        .unwrap();
        let second_result: api::WorkerOperationResult = serde_json::from_value(
            serde_json::json!({"state": "succeeded", "status_code": 200, "content_base64": "c2Vjb25k"}),
        )
        .unwrap();

        // Unknown operation creates no orphan result file.
        let unknown_id = Uuid::new_v4();
        assert!(matches!(
            journal.terminal(unknown_id, &first_result),
            Err(CtError::Store(_))
        ));
        assert!(!path.join(format!("{unknown_id}.result")).exists());

        // Received operation creates no orphan result file.
        let env = envelope();
        let result_path = path.join(format!("{}.result", env.operation_id));
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        assert!(matches!(
            journal.terminal(env.operation_id, &first_result),
            Err(CtError::Store(_))
        ));
        assert!(!result_path.exists());

        // Valid Started -> Terminal succeeds and stores first_result.
        journal.started(env.operation_id).unwrap();
        journal.terminal(env.operation_id, &first_result).unwrap();
        let committed_bytes = std::fs::read(&result_path).unwrap();

        // Duplicate terminal() fails without overwriting the committed result file.
        assert!(matches!(
            journal.terminal(env.operation_id, &second_result),
            Err(CtError::Store(_))
        ));
        assert_eq!(std::fs::read(&result_path).unwrap(), committed_bytes);
        assert_eq!(
            journal.result(env.operation_id).unwrap().content_base64,
            first_result.content_base64
        );

        // Acknowledged operation rejects terminal() and creates no orphan result file.
        journal.acknowledge(env.operation_id).unwrap();
        assert!(!result_path.exists());
        assert!(matches!(
            journal.terminal(env.operation_id, &second_result),
            Err(CtError::Store(_))
        ));
        assert!(!result_path.exists());
    }

    struct FaultyJournalFile {
        file: std::fs::File,
        partial_write_len: Option<usize>,
        fail_sync_count: std::cell::Cell<usize>,
        fail_set_len: bool,
    }

    impl JournalFile for FaultyJournalFile {
        fn len_bytes(&self) -> std::io::Result<u64> {
            self.file.metadata().map(|metadata| metadata.len())
        }

        fn write_all_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            if let Some(partial) = self.partial_write_len.take() {
                self.file.write_all(&bytes[..partial])?;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated partial write",
                ));
            }
            self.file.write_all(bytes)
        }

        fn sync_file_data(&self) -> std::io::Result<()> {
            let remaining = self.fail_sync_count.get();
            if remaining > 0 {
                self.fail_sync_count.set(remaining - 1);
                return Err(std::io::Error::other("simulated sync_data failure"));
            }
            self.file.sync_data()
        }

        fn set_file_len(&self, len: u64) -> std::io::Result<()> {
            if self.fail_set_len {
                return Err(std::io::Error::other("simulated set_len failure"));
            }
            self.file.set_len(len)
        }
    }

    #[test]
    fn append_with_rollback_truncates_partial_and_unsynced_writes_and_reports_poison() {
        let root = tempfile::tempdir().unwrap();
        let file_path = root.path().join("journal.jsonl");
        let valid_prefix = b"{\"kind\":\"cursor\",\"sequence\":0}\n";
        std::fs::write(&file_path, valid_prefix).unwrap();

        let open_append = || {
            std::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(&file_path)
                .unwrap()
        };

        // Case 1: partial write rolls back to exact previous length.
        let mut partial = FaultyJournalFile {
            file: open_append(),
            partial_write_len: Some(12),
            fail_sync_count: std::cell::Cell::new(0),
            fail_set_len: false,
        };
        let record = b"{\"kind\":\"cursor\",\"sequence\":1}\n";
        assert!(matches!(
            append_with_rollback(&mut partial, record),
            Err(AppendError::RolledBack)
        ));
        assert_eq!(std::fs::read(&file_path).unwrap(), valid_prefix);

        // Case 2: sync_data failure after full write rolls back to exact previous length.
        let mut sync_fail = FaultyJournalFile {
            file: open_append(),
            partial_write_len: None,
            fail_sync_count: std::cell::Cell::new(1),
            fail_set_len: false,
        };
        assert!(matches!(
            append_with_rollback(&mut sync_fail, record),
            Err(AppendError::RolledBack)
        ));
        assert_eq!(std::fs::read(&file_path).unwrap(), valid_prefix);

        // Next clean append produces valid framed JSONL.
        let mut healthy = FaultyJournalFile {
            file: open_append(),
            partial_write_len: None,
            fail_sync_count: std::cell::Cell::new(0),
            fail_set_len: false,
        };
        assert!(append_with_rollback(&mut healthy, record).is_ok());
        let expected = [valid_prefix.as_slice(), record.as_slice()].concat();
        assert_eq!(std::fs::read(&file_path).unwrap(), expected);

        // Case 3: failed rollback reports RollbackFailed so caller can poison journal.
        let mut rollback_fail = FaultyJournalFile {
            file: open_append(),
            partial_write_len: Some(5),
            fail_sync_count: std::cell::Cell::new(0),
            fail_set_len: true,
        };
        assert!(matches!(
            append_with_rollback(&mut rollback_fail, record),
            Err(AppendError::RollbackFailed)
        ));

        // Case 4: poisoned journal fails closed on subsequent operations.
        let journal_path = root.path().join("poisoned-journal");
        let mut journal = ReceiptJournal::open(&journal_path).unwrap();
        let env = envelope();
        journal.poisoned = true;
        assert!(matches!(
            journal.received(Delivery::of(&env, WORKER)),
            Err(CtError::Store(_))
        ));
        assert!(matches!(journal.advance_cursor(1), Err(CtError::Store(_))));
        assert!(matches!(journal.compact(), Err(CtError::Store(_))));
        assert!(matches!(
            journal.append(&Record::Cursor { sequence: 1 }),
            Err(CtError::Store(_))
        ));
    }

    #[tokio::test]
    async fn retire_rejects_mismatched_directory_path() {
        let root = tempfile::tempdir().unwrap();
        let path_a = root.path().join("journal-a");
        let path_b = root.path().join("journal-b");
        let _dir_b = private_directory(&path_b).unwrap();
        let journal = Journal::open(path_a.clone()).await.unwrap();
        assert!(matches!(
            journal.retire(path_b.clone()).await,
            Err(CtError::Store(_))
        ));
        assert!(path_a.join("journal.jsonl").is_file());
        assert!(path_b.is_dir());
    }

    #[tokio::test]
    async fn retire_retries_cleanup_after_unlinked_partial_failure() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("state");
        private_directory(&state_dir).unwrap();
        let path = state_dir.join("journal");
        let journal = Journal::open(path.clone()).await.unwrap();
        let env = envelope();

        // Simulate unlink succeeding before sync_dir / remove_dir failed.
        journal
            .apply(move |j| {
                j.dir
                    .remove_file("journal.jsonl")
                    .map_err(|_| journal_error())?;
                j.file = None;
                j.retire_state = RetireState::Unlinked;
                // Mutations already fail closed while Unlinked.
                assert!(matches!(
                    j.received(Delivery::of(&env, WORKER)),
                    Err(CtError::Store(_))
                ));
                Ok(())
            })
            .await
            .unwrap();
        assert!(path.is_dir());

        // Retrying retire() completes directory removal and marks Retired.
        journal.retire(path.clone()).await.unwrap();
        assert!(!path.exists());
        journal
            .apply(|j| {
                assert!(j.retire_state == RetireState::Retired);
                Ok(())
            })
            .await
            .unwrap();
        // Subsequent retire() is idempotent.
        journal.retire(path).await.unwrap();
    }

    #[test]
    fn matching_fence_redelivery_retries_pending_stale_result_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("journal");
        let mut journal = ReceiptJournal::open(&path).unwrap();
        let mut env = envelope();
        env.effect = api::OperationEffect::Read;
        let op_id = env.operation_id;
        let result_path = path.join(format!("{op_id}.result"));
        journal.received(Delivery::of(&env, WORKER)).unwrap();
        std::fs::write(&result_path, b"stale").unwrap();
        journal.pending_result_removals.insert(op_id);

        assert!(journal.received(Delivery::of(&env, WORKER)).unwrap() == JournalState::Received);
        assert!(!result_path.exists());
        assert!(!journal.pending_result_removals.contains(&op_id));

        // Simulate remove_file having succeeded before sync_dir failed: file is
        // already absent, yet pending retry still syncs dir and clears the flag.
        journal.pending_result_removals.insert(op_id);
        assert!(journal.received(Delivery::of(&env, WORKER)).unwrap() == JournalState::Received);
        assert!(!journal.pending_result_removals.contains(&op_id));
    }
}
