//! `ba doctor` is passive: it reports capabilities without starting a daemon,
//! creating a session or touching configuration, and its `--require` exits are
//! honest about unavailable optional capabilities.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(args: &[&str], temp: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(args)
        .env("BAKU_RUNTIME_DIR", temp.join("runtime"))
        .env("BAKU_STATE_DIR", temp.join("state"))
        .env("BAKU_CONFIG", temp.join("config.json"))
        .env_remove("BAKU_SESSION")
        .env_remove("BAKU_SOCKET")
        .env_remove("BAKU_GPU_MEMORY_PROBE")
        .env_remove("BAKU_HOST_MEMORY_PROBE")
        .output()
        .expect("run ba doctor")
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ba-doctor-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn capability(report: &Value, name: &str) -> Value {
    report["capabilities"]
        .as_array()
        .expect("capabilities array")
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("capability {name} in report"))
        .clone()
}

#[test]
fn doctor_json_is_passive_and_truthful() {
    let dir = temp("passive");
    let out = run(&["doctor", "--json"], &dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "complete report exits 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("doctor JSON");
    assert_eq!(report["tool"], "ba doctor");
    assert_eq!(report["report_version"], 1);
    assert!(report["protocol_version"].as_u64().is_some());

    for name in [
        "blender-library",
        "native-edit-codec",
        "gpu-telemetry",
        "host-memory",
        "render-verified",
        "session",
        "extensions",
    ] {
        let cap = capability(&report, name);
        assert!(
            matches!(
                cap["state"].as_str(),
                Some("available" | "unavailable" | "unknown" | "error")
            ),
            "{name}: unexpected state {}",
            cap["state"]
        );
        assert!(
            cap["source"].as_str().is_some_and(|s| !s.is_empty()),
            "{name} source"
        );
        assert!(
            cap["reason"].as_str().is_some_and(|s| !s.is_empty()),
            "{name} reason"
        );
        assert!(
            cap["remediation"].as_str().is_some_and(|s| !s.is_empty()),
            "{name} remediation"
        );
    }

    // Doctor rendered nothing and started nothing: no session registry, no
    // sockets, no state was materialized by the report.
    let runtime = dir.join("runtime");
    let sockets = runtime.join("sockets");
    let socket_count = std::fs::read_dir(&sockets).map_or(0, |rd| rd.count());
    assert_eq!(
        socket_count, 0,
        "doctor must not start a daemon: {runtime:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn doctor_relative_codec_override_is_unavailable_with_exact_cause() {
    let dir = temp("relative");
    let out = Command::new(env!("CARGO_BIN_EXE_ba"))
        .args(["doctor", "--json"])
        .env("BAKU_RUNTIME_DIR", dir.join("runtime"))
        .env("BAKU_STATE_DIR", dir.join("state"))
        .env("BAKU_CONFIG", dir.join("config.json"))
        .env("BAKU_EDIT_LIB_DIR", "relative/bundle")
        .output()
        .expect("run ba doctor");
    assert_eq!(out.status.code(), Some(0));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let codec = capability(&report, "native-edit-codec");
    assert_eq!(codec["state"], "unavailable");
    assert!(
        codec["reason"]
            .as_str()
            .unwrap()
            .contains("BAKU_EDIT_LIB_DIR must be absolute"),
        "exact loader cause: {}",
        codec["reason"]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn doctor_require_exits_are_honest() {
    let dir = temp("require");
    let missing = run(
        &[
            "doctor",
            "--json",
            "--require",
            "native-edit-codec",
            "--require",
            "render-verified",
        ],
        &dir,
    );
    // Neither a verified render (doctor never renders) nor, on a machine
    // without a bundle, the codec can be available here; if this machine
    // happens to ship a loadable bundle the codec leg may pass, but
    // render-verified never can without an attached session.
    assert_eq!(
        missing.status.code(),
        Some(5),
        "unmet --require exits EXIT_STATE"
    );
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("render-verified"), "{stderr}");

    let unknown = run(&["doctor", "--json", "--require", "bogus-capability"], &dir);
    assert_eq!(
        unknown.status.code(),
        Some(2),
        "unknown capability exits EXIT_USAGE"
    );

    let bad_args = run(&["doctor", "--wat"], &dir);
    assert_eq!(
        bad_args.status.code(),
        Some(2),
        "invalid arguments exit EXIT_USAGE"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn doctor_missing_session_is_reported_not_started() {
    let dir = temp("missing-session");
    let out = run(&["--session", "doctor-ghost", "doctor", "--json"], &dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "complete report: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let session = capability(&report, "session");
    assert_eq!(session["state"], "unavailable", "{session}");
    let rendered = capability(&report, "render-verified");
    assert_eq!(rendered["state"], "unknown", "{rendered}");
    // Still nothing started.
    let sockets = dir.join("runtime/sockets");
    assert_eq!(std::fs::read_dir(&sockets).map_or(0, |rd| rd.count()), 0);
    std::fs::remove_dir_all(dir).unwrap();
}
