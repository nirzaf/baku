//! Resource snapshots and the host-memory admission gate.
//!
//! Three quantities stay strictly separate: dedicated GPU memory (whole card), per-process
//! GPU usage, and host available memory. Each snapshot names its source, scope/device
//! identity and timestamp, and carries an explicit state (`known`, `unknown`,
//! `unsupported` or `error`): an unavailable measurement is never reported as a
//! successful zero. Zero appears only after a successful measurement that read zero.
//!
//! Host probes are native and in-process (no helper processes): Linux reads
//! `/proc/meminfo`, macOS asks the kernel for VM statistics, Windows calls
//! `GlobalMemoryStatusEx`. The gate (`host_min_available_mib`) polls at most once per
//! second and treats a reading older than two seconds as stale; when the probe is
//! unavailable, unsupported, failing or stale the gate is skipped with the reason
//! exposed and every other admission rule stays active.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Environment variable that turns host-memory readings off: `none`.
pub const ENV_HOST_MEMORY_PROBE: &str = "BAKU_HOST_MEMORY_PROBE";

/// State of one measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasurementState {
    Known,
    Unknown,
    Unsupported,
    Error,
}

impl MeasurementState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Known => "known",
            Self::Unknown => "unknown",
            Self::Unsupported => "unsupported",
            Self::Error => "error",
        }
    }
}

/// One host-memory reading, with its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMemory {
    pub state: MeasurementState,
    /// Available host memory in MiB; Some only for a successful reading (0 is a real
    /// successful zero, never a stand-in for "unmeasured").
    pub available_mib: Option<u64>,
    /// Total host memory in MiB when the probe reports it.
    pub total_mib: Option<u64>,
    /// Where the reading came from (`proc-meminfo`, `vm-statistics`, `global-memory-status-ex`).
    pub source: &'static str,
    /// Unix seconds when the reading was taken (0 with the snapshot clock fallback).
    pub sampled_at: u64,
}

/// One dedicated-GPU-memory reading, with its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuMemorySnapshot {
    pub state: MeasurementState,
    /// Memory of the device the reading scopes to (None unless known).
    pub memory: Option<crate::vram::GpuMemory>,
    /// Backend that produced it (`nvml` or `none`).
    pub backend: &'static str,
    /// Scope/device identity: the GPU index the snapshot is scoped to.
    pub device_index: Option<u32>,
    pub sampled_at: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Whether any native host probe exists on this OS.
pub const HOST_PROBE_SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
));

/// Native host-available-memory probe (MiB), or None when it cannot be measured.
/// Never launches a helper process. Turned off entirely by `BAKU_HOST_MEMORY_PROBE=none`.
pub fn host_available_mib() -> Option<u64> {
    host_memory().available_mib
}

/// A host-memory snapshot from the native probe.
pub fn host_memory() -> HostMemory {
    let sampled_at = now_secs();
    if std::env::var(ENV_HOST_MEMORY_PROBE).ok().as_deref() == Some("none") {
        return HostMemory {
            state: MeasurementState::Unknown,
            available_mib: None,
            total_mib: None,
            source: "disabled",
            sampled_at,
        };
    }
    #[cfg(target_os = "linux")]
    {
        match linux_meminfo() {
            Some((available_kib, total_kib)) => HostMemory {
                state: MeasurementState::Known,
                available_mib: Some(available_kib / 1024),
                total_mib: Some(total_kib / 1024),
                source: "proc-meminfo",
                sampled_at,
            },
            None => HostMemory {
                state: MeasurementState::Unknown,
                available_mib: None,
                total_mib: None,
                source: "proc-meminfo",
                sampled_at,
            },
        }
    }
    #[cfg(target_os = "macos")]
    {
        match macos_memory() {
            Some((available_mib, total_mib)) => HostMemory {
                state: MeasurementState::Known,
                available_mib: Some(available_mib),
                total_mib: Some(total_mib),
                source: "vm-statistics",
                sampled_at,
            },
            None => HostMemory {
                state: MeasurementState::Unknown,
                available_mib: None,
                total_mib: None,
                source: "vm-statistics",
                sampled_at,
            },
        }
    }
    #[cfg(target_os = "windows")]
    {
        match windows_memory() {
            Some((available_mib, total_mib)) => HostMemory {
                state: MeasurementState::Known,
                available_mib: Some(available_mib),
                total_mib: Some(total_mib),
                source: "global-memory-status-ex",
                sampled_at,
            },
            None => HostMemory {
                state: MeasurementState::Unknown,
                available_mib: None,
                total_mib: None,
                source: "global-memory-status-ex",
                sampled_at,
            },
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        HostMemory {
            state: MeasurementState::Unsupported,
            available_mib: None,
            total_mib: None,
            source: "none",
            sampled_at,
        }
    }
}

/// A dedicated-GPU snapshot scoped to the first device (the admission probe's scope).
pub fn gpu_memory_snapshot() -> GpuMemorySnapshot {
    let backend = crate::vram::backend();
    let sampled_at = now_secs();
    match backend {
        crate::vram::GpuMemoryBackend::None => GpuMemorySnapshot {
            state: MeasurementState::Unsupported,
            memory: None,
            backend: backend.name(),
            device_index: None,
            sampled_at,
        },
        crate::vram::GpuMemoryBackend::Nvml => match crate::vram::query_gpu_memory() {
            Some(memory) => GpuMemorySnapshot {
                state: MeasurementState::Known,
                memory: Some(memory),
                backend: backend.name(),
                device_index: Some(0),
                sampled_at,
            },
            None => GpuMemorySnapshot {
                state: MeasurementState::Error,
                memory: None,
                backend: backend.name(),
                device_index: Some(0),
                sampled_at,
            },
        },
    }
}

#[cfg(target_os = "linux")]
fn linux_meminfo() -> Option<(u64, u64)> {
    // MemAvailable is the kernel's estimate of memory available for starting new
    // allocations without swapping; MemTotal is the physical total. Both in KiB.
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut available = None;
    let mut total = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next()) {
            (Some("MemAvailable:"), Some(value)) => {
                available = value.parse::<u64>().ok();
            }
            (Some("MemTotal:"), Some(value)) => {
                total = value.parse::<u64>().ok();
            }
            _ => {}
        }
    }
    Some((available?, total?))
}

#[cfg(target_os = "macos")]
// libc marks the Mach host-self accessor deprecated in favour of the `mach2`
// crate; adding a dependency for one call is not worth it, and the underlying
// `mach_host_self` trap remains the documented way to name the host port here.
#[allow(deprecated)]
fn macos_memory() -> Option<(u64, u64)> {
    use std::mem::size_of;
    // vm_statistics64: free + inactive + speculative pages are available for reuse
    // without pressure; purgeable pages are counted in free already on modern macOS.
    // SAFETY: `vm_statistics64_data_t` is a plain kernel-filled struct; the buffer is
    // zero-initialized by the kernel on a successful call and count is set in/out.
    // libc spells the info buffer as `*mut c_int` (an integer_t array view).
    unsafe {
        let mut stats: libc::vm_statistics64_data_t = std::mem::zeroed();
        let mut count = (size_of::<libc::vm_statistics64_data_t>() / size_of::<u32>())
            as libc::mach_msg_type_number_t;
        let host = libc::mach_host_self();
        let rc = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut stats as *mut libc::vm_statistics64_data_t as *mut libc::c_int,
            &mut count,
        );
        if rc != libc::KERN_SUCCESS {
            return None;
        }
        let page = libc::sysconf(libc::_SC_PAGESIZE);
        if page <= 0 {
            return None;
        }
        let page = page as u64;
        let available_pages = u64::from(stats.free_count)
            + u64::from(stats.inactive_count)
            + u64::from(stats.speculative_count);
        let mut total: u64 = 0;
        let mut size = size_of::<u64>();
        let sysctl_rc = libc::sysctlbyname(
            b"hw.memsize\0".as_ptr() as *const libc::c_char,
            &mut total as *mut u64 as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        );
        if sysctl_rc != 0 {
            return None;
        }
        let mib = 1024 * 1024;
        Some((available_pages.saturating_mul(page) / mib, total / mib))
    }
}

#[cfg(target_os = "windows")]
fn windows_memory() -> Option<(u64, u64)> {
    // SAFETY: MEMORYSTATUSEX is filled by the call; dwLength must be set first.
    unsafe {
        type MemoryStatus = windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX;
        let mut status: MemoryStatus = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MemoryStatus>() as u32;
        if windows_sys::Win32::System::SystemInformation::GlobalMemoryStatusEx(&mut status) == 0 {
            return None;
        }
        let mib = 1024 * 1024;
        Some((
            status.ullAvailPhys / mib as u64,
            status.ullTotalPhys / mib as u64,
        ))
    }
}

/// What can be proven about a process id (cleanup-lease reconciliation and journal
/// owner liveness): alive, proven dead, or not provable from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidState {
    Alive,
    Dead,
    Unknown,
}

impl PidState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }
}

/// Probe a pid without signalling it. `Dead` means proven gone (ESRCH / an exited
/// process handle); permission-denied style failures resolve to Alive/Unknown,
/// never to a confident death a cleanup could act on.
#[cfg(unix)]
pub fn pid_state(pid: u32) -> PidState {
    if pid == 0 {
        return PidState::Dead;
    }
    if pid == std::process::id() {
        return PidState::Alive;
    }
    // SAFETY: signal 0 only probes existence/permission; nothing is delivered.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return PidState::Alive;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => PidState::Dead,
        Some(libc::EPERM) => PidState::Alive,
        _ => PidState::Unknown,
    }
}

#[cfg(windows)]
pub fn pid_state(pid: u32) -> PidState {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == 0 {
        return PidState::Dead;
    }
    if pid == std::process::id() {
        return PidState::Alive;
    }
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    // SAFETY: OpenProcess with query-limited access; the handle is closed once.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(code) if code as u32 == ERROR_INVALID_PARAMETER => PidState::Dead,
            Some(code) if code as u32 == ERROR_ACCESS_DENIED => PidState::Alive,
            _ => PidState::Unknown,
        };
    }
    let mut code = 0u32;
    // SAFETY: `code` is a valid out-pointer for the open handle.
    let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
    // SAFETY: the handle came from OpenProcess above and is closed exactly once.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        PidState::Unknown
    } else if code == STILL_ACTIVE {
        PidState::Alive
    } else {
        PidState::Dead
    }
}

#[cfg(not(any(unix, windows)))]
pub fn pid_state(_pid: u32) -> PidState {
    PidState::Unknown
}

/// The verdict of the host-memory gate for one admission decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostVerdict {
    /// Reserve is 0: the gate is off and no probe was consulted.
    Disabled,
    /// A fresh known reading at or above the reserve.
    Ok { available_mib: u64 },
    /// A fresh known reading below the reserve: defer new admission.
    BelowReserve { available_mib: u64 },
    /// The gate is skipped this round (unknown / unsupported / failed / stale probe),
    /// with the reason. Every other admission rule stays active.
    Skipped { reason: &'static str },
}

/// Poll-cached host-memory gate: at most one probe call per second, readings older
/// than two seconds are stale. The probe is injectable for tests; production uses
/// [`host_available_mib`].
pub struct HostGate {
    min_available_mib: AtomicU64,
    probe: std::sync::Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    cache: Mutex<Option<(Instant, Option<u64>)>>,
}

impl std::fmt::Debug for HostGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostGate")
            .field(
                "min_available_mib",
                &self.min_available_mib.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl HostGate {
    pub fn new(
        min_available_mib: u64,
        probe: impl Fn() -> Option<u64> + Send + Sync + 'static,
    ) -> Self {
        Self {
            min_available_mib: AtomicU64::new(min_available_mib),
            probe: std::sync::Arc::new(probe),
            cache: Mutex::new(None),
        }
    }

    /// A gate over the native probe.
    pub fn native(min_available_mib: u64) -> Self {
        Self::new(min_available_mib, host_available_mib)
    }

    pub fn set_min(&self, min_available_mib: u64) {
        self.min_available_mib
            .store(min_available_mib, Ordering::Relaxed);
    }

    pub fn min_available_mib(&self) -> u64 {
        self.min_available_mib.load(Ordering::Relaxed)
    }

    fn verdict_for(&self, available_mib: u64) -> HostVerdict {
        let min = self.min_available_mib();
        if available_mib >= min {
            HostVerdict::Ok { available_mib }
        } else {
            HostVerdict::BelowReserve { available_mib }
        }
    }

    /// The gate's verdict at `now` (injectable clock for tests).
    pub fn verdict_at(&self, now: Instant) -> HostVerdict {
        if self.min_available_mib() == 0 {
            return HostVerdict::Disabled;
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, value)) = *cache
            && now.saturating_duration_since(at) < std::time::Duration::from_secs(1)
        {
            return match value {
                Some(mib) => self.verdict_for(mib),
                None => HostVerdict::Skipped {
                    reason: "unavailable",
                },
            };
        }
        let previous_good = match *cache {
            Some((at, Some(mib))) => Some((at, mib)),
            _ => None,
        };
        match (self.probe)() {
            Some(mib) => {
                *cache = Some((now, Some(mib)));
                self.verdict_for(mib)
            }
            None => {
                if let Some((at, mib)) = previous_good
                    && now.saturating_duration_since(at) <= std::time::Duration::from_secs(2)
                {
                    // The last good reading is still fresh enough to judge by.
                    self.verdict_for(mib)
                } else {
                    *cache = Some((now, None));
                    HostVerdict::Skipped {
                        reason: if previous_good.is_some() {
                            "stale"
                        } else {
                            "unavailable"
                        },
                    }
                }
            }
        }
    }

    /// The gate's verdict now.
    pub fn verdict(&self) -> HostVerdict {
        self.verdict_at(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64 as Counter, Ordering as CounterOrder};

    #[test]
    fn gate_disabled_never_probes() {
        let calls = std::sync::Arc::new(Counter::new(0));
        let counting = calls.clone();
        let gate = HostGate::new(0, move || {
            counting.fetch_add(1, CounterOrder::SeqCst);
            Some(0)
        });
        assert_eq!(gate.verdict(), HostVerdict::Disabled);
        assert_eq!(calls.load(CounterOrder::SeqCst), 0);
    }

    #[test]
    fn true_zero_is_a_reading_below_reserve_not_unknown() {
        let gate = HostGate::new(1, || Some(0));
        assert_eq!(
            gate.verdict(),
            HostVerdict::BelowReserve { available_mib: 0 },
            "a successful zero measurement must not read as unavailable"
        );
        let open = HostGate::new(512, || Some(1024));
        assert_eq!(
            open.verdict(),
            HostVerdict::Ok {
                available_mib: 1024
            }
        );
    }

    #[test]
    fn unavailable_failed_and_stale_probes_skip_only_the_gate() {
        let gate = HostGate::new(512, || None);
        assert_eq!(
            gate.verdict(),
            HostVerdict::Skipped {
                reason: "unavailable"
            }
        );

        // A good reading, then failures: fresh-enough last-good still judges,
        // older than two seconds goes stale-skipped.
        let value = std::sync::Arc::new(Mutex::new(Some(2048u64)));
        let probe_value = value.clone();
        let gate = HostGate::new(512, move || *probe_value.lock().unwrap());
        let t0 = Instant::now();
        assert_eq!(
            gate.verdict_at(t0),
            HostVerdict::Ok {
                available_mib: 2048
            }
        );
        *value.lock().unwrap() = None;
        assert_eq!(
            gate.verdict_at(t0 + std::time::Duration::from_secs(3)),
            HostVerdict::Skipped { reason: "stale" }
        );
    }

    #[test]
    fn polling_is_cached_for_one_second() {
        let calls = std::sync::Arc::new(Counter::new(0));
        let counting = calls.clone();
        let gate = HostGate::new(1, move || {
            counting.fetch_add(1, CounterOrder::SeqCst);
            Some(4096)
        });
        let t0 = Instant::now();
        for offset in [0u64, 100, 900] {
            let _ = gate.verdict_at(t0 + std::time::Duration::from_millis(offset));
        }
        assert_eq!(
            calls.load(CounterOrder::SeqCst),
            1,
            "three polls inside one second probe once"
        );
        let _ = gate.verdict_at(t0 + std::time::Duration::from_millis(1100));
        assert_eq!(
            calls.load(CounterOrder::SeqCst),
            2,
            "a poll after one second probes again"
        );
    }

    #[test]
    fn native_snapshot_shape_is_truthful() {
        let memory = host_memory();
        if HOST_PROBE_SUPPORTED
            && std::env::var(ENV_HOST_MEMORY_PROBE).ok().as_deref() != Some("none")
        {
            // A supported platform either reads known memory or honestly unknown.
            assert!(matches!(
                memory.state,
                MeasurementState::Known | MeasurementState::Unknown
            ));
            if memory.state == MeasurementState::Known {
                assert!(memory.available_mib.is_some());
            } else {
                assert_eq!(memory.available_mib, None);
            }
        }
        let gpu = gpu_memory_snapshot();
        match gpu.state {
            MeasurementState::Known => assert!(gpu.memory.is_some()),
            _ => assert_eq!(gpu.memory, None),
        }
    }
}
