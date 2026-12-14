//! `ba doctor`: a passive capability report.
//!
//! The report is emitted without starting a daemon, creating a scene, rendering,
//! installing components or changing configuration. Every capability carries an
//! explicit state (`available`, `unavailable`, `unknown` or `error`) with its
//! source, reason and remediation; file presence is never reported as a loaded
//! ABI or a verified render, and renderer success is never inferred from a
//! library's existence. With an explicit `--session`, doctor attaches only to an
//! already-running session (through the supervisor's status probe) and reports a
//! stopped or missing one without starting it.
//!
//! Exit codes: a complete report exits 0 (optional unavailable items included);
//! `--require CAP` (repeatable) exits with EXIT_STATE when any named capability
//! is not demonstrably available, and EXIT_USAGE for an unknown capability name
//! or invalid arguments.

use crate::args::Globals;
use crate::error::CliError;
use crate::output as out;
use crate::session::Paths;
use ba_protocol::error::{EXIT_STATE, EXIT_USAGE};
use ba_protocol::{BaConfig, PROTOCOL_VERSION};
use serde_json::{Value, json};
use std::path::PathBuf;

/// One capability definition: name, evidence requirement, remediation when absent.
/// The documented matrix in docs/capabilities.md is generated from this list.
#[derive(Debug, Clone, Copy)]
pub struct CapabilityDef {
    pub name: &'static str,
    pub requirement: &'static str,
    pub remediation: &'static str,
}

/// Every capability doctor can report, in report order. `--require` accepts
/// exactly these names.
pub const CAPABILITIES: &[CapabilityDef] = &[
    CapabilityDef {
        name: "blender-library",
        requirement: "The Blender native library file (libbaku) is present in the install prefix or BAKU_LIB_DIR. Presence only: doctor does not load it or claim a verified render.",
        remediation: "Install Baku from a release package, or point BAKU_LIB_DIR at a built lib directory.",
    },
    CapabilityDef {
        name: "native-edit-codec",
        requirement: "ba_edit::codec::identity() loads the FFmpeg 8 edit bundle in this process and reports its identity hash. A missing, relative, wrong-arch or wrong-ABI bundle is unavailable with the loader's exact cause.",
        remediation: "Use a package that ships lib/edit/libba_media (.so/.dylib), or set BAKU_EDIT_LIB_DIR to a directory containing a matching bundle.",
    },
    CapabilityDef {
        name: "gpu-telemetry",
        requirement: "Dedicated GPU memory is measurable (NVML backend loaded and the first device answers). Per-process usage is reported separately and only when complete.",
        remediation: "Install the NVIDIA driver/NVML, or accept that GPU admission runs without VRAM readings (reported as unknown there).",
    },
    CapabilityDef {
        name: "host-memory",
        requirement: "Host available memory is measurable from the native OS probe (proc meminfo, vm-statistics, or GlobalMemoryStatusEx) in this process.",
        remediation: "No action available on this OS; the host_min_available_mib gate simply skips there.",
    },
    CapabilityDef {
        name: "render-verified",
        requirement: "An attached running session reports a real GPU backend (VULKAN/OPENGL/METAL) from its own renderer state. Doctor never renders, so without an attached session this stays unproven.",
        remediation: "Start a GPU session (`ba --session NAME daemon start` is an explicit user action doctor never takes), then re-run with --session.",
    },
    CapabilityDef {
        name: "session",
        requirement: "With an explicit --session: the named session is running (supervisor status probe answered). Without one: the runtime's logical session list was readable.",
        remediation: "Run `ba session.list` to see sessions, or start one explicitly.",
    },
    CapabilityDef {
        name: "extensions",
        requirement: "Extension trust is per-project opt-in and is never granted by a diagnostic. Doctor reports the environment it can see without trusting anything.",
        remediation: "Use `ba extension list/describe` inside the project to inspect verified extensions.",
    },
];

fn capability_by_name(name: &str) -> Option<&'static CapabilityDef> {
    CAPABILITIES.iter().find(|def| def.name == name)
}

#[derive(Debug, Clone)]
struct Finding {
    def: &'static CapabilityDef,
    state: &'static str,
    source: String,
    reason: String,
    evidence: Value,
}

impl Finding {
    fn to_json(&self) -> Value {
        json!({
            "name": self.def.name,
            "state": self.state,
            "requirement": self.def.requirement,
            "source": self.source,
            "reason": self.reason,
            "remediation": self.def.remediation,
            "evidence": self.evidence,
        })
    }
}

#[derive(Debug, Default)]
struct DoctorArgs {
    json: bool,
    require: Vec<String>,
}

fn parse_args(raw: &[String]) -> Result<DoctorArgs, CliError> {
    let mut args = DoctorArgs {
        json: false,
        require: Vec::new(),
    };
    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        match arg {
            "--json" => args.json = true,
            "--require" => {
                let value = raw
                    .get(i + 1)
                    .ok_or_else(|| CliError::parse("--require needs a capability name"))?;
                args.require.push(value.clone());
                i += 1;
            }
            other if other.starts_with("--require=") => {
                args.require.push(other["--require=".len()..].to_string());
            }
            other => {
                return Err(CliError::parse(format!(
                    "unknown doctor argument {other:?}; run `ba doctor --help`"
                )));
            }
        }
        i += 1;
    }
    for name in &args.require {
        if capability_by_name(name).is_none() {
            return Err(CliError::new(
                "VALIDATION_ERROR",
                format!(
                    "unknown capability {name:?}; known capabilities: {}",
                    CAPABILITIES
                        .iter()
                        .map(|def| def.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    Ok(args)
}

fn lib_filename() -> String {
    libloading_filename("baku")
}

fn libloading_filename(stem: &str) -> String {
    match std::env::consts::OS {
        "windows" => format!("{stem}.dll"),
        "macos" => format!("lib{stem}.dylib"),
        _ => format!("lib{stem}.so"),
    }
}

/// Candidate locations of the installed Blender library, in preference order.
fn blender_library_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::var_os("BAKU_LIB_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(dir).join(lib_filename()));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
        && let Some(prefix) = bin.parent()
    {
        candidates.push(prefix.join("lib").join(lib_filename()));
    }
    candidates
}

fn check_blender_library() -> Finding {
    let def = capability_by_name("blender-library").unwrap();
    let candidates = blender_library_candidates();
    for path in &candidates {
        if let Ok(meta) = std::fs::metadata(path)
            && meta.is_file()
            && meta.len() > 0
        {
            return Finding {
                def,
                state: "available",
                source: "install-prefix".to_string(),
                reason: "library file present (presence only; not loaded or rendered by doctor)"
                    .to_string(),
                evidence: json!({"path": path, "bytes": meta.len()}),
            };
        }
    }
    Finding {
        def,
        state: "unavailable",
        source: "install-prefix".to_string(),
        reason: "no non-empty Blender library at any candidate path".to_string(),
        evidence: json!({"candidates": candidates}),
    }
}

fn check_native_edit_codec() -> Finding {
    let def = capability_by_name("native-edit-codec").unwrap();
    match ba_edit::codec::identity() {
        Ok(identity) => Finding {
            def,
            state: "available",
            source: "ba_edit::codec::identity".to_string(),
            reason: "bundle loaded and FFmpeg 8 ABI verified by the loader".to_string(),
            evidence: json!({"identity": identity}),
        },
        Err(error) => Finding {
            def,
            state: "unavailable",
            source: "ba_edit::codec::identity".to_string(),
            reason: format!("{error:#}"),
            evidence: json!({}),
        },
    }
}

fn check_gpu_telemetry() -> Finding {
    let def = capability_by_name("gpu-telemetry").unwrap();
    let snapshot = ba_supervisor::resources::gpu_memory_snapshot();
    let (state, reason) = match snapshot.state {
        ba_supervisor::resources::MeasurementState::Known => {
            ("available", "first device memory measured".to_string())
        }
        ba_supervisor::resources::MeasurementState::Unsupported => (
            "unavailable",
            "no supported GPU-memory backend on this machine (NVML only)".to_string(),
        ),
        ba_supervisor::resources::MeasurementState::Error => (
            "error",
            "backend present but the device query failed".to_string(),
        ),
        ba_supervisor::resources::MeasurementState::Unknown => {
            ("unknown", "GPU memory could not be measured".to_string())
        }
    };
    Finding {
        def,
        state,
        source: format!("gpu-memory backend {}", snapshot.backend),
        reason,
        evidence: json!({
            "state": snapshot.state.as_str(),
            "backend": snapshot.backend,
            "memory": snapshot.memory.map(|m| json!({
                "total_mib": m.total_mib,
                "used_mib": m.used_mib,
                "free_mib": m.free_mib,
            })),
            "device_index": snapshot.device_index,
        }),
    }
}

fn check_host_memory() -> Finding {
    let def = capability_by_name("host-memory").unwrap();
    let memory = ba_supervisor::resources::host_memory();
    let (state, reason) = match memory.state {
        ba_supervisor::resources::MeasurementState::Known => {
            ("available", "native probe returned a reading".to_string())
        }
        ba_supervisor::resources::MeasurementState::Unsupported => (
            "unavailable",
            "no native host-memory probe on this OS".to_string(),
        ),
        _ => ("unknown", "native probe returned no reading".to_string()),
    };
    Finding {
        def,
        state,
        source: memory.source.to_string(),
        reason,
        evidence: json!({
            "state": memory.state.as_str(),
            "available_mib": memory.available_mib,
            "total_mib": memory.total_mib,
            "sampled_at": memory.sampled_at,
        }),
    }
}

/// The attached session's status probe (never starts anything), when requested.
fn attached_session(
    globals: &Globals,
) -> Option<(String, Result<ba_supervisor::SessionStatus, String>)> {
    if !globals.has_explicit_session() {
        return None;
    }
    let name = globals.session_name();
    let paths = Paths::resolve(globals.runtime_dir.as_deref());
    let manager = paths.manager();
    Some((
        name.clone(),
        manager.status(&name).map_err(|e| e.to_string()),
    ))
}

fn check_session(
    globals: &Globals,
    attached: &Option<(String, Result<ba_supervisor::SessionStatus, String>)>,
) -> Finding {
    let def = capability_by_name("session").unwrap();
    if let Some((name, result)) = attached {
        return match result {
            Ok(status) if status.running => Finding {
                def,
                state: "available",
                source: "supervisor status probe".to_string(),
                reason: format!("session '{name}' is running (pid {:?})", status.pid),
                evidence: json!({
                    "session": name,
                    "running": true,
                    "pid": status.pid,
                    "healthy": status.healthy,
                    "gpu": status.gpu,
                }),
            },
            Ok(status) => Finding {
                def,
                state: "unavailable",
                source: "supervisor status probe".to_string(),
                reason: format!(
                    "session '{name}' is not running (state: {})",
                    status.status.as_str()
                ),
                evidence: json!({"session": name, "running": false, "healthy": status.healthy}),
            },
            Err(error) => Finding {
                def,
                state: "unavailable",
                source: "supervisor status probe".to_string(),
                reason: format!("session '{name}' could not be probed: {error}"),
                evidence: json!({"session": name, "running": false}),
            },
        };
    }
    // No explicit session: the logical list is readable without starting anything.
    match crate::session::list_logical(globals) {
        Ok(list) => Finding {
            def,
            state: "available",
            source: "logical session list".to_string(),
            reason: "runtime session registry readable (no session attached)".to_string(),
            evidence: json!({"sessions": list.get("sessions"), "entries": list.get("entries")}),
        },
        Err(error) => Finding {
            def,
            state: "error",
            source: "logical session list".to_string(),
            reason: error.message.clone(),
            evidence: json!({}),
        },
    }
}

fn check_render_verified(
    globals: &Globals,
    attached: &Option<(String, Result<ba_supervisor::SessionStatus, String>)>,
) -> Finding {
    let def = capability_by_name("render-verified").unwrap();
    let _ = globals;
    if let Some((name, Ok(status))) = attached
        && status.running
    {
        let backend = status
            .gpu
            .as_ref()
            .and_then(|gpu| gpu.get("backend"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if matches!(backend.as_str(), "VULKAN" | "OPENGL" | "METAL") {
            return Finding {
                def,
                state: "available",
                source: "attached session gpu report".to_string(),
                reason: format!(
                    "session '{name}' reports renderer backend {backend} (its own report; doctor rendered nothing)"
                ),
                evidence: json!({"session": name, "backend": backend, "gpu": status.gpu}),
            };
        }
        return Finding {
            def,
            state: "unavailable",
            source: "attached session gpu report".to_string(),
            reason: format!(
                "session '{name}' reports backend {backend:?}, not a live GPU renderer"
            ),
            evidence: json!({"session": name, "backend": backend, "gpu": status.gpu}),
        };
    }
    Finding {
        def,
        state: "unknown",
        source: "none".to_string(),
        reason: "no attached running session to report renderer state; doctor does not render"
            .to_string(),
        evidence: json!({}),
    }
}

fn check_extensions() -> Finding {
    let def = capability_by_name("extensions").unwrap();
    Finding {
        def,
        state: "unknown",
        source: "none".to_string(),
        reason: "extension trust is per-project opt-in; doctor grants none".to_string(),
        evidence: json!({"env_project": ba_ext::env_extensions_project()}),
    }
}

fn config_section() -> Value {
    match BaConfig::load() {
        Ok(config) => json!({
            "retention_mode": config.retention_mode.as_str(),
            "host_min_available_mib": config.host_min_available_mib,
            "operation_max_records": config.operation_max_records,
            "operation_max_bytes": config.operation_max_bytes,
            "render_budgets_ms": {
                "render_setup_timeout_ms": config.render_setup_timeout_ms,
                "render_first_frame_timeout_ms": config.render_first_frame_timeout_ms,
                "render_encode_timeout_ms": config.render_encode_timeout_ms,
                "render_active_timeout_ms": config.render_active_timeout_ms,
                "render_queue_timeout_ms": config.render_queue_timeout_ms,
            },
            "gpu": config.gpu.to_json(),
        }),
        Err(error) => json!({"error": error.to_string()}),
    }
}

pub fn run(globals: &Globals, raw: &[String]) -> i32 {
    let args = match parse_args(raw) {
        Ok(args) => args,
        Err(error) => {
            // Unknown capability names and invalid arguments are usage errors.
            out::print_error(&error, globals.pretty);
            return EXIT_USAGE;
        }
    };
    let attached = attached_session(globals);
    let findings = vec![
        check_blender_library(),
        check_native_edit_codec(),
        check_gpu_telemetry(),
        check_host_memory(),
        check_render_verified(globals, &attached),
        check_session(globals, &attached),
        check_extensions(),
    ];
    let executable = std::env::current_exe().ok();
    let report = json!({
        "report_version": 1,
        "tool": "ba doctor",
        "build": env!("BA_BUILD_VERSION"),
        "commit": env!("BA_BUILD_COMMIT"),
        "protocol_version": PROTOCOL_VERSION,
        "executable": executable,
        "capabilities": findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
        "config": config_section(),
        "session_attached": attached.as_ref().map(|(name, _)| name.as_str()),
    });
    if args.json {
        out::print_json(&report, globals.pretty);
    } else {
        let mut text = format!(
            "ba doctor (build {}, protocol {})\n",
            env!("BA_BUILD_VERSION"),
            PROTOCOL_VERSION
        );
        for finding in &findings {
            text.push_str(&format!(
                "{:<18} {:<11} {}\n",
                finding.def.name, finding.state, finding.reason
            ));
        }
        out::print_text(&text);
    }
    if args.require.is_empty() {
        return 0;
    }
    let unmet: Vec<&str> = args
        .require
        .iter()
        .filter(|name| {
            findings
                .iter()
                .find(|f| f.def.name == name.as_str())
                .is_none_or(|f| f.state != "available")
        })
        .map(String::as_str)
        .collect();
    if unmet.is_empty() {
        0
    } else {
        eprintln!(
            "[baku] doctor: required capabilities not available: {}",
            unmet.join(", ")
        );
        EXIT_STATE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_names_are_unique_and_documented() {
        let mut names: Vec<&str> = CAPABILITIES.iter().map(|d| d.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(
            names.len(),
            CAPABILITIES.len(),
            "duplicate capability names"
        );
        let docs = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/capabilities.md"
        ))
        .expect("docs/capabilities.md exists");
        for def in CAPABILITIES {
            assert!(
                docs.contains(def.name),
                "{} missing from docs/capabilities.md",
                def.name
            );
        }
    }

    #[test]
    fn unknown_capability_is_a_usage_error_shape() {
        let err = parse_args(&["--require".into(), "bogus".into()]).unwrap_err();
        assert!(
            err.message.contains("unknown capability"),
            "{}",
            err.message
        );
        assert!(parse_args(&["--wat".into()]).is_err());
        assert!(parse_args(&["--require".into()]).is_err());
        assert!(parse_args(&["--require=host-memory".into()]).is_ok());
    }
}
