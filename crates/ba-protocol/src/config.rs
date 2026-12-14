//! Persistent daemon configuration.
//!
//! BaConfig is loaded from JSON, then environment variables are layered on top
//! so containers and tests can override a user's file without rewriting it.
//! Every field has a default, therefore a missing file (or a missing field in an
//! existing file) is valid.

use crate::platform::{OwnerOnly, replace_file};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment variable selecting an explicit config file.
pub const ENV_CONFIG_PATH: &str = "BAKU_CONFIG";

/// All supported environment overrides, in documentation order.
pub const ENV_OVERRIDES: &[&str] = &[
    "BAKU_GPU",
    "BAKU_DEFAULT_ENGINE",
    "BAKU_CYCLES_DEVICE",
    "BAKU_CACHE_DIR",
    "BAKU_DEFAULT_TIMEOUT_MS",
    "BAKU_IDLE_SHUTDOWN_SECS",
    "BAKU_RENDER_STALL_SECS",
    "BAKU_LOG_LEVEL",
    "BAKU_SHADER_CACHE_SIZE",
    "BAKU_GPU_SLOTS",
    "BAKU_GPU_MIN_FREE_MIB",
    "BAKU_GPU_SLOT_PREFIX",
    "BAKU_GPU_SLOTS_FOR_CPU_RENDERS",
    "BAKU_SCRIPT_MAX_SOURCE_BYTES",
    "BAKU_SCRIPT_MODULE_PATHS",
    "BAKU_TASKS",
    "BAKU_RENDER_SETUP_TIMEOUT_MS",
    "BAKU_RENDER_FIRST_FRAME_TIMEOUT_MS",
    "BAKU_RENDER_ENCODE_TIMEOUT_MS",
    "BAKU_RENDER_ACTIVE_TIMEOUT_MS",
    "BAKU_RENDER_QUEUE_TIMEOUT_MS",
];

/// Default number of machine-wide GPU slots (config gpu_slots).
pub const DEFAULT_GPU_SLOTS: usize = 2;

/// Default cap on resident GPU-capable workers, machine-wide (config max_gpu_sessions).
pub const DEFAULT_MAX_GPU_SESSIONS: usize = 3;
/// Hard ceiling for config max_gpu_sessions.
pub const MAX_GPU_SESSIONS_CEILING: usize = 64;

/// Default disk budget for parked sessions, 4 GiB (config max_parked_bytes).
pub const DEFAULT_MAX_PARKED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Hard ceiling for config max_parked_bytes (1 TiB).
pub const MAX_PARKED_BYTES_CEILING: u64 = 1 << 40;

/// Default expiry of a parked session, 24 hours (config parked_ttl_secs).
pub const DEFAULT_PARKED_TTL_SECS: u64 = 24 * 60 * 60;
/// Hard ceiling for config parked_ttl_secs (7 days).
pub const PARKED_TTL_SECS_CEILING: u64 = 604_800;

/// Host policy keys: machine-wide limits read only from the host config file. A session may
/// not override one (a per-session override could raise a shared limit for everyone).
pub const HOST_POLICY_KEYS: &[&str] = &[
    "max_gpu_sessions",
    "max_parked_bytes",
    "parked_ttl_secs",
    "retention_mode",
    "host_min_available_mib",
    "operation_max_records",
    "operation_max_bytes",
];

/// Default per-logical-session cap on durable live-mutation operation records (config
/// operation_max_records): intents, retained terminal results and tombstones together.
pub const DEFAULT_OPERATION_MAX_RECORDS: usize = 4096;
/// Hard ceiling for config operation_max_records.
pub const OPERATION_MAX_RECORDS_CEILING: usize = 1_000_000;
/// Default per-logical-session byte budget for operation records (config
/// operation_max_bytes), 64 MiB.
pub const DEFAULT_OPERATION_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Hard ceiling for config operation_max_bytes (1 TiB).
pub const OPERATION_MAX_BYTES_CEILING: u64 = 1 << 40;
/// Hard ceiling for config host_min_available_mib (1 TiB of reserved host memory).
pub const HOST_MIN_AVAILABLE_MIB_CEILING: u64 = 1_048_576;
/// Hard ceiling for each render-budget timeout in milliseconds (24 hours).
pub const RENDER_BUDGET_MS_CEILING: u64 = 86_400_000;

/// The five opt-in render-budget timeouts (config `render_*_timeout_ms`, per-job
/// `render_budget`): 0 disables that budget. The queue budget starts at acceptance; the
/// others measure isolated-renderer work only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RenderBudgets {
    pub setup_ms: u64,
    pub first_frame_ms: u64,
    pub encode_ms: u64,
    pub active_ms: u64,
    pub queue_ms: u64,
}

impl RenderBudgets {
    /// The configured budgets from a [`BaConfig`].
    pub fn from_config(config: &BaConfig) -> Self {
        Self {
            setup_ms: config.render_setup_timeout_ms,
            first_frame_ms: config.render_first_frame_timeout_ms,
            encode_ms: config.render_encode_timeout_ms,
            active_ms: config.render_active_timeout_ms,
            queue_ms: config.render_queue_timeout_ms,
        }
    }

    /// Effective budgets for one job: an explicit per-job value wins (explicit 0 disables
    /// that budget for the job); an omitted field inherits the configured value.
    pub fn resolve(
        config: &BaConfig,
        setup_ms: Option<u64>,
        first_frame_ms: Option<u64>,
        encode_ms: Option<u64>,
        active_ms: Option<u64>,
        queue_ms: Option<u64>,
    ) -> Self {
        let base = Self::from_config(config);
        Self {
            setup_ms: setup_ms.unwrap_or(base.setup_ms),
            first_frame_ms: first_frame_ms.unwrap_or(base.first_frame_ms),
            encode_ms: encode_ms.unwrap_or(base.encode_ms),
            active_ms: active_ms.unwrap_or(base.active_ms),
            queue_ms: queue_ms.unwrap_or(base.queue_ms),
        }
    }

    /// The config key names, in documentation order.
    pub const KEYS: [&'static str; 5] = [
        "render_setup_timeout_ms",
        "render_first_frame_timeout_ms",
        "render_encode_timeout_ms",
        "render_active_timeout_ms",
        "render_queue_timeout_ms",
    ];

    /// Validate one budget value (integers 0..=86_400_000); `field` names it in the error.
    pub fn validate_value(field: &str, value: u64) -> Result<(), String> {
        if value > RENDER_BUDGET_MS_CEILING {
            return Err(format!(
                "{field} must be 0..={RENDER_BUDGET_MS_CEILING} (got {value})"
            ));
        }
        Ok(())
    }
}

/// How parked checkpoints are retained (config `retention_mode`, host policy).
///
/// `project` (the default) protects dirty/unsaved work from TTL expiry and quota
/// eviction: a project user must never lose the only copy of unsaved work to a timer.
/// `scratch` keeps the previous behaviour, where every parked entry is TTL-eligible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RetentionMode {
    #[default]
    Project,
    Scratch,
}

impl RetentionMode {
    /// Parse `"project"` or `"scratch"`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "project" => Some(Self::Project),
            "scratch" => Some(Self::Scratch),
            _ => None,
        }
    }

    /// The config word: `"project"` or `"scratch"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Scratch => "scratch",
        }
    }
}

impl std::fmt::Display for RetentionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for RetentionMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RetentionMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "retention_mode must be \"project\" or \"scratch\" (got {raw:?})"
            ))
        })
    }
}

/// Cycles device names accepted by config.cycles_device. AUTO picks the
/// first entry of [`CYCLES_AUTO_ORDER`] that has a usable device on this machine.
pub const CYCLES_DEVICES: &[&str] = &["AUTO", "CPU", "CUDA", "OPTIX", "HIP", "METAL", "ONEAPI"];

/// The order AUTO tries Cycles backends in (GPU backends first, CPU last).
pub const CYCLES_AUTO_ORDER: &[&str] = &["OPTIX", "CUDA", "HIP", "ONEAPI", "METAL", "CPU"];

/// Whether daemons initialise Blender's GPU backend (config `gpu`). JSON: `"auto"`, `true` or
/// `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuMode {
    /// Use the GPU when this machine has a usable GPU device ([`crate::platform::usable_gpu_device`]).
    #[default]
    Auto,
    On,
    Off,
}

impl GpuMode {
    /// `auto` or a boolean word (true/false, 1/0, yes/no, on/off).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "1" | "true" | "yes" | "on" => Some(Self::On),
            "0" | "false" | "no" | "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// The JSON value: "auto", true or false.
    pub fn to_json(self) -> serde_json::Value {
        match self {
            Self::Auto => serde_json::Value::from("auto"),
            Self::On => serde_json::Value::Bool(true),
            Self::Off => serde_json::Value::Bool(false),
        }
    }

    /// Mode from a JSON value: "auto", a boolean, or a boolean word.
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::Bool(true) => Some(Self::On),
            serde_json::Value::Bool(false) => Some(Self::Off),
            serde_json::Value::String(raw) => Self::parse(raw),
            _ => None,
        }
    }
}

impl std::fmt::Display for GpuMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::On => "true",
            Self::Off => "false",
        })
    }
}

impl Serialize for GpuMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GpuMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_json(&value).ok_or_else(|| {
            serde::de::Error::custom(format!("gpu must be \"auto\", true or false (got {value})"))
        })
    }
}

/// Whether a daemon gets the GPU, and why (reported as gpu.reason by session.info).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDecision {
    pub enabled: bool,
    pub reason: String,
}

/// Default cap on a script.run program's source (config script_max_source_bytes).
pub const DEFAULT_SCRIPT_MAX_SOURCE_BYTES: u64 = 64 << 20;
/// Hard ceiling for config script_max_source_bytes.
pub const SCRIPT_MAX_SOURCE_BYTES_CEILING: u64 = 1 << 30;

/// Default cap on the bytes a session keeps to roll back the files it writes (config
/// file_rollback_max_bytes), 4 GiB.
pub const DEFAULT_FILE_ROLLBACK_MAX_BYTES: u64 = 4 << 30;
/// Hard ceiling for config file_rollback_max_bytes (1 TiB).
pub const FILE_ROLLBACK_MAX_BYTES_CEILING: u64 = 1 << 40;

/// Default config render_stall_secs: five minutes between the frames of a multi-frame render.
pub const DEFAULT_RENDER_STALL_SECS: u64 = 300;
/// Default bound for the shared shader cache (4 GiB).
pub const DEFAULT_SHADER_CACHE_SIZE: u64 = 4 * 1024 * 1024 * 1024;
/// Hard ceiling for config shader_cache_size (64 GiB).
pub const SHADER_CACHE_SIZE_CEILING: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BaConfig {
    /// Whether GPU rendering / the GPU backend (Vulkan, Metal or OpenGL) is initialised: auto
    /// (when a usable GPU device exists), true, or false (GPU-free mode).
    pub gpu: GpuMode,
    /// The environment override that set `gpu` (`NAME=value`), for [`BaConfig::gpu_decision`].
    #[serde(skip)]
    pub gpu_env: Option<String>,
    /// Default render engine name passed to Blender (BLENDER_EEVEE or CYCLES).
    pub default_engine: String,
    /// Cycles compute device preference: AUTO (first available GPU backend, else CPU), CPU, CUDA,
    /// OPTIX, HIP, METAL or ONEAPI.
    pub cycles_device: String,
    /// The GPU shader and kernel cache shared by all daemons (each sets it as XDG_CACHE_HOME);
    /// None is `<runtime folder>/shader-cache`.
    pub cache_dir: Option<PathBuf>,
    /// Default command timeout in milliseconds (0 means no client timeout).
    pub default_timeout_ms: u64,
    /// After this many idle seconds (no command, job or request in flight) an idle GPU resident
    /// parks its scene and stops, giving up its GPU worker; a GPU-free worker, or a refused or
    /// unavailable park, shuts down instead. 0 disables both.
    pub idle_shutdown_secs: u64,
    /// Stops a multi-frame GPU render that writes no frame for this long (or 10x its slowest
    /// frame, if longer) after its first, frame stats included; a single frame and the MP4 encode
    /// aren't timed. 0 disables.
    pub render_stall_secs: u64,
    /// Daemon log filter (error, warn, info, debug, trace).
    pub log_level: String,
    /// Startup budget in bytes: half GL/Vulkan, one eighth each OptiX and CUDA,
    /// the rest Blender SPIR-V. Zero bypasses persistent caching.
    pub shader_cache_size: u64,
    /// Machine-wide GPU slots: at most this many processes using the same slot prefix render on
    /// the GPU at once; the others queue (0 = no admission).
    pub gpu_slots: usize,
    /// VRAM headroom in MiB kept after admission: free VRAM minus the running renders'
    /// reservations minus a render's own must stay at least this (0 = no VRAM check; skipped
    /// with a warning where VRAM cannot be measured).
    pub gpu_min_free_mib: u64,
    /// Lock file prefix of the GPU slots (`<prefix>-<n>.lock`); None = the per-user default.
    pub gpu_slot_prefix: Option<PathBuf>,
    /// Renders in GPU-free daemons (Cycles on the CPU) take GPU slots too (tests, or throttling
    /// CPU renders).
    pub gpu_slots_for_cpu_renders: bool,
    /// GPU admission priority by session: an exact session name, or a prefix ending in `*`
    /// (the longest match wins), to a number in -100..=100 (default 0). A waiting render is
    /// admitted before every waiting render of lower priority.
    pub gpu_priority: std::collections::BTreeMap<String, i32>,
    /// Cap in bytes on a script.run program's source and on each module file it imports.
    pub script_max_source_bytes: u64,
    /// Read-only directories script.run imports module files from (script.run module_paths
    /// overrides them per call).
    pub script_module_paths: Vec<PathBuf>,
    /// Cap in bytes on the previous contents a session keeps of the files it writes, to restore
    /// them on a failed atomic script.run or a snapshot.restore.
    pub file_rollback_max_bytes: u64,
    /// The task system (`ba task`, `put`, `wait`, `status`; MCP task, put, wait, status): when
    /// false none of it is registered and daemons record no job events.
    pub tasks: bool,
    /// Local activation bit maintained by the worker administrator. This is
    /// never a grant and is deliberately absent from session config.set.
    #[cfg(feature = "farm")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub farm: bool,
    /// Host policy, host config file only: at most this many GPU-capable workers resident
    /// machine-wide, across runtime roots. Parked sessions hold none. Positive.
    pub max_gpu_sessions: usize,
    /// Host policy, host config file only: disk budget in bytes for parked sessions
    /// (checkpoints, snapshots, journaled results); 0 disables parking.
    pub max_parked_bytes: u64,
    /// Host policy, host config file only: expire a parked session unclaimed for this many
    /// seconds, oldest parked first; 0 never expires.
    pub parked_ttl_secs: u64,
    /// Host policy, host config file only: how parked checkpoints are retained. `project`
    /// (default) protects dirty/unsaved work from TTL expiry and quota eviction; `scratch`
    /// keeps the previous all-eligible TTL behaviour. Captured per logical session at
    /// creation; a later host-default change applies only to new sessions and never
    /// downgrades an existing protected checkpoint.
    pub retention_mode: RetentionMode,
    /// Host policy, host config file only: host RAM (MiB) that render admission keeps free;
    /// a fresh known reading below this defers new renders. 0 disables the gate. Unknown,
    /// unsupported, failed or stale readings skip only this gate (with the reason exposed).
    pub host_min_available_mib: u64,
    /// Host policy, host config file only: durable live-mutation operation records kept
    /// per logical session (intents, retained results, tombstones). Positive.
    pub operation_max_records: usize,
    /// Host policy, host config file only: byte budget for those operation records.
    pub operation_max_bytes: u64,
    /// Opt-in renderer setup budget in ms (spawn/init + scene sync, before the first frame);
    /// 0 disables. Enforced only on the isolated renderer, never on the author.
    pub render_setup_timeout_ms: u64,
    /// Opt-in first-frame budget in ms (setup-complete to first completed frame; a fully
    /// cached plan completes it without a new frame); 0 disables.
    pub render_first_frame_timeout_ms: u64,
    /// Opt-in encode budget in ms (explicit encode transitions only); 0 disables.
    pub render_encode_timeout_ms: u64,
    /// Opt-in active-total budget in ms (setup + render + encode, pauses while queued);
    /// 0 disables. Separate from default_timeout_ms (the active script budget).
    pub render_active_timeout_ms: u64,
    /// Opt-in queue budget in ms (acceptance to residency admission, accumulating
    /// scheduler, residency, slot and farm waits); 0 disables.
    pub render_queue_timeout_ms: u64,
}

impl Default for BaConfig {
    fn default() -> Self {
        Self {
            gpu: GpuMode::Auto,
            gpu_env: None,
            default_engine: "BLENDER_EEVEE".to_string(),
            cycles_device: "AUTO".to_string(),
            cache_dir: None,
            default_timeout_ms: 600_000,
            idle_shutdown_secs: 600,
            render_stall_secs: DEFAULT_RENDER_STALL_SECS,
            log_level: "info".to_string(),
            shader_cache_size: DEFAULT_SHADER_CACHE_SIZE,
            gpu_slots: DEFAULT_GPU_SLOTS,
            gpu_min_free_mib: 0,
            gpu_slot_prefix: None,
            gpu_slots_for_cpu_renders: false,
            gpu_priority: std::collections::BTreeMap::new(),
            script_max_source_bytes: DEFAULT_SCRIPT_MAX_SOURCE_BYTES,
            script_module_paths: Vec::new(),
            file_rollback_max_bytes: DEFAULT_FILE_ROLLBACK_MAX_BYTES,
            tasks: true,
            #[cfg(feature = "farm")]
            farm: false,
            max_gpu_sessions: DEFAULT_MAX_GPU_SESSIONS,
            max_parked_bytes: DEFAULT_MAX_PARKED_BYTES,
            parked_ttl_secs: DEFAULT_PARKED_TTL_SECS,
            retention_mode: RetentionMode::Project,
            host_min_available_mib: 0,
            operation_max_records: DEFAULT_OPERATION_MAX_RECORDS,
            operation_max_bytes: DEFAULT_OPERATION_MAX_BYTES,
            render_setup_timeout_ms: 0,
            render_first_frame_timeout_ms: 0,
            render_encode_timeout_ms: 0,
            render_active_timeout_ms: 0,
            render_queue_timeout_ms: 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not write config file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in config file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("could not serialize config: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid environment override {var}={value:?}: {reason}")]
    InvalidEnv {
        var: &'static str,
        value: String,
        reason: String,
    },
}

impl BaConfig {
    /// Check the host policy keys ([HOST_POLICY_KEYS]): max_gpu_sessions is positive, the byte
    /// and second budgets may be 0 (parking disabled, never expiring). Host policy comes only
    /// from the host config file; an invalid value is reported and defaults apply.
    pub fn validate_host_policy(&self) -> Result<(), String> {
        if !(1..=MAX_GPU_SESSIONS_CEILING).contains(&self.max_gpu_sessions) {
            return Err(format!(
                "max_gpu_sessions must be 1..={MAX_GPU_SESSIONS_CEILING} (got {})",
                self.max_gpu_sessions
            ));
        }
        if self.max_parked_bytes > MAX_PARKED_BYTES_CEILING {
            return Err(format!(
                "max_parked_bytes must be 0..={MAX_PARKED_BYTES_CEILING} (got {})",
                self.max_parked_bytes
            ));
        }
        if self.parked_ttl_secs > PARKED_TTL_SECS_CEILING {
            return Err(format!(
                "parked_ttl_secs must be 0..={PARKED_TTL_SECS_CEILING} (got {})",
                self.parked_ttl_secs
            ));
        }
        if self.host_min_available_mib > HOST_MIN_AVAILABLE_MIB_CEILING {
            return Err(format!(
                "host_min_available_mib must be 0..={HOST_MIN_AVAILABLE_MIB_CEILING} (got {})",
                self.host_min_available_mib
            ));
        }
        if !(1..=OPERATION_MAX_RECORDS_CEILING).contains(&self.operation_max_records) {
            return Err(format!(
                "operation_max_records must be 1..={OPERATION_MAX_RECORDS_CEILING} (got {})",
                self.operation_max_records
            ));
        }
        if self.operation_max_bytes == 0 || self.operation_max_bytes > OPERATION_MAX_BYTES_CEILING {
            return Err(format!(
                "operation_max_bytes must be 1..={OPERATION_MAX_BYTES_CEILING} (got {})",
                self.operation_max_bytes
            ));
        }
        Ok(())
    }

    /// Check the five render-budget timeouts (each 0..=86_400_000, 0 disabling that budget).
    /// Session-settable keys are also range-checked in `config.set` and per-job extraction;
    /// this covers values that arrive through the config file.
    pub fn validate_render_budgets(&self) -> Result<(), String> {
        for (field, value) in [
            ("render_setup_timeout_ms", self.render_setup_timeout_ms),
            (
                "render_first_frame_timeout_ms",
                self.render_first_frame_timeout_ms,
            ),
            ("render_encode_timeout_ms", self.render_encode_timeout_ms),
            ("render_active_timeout_ms", self.render_active_timeout_ms),
            ("render_queue_timeout_ms", self.render_queue_timeout_ms),
        ] {
            RenderBudgets::validate_value(field, value)?;
        }
        Ok(())
    }

    /// Replace the host policy keys with their defaults: an invalid value in the host file must
    /// never widen a shared limit.
    pub fn reset_host_policy(&mut self) {
        self.max_gpu_sessions = DEFAULT_MAX_GPU_SESSIONS;
        self.max_parked_bytes = DEFAULT_MAX_PARKED_BYTES;
        self.parked_ttl_secs = DEFAULT_PARKED_TTL_SECS;
        self.retention_mode = RetentionMode::Project;
        self.host_min_available_mib = 0;
        self.operation_max_records = DEFAULT_OPERATION_MAX_RECORDS;
        self.operation_max_bytes = DEFAULT_OPERATION_MAX_BYTES;
    }

    /// The GPU admission priority of `session` (config gpu_priority): its exact name, else the
    /// longest matching `prefix*`, else 0; clamped to -100..=100.
    pub fn gpu_priority_of(&self, session: &str) -> i32 {
        let exact = self.gpu_priority.get(session).copied();
        let prefix = || {
            self.gpu_priority
                .iter()
                .filter_map(|(pattern, priority)| {
                    let prefix = pattern.strip_suffix('*')?;
                    session
                        .starts_with(prefix)
                        .then_some((prefix.len(), *priority))
                })
                .max_by_key(|(len, _)| *len)
                .map(|(_, priority)| priority)
        };
        exact.or_else(prefix).unwrap_or(0).clamp(-100, 100)
    }

    /// Resolve the config file path.
    ///
    /// Order: BAKU_CONFIG, then `config.json` in [`crate::platform::config_dir`]
    /// ($XDG_CONFIG_HOME/baku, ~/.config/baku, %APPDATA%\baku on
    /// Windows, then a temp-dir fallback).
    pub fn config_path() -> PathBuf {
        if let Some(path) = non_empty_os(std::env::var_os(ENV_CONFIG_PATH)) {
            return PathBuf::from(path);
        }
        crate::platform::config_dir().join("config.json")
    }

    /// Load the default config file and apply environment overrides.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(Self::config_path())
    }

    /// Load the given path and apply environment overrides.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let mut config = Self::load_file(path)?;
        config.apply_env_overrides()?;
        Ok(config)
    }

    /// Load only the JSON file, without environment overrides.
    ///
    /// A missing or whitespace-only file yields defaults. Unknown fields are
    /// ignored so a newer config remains readable by an older daemon.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Save to the resolved default config path, returning the path written.
    pub fn save(&self) -> Result<PathBuf, ConfigError> {
        let path = Self::config_path();
        self.save_to(&path)?;
        Ok(path)
    }

    /// Atomically write pretty JSON with a trailing newline.
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), ConfigError> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;

        let mut json = serde_json::to_string_pretty(self)
            .map_err(|source| ConfigError::Serialize { source })?;
        json.push('\n');

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.json".to_string());
        let tmp = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));

        let result = (|| {
            let mut f = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .owner_only()
                .open(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
            drop(f);
            replace_file(&tmp, path)?;
            Ok::<(), std::io::Error>(())
        })();
        if let Err(source) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(ConfigError::Write {
                path: path.to_path_buf(),
                source,
            });
        }
        restrict_permissions(path);
        Ok(())
    }

    /// Whether a daemon started with this config gets the GPU, and why. `probe` names the usable
    /// GPU device for `auto` (None = no usable device); it is only called for `auto`.
    pub fn gpu_decision(&self, probe: impl FnOnce() -> Option<String>) -> GpuDecision {
        let source = match &self.gpu_env {
            Some(env) => format!("env {env}"),
            None => format!("config gpu={}", self.gpu),
        };
        match self.gpu {
            GpuMode::On => GpuDecision {
                enabled: true,
                reason: source,
            },
            GpuMode::Off => GpuDecision {
                enabled: false,
                reason: source,
            },
            GpuMode::Auto => match probe() {
                Some(device) => GpuDecision {
                    enabled: true,
                    reason: format!("{source}: {device}"),
                },
                None => GpuDecision {
                    enabled: false,
                    reason: format!("{source}: no usable GPU device"),
                },
            },
        }
    }

    /// Apply all BAKU_* overrides to this config.
    pub fn apply_env_overrides(&mut self) -> Result<(), ConfigError> {
        self.apply_env_overrides_with(|name| std::env::var(name).ok())
    }

    /// Apply overrides from a lookup function. Useful for tests and for callers
    /// that already hold a sanitized environment snapshot.
    pub fn apply_env_overrides_with<F>(&mut self, mut get: F) -> Result<(), ConfigError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        if let Some(value) = clean(&mut get, "BAKU_GPU") {
            self.gpu = parse_gpu("BAKU_GPU", &value)?;
            self.gpu_env = Some(format!("BAKU_GPU={value}"));
        } else if let Some(value) = clean(&mut get, "BA_INIT_GPU") {
            eprintln!("[baku] warning: BA_INIT_GPU is deprecated; use BAKU_GPU instead");
            self.gpu = parse_gpu("BA_INIT_GPU", &value)?;
            self.gpu_env = Some(format!("BA_INIT_GPU={value}"));
        }
        if let Some(value) = clean(&mut get, "BAKU_DEFAULT_ENGINE") {
            self.default_engine = require_non_empty("BAKU_DEFAULT_ENGINE", value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_CYCLES_DEVICE") {
            self.cycles_device = require_non_empty("BAKU_CYCLES_DEVICE", value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_CACHE_DIR") {
            self.cache_dir = if value.is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            };
        }
        if let Some(value) = clean(&mut get, "BAKU_DEFAULT_TIMEOUT_MS") {
            self.default_timeout_ms = parse_env("BAKU_DEFAULT_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_IDLE_SHUTDOWN_SECS") {
            self.idle_shutdown_secs = parse_env("BAKU_IDLE_SHUTDOWN_SECS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_STALL_SECS") {
            self.render_stall_secs = parse_env("BAKU_RENDER_STALL_SECS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_LOG_LEVEL") {
            self.log_level = require_non_empty("BAKU_LOG_LEVEL", value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_SHADER_CACHE_SIZE") {
            self.shader_cache_size = parse_env("BAKU_SHADER_CACHE_SIZE", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_GPU_SLOTS") {
            self.gpu_slots = parse_env("BAKU_GPU_SLOTS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_GPU_MIN_FREE_MIB") {
            self.gpu_min_free_mib = parse_env("BAKU_GPU_MIN_FREE_MIB", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_GPU_SLOT_PREFIX") {
            self.gpu_slot_prefix = if value.is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            };
        }
        if let Some(value) = clean(&mut get, "BAKU_GPU_SLOTS_FOR_CPU_RENDERS") {
            self.gpu_slots_for_cpu_renders = parse_bool("BAKU_GPU_SLOTS_FOR_CPU_RENDERS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_TASKS") {
            self.tasks = parse_bool("BAKU_TASKS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_SETUP_TIMEOUT_MS") {
            self.render_setup_timeout_ms = parse_env("BAKU_RENDER_SETUP_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_FIRST_FRAME_TIMEOUT_MS") {
            self.render_first_frame_timeout_ms =
                parse_env("BAKU_RENDER_FIRST_FRAME_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_ENCODE_TIMEOUT_MS") {
            self.render_encode_timeout_ms = parse_env("BAKU_RENDER_ENCODE_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_ACTIVE_TIMEOUT_MS") {
            self.render_active_timeout_ms = parse_env("BAKU_RENDER_ACTIVE_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_RENDER_QUEUE_TIMEOUT_MS") {
            self.render_queue_timeout_ms = parse_env("BAKU_RENDER_QUEUE_TIMEOUT_MS", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_SCRIPT_MAX_SOURCE_BYTES") {
            self.script_max_source_bytes = parse_env("BAKU_SCRIPT_MAX_SOURCE_BYTES", &value)?;
        }
        if let Some(value) = clean(&mut get, "BAKU_SCRIPT_MODULE_PATHS") {
            // The platform's path list (':'-separated, ';' on Windows); empty entries are dropped.
            self.script_module_paths = std::env::split_paths(&value)
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
        }
        Ok(())
    }

    /// Consuming variant of apply_env_overrides.
    pub fn with_env_overrides(mut self) -> Result<Self, ConfigError> {
        self.apply_env_overrides()?;
        Ok(self)
    }
}

fn clean<F>(get: &mut F, name: &str) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    get(name).map(|value| value.trim().to_string())
}

fn require_non_empty(var: &'static str, value: String) -> Result<String, ConfigError> {
    if value.is_empty() {
        Err(ConfigError::InvalidEnv {
            var,
            value,
            reason: "must not be empty".to_string(),
        })
    } else {
        Ok(value)
    }
}

fn parse_env<T>(var: &'static str, value: &str) -> Result<T, ConfigError>
where
    T: std::str::FromStr,
{
    value.parse().map_err(|_| ConfigError::InvalidEnv {
        var,
        value: value.to_string(),
        reason: format!("expected a {}", std::any::type_name::<T>()),
    })
}

fn parse_gpu(var: &'static str, value: &str) -> Result<GpuMode, ConfigError> {
    GpuMode::parse(value).ok_or_else(|| ConfigError::InvalidEnv {
        var,
        value: value.to_string(),
        reason: "expected auto or one of true/false, 1/0, yes/no, on/off".to_string(),
    })
}

fn parse_bool(var: &'static str, value: &str) -> Result<bool, ConfigError> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidEnv {
            var,
            value: value.to_string(),
            reason: "expected one of true/false, 1/0, yes/no, on/off".to_string(),
        }),
    }
}

fn non_empty_os(value: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    value.filter(|v| !v.is_empty())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy_defaults_and_validation() {
        let cfg = BaConfig::default();
        assert_eq!(cfg.max_gpu_sessions, 3);
        assert_eq!(cfg.max_parked_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(cfg.parked_ttl_secs, 86_400);
        assert!(cfg.validate_host_policy().is_ok());

        let mut bad = cfg.clone();
        bad.max_gpu_sessions = 0;
        assert!(
            bad.validate_host_policy().is_err(),
            "0 residents must be rejected"
        );
        bad.max_gpu_sessions = MAX_GPU_SESSIONS_CEILING + 1;
        assert!(bad.validate_host_policy().is_err());
        bad.max_gpu_sessions = DEFAULT_MAX_GPU_SESSIONS;
        bad.max_parked_bytes = MAX_PARKED_BYTES_CEILING + 1;
        assert!(bad.validate_host_policy().is_err());
        bad.max_parked_bytes = 0;
        bad.parked_ttl_secs = PARKED_TTL_SECS_CEILING + 1;
        assert!(bad.validate_host_policy().is_err());
        bad.parked_ttl_secs = 0;
        assert!(
            bad.validate_host_policy().is_ok(),
            "0 disables parking/expiry"
        );

        let partial: BaConfig = serde_json::from_str(r#"{"gpu_slots": 1}"#).unwrap();
        assert_eq!(
            (
                partial.max_gpu_sessions,
                partial.max_parked_bytes,
                partial.parked_ttl_secs
            ),
            (3, 4 * 1024 * 1024 * 1024, 86_400)
        );

        let json = serde_json::to_value(&cfg).unwrap();
        for key in HOST_POLICY_KEYS {
            assert!(
                json.get(*key).is_some(),
                "{key} must be in the serialized config"
            );
        }
    }

    #[test]
    fn retention_render_budget_and_operation_defaults() {
        let cfg = BaConfig::default();
        assert_eq!(cfg.retention_mode, RetentionMode::Project);
        assert_eq!(cfg.retention_mode.as_str(), "project");
        assert_eq!(
            RetentionMode::parse("scratch"),
            Some(RetentionMode::Scratch)
        );
        assert_eq!(RetentionMode::parse("bogus"), None);
        assert_eq!(
            cfg.host_min_available_mib, 0,
            "host-memory gate starts disabled"
        );
        assert_eq!(cfg.operation_max_records, 4096);
        assert_eq!(cfg.operation_max_bytes, 67_108_864);
        let budgets = RenderBudgets::from_config(&cfg);
        assert_eq!(
            budgets,
            RenderBudgets::default(),
            "every budget starts disabled"
        );
        assert!(cfg.validate_render_budgets().is_ok());

        let mut bad = cfg.clone();
        bad.operation_max_records = 0;
        assert!(bad.validate_host_policy().is_err());
        bad.operation_max_records = cfg.operation_max_records;
        bad.operation_max_bytes = 0;
        assert!(bad.validate_host_policy().is_err());
        bad.operation_max_bytes = cfg.operation_max_bytes;
        bad.host_min_available_mib = HOST_MIN_AVAILABLE_MIB_CEILING + 1;
        assert!(bad.validate_host_policy().is_err());
        bad.host_min_available_mib = 0;
        bad.reset_host_policy();
        assert_eq!(bad.retention_mode, RetentionMode::Project);

        bad.render_active_timeout_ms = RENDER_BUDGET_MS_CEILING + 1;
        assert!(bad.validate_render_budgets().is_err());
        bad.render_active_timeout_ms = RENDER_BUDGET_MS_CEILING;
        assert!(bad.validate_render_budgets().is_ok());

        // Per-job resolution: explicit wins (0 disables), omitted inherits.
        let resolved = RenderBudgets::resolve(&cfg, Some(0), None, Some(5), None, Some(9));
        assert_eq!(resolved.setup_ms, 0);
        assert_eq!(resolved.encode_ms, 5);
        assert_eq!(resolved.queue_ms, 9);
        assert_eq!(resolved.active_ms, 0);

        let scratch: BaConfig = serde_json::from_str(r#"{"retention_mode":"scratch"}"#).unwrap();
        assert_eq!(scratch.retention_mode, RetentionMode::Scratch);
        assert!(
            serde_json::from_str::<BaConfig>(r#"{"retention_mode":"keep"}"#).is_err(),
            "an unknown retention_mode is a config error, not a silent default"
        );
        let mut env_cfg = BaConfig::default();
        env_cfg
            .apply_env_overrides_with(|name| {
                (name == "BAKU_RENDER_QUEUE_TIMEOUT_MS").then(|| "250".to_string())
            })
            .unwrap();
        assert_eq!(env_cfg.render_queue_timeout_ms, 250);
    }
}
