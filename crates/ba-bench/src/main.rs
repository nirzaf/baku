//! `ba-bench`: reproducible benchmarks for the pure-Rust, in-process Baku.
//!
//! By default the harness is GPU-free: it measures init without a GPU context, scene
//! build, custom properties, depsgraph, scene inspect, state digest and diff
//! walking, snapshots, and the CLI/daemon round trip. Render
//! benchmarks (Workbench, EEVEE previews/sequences, contact sheets, Cycles) are
//! behind `--gpu` because the GPU may be busy with training or another job.
//!
//! It measures a synthetic toy scene built through the C ABI and, when one is given with
//! `--scene PATH` (or `BA_BENCH_SCENE`), any .blend of your own.

mod capture;
mod cli;
mod measure;
mod report;
mod scene;

use blender_sys::BlenderEngine;
use report::{Metric, Report, round3};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse(&raw) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    if args.help {
        print!("{}", cli::usage());
        return;
    }

    let mut capture = match capture::ReportWriter::capture() {
        Ok(capture) => capture,
        Err(e) => {
            eprintln!("error: cannot capture stdout: {e}");
            std::process::exit(1);
        }
    };

    if let Some(gpu) = args.init_probe {
        match measure::probe_init(gpu) {
            Ok(value) => {
                let _ = writeln!(capture.out(), "{}", serde_json::to_string(&value).unwrap());
                return;
            }
            Err(e) => {
                eprintln!("init probe failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let code = run(&args, capture.out());
    std::process::exit(code);
}

/// Environment recorded with every measured run (see docs/benchmarks.md).
fn environment(args: &cli::Args) -> Value {
    let scene_digest = args.scene.as_ref().and_then(|path| {
        let bytes = std::fs::read(path).ok()?;
        // FNV-1a over the scene file: a fixture identity for comparability,
        // not a security hash.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in &bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Some(format!("fnv1a:{hash:016x}:{}B", bytes.len()))
    });
    json!({
        "baku": {
            "commit": std::env::var("BAKU_BUILD_COMMIT").unwrap_or_else(|_| "unknown".to_string()),
            "version": env!("CARGO_PKG_VERSION"),
        },
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpu_count": std::thread::available_parallelism().map_or(0, |n| n.get()),
        "cpu_model": cpu_model(),
        "scene_digest": scene_digest,
        "seed": "toy-fixed",
        "measurement": "wall-clock, process-local (std::time::Instant)",
    })
}

#[cfg(target_os = "linux")]
fn cpu_model() -> String {
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some((_, model)) = line.split_once(':')
                && line.starts_with("model name")
            {
                return model.trim().to_string();
            }
        }
    }
    "unknown".to_string()
}

#[cfg(not(target_os = "linux"))]
fn cpu_model() -> String {
    "unknown".to_string()
}

fn compare_files(
    baseline_path: &std::path::Path,
    candidate_path: &std::path::Path,
    out: &mut impl Write,
) -> i32 {
    let load = |path: &std::path::Path| -> Result<Report, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} is not a ba-bench JSON report: {e}", path.display()))?;
        Report::from_json(&value)
    };
    let (baseline, candidate) = match (load(baseline_path), load(candidate_path)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    match report::compare_reports(&baseline, &candidate) {
        Err(error) => {
            eprintln!("error: comparison invalid: {error}");
            1
        }
        Ok(compared) => {
            let _ = writeln!(
                out,
                "| Scene | Metric | Baseline p50 | Candidate p50 | Delta % |"
            );
            let _ = writeln!(out, "| --- | --- | ---: | ---: | ---: |");
            if let Some(rows) = compared["comparisons"].as_array() {
                for row in rows {
                    let _ = writeln!(
                        out,
                        "| {} | `{}` | {} {} | {} {} | {:+.1} |",
                        row["scene"].as_str().unwrap_or_default(),
                        row["metric"].as_str().unwrap_or_default(),
                        row["baseline_p50"],
                        row["unit"].as_str().unwrap_or_default(),
                        row["candidate_p50"],
                        row["unit"].as_str().unwrap_or_default(),
                        row["delta_pct"].as_f64().unwrap_or(0.0),
                    );
                }
            }
            if let Some(warnings) = compared["warnings"].as_array() {
                for warning in warnings {
                    let _ = writeln!(out, "warning: {}", warning.as_str().unwrap_or_default());
                }
            }
            0
        }
    }
}

fn run(args: &cli::Args, out: &mut impl Write) -> i32 {
    if let Some((baseline, candidate)) = &args.compare {
        return compare_files(baseline, candidate, out);
    }
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("ba-bench-{}", std::process::id())));
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("error: cannot create {}: {e}", out_dir.display());
        return 1;
    }
    let keep_outputs = args.keep || args.out_dir.is_some();

    let mut report = Report {
        blender_version: String::new(),
        gpu: Value::Null,
        config: json!({
            "build": if cfg!(debug_assertions) { "debug" } else { "release" },
            "scene": args.scene.as_ref().map(|p| p.display().to_string()),
            "gpu": args.gpu,
            "heavy": args.heavy,
            "cycles": args.cycles,
            "repeat": args.repeat,
            "probe": !args.no_probe,
            "out_dir": out_dir.display().to_string(),
        }),
        environment: environment(args),
        ..Default::default()
    };

    if cfg!(debug_assertions) {
        report.note(
            "debug build: timings include unoptimized Rust; run \
             cargo run --release -p ba-bench for comparable numbers",
        );
    }
    report.note(
        "The targets assume an idle host; shared CI/GPU machines may miss them. \
         Re-run when the machine is quiet before treating a miss as a regression.",
    );
    report.note(load_note());
    if args.heavy && !args.gpu {
        report.note("--heavy only affects GPU sequences; pass --gpu to use it.");
    }

    // CPU-only transport cost: a CLI<->daemon round trip over a local socket,
    // plus full end-to-end fresh connection + CLI process invocation against a warm daemon.
    measure::measure_ipc(args.repeat, &mut report);
    if !args.no_probe {
        measure::measure_cli_e2e(args.repeat, &mut report);
    }

    if !args.no_probe {
        probe("init", "init_no_gpu", false, 250.0, &mut report);
        if args.gpu {
            probe("init", "init_gpu", true, 700.0, &mut report);
        } else {
            report.add(Metric::skipped(
                "init",
                "init_gpu",
                "GPU benchmarks disabled (default); pass --gpu when the GPU is free",
            ));
        }
    }

    let eng = match BlenderEngine::init_default(args.gpu) {
        Ok(eng) => Some(eng),
        Err(e) if args.gpu => {
            report.note(format!(
                "GPU init failed ({e}); falling back to a no-GPU session. Render metrics are skipped."
            ));
            BlenderEngine::init_default(false).ok()
        }
        Err(e) => {
            report.note(format!("Blender init failed: {e}"));
            None
        }
    };
    let Some(eng) = eng else {
        emit(&report, args, out);
        return 1;
    };

    report.blender_version = eng.version();
    if let Ok(raw_gpu) = eng.gpu_info_json()
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw_gpu)
    {
        report.gpu = parsed;
    }
    let gpu_ok = report
        .gpu
        .get("backend")
        .and_then(Value::as_str)
        .map(|b| !b.eq_ignore_ascii_case("NONE") && !b.is_empty())
        .unwrap_or(false);
    report.add(Metric::boolean("init", "gpu_benchmarks", args.gpu));
    if args.gpu {
        report.add(Metric::boolean("init", "gpu_backend_active", gpu_ok));
    } else {
        report.note(
            "GPU-free mode: no GPU context is created and no render benchmarks run. \
             Pass --gpu when the GPU is free.",
        );
    }

    if !args.scene_only {
        measure::measure_toy(&eng, &out_dir, args.repeat, args.gpu, &mut report);
    }

    if !args.toy_only {
        let scene = resolve_scene(args);
        if let Some(scene) = scene.as_ref().filter(|p| p.is_file()) {
            measure::measure_scene(
                &eng,
                scene,
                &out_dir,
                args.repeat,
                args.gpu,
                args.heavy,
                &mut report,
            );
        } else if let Some(scene) = &scene {
            report.note(format!("scene not found: {}", scene.display()));
            emit(&report, args, out);
            return 1;
        } else {
            report.add(Metric::skipped(
                "scene",
                "open_scene",
                "no scene given; pass --scene PATH or set BA_BENCH_SCENE",
            ));
            report.note(
                "The external-scene section was skipped. Pass --scene PATH (any .blend) to \
                 measure open, inspect, digest, snapshots and renders on a scene of your own.",
            );
        }
    }

    if args.cycles && args.gpu {
        measure::measure_cycles(&eng, &out_dir, &mut report);
    } else if args.cycles {
        report.add(Metric::skipped(
            "cycles",
            "optix_render",
            "--cycles also needs --gpu (default is GPU-free)",
        ));
    }

    report.note(
        "Full CLI process startup and pool/job numbers are covered by the RS-14/15/16 test suites.",
    );

    emit(&report, args, out);

    drop(eng);
    if keep_outputs {
        eprintln!("renders kept in {}", out_dir.display());
    } else if let Err(e) = std::fs::remove_dir_all(&out_dir) {
        eprintln!("note: could not remove {}: {e}", out_dir.display());
    }

    if args.strict && report.failures() > 0 {
        2
    } else {
        0
    }
}

fn emit(report: &Report, args: &cli::Args, out: &mut impl Write) {
    if args.json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&report.to_json()).unwrap()
        );
        return;
    }
    if args.markdown {
        let _ = out.write_all(report.markdown_table().as_bytes());
        return;
    }

    let gpu = gpu_summary(&report.gpu);
    let mode = if args.gpu { "gpu" } else { "gpu-free" };
    let _ = writeln!(out, "Baku benchmark (ba-bench, {mode})");
    if gpu.is_empty() {
        let _ = writeln!(out, "Blender {}", report.blender_version);
    } else {
        let _ = writeln!(out, "Blender {} | {}", report.blender_version, gpu);
    }
    let _ = writeln!(out, "method: medians, previews warmed");
    let _ = writeln!(out);
    let _ = out.write_all(report.ascii_table().as_bytes());
    let failures = report.failures();
    let skipped = report.skipped();
    let _ = writeln!(out);
    if failures == 0 {
        let _ = writeln!(
            out,
            "all measured metrics within target ({skipped} skipped)"
        );
    } else if args.strict {
        let _ = writeln!(
            out,
            "{failures} metric(s) missed target ({skipped} skipped)"
        );
    } else {
        let _ = writeln!(
            out,
            "{failures} metric(s) missed target ({skipped} skipped); pass --strict to exit non-zero"
        );
    }
    let _ = out.flush();
}

fn load_note() -> String {
    // Linux reports a load average in /proc; other platforms have no portable equivalent.
    #[cfg(target_os = "linux")]
    let load = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    #[cfg(not(target_os = "linux"))]
    let load = 0.0f64;
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    format!("host load average 1m: {load:.2} on {cpus} CPUs")
}

fn gpu_summary(gpu: &Value) -> String {
    if gpu.is_null() {
        return String::new();
    }
    let backend = gpu.get("backend").and_then(Value::as_str).unwrap_or("");
    let device = gpu
        .get("device")
        .or_else(|| gpu.get("renderer"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match (backend.is_empty(), device.is_empty()) {
        (false, false) => format!("GPU: {backend} | {device}"),
        (false, true) => format!("GPU: {backend}"),
        (true, false) => format!("GPU: {device}"),
        (true, true) => {
            let mut s = gpu.to_string();
            if s.len() > 120 {
                s.truncate(120);
                s.push_str("...");
            }
            s
        }
    }
}

fn probe(scene: &'static str, metric: &'static str, gpu: bool, target: f64, report: &mut Report) {
    match spawn_probe(gpu) {
        Ok(value) => {
            let init_ms = value.get("init_ms").and_then(Value::as_f64).unwrap_or(0.0);
            let mut note = String::from("child process, ba_init only");
            if let Some(backend) = value
                .get("gpu")
                .and_then(|g| g.get("backend"))
                .and_then(Value::as_str)
            {
                note.push_str(&format!("; backend={backend}"));
            }
            report.add(
                Metric::ms(scene, metric, round3(init_ms))
                    .at_most(target)
                    .with_note(note),
            );
            if report.blender_version.is_empty()
                && let Some(v) = value.get("blender_version").and_then(Value::as_str)
            {
                report.blender_version = v.to_string();
            }
            if report.gpu.is_null()
                && let Some(g) = value.get("gpu")
            {
                report.gpu = g.clone();
            }
        }
        Err(e) => report.add(Metric::skipped(
            scene,
            metric,
            format!("init probe failed: {e}"),
        )),
    }
}

fn spawn_probe(gpu: bool) -> Result<Value, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let output = Command::new(exe)
        .arg("--init-probe")
        .arg(if gpu { "gpu" } else { "nogpu" })
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "probe exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| "probe produced no JSON".to_string())
        .and_then(|l| serde_json::from_str(l.trim()).map_err(|e| e.to_string()))
}

/// The external scene: --scene, then BA_BENCH_SCENE.
fn resolve_scene(args: &cli::Args) -> Option<PathBuf> {
    if let Some(path) = &args.scene {
        return Some(path.clone());
    }
    if let Ok(path) = std::env::var("BA_BENCH_SCENE")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_summary_handles_shapes() {
        assert_eq!(gpu_summary(&Value::Null), "");
        assert_eq!(
            gpu_summary(&json!({"backend": "VULKAN", "device": "RTX 5090"})),
            "GPU: VULKAN | RTX 5090"
        );
        assert_eq!(gpu_summary(&json!({"backend": "VULKAN"})), "GPU: VULKAN");
        let fallback = gpu_summary(&json!({"note": "x"}));
        assert!(fallback.contains("note"));
    }

    #[test]
    fn resolve_scene_prefers_explicit_path() {
        let args = cli::Args {
            scene: Some(PathBuf::from("/tmp/explicit.blend")),
            ..Default::default()
        };
        assert_eq!(
            resolve_scene(&args),
            Some(PathBuf::from("/tmp/explicit.blend"))
        );
    }
}
