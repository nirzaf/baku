//! Durable live-mutation operation journal (`session.operation`, scope `mutation`).
//!
//! A keyed non-creator scene mutation persists an intent record before its effects run
//! and a terminal record before its reply is delivered, so a lost reply can be resolved
//! by lookup instead of re-execution. Records are keyed by logical-session incarnation
//! plus operation ID and bound to the canonical command, canonical parameters and the
//! expected scene revision: the same key with different arguments is a mismatch, never a
//! fresh run. Terminal results replay for 24 hours; after that a compact tombstone keeps
//! the key from looking unused again. A record left non-terminal by a dead owner reports
//! `unknown` and is never re-executed on its behalf.
//!
//! Storage mirrors the creator receipts: one owner-only JSON file per key under
//! `<root>/operations/<session>/<incarnation>/`, published with
//! [`crate::durable::write_atomic`] and serialized per key by a [`crate::FileLock`]
//! held for the whole execution. Identity is compared on the stored key, command,
//! parameters and expected revision — never on the hashed filename alone.
use crate::durable::{fnv, now_secs, remove_file, write_atomic};
use crate::paths::ensure_private_dir;
use crate::{FileLock, validate_session_id};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Same bound as creator request keys (`receipt::MAX_KEY_BYTES`).
pub const MAX_OPERATION_ID_BYTES: usize = 128;
/// How long a terminal result stays replayable before it becomes a tombstone.
pub const TERMINAL_RETENTION_SECS: u64 = 24 * 60 * 60;

const FORMAT: u32 = 1;

/// Per-logical-session journal limits (host config `operation_max_records` /
/// `operation_max_bytes`): intents, retained results and tombstones all count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_records: usize,
    pub max_bytes: u64,
}

impl Limits {
    pub fn from_config(config: &ba_protocol::BaConfig) -> Self {
        Self {
            max_records: config.operation_max_records,
            max_bytes: config.operation_max_bytes,
        }
    }
}

/// An opaque expected-revision token: `<generation>:<counter>`. The generation is a
/// public scene identity, the counter a checked monotonic revision within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub generation: String,
    pub counter: u64,
}

impl Revision {
    pub fn parse(token: &str) -> Result<Self, String> {
        let (generation, counter) = token.split_once(':').ok_or_else(|| {
            format!("VALIDATION_ERROR: malformed expected_revision {token:?} (want <generation>:<counter>)")
        })?;
        if generation.is_empty()
            || generation.len() > 64
            || !generation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "VALIDATION_ERROR: malformed expected_revision {token:?} (bad generation)"
            ));
        }
        if counter.is_empty() || !counter.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "VALIDATION_ERROR: malformed expected_revision {token:?} (bad counter)"
            ));
        }
        let counter: u64 = counter.parse().map_err(|_| {
            format!("VALIDATION_ERROR: malformed expected_revision {token:?} (counter overflow)")
        })?;
        Ok(Self {
            generation: generation.to_string(),
            counter,
        })
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.generation, self.counter)
    }
}

/// Validate an operation ID: 1..=128 printable ASCII characters without spaces,
/// matching the creator-key rule so both transports accept the same keys.
pub fn validate_operation_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > MAX_OPERATION_ID_BYTES
        || !id.bytes().all(|c| c.is_ascii_graphic())
    {
        return Err(format!(
            "VALIDATION_ERROR: operation id must be 1–{MAX_OPERATION_ID_BYTES} printable ASCII characters without spaces"
        ));
    }
    Ok(())
}

fn validate_incarnation(incarnation: &str) -> Result<(), String> {
    if incarnation.is_empty()
        || incarnation.len() > 64
        || !incarnation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!(
            "VALIDATION_ERROR: invalid operation incarnation {incarnation:?}"
        ));
    }
    Ok(())
}

/// The current incarnation of a logical session: its receipt close epoch. Closing and
/// recreating the session advances the epoch, which fences every record of the previous
/// incarnation — lookup and replay can never cross a close/recreate boundary.
pub fn incarnation_of(root: &Path, session: &str) -> Result<String, String> {
    Ok(crate::receipt::epoch_of(root, session)?.to_string())
}

/// One durable journal record. `params` is stored in full (bounded by the caller's own
/// parameter limits) so identity comparison never rests on a digest alone; the digest
/// is kept as a cheap pre-check and diagnostic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    pub format: u32,
    pub incarnation: String,
    pub id: String,
    pub command: String,
    pub params: Value,
    pub params_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_after: Option<String>,
    /// `accepted`, `running`, `complete`, `failed`, `cancelled`, `unknown` or `expired`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub owner_pid: u32,
    pub created_at: u64,
    pub updated_at: u64,
    /// Terminal replay deadline; None for intents and tombstones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// Preserved terminal response (`{ok:true,result}` or the error body), replayed
    /// verbatim on a matching retry. None once tombstoned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Whether the recorded resulting scene state is proven recovered after a restart;
    /// a completion receipt alone does not prove unsaved memory survived a crash.
    #[serde(default)]
    pub result_state_recovered: bool,
}

impl OperationRecord {
    pub fn is_terminal(&self) -> bool {
        matches!(self.state.as_str(), "complete" | "failed" | "cancelled")
    }

    /// The `details.reason` callers report for a journal refusal.
    pub fn reason(&self) -> &'static str {
        match self.state.as_str() {
            "expired" => "operation_expired",
            "unknown" => "operation_outcome_unknown",
            _ => "operation_key_mismatch",
        }
    }
}

#[derive(Debug)]
pub enum OpError {
    Validation(String),
    /// Same key, different command/params/expected revision.
    Mismatch(Box<OperationRecord>),
    /// The key's retained result has expired (a tombstone remains).
    Expired(Box<OperationRecord>),
    /// Execution began but no terminal outcome can be proven; never re-execute.
    OutcomeUnknown(Box<OperationRecord>),
    /// Record/byte capacity cannot be reserved for a new key.
    Capacity(String),
    Io(String),
}

impl OpError {
    /// The `details.reason` for `INVALID_STATE` reporting.
    pub fn reason(&self) -> &'static str {
        match self {
            OpError::Mismatch(_) => "operation_key_mismatch",
            OpError::Expired(_) => "operation_expired",
            OpError::OutcomeUnknown(_) => "operation_outcome_unknown",
            OpError::Capacity(_) => "session_capacity",
            OpError::Validation(_) | OpError::Io(_) => "invalid_operation",
        }
    }

    /// The recorded operation, when the refusal is about an existing record.
    pub fn record(&self) -> Option<&OperationRecord> {
        match self {
            OpError::Mismatch(r) | OpError::Expired(r) | OpError::OutcomeUnknown(r) => Some(r),
            OpError::Validation(_) | OpError::Capacity(_) | OpError::Io(_) => None,
        }
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::Validation(e) => write!(f, "{e}"),
            OpError::Mismatch(r) => write!(
                f,
                "INVALID_STATE: operation '{}' was already used for different arguments",
                r.id
            ),
            OpError::Expired(r) => write!(
                f,
                "INVALID_STATE: operation '{}' result has expired; the key is not reusable",
                r.id
            ),
            OpError::OutcomeUnknown(r) => write!(
                f,
                "INVALID_STATE: operation '{}' may have run; outcome unknown, do not resubmit",
                r.id
            ),
            OpError::Capacity(e) => write!(f, "SESSION_CAPACITY: {e}"),
            OpError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for OpError {}

impl From<String> for OpError {
    fn from(error: String) -> Self {
        OpError::Io(error)
    }
}

impl std::fmt::Debug for PendingOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOp")
            .field("path", &self.path)
            .field("record", &self.record)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum Begin {
    /// A matching terminal record exists: replay it, do not execute again.
    Replay(OperationRecord),
    /// A fresh intent was persisted; the caller owns the per-key lock until it
    /// completes, fails, abandons or discards this handle.
    Fresh(PendingOp),
}

pub struct PendingOp {
    _lock: FileLock,
    path: PathBuf,
    pub record: OperationRecord,
}

fn dir(root: &Path, session: &str, incarnation: &str) -> Result<PathBuf, OpError> {
    validate_session_id(session).map_err(|e| OpError::Validation(e.to_string()))?;
    validate_incarnation(incarnation)?;
    Ok(root.join("operations").join(session).join(incarnation))
}

fn record_path(
    root: &Path,
    session: &str,
    incarnation: &str,
    id: &str,
) -> Result<PathBuf, OpError> {
    Ok(dir(root, session, incarnation)?.join(format!("{:016x}.json", fnv(id.as_bytes()))))
}

fn digest(params: &Value) -> String {
    let canonical = serde_json::to_string(params).unwrap_or_default();
    format!("{:016x}:{}", fnv(canonical.as_bytes()), canonical.len())
}

fn write_record(path: &Path, record: &OperationRecord) -> Result<(), OpError> {
    let bytes = serde_json::to_vec(record).map_err(|e| OpError::Io(e.to_string()))?;
    write_atomic(path, &bytes).map_err(|e| OpError::Io(e.to_string()))
}

fn read_record_path(path: &Path) -> Result<Option<OperationRecord>, OpError> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| OpError::Io(format!("parse {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(OpError::Io(format!("read {}: {e}", path.display()))),
    }
}

/// Read one record without taking its lock or creating anything (offline lookup).
pub fn read_record(
    root: &Path,
    session: &str,
    incarnation: &str,
    id: &str,
) -> Result<Option<OperationRecord>, OpError> {
    validate_operation_id(id).map_err(OpError::Validation)?;
    read_record_path(&record_path(root, session, incarnation, id)?)
}

/// Whether a record binds the same command, canonical parameters and expected
/// revision as a retry presents (the supervisor-side pre-check behind `begin`).
pub fn identity_matches(
    record: &OperationRecord,
    command: &str,
    params: &Value,
    expected_revision: Option<&str>,
) -> bool {
    record.command == command
        && record.params_digest == digest(params)
        && record.params == *params
        && record.expected_revision.as_deref() == expected_revision
}

fn tombstone(record: &mut OperationRecord) {
    record.state = "expired".to_string();
    record.result = None;
    record.result_state_recovered = false;
    record.expires_at = None;
    record.updated_at = now_secs();
}

/// Convert every expired terminal record in one incarnation directory to a tombstone.
/// Tombstones keep their identity fields (id, command, params digest) so the key stays
/// spoken-for, but drop the replayable result.
pub fn sweep_expired(root: &Path, session: &str, incarnation: &str) -> Result<usize, OpError> {
    let directory = dir(root, session, incarnation)?;
    let mut converted = 0;
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(OpError::Io(e.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| OpError::Io(e.to_string()))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(mut record) = read_record_path(&path)? else {
            continue;
        };
        if record.is_terminal()
            && record
                .expires_at
                .is_some_and(|expires| expires <= now_secs())
        {
            tombstone(&mut record);
            write_record(&path, &record)?;
            converted += 1;
        }
    }
    Ok(converted)
}

fn usage(directory: &Path) -> Result<(usize, u64), OpError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(OpError::Io(e.to_string())),
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries {
        let entry = entry.map_err(|e| OpError::Io(e.to_string()))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        count += 1;
        bytes = bytes.saturating_add(
            entry
                .metadata()
                .map_err(|e| OpError::Io(e.to_string()))?
                .len(),
        );
    }
    Ok((count, bytes))
}

/// Persist intent for a new keyed mutation, or resolve a retry against the journal.
///
/// A matching terminal record replays. The same key with different arguments refuses
/// with [`OpError::Mismatch`]; an expired key (tombstone kept) refuses with
/// [`OpError::Expired`] and never becomes fresh again; a key whose previous execution
/// left no provable terminal record refuses with [`OpError::OutcomeUnknown`]. Capacity
/// is reserved before the intent is written: when the per-session record or byte budget
/// is exhausted the caller gets [`OpError::Capacity`] before any effect.
#[allow(clippy::too_many_arguments)] // root/session/incarnation locate the store; the rest bind identity
pub fn begin(
    root: &Path,
    session: &str,
    incarnation: &str,
    id: &str,
    command: &str,
    params: &Value,
    expected_revision: Option<&str>,
    limits: Limits,
) -> Result<Begin, OpError> {
    validate_operation_id(id).map_err(OpError::Validation)?;
    if let Some(expected) = expected_revision {
        Revision::parse(expected).map_err(OpError::Validation)?;
    }
    let directory = dir(root, session, incarnation)?;
    ensure_private_dir(&directory).map_err(|e| OpError::Io(e.to_string()))?;
    let path = directory.join(format!("{:016x}.json", fnv(id.as_bytes())));
    // The per-key lock joins concurrent duplicates across processes: the loser waits,
    // then observes the winner's terminal record (or its absence) instead of running.
    let lock = FileLock::acquire(&directory.join(format!("key-{:016x}.lock", fnv(id.as_bytes()))))
        .map_err(|e| OpError::Io(e.to_string()))?;
    if let Some(mut record) = read_record_path(&path)? {
        if record.format != FORMAT || record.incarnation != incarnation || record.id != id {
            return Err(OpError::Io(format!("invalid operation record for '{id}'")));
        }
        if !identity_matches(&record, command, params, expected_revision) {
            return Err(OpError::Mismatch(Box::new(record)));
        }
        if record.is_terminal() {
            if record
                .expires_at
                .is_some_and(|expires| expires <= now_secs())
            {
                tombstone(&mut record);
                write_record(&path, &record)?;
                return Err(OpError::Expired(Box::new(record)));
            }
            return Ok(Begin::Replay(record));
        }
        match record.state.as_str() {
            "expired" => return Err(OpError::Expired(Box::new(record))),
            "unknown" => return Err(OpError::OutcomeUnknown(Box::new(record))),
            // accepted/running with the lock now held by us: the previous owner
            // released it without a terminal record (crash, or a lost terminal write).
            // The outcome cannot be proven; reconcile conservatively to unknown.
            _ => {
                record.state = "unknown".to_string();
                record.updated_at = now_secs();
                write_record(&path, &record)?;
                return Err(OpError::OutcomeUnknown(Box::new(record)));
            }
        }
    }
    sweep_expired(root, session, incarnation)?;
    let (count, bytes) = usage(&directory)?;
    let now = now_secs();
    let record = OperationRecord {
        format: FORMAT,
        incarnation: incarnation.to_string(),
        id: id.to_string(),
        command: command.to_string(),
        params: params.clone(),
        params_digest: digest(params),
        expected_revision: expected_revision.map(str::to_string),
        generation_before: None,
        generation_after: None,
        state: "accepted".to_string(),
        job_id: None,
        owner_pid: std::process::id(),
        created_at: now,
        updated_at: now,
        expires_at: None,
        result: None,
        result_state_recovered: false,
    };
    let intent_bytes = serde_json::to_vec(&record)
        .map_err(|e| OpError::Io(e.to_string()))?
        .len() as u64;
    if count >= limits.max_records || bytes.saturating_add(intent_bytes) > limits.max_bytes {
        return Err(OpError::Capacity(format!(
            "operation journal full for session '{session}' ({count} records, {bytes} bytes; limits {} records / {} bytes)",
            limits.max_records, limits.max_bytes
        )));
    }
    write_record(&path, &record)?;
    Ok(Begin::Fresh(PendingOp {
        _lock: lock,
        path,
        record,
    }))
}

impl PendingOp {
    fn persist(&mut self) -> Result<(), OpError> {
        self.record.updated_at = now_secs();
        self.record.owner_pid = std::process::id();
        write_record(&self.path, &self.record)
    }

    /// Execution has begun (effects may follow): record the job identity and the public
    /// scene generation the revision guard was checked against.
    pub fn mark_running(
        &mut self,
        job_id: Option<&str>,
        generation_before: Option<&str>,
    ) -> Result<(), OpError> {
        self.record.state = "running".to_string();
        self.record.job_id = job_id.map(str::to_string);
        self.record.generation_before = generation_before.map(str::to_string);
        self.persist()
    }

    /// Persist the terminal outcome. Callers deliver the reply only after this returns,
    /// so a lost reply still resolves through lookup/replay.
    pub fn complete(
        mut self,
        result: Value,
        generation_after: Option<&str>,
        result_state_recovered: bool,
    ) -> Result<(), OpError> {
        self.record.state = "complete".to_string();
        self.finish(result, generation_after, result_state_recovered)
    }

    /// Persist a terminal failure/cancellation: the preserved error response replays
    /// instead of the operation running again.
    pub fn fail(
        mut self,
        result: Value,
        generation_after: Option<&str>,
        result_state_recovered: bool,
    ) -> Result<(), OpError> {
        self.record.state = "failed".to_string();
        self.finish(result, generation_after, result_state_recovered)
    }

    fn finish(
        &mut self,
        result: Value,
        generation_after: Option<&str>,
        result_state_recovered: bool,
    ) -> Result<(), OpError> {
        self.record.result = Some(result);
        self.record.generation_after = generation_after.map(str::to_string);
        self.record.result_state_recovered = result_state_recovered;
        self.record.expires_at = Some(now_secs() + TERMINAL_RETENTION_SECS);
        self.persist()
    }

    /// The execution outcome cannot be proven (terminal persistence itself failed, or
    /// the caller is abandoning a half-finished operation): fence the key as unknown.
    pub fn abandon_unknown(mut self) -> Result<(), OpError> {
        self.record.state = "unknown".to_string();
        self.record.expires_at = None;
        self.persist()
    }

    /// The request was refused without running: release the key for a genuine retry,
    /// dropping the intent before the lock is released.
    pub fn discard(self) -> Result<(), OpError> {
        remove_file(&self.path).map_err(|e| OpError::Io(e.to_string()))
    }
}

/// Whether `pid` is a live process: `lookup` distinguishes a genuinely running
/// operation from one orphaned by a dead owner's crash. A pid we cannot prove alive
/// counts as dead, which resolves conservatively to `unknown`.
fn owner_alive(pid: u32) -> bool {
    crate::resources::pid_state(pid) == crate::resources::PidState::Alive
}

/// The effective lookup status of one record (shared by offline and live query paths).
pub fn effective_status(record: &OperationRecord) -> &'static str {
    if record.is_terminal() {
        if record
            .expires_at
            .is_some_and(|expires| expires <= now_secs())
        {
            "expired"
        } else {
            "complete"
        }
    } else if record.state == "expired" {
        "expired"
    } else if record.state == "unknown" || !owner_alive(record.owner_pid) {
        "unknown"
    } else if record.state == "running" {
        "running"
    } else {
        "accepted"
    }
}

/// Normalized `session.operation` (scope `mutation`) status object for one record.
pub fn status_json(record: &OperationRecord, current_generation: Option<&str>) -> Value {
    let status = effective_status(record);
    let mut out = json!({
        "id": record.id,
        "scope": "mutation",
        "status": status,
        "incarnation": record.incarnation,
        "command": record.command,
        "job_id": record.job_id,
        "expected_revision": record.expected_revision,
        "generation_before": record.generation_before,
        "generation_after": record.generation_after,
        "current_generation": current_generation,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "expires_at": if status == "complete" { record.expires_at } else { None::<u64> },
        // A completion receipt proves the resulting state was live when recorded;
        // once its owner is gone that proof lapses (unsaved memory may not have
        // survived), so recovery can no longer be claimed for the record.
        "result_state_recovered": status == "complete"
            && record.result_state_recovered
            && owner_alive(record.owner_pid),
    });
    if status == "complete" {
        out["result"] = record.result.clone().unwrap_or(Value::Null);
    }
    if status == "unknown" {
        out["reason"] = json!("operation_outcome_unknown");
    }
    out
}

/// Read-only offline lookup: resolves a record (or its absence) without taking any
/// lock, creating a directory or touching Blender-adjacent state.
pub fn lookup(root: &Path, session: &str, incarnation: &str, id: &str) -> Result<Value, OpError> {
    validate_operation_id(id).map_err(OpError::Validation)?;
    match read_record(root, session, incarnation, id)? {
        Some(record) => Ok(status_json(&record, None)),
        None => Ok(json!({
            "id": id,
            "scope": "mutation",
            "status": "not_found",
            "incarnation": incarnation,
            "current_generation": null,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ba-operations-{tag}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fresh(
        root: &Path,
        id: &str,
        command: &str,
        params: Value,
        expected: Option<&str>,
    ) -> PendingOp {
        match begin(
            root,
            "s1",
            "0",
            id,
            command,
            &params,
            expected,
            Limits {
                max_records: 4096,
                max_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap()
        {
            Begin::Fresh(pending) => pending,
            Begin::Replay(_) => panic!("expected a fresh intent"),
        }
    }

    #[test]
    fn revision_tokens_parse_strictly() {
        let rev = Revision::parse("gen-1_2:42").unwrap();
        assert_eq!(rev.generation, "gen-1_2");
        assert_eq!(rev.counter, 42);
        assert_eq!(rev.to_string(), "gen-1_2:42");
        for bad in [
            "",
            "nocolon",
            ":1",
            "g:",
            "g:x",
            "g:1x",
            "g g:1",
            "g:18446744073709551616",
        ] {
            assert!(Revision::parse(bad).is_err(), "{bad:?} must be rejected");
            assert!(
                Revision::parse(bad)
                    .unwrap_err()
                    .starts_with("VALIDATION_ERROR")
            );
        }
    }

    #[test]
    fn terminal_outcome_replays_without_reexecution() {
        let root = root("replay");
        let params = json!({"source": "a = 1"});
        let mut pending = fresh(&root, "op-1", "script.run", params.clone(), Some("g1:3"));
        pending.mark_running(Some("job-1"), Some("g1")).unwrap();
        pending
            .complete(
                json!({"ok": true, "result": {"changed": true}}),
                Some("g1"),
                true,
            )
            .unwrap();
        match begin(
            &root,
            "s1",
            "0",
            "op-1",
            "script.run",
            &params,
            Some("g1:3"),
            Limits {
                max_records: 16,
                max_bytes: 1 << 20,
            },
        )
        .unwrap()
        {
            Begin::Replay(record) => {
                assert_eq!(record.state, "complete");
                assert_eq!(record.job_id.as_deref(), Some("job-1"));
                assert_eq!(record.generation_before.as_deref(), Some("g1"));
                assert_eq!(record.generation_after.as_deref(), Some("g1"));
                assert!(record.result_state_recovered);
                assert!(record.expires_at.unwrap() > now_secs());
            }
            Begin::Fresh(_) => panic!("a terminal record must replay, never run fresh"),
        }
        let looked = lookup(&root, "s1", "0", "op-1").unwrap();
        assert_eq!(looked["status"], "complete");
        assert_eq!(looked["result"]["ok"], true);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_key_with_different_arguments_is_a_mismatch() {
        let root = root("mismatch");
        fresh(&root, "op-1", "script.run", json!({"a": 1}), None)
            .complete(json!({"ok": true}), None, false)
            .unwrap();
        let limits = Limits {
            max_records: 16,
            max_bytes: 1 << 20,
        };
        for (command, params, expected) in [
            ("script.run", json!({"a": 2}), None),
            ("scene.transforms.set", json!({"a": 1}), None),
            ("script.run", json!({"a": 1}), Some("g:1")),
        ] {
            let err =
                begin(&root, "s1", "0", "op-1", command, &params, expected, limits).unwrap_err();
            assert_eq!(err.reason(), "operation_key_mismatch", "{command} {params}");
            assert!(err.to_string().starts_with("INVALID_STATE"), "{err}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn crash_after_intent_reports_unknown_and_never_reruns() {
        let root = root("crash");
        let mut pending = fresh(&root, "op-1", "script.run", json!({}), None);
        pending.mark_running(None, Some("g1")).unwrap();
        drop(pending); // crash between intent and terminal persistence: lock freed, file stays.
        let limits = Limits {
            max_records: 16,
            max_bytes: 1 << 20,
        };
        let err = begin(
            &root,
            "s1",
            "0",
            "op-1",
            "script.run",
            &json!({}),
            None,
            limits,
        )
        .unwrap_err();
        assert_eq!(err.reason(), "operation_outcome_unknown");
        let looked = lookup(&root, "s1", "0", "op-1").unwrap();
        assert_eq!(looked["status"], "unknown");
        assert_eq!(looked["reason"], "operation_outcome_unknown");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn expired_results_tombstone_and_the_key_stays_spent() {
        let root = root("expiry");
        fresh(&root, "op-1", "script.run", json!({}), None)
            .complete(json!({"ok": true, "result": 1}), None, false)
            .unwrap();
        // Age the terminal record past its replay window.
        let path = record_path(&root, "s1", "0", "op-1").unwrap();
        let mut record: OperationRecord =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record.expires_at = Some(1);
        write_record(&path, &record).unwrap();

        assert_eq!(
            lookup(&root, "s1", "0", "op-1").unwrap()["status"],
            "expired"
        );
        let limits = Limits {
            max_records: 16,
            max_bytes: 1 << 20,
        };
        let err = begin(
            &root,
            "s1",
            "0",
            "op-1",
            "script.run",
            &json!({}),
            None,
            limits,
        )
        .unwrap_err();
        assert_eq!(err.reason(), "operation_expired");
        // The tombstone dropped the result but kept the identity spent.
        let tombstoned = read_record(&root, "s1", "0", "op-1").unwrap().unwrap();
        assert_eq!(tombstoned.state, "expired");
        assert!(tombstoned.result.is_none());
        assert_eq!(tombstoned.command, "script.run");
        let again = begin(
            &root,
            "s1",
            "0",
            "op-1",
            "script.run",
            &json!({}),
            None,
            limits,
        )
        .unwrap_err();
        assert_eq!(
            again.reason(),
            "operation_expired",
            "an expired key must not look fresh"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn capacity_refuses_new_keys_before_any_intent() {
        let root = root("capacity");
        let limits = Limits {
            max_records: 1,
            max_bytes: 1 << 20,
        };
        fresh(&root, "op-1", "script.run", json!({}), None)
            .complete(json!({"ok": true}), None, false)
            .unwrap();
        let err = begin(
            &root,
            "s1",
            "0",
            "op-2",
            "script.run",
            &json!({}),
            None,
            limits,
        )
        .unwrap_err();
        assert_eq!(err.reason(), "session_capacity");
        assert!(read_record(&root, "s1", "0", "op-2").unwrap().is_none());
        // Reads and lookup stay available at capacity.
        assert_eq!(
            lookup(&root, "s1", "0", "op-1").unwrap()["status"],
            "complete"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discarded_intents_free_the_key_for_a_genuine_retry() {
        let root = root("discard");
        fresh(&root, "op-1", "script.run", json!({}), None)
            .discard()
            .unwrap();
        let pending = fresh(&root, "op-1", "script.run", json!({}), None);
        drop(pending);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incarnations_do_not_cross_close_recreate_boundaries() {
        let root = root("incarnation");
        fresh(&root, "op-1", "script.run", json!({}), None)
            .complete(json!({"ok": true}), None, false)
            .unwrap();
        // The next incarnation sees no record: its own retries are fresh there,
        // and the old incarnation's record is unreachable from it.
        assert_eq!(
            lookup(&root, "s1", "1", "op-1").unwrap()["status"],
            "not_found"
        );
        assert_eq!(
            lookup(&root, "s1", "0", "op-1").unwrap()["status"],
            "complete"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
