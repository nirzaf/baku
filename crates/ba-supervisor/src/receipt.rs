//! Creator receipts. A per-key lock joins concurrent retries across CLI/MCP
//! processes; a durable pre-send record fences a crash with an unknown outcome.
//! Close advances a per-document epoch without taking any operation locks.
use crate::durable::{fnv, now_secs, remove_file, write_atomic};
use crate::logical::{self, read_json};
use crate::{FileLock, paths::ensure_private_dir, validate_session_id};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const MAX_KEY_BYTES: usize = 128;
const RETENTION: u64 = 24 * 60 * 60;

pub enum Receipt {
    Replay(Value),
    Fresh(Pending),
}

pub struct Pending {
    _lock: FileLock,
    path: PathBuf,
    record: Value,
}

/// The session's current close epoch (0 until first closed), read-only: the
/// logical-session incarnation the operation journal keys its records by.
pub fn epoch_of(root: &Path, id: &str) -> Result<u64, String> {
    epoch(&root.join("receipts"), id)
}

fn epoch(dir: &Path, id: &str) -> Result<u64, String> {
    validate_session_id(id).map_err(|e| e.to_string())?;
    match read_json(&dir.join(format!("closed-{id}")))? {
        None => Ok(0),
        Some(n) => n
            .as_u64()
            .ok_or_else(|| "invalid session generation".into()),
    }
}

pub fn close(root: &Path, id: &str) -> Result<(), String> {
    let _guard = logical::lock(root, id)?;
    close_locked(root, id)
}

/// Caller holds the logical session lock across removal and tombstoning.
pub fn close_locked(root: &Path, id: &str) -> Result<(), String> {
    let dir = root.join("receipts");
    if !dir.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let next = epoch(&dir, id)?
        .checked_add(1)
        .ok_or("session generation overflow")?;
    write_atomic(
        &dir.join(format!("closed-{id}")),
        next.to_string().as_bytes(),
    )
    .map_err(|e| e.to_string())
}

pub fn begin(
    root: &Path,
    key: &str,
    command: &str,
    session: Option<&str>,
    args: &Value,
) -> Result<Receipt, String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(format!(
            "VALIDATION_ERROR: request_key must be 1–{MAX_KEY_BYTES} printable ASCII characters without spaces"
        ));
    }
    let dir = root.join("receipts");
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    // Stable filename, not an equality check. Compare the actual key and
    // canonical arguments, so a hash collision can never replay another call.
    let hash = fnv(key.as_bytes());
    let path = dir.join(format!("{hash:016x}.json"));
    let lock =
        FileLock::acquire(&dir.join(format!("key-{hash:016x}.lock"))).map_err(|e| e.to_string())?;
    let input = json!([key, command, session, args]);
    let now = now_secs();
    if let Some(record) = read_json(&path)?
        && record["expires"]
            .as_u64()
            .ok_or("invalid operation receipt")?
            > now
    {
        if record["input"] != input {
            return Err("INVALID_STATE: request key already used for different arguments".into());
        }
        let id = record["session"]
            .as_str()
            .ok_or("invalid operation target")?;
        if record["epoch"] != epoch(&dir, id)? {
            return Err(format!(
                "NOT_FOUND: session '{id}' was closed. Use session_list; use a new request_key for a new scene."
            ));
        }
        return match record.get("result") {
            Some(result) => Ok(Receipt::Replay(result.clone())),
            None => Err(format!(
                "OUTCOME_UNKNOWN: session '{id}' may have changed. Check session_info or job_list; do not repeat open/reset."
            )),
        };
    }
    Ok(Receipt::Fresh(Pending {
        _lock: lock,
        path,
        record: json!({"input":input,"expires":now+RETENTION}),
    }))
}

/// Read-only creator-receipt lookup for `session.operation` with `scope: "creation"`.
///
/// Never calls [`begin`], never takes the per-key lock, creates nothing and changes no
/// fence or expiry state: a lookup against a dead or parked session resolves recorded
/// evidence without starting anything. The result is always a normalized status object:
/// `complete` (a terminal result is retained), `unknown` (the operation was sent but no
/// terminal result was recorded, so it may have run), `expired` (the 24-hour replay
/// window passed) or `not_found` (no record, a hash-collision file that is not this key,
/// or the session was closed since). Creator receipts carry no actor-level completion
/// guarantee, and this lookup does not invent one: a lost reply can remain `unknown`.
pub fn lookup(root: &Path, key: &str) -> Result<Value, String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(format!(
            "VALIDATION_ERROR: request_key must be 1–{MAX_KEY_BYTES} printable ASCII characters without spaces"
        ));
    }
    let dir = root.join("receipts");
    let hash = fnv(key.as_bytes());
    let found = |status: &str, extra: Value| {
        let mut out = json!({
            "id": key,
            "scope": "creation",
            "status": status,
        });
        if let Some(object) = extra.as_object() {
            out.as_object_mut()
                .unwrap()
                .extend(object.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Ok(out)
    };
    let Some(record) = read_json(&dir.join(format!("{hash:016x}.json")))? else {
        return found("not_found", json!({}));
    };
    // Filename is a hash, not identity: the stored key must be this key.
    let input = &record["input"];
    if input.get(0).and_then(Value::as_str) != Some(key) {
        return found("not_found", json!({}));
    }
    let command = input.get(1).and_then(Value::as_str).unwrap_or_default();
    // The session this receipt actually sent to is recorded by `sending()`; the
    // begin-time input session is None for the usual reserve-first flow.
    let session = record
        .get("session")
        .and_then(Value::as_str)
        .or_else(|| input.get(2).and_then(Value::as_str));
    let expires = record["expires"].as_u64();
    let mut base = json!({
        "command": command,
        "session": session,
        "expires_at": expires,
    });
    if expires.is_some_and(|expires| expires <= now_secs()) {
        return found("expired", base);
    }
    if let Some(id) = session {
        if record["epoch"] != epoch(&dir, id)? {
            base["reason"] = json!("session_closed");
            return found("not_found", base);
        }
    }
    match record.get("result") {
        Some(result) => {
            base["result"] = result.clone();
            found("complete", base)
        }
        None => found("unknown", base),
    }
}

impl Pending {
    pub fn sending(&mut self, session: &str) -> Result<(), String> {
        self.record["session"] = json!(session);
        self.record["epoch"] = json!(epoch(self.path.parent().unwrap(), session)?);
        write_atomic(&self.path, self.record.to_string().as_bytes()).map_err(|e| e.to_string())
    }
    /// The request was refused without running. Drop the pre-send fence
    /// before releasing the key lock so an immediate retry can proceed.
    pub fn discard(self) -> Result<(), String> {
        remove_file(&self.path).map_err(|e| format!("cannot release unused request key: {e}"))
    }

    pub fn complete(mut self, result: &Value) -> Result<(), String> {
        self.record["result"] = result.clone();
        write_atomic(&self.path, self.record.to_string().as_bytes()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crash_replay_and_close_are_distinct() {
        let root =
            std::env::temp_dir().join(format!("ba-key-{}-{}", std::process::id(), now_secs()));
        let retry = |key: &str| begin(&root, key, "session.reset", None, &json!({}));
        let Receipt::Fresh(mut lost) = retry("lost").unwrap() else {
            panic!()
        };
        lost.sending("s1").unwrap();
        drop(lost);
        assert!(retry("lost").err().unwrap().starts_with("OUTCOME_UNKNOWN"));
        let Receipt::Fresh(mut op) = retry("abc").unwrap() else {
            panic!()
        };
        op.sending("s2").unwrap();
        let other = root.clone();
        let join =
            std::thread::spawn(move || begin(&other, "abc", "session.reset", None, &json!({})));
        op.complete(&json!({"session":"s2"})).unwrap();
        assert!(matches!(join.join().unwrap(),Ok(Receipt::Replay(v)) if v["session"]=="s2"));
        assert!(begin(&root, "abc", "session.reset", Some("other"), &json!({})).is_err());
        close(&root, "s2").unwrap();
        assert!(retry("abc").err().unwrap().starts_with("NOT_FOUND"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lookup_is_read_only_and_normalizes_every_state() {
        let root =
            std::env::temp_dir().join(format!("ba-lookup-{}-{}", std::process::id(), now_secs()));
        // Missing entirely: no directory is created by looking.
        let missing = lookup(&root, "nope").unwrap();
        assert_eq!(missing["status"], "not_found");
        assert!(
            !root.join("receipts").exists(),
            "lookup must not create the store"
        );

        let Receipt::Fresh(mut op) =
            begin(&root, "done-key", "session.open", None, &json!({})).unwrap()
        else {
            panic!()
        };
        op.sending("s1").unwrap();
        op.complete(&json!({"session": "s1"})).unwrap();
        let done = dir_files(&root);
        let hit = lookup(&root, "done-key").unwrap();
        assert_eq!(hit["status"], "complete");
        assert_eq!(hit["scope"], "creation");
        assert_eq!(hit["command"], "session.open");
        assert_eq!(hit["result"]["session"], "s1");
        assert!(hit["expires_at"].as_u64().unwrap() > now_secs());
        assert_eq!(dir_files(&root), done, "lookup changed the store");

        // Sent but never completed: unknown, exactly the crash fence begin() would report.
        let Receipt::Fresh(mut lost) =
            begin(&root, "lost-key", "session.open", None, &json!({})).unwrap()
        else {
            panic!()
        };
        lost.sending("s1").unwrap();
        drop(lost);
        assert_eq!(lookup(&root, "lost-key").unwrap()["status"], "unknown");

        // Expired records stop replaying and report expired, not complete.
        let Receipt::Fresh(mut old) =
            begin(&root, "old-key", "session.open", None, &json!({})).unwrap()
        else {
            panic!()
        };
        old.sending("s2").unwrap();
        old.complete(&json!({"session": "s2"})).unwrap();
        let hash = format!("{:016x}.json", fnv(b"old-key"));
        let path = root.join("receipts").join(hash);
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["expires"] = json!(1);
        std::fs::write(&path, record.to_string()).unwrap();
        assert_eq!(lookup(&root, "old-key").unwrap()["status"], "expired");

        // A closed session's receipt no longer resolves as complete.
        close(&root, "s1").unwrap();
        let closed = lookup(&root, "done-key").unwrap();
        assert_eq!(closed["status"], "not_found");
        assert_eq!(closed["reason"], "session_closed");

        assert!(
            lookup(&root, "bad key").is_err(),
            "invalid keys are validation errors"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn dir_files(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(root.join("receipts"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }
}
