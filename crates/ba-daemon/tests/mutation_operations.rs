//! Guarded live mutations at the admission, revision and journal boundaries.
//!
//! The actor-side enforcement (replay before revision check, intent before
//! effects, terminal before reply) shares these exact surfaces: `admit`
//! extracts and validates the nested `operation` control, `SessionState`
//! owns the public generation/counter, and the supervisor journal owns
//! durable intent/result/tombstone records. Engine-level execution is
//! covered by the script/scene contract suites; these tests pin the
//! boundaries those suites rely on, without needing a scene.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::ErrorCode;
use ba_spec::SpecRegistry;
use ba_supervisor::operations::{
    Begin, Limits, OpError, PendingOp, begin, incarnation_of, lookup, read_record,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::mpsc;

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ba-mutation-ops-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn limits() -> Limits {
    Limits {
        max_records: 4096,
        max_bytes: 64 * 1024 * 1024,
    }
}

fn fresh(
    root: &std::path::Path,
    incarnation: &str,
    id: &str,
    params: &Value,
    expected: Option<&str>,
) -> PendingOp {
    match begin(
        root,
        "s1",
        incarnation,
        id,
        "script.run",
        params,
        expected,
        limits(),
    )
    .unwrap()
    {
        Begin::Fresh(pending) => pending,
        Begin::Replay(_) => panic!("expected a fresh intent"),
    }
}

#[test]
fn admit_extracts_operation_and_render_budget_before_handlers() {
    let registry = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let state = SessionState::new("admit-session");

    // Valid control: extracted, never present in handler params.
    let admitted = registry
        .admit(
            "script.run",
            &json!({
                "code": "return 1",
                "operation": {"id": "op-1", "expected_revision": state.public_revision()},
                "background": true,
            }),
            &specs,
        )
        .unwrap();
    let operation = admitted.operation().expect("operation control");
    assert_eq!(operation.id.as_deref(), Some("op-1"));
    assert_eq!(
        operation.expected_revision.as_deref(),
        Some(state.public_revision().as_str())
    );
    assert!(admitted.params().get("operation").is_none());
    assert!(admitted.params().get("background").is_none());

    // Render budget rides the same extraction, resolved over config defaults.
    let admitted = registry
        .admit(
            "render.frame",
            &json!({
                "preset": "eevee_fast",
                "render_budget": {"render_queue_timeout_ms": 0, "render_active_timeout_ms": 5000},
            }),
            &specs,
        )
        .unwrap();
    let budget = admitted.render_budget().expect("render budget");
    assert_eq!(
        budget.queue_ms,
        Some(0),
        "explicit zero disables for this job"
    );
    assert_eq!(budget.active_ms, Some(5000));
    assert!(admitted.params().get("render_budget").is_none());

    // Malformed controls are validation errors before queueing.
    for (cmd, params) in [
        ("script.run", json!({"code": "x", "operation": {}})),
        (
            "script.run",
            json!({"code": "x", "operation": {"bogus": 1}}),
        ),
        ("script.run", json!({"code": "x", "operation": {"id": ""}})),
        (
            "script.run",
            json!({"code": "x", "operation": {"id": "has space"}}),
        ),
        (
            "script.run",
            json!({"code": "x", "operation": {"expected_revision": "nope"}}),
        ),
        ("session.info", json!({"operation": {"id": "op-1"}})),
        (
            "scene.inspect",
            json!({"render_budget": {"render_queue_timeout_ms": 1}}),
        ),
        (
            "render.frame",
            json!({"preset": "eevee_fast", "render_budget": {"render_queue_timeout_ms": -1}}),
        ),
        (
            "render.frame",
            json!({"preset": "eevee_fast", "render_budget": {"nope": 1}}),
        ),
    ] {
        let error = registry.admit(cmd, &params, &specs).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::ValidationError,
            "{cmd} {params}: {error:?}"
        );
    }
}

#[test]
fn revision_guard_and_generation_rotation() {
    let mut state = SessionState::new("revision-session");
    let token = state.public_revision();
    assert!(state.check_expected_revision(&token).is_ok());

    state.bump_scene_revision().unwrap();
    let err = state.check_expected_revision(&token).unwrap_err();
    assert!(err.contains("expected"), "{err}");

    // Document replacement mints a generation: old tokens can never match.
    state.new_scene_generation();
    assert!(state.check_expected_revision(&token).is_err());
    assert!(
        state
            .check_expected_revision(&state.public_revision())
            .is_ok()
    );
}

#[test]
fn lost_reply_replays_terminal_result_without_reexecution() {
    let root = temp_root("replay");
    let incarnation = incarnation_of(&root, "s1").unwrap();
    let params = json!({"code": "return 1"});
    let mut pending = fresh(&root, &incarnation, "op-1", &params, None);
    pending
        .mark_running(Some("job-000001"), Some("gen0"))
        .unwrap();
    pending
        .complete(
            json!({"ok": true, "result": {"value": 1}}),
            Some("gen0"),
            true,
        )
        .unwrap();

    // A retry (reply lost) resolves by identity first, then replays.
    match begin(
        &root,
        "s1",
        &incarnation,
        "op-1",
        "script.run",
        &params,
        None,
        limits(),
    )
    .unwrap()
    {
        Begin::Replay(record) => {
            assert_eq!(record.job_id.as_deref(), Some("job-000001"));
            assert_eq!(
                record.result,
                Some(json!({"ok": true, "result": {"value": 1}}))
            );
        }
        Begin::Fresh(_) => panic!("terminal record must replay"),
    }

    // Same key, changed arguments: mismatch, no effect.
    let err = begin(
        &root,
        "s1",
        &incarnation,
        "op-1",
        "script.run",
        &json!({"code": "return 2"}),
        None,
        limits(),
    )
    .unwrap_err();
    assert_eq!(err.reason(), "operation_key_mismatch");

    // Offline lookup sees the same record without any daemon.
    let looked = lookup(&root, "s1", &incarnation, "op-1").unwrap();
    assert_eq!(looked["status"], "complete");
    assert_eq!(looked["job_id"], "job-000001");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn crash_boundaries_report_unknown_and_expired_keys_stay_spent() {
    let root = temp_root("crash");
    let incarnation = incarnation_of(&root, "s1").unwrap();

    // Crash after intent, before terminal persistence: unknown, never fresh.
    let pending = fresh(&root, &incarnation, "op-crash", &json!({}), None);
    drop(pending);
    let err = begin(
        &root,
        "s1",
        &incarnation,
        "op-crash",
        "script.run",
        &json!({}),
        None,
        limits(),
    )
    .unwrap_err();
    assert_eq!(err.reason(), "operation_outcome_unknown");
    assert_eq!(
        lookup(&root, "s1", &incarnation, "op-crash").unwrap()["status"],
        "unknown"
    );

    // Complete, then age past the replay window: tombstone, expired, spent.
    fresh(&root, &incarnation, "op-old", &json!({}), None)
        .complete(json!({"ok": true}), None, false)
        .unwrap();
    let path = root.join("operations/s1").join(&incarnation).join(format!(
        "{:016x}.json",
        ba_supervisor::durable::fnv(b"op-old")
    ));
    let mut record = read_record(&root, "s1", &incarnation, "op-old")
        .unwrap()
        .unwrap();
    record.expires_at = Some(1);
    ba_supervisor::durable::write_atomic(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    let err = begin(
        &root,
        "s1",
        &incarnation,
        "op-old",
        "script.run",
        &json!({}),
        None,
        limits(),
    )
    .unwrap_err();
    assert_eq!(err.reason(), "operation_expired");
    assert!(matches!(err, OpError::Expired(_)));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn concurrent_duplicate_joins_the_same_record() {
    let root = temp_root("concurrent");
    let incarnation = incarnation_of(&root, "s1").unwrap();
    let mut pending = fresh(&root, &incarnation, "op-dupe", &json!({}), None);
    pending.mark_running(None, None).unwrap();

    let (tx, rx) = mpsc::channel();
    let thread_root = root.clone();
    let thread_incarnation = incarnation.clone();
    let duplicate = std::thread::spawn(move || {
        let outcome = begin(
            &thread_root,
            "s1",
            &thread_incarnation,
            "op-dupe",
            "script.run",
            &json!({}),
            None,
            limits(),
        );
        let _ = tx.send(match outcome {
            Ok(Begin::Replay(record)) => format!("replay:{}", record.state),
            Ok(Begin::Fresh(_)) => "fresh".to_string(),
            Err(error) => format!("error:{}", error.reason()),
        });
    });
    // The duplicate blocks on the per-key lock while the first execution runs.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        rx.try_recv().is_err(),
        "duplicate must wait for the first writer"
    );

    pending
        .complete(json!({"ok": true, "result": 7}), None, true)
        .unwrap();
    let outcome = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("duplicate resolves after completion");
    assert_eq!(outcome, "replay:complete");
    duplicate.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn capacity_refuses_new_keys_but_keeps_lookup() {
    let root = temp_root("capacity");
    let incarnation = incarnation_of(&root, "s1").unwrap();
    let tight = Limits {
        max_records: 1,
        max_bytes: 1 << 20,
    };
    match begin(
        &root,
        "s1",
        &incarnation,
        "op-1",
        "script.run",
        &json!({}),
        None,
        tight,
    )
    .unwrap()
    {
        Begin::Fresh(pending) => pending.complete(json!({"ok": true}), None, false).unwrap(),
        Begin::Replay(_) => panic!("first key must be fresh"),
    }
    let err = begin(
        &root,
        "s1",
        &incarnation,
        "op-2",
        "script.run",
        &json!({}),
        None,
        tight,
    )
    .unwrap_err();
    assert_eq!(err.reason(), "session_capacity");
    assert_eq!(
        lookup(&root, "s1", &incarnation, "op-1").unwrap()["status"],
        "complete"
    );
    std::fs::remove_dir_all(root).unwrap();
}
