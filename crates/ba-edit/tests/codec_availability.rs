//! Codec loader availability, one case per child process.
//!
//! The loader caches a successful load in a `OnceLock` for the whole process,
//! so every case runs in a re-executed child (`BAKU_CODEC_CASE=1`) whose only
//! job is `ba_edit::codec::identity()`. Cases that need no compiler (missing
//! bundle, relative override, a file that is not a library) always run. Cases
//! needing a built fixture library (wrong ABI, missing symbol, valid bundle)
//! build a tiny shared library exporting the loader's `av*` symbols when a C
//! compiler is available, and say so when they skip. A wrong-architecture
//! bundle is indistinguishable from a corrupt one at the loader (dlopen/load
//! failure) and is covered by the not-a-library case class.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CASE_ENV: &str = "BAKU_CODEC_CASE";

/// Child entry point: with `BAKU_CODEC_CASE` set, probe the loader once and
/// report through exit status (0 loaded, 3 failed) plus a marker line.
#[test]
fn codec_case_child() {
    if std::env::var_os(CASE_ENV).is_none() {
        return;
    }
    match ba_edit::codec::identity() {
        Ok(identity) => {
            println!("CODEC_OK {identity}");
            std::process::exit(0);
        }
        Err(error) => {
            eprintln!("CODEC_ERR {error:#}");
            std::process::exit(3);
        }
    }
}

fn bundle_filename() -> &'static str {
    match std::env::consts::OS {
        "windows" => "ba_media.dll",
        "macos" => "libba_media.dylib",
        _ => "libba_media.so",
    }
}

fn run_case(edit_lib_dir: Option<&Path>) -> (bool, String) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "codec_case_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CASE_ENV, "1")
        .env_remove("BAKU_EDIT_LIB_DIR");
    if let Some(dir) = edit_lib_dir {
        command.env("BAKU_EDIT_LIB_DIR", dir);
    }
    let out: Output = command.output().expect("spawn codec case child");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), combined)
}

#[test]
fn missing_bundle_is_unavailable_with_platform_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, text) = run_case(Some(dir.path()));
    assert!(!ok, "missing bundle must fail:\n{text}");
    assert!(text.contains("CODEC_ERR"), "{text}");
    assert!(
        text.contains("Cannot load Baku Edit movie codecs at"),
        "loader cause: {text}"
    );
    assert!(
        text.contains("BAKU_EDIT_LIB_DIR"),
        "remediation hint: {text}"
    );
}

#[test]
fn relative_override_is_rejected_before_loading() {
    let relative = Path::new("relative/bundle");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "codec_case_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CASE_ENV, "1")
        .env("BAKU_EDIT_LIB_DIR", relative);
    let out = command.output().expect("spawn codec case child");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("BAKU_EDIT_LIB_DIR must be absolute"),
        "{text}"
    );
}

#[test]
fn a_file_that_is_not_a_library_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(bundle_filename()),
        b"this is not a shared library",
    )
    .unwrap();
    let (ok, text) = run_case(Some(dir.path()));
    assert!(!ok, "corrupt bundle must fail:\n{text}");
    assert!(
        text.contains("Cannot load Baku Edit movie codecs at"),
        "{text}"
    );
}

/// The loader's `av*` symbol list, parsed from the same `api!` block the
/// bundle builder (`tools/build-edit-codecs.sh`) extracts.
fn av_symbols() -> Vec<String> {
    let sys = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/codec/sys.rs"))
        .expect("read codec sys.rs");
    let mut inside = false;
    let mut symbols = Vec::new();
    for line in sys.lines() {
        if line.trim() == "api! {" {
            inside = true;
            continue;
        }
        if inside && line.trim() == "}" {
            break;
        }
        if inside {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("av")
                && let Some(end) = rest.find('(')
            {
                symbols.push(format!("av{}", &rest[..end]));
            }
        }
    }
    assert!(!symbols.is_empty(), "parsed av symbols from sys.rs");
    symbols
}

/// Build a fixture bundle exporting `symbols` (wrong-ABI majors for the three
/// version queries, or the correct FFmpeg 8 majors). None when no C compiler
/// is available on PATH.
fn build_fixture(dir: &Path, symbols: &[String], correct_abi: bool) -> Option<PathBuf> {
    let mut source = String::new();
    for symbol in symbols {
        let major = match (symbol.as_str(), correct_abi) {
            ("avcodec_version" | "avformat_version", true) => 62 << 16,
            ("avcodec_version" | "avformat_version", false) => 59 << 16,
            ("avutil_version", true) => 60 << 16,
            ("avutil_version", false) => 59 << 16,
            _ => 0,
        };
        source.push_str(&format!("long {symbol}(void){{return {major};}}\n"));
    }
    let src = dir.join("fixture.c");
    std::fs::write(&src, source).unwrap();
    let out = dir.join(bundle_filename());
    let compiler = ["cc", "gcc", "clang", "x86_64-w64-mingw32-gcc"]
        .into_iter()
        .find(|candidate| {
            Command::new(candidate)
                .arg("--version")
                .output()
                .is_ok_and(|probe| probe.status.success())
        });
    let Some(compiler) = compiler else {
        eprintln!("codec fixture cases skipped: no C compiler on PATH");
        return None;
    };
    let mut command = Command::new(compiler);
    match std::env::consts::OS {
        "macos" => {
            command.arg("-dynamiclib");
        }
        "windows" => {
            command.arg("-shared");
        }
        _ => {
            command.args(["-shared", "-fPIC"]);
        }
    }
    command.arg(&src).arg("-o").arg(&out);
    match command.output() {
        Ok(build) if build.status.success() && out.is_file() => Some(out),
        Ok(build) => {
            eprintln!(
                "codec fixture build failed ({}): {}",
                bundle_filename(),
                String::from_utf8_lossy(&build.stderr)
            );
            None
        }
        Err(error) => {
            eprintln!("codec fixture cases skipped: no cc on PATH ({error})");
            None
        }
    }
}

#[test]
fn built_fixture_bundles_exercise_abi_symbol_and_valid_paths() {
    let symbols = av_symbols();
    let dir = tempfile::tempdir().unwrap();

    // Valid bundle: correct majors, every symbol present -> identity loads.
    if build_fixture(dir.path(), &symbols, true).is_some() {
        let (ok, text) = run_case(Some(dir.path()));
        assert!(ok, "valid fixture bundle must load:\n{text}");
        assert!(text.contains("CODEC_OK"), "{text}");
    }

    // Wrong ABI: every symbol present, majors from an older FFmpeg.
    let wrong_abi_dir = tempfile::tempdir().unwrap();
    if build_fixture(wrong_abi_dir.path(), &symbols, false).is_some() {
        let (ok, text) = run_case(Some(wrong_abi_dir.path()));
        assert!(!ok, "wrong-ABI bundle must fail:\n{text}");
        assert!(
            text.contains("unsupported edit library ABI (need FFmpeg 8)"),
            "exact ABI cause: {text}"
        );
    }

    // Missing symbol: drop the last av symbol from the export list.
    let missing_dir = tempfile::tempdir().unwrap();
    let dropped = symbols.last().cloned().unwrap();
    if build_fixture(missing_dir.path(), &symbols[..symbols.len() - 1], true).is_some() {
        let (ok, text) = run_case(Some(missing_dir.path()));
        assert!(!ok, "missing-symbol bundle must fail:\n{text}");
        // Linux loaders name the undefined symbol; Windows' GetProcAddress error
        // is generic ("could not be found"). Either proves the missing export.
        assert!(
            text.contains(&dropped)
                || text.contains("could not be found")
                || text.contains("undefined symbol"),
            "error evidences the missing symbol {dropped}: {text}"
        );
    }
}
