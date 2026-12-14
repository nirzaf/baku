//! Liveness is not progress. The renderer's writer thread heartbeats whatever Blender does, so
//! a worker stuck inside a GPU wait (a Cycles Metal kernel that is never built) stays "alive"
//! forever. This is the separate deadline on what a multi-frame render produces.
//!
//! Only what reports progress is timed: once a render has written its first frame, every later
//! frame, and each frame's stats after the last, must come within
//! `max(floor, MULTIPLE x the slowest frame of this render)`, the floor being
//! config.render_stall_secs (default 300 s). What reports nothing until it ends is not timed:
//! everything before the first frame (loading, kernel compiles, the frame itself, so a single
//! frame never is: a slow 8K still and a hang look the same) and the MP4 encode. Time queued for
//! GPU admission or waiting for farm commits never counts. Heartbeats and cancel still apply throughout.
use super::worker_log::Destination;
use ba_commands::handlers::render::{CACHE_HIT_STAGE, ENCODE_STAGE, ENCODED_STAGE};
use ba_protocol::{CommandError, ErrorCode, ProgressEvent};
use serde_json::json;
use std::time::Duration;

/// A frame may take this many times the slowest one before it: frames of one shot differ, a
/// close-up or heavy motion blur can cost several times a wide shot.
const MULTIPLE: u32 = 10;

/// What the author measures progress with: wall time, or in tests heartbeats, so a stall is
/// a count of frames on the wire rather than a duration.
#[derive(Clone, Copy)]
pub(super) enum Clock {
    Wall(std::time::Instant),
    #[cfg(test)]
    Beats(u32, Duration),
}
impl Clock {
    pub(super) fn wall() -> Self {
        Self::Wall(std::time::Instant::now())
    }
    pub(super) fn now(&self) -> Duration {
        match self {
            Self::Wall(start) => start.elapsed(),
            #[cfg(test)]
            Self::Beats(count, unit) => *unit * *count,
        }
    }
    pub(super) fn beat(&mut self) {
        #[cfg(test)]
        if let Self::Beats(count, _) = self {
            *count += 1
        }
    }
}

/// One render's progress deadline, plus the opt-in phase budgets (config
/// `render_*_timeout_ms`, per-job `render_budget`): setup ends only at the explicit
/// `setup` stage, the first frame ends first-frame timing (a fully cached plan or
/// an empty frame plan completes it without a new frame), encode runs between the
/// encode stages, and the active total spans setup+render+encode. Queue waits
/// (GPU admission, farm) pause the work budgets and accumulate into the queue
/// budget. Every budget at zero (the default) leaves the historical stall
/// watchdog behaviour untouched.
pub(super) struct Watch {
    floor: Duration,
    budgets: ba_protocol::RenderBudgets,
    frames: Option<(i32, i32)>,
    /// After source lookup the renderer, not the author, knows which
    /// frames remain. A fresh list replaces the first one on a retry.
    pending: Option<std::vec::IntoIter<i32>>,
    plan_empty: bool,
    started: Duration,
    since: Duration,
    /// Queued for GPU admission or encoding: nothing to time until the next stage.
    paused: bool,
    #[cfg(feature = "farm")]
    farm_wait: Option<Duration>,
    /// The slowest interval up to a written frame, the first (with setup) included.
    slowest: Duration,
    last: Option<ProgressEvent>,
    // Budget timers. Each start stores (wall-clock `Duration` from the Clock,
    // accumulated pause at that moment) so elapsed-active maths is exact.
    phase: &'static str,
    setup_start: Option<(Duration, Duration)>,
    setup_done: bool,
    first_start: Option<(Duration, Duration)>,
    first_done: bool,
    encode_start: Option<(Duration, Duration)>,
    encode_done: bool,
    paused_total: Duration,
    paused_at: Option<Duration>,
    queued_total: Duration,
}

/// A breached opt-in budget: which config key, the phase it was in, and the
/// elapsed/limit pair for the TIMEOUT details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BudgetBreach {
    pub key: &'static str,
    pub phase: &'static str,
    pub elapsed: Duration,
    pub limit: Duration,
}

fn budget_duration(ms: u64) -> Duration {
    Duration::from_millis(ms)
}
impl Watch {
    /// `floor` zero disables the deadline. (Production constructs via
    /// [`Self::with_budgets`]; this shorthand remains for the stall unit tests.)
    #[cfg(test)]
    pub(super) fn new(floor: Duration, frames: Option<(i32, i32)>) -> Self {
        Self::with_budgets(floor, frames, ba_protocol::RenderBudgets::default())
    }

    /// A watch with effective per-job budgets (all zero = historical behaviour only).
    pub(super) fn with_budgets(
        floor: Duration,
        frames: Option<(i32, i32)>,
        budgets: ba_protocol::RenderBudgets,
    ) -> Self {
        Self {
            floor,
            budgets,
            frames,
            pending: None,
            plan_empty: false,
            started: Duration::ZERO,
            since: Duration::ZERO,
            paused: false,
            #[cfg(feature = "farm")]
            farm_wait: None,
            slowest: Duration::ZERO,
            last: None,
            phase: "setup",
            setup_start: None,
            setup_done: false,
            first_start: None,
            first_done: false,
            encode_start: None,
            encode_done: false,
            paused_total: Duration::ZERO,
            paused_at: None,
            queued_total: Duration::ZERO,
        }
    }

    /// Accumulated pause (queued/farm waits) up to `now`.
    fn pause_elapsed(&self, now: Duration) -> Duration {
        self.paused_total
            + self
                .paused_at
                .map_or(Duration::ZERO, |at| now.saturating_sub(at))
    }

    /// Active (unpaused) elapsed since a timer start recorded as (wall, pause snapshot).
    fn active_since(&self, start: (Duration, Duration), now: Duration) -> Duration {
        now.saturating_sub(start.0)
            .saturating_sub(self.pause_elapsed(now).saturating_sub(start.1))
    }

    fn timer_start(&self, now: Duration) -> (Duration, Duration) {
        (now, self.pause_elapsed(now))
    }

    /// The render was sent at `now`: setup timing starts (residency admission has
    /// happened author-side; scene synchronisation on the worker is included).
    pub(super) fn begin(&mut self, now: Duration) {
        self.started = now;
        self.since = now;
        self.phase = "setup";
        self.setup_start = Some(self.timer_start(now));
        self.setup_done = false;
        self.first_start = None;
        self.first_done = false;
        self.encode_start = None;
        self.encode_done = false;
        self.paused_total = Duration::ZERO;
        self.paused_at = None;
        self.queued_total = Duration::ZERO;
        self.plan_empty = false;
    }

    pub(super) fn plan(&mut self, frames: Vec<i32>) {
        // An authoritative plan with no cache misses completes first-frame timing
        // without waiting for a newly rendered frame (once setup itself completed).
        self.plan_empty = frames.is_empty();
        if self.plan_empty && self.setup_done && !self.first_done {
            self.first_done = true;
        }
        self.pending = Some(frames.into_iter());
    }

    fn pause_budgets(&mut self, now: Duration) {
        if self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    fn resume_budgets(&mut self, now: Duration) {
        if let Some(at) = self.paused_at.take() {
            let span = now.saturating_sub(at);
            self.paused_total += span;
            self.queued_total += span;
        }
    }

    /// The setup-complete transition (explicit `setup` stage from the worker):
    /// stop setup timing, start first-frame timing.
    fn setup_completed(&mut self, now: Duration) {
        if self.setup_done {
            return;
        }
        self.setup_done = true;
        self.phase = "render";
        if self.first_start.is_none() {
            self.first_start = Some(self.timer_start(now));
        }
        if self.plan_empty {
            self.first_done = true;
        }
    }

    fn first_frame_completed(&mut self, now: Duration) {
        if self.first_done {
            return;
        }
        // A first frame cannot complete first-frame timing before setup did:
        // the frame's own arrival also proves setup finished.
        self.setup_completed(now);
        self.first_done = true;
        self.phase = "render";
    }

    /// Whether any enabled budget has been exceeded at `now`.
    pub(super) fn budget_breach(&self, now: Duration) -> Option<BudgetBreach> {
        let queued_now = self.queued_total
            + self
                .paused_at
                .map_or(Duration::ZERO, |at| now.saturating_sub(at));
        let queue_limit = budget_duration(self.budgets.queue_ms);
        if !queue_limit.is_zero() && queued_now > queue_limit {
            return Some(BudgetBreach {
                key: "render_queue_timeout_ms",
                phase: "queued",
                elapsed: queued_now,
                limit: queue_limit,
            });
        }
        if !self.setup_done
            && let Some(start) = self.setup_start
        {
            let limit = budget_duration(self.budgets.setup_ms);
            let elapsed = self.active_since(start, now);
            if !limit.is_zero() && elapsed > limit {
                return Some(BudgetBreach {
                    key: "render_setup_timeout_ms",
                    phase: "setup",
                    elapsed,
                    limit,
                });
            }
        }
        if self.setup_done
            && !self.first_done
            && let Some(start) = self.first_start
        {
            let limit = budget_duration(self.budgets.first_frame_ms);
            let elapsed = self.active_since(start, now);
            if !limit.is_zero() && elapsed > limit {
                return Some(BudgetBreach {
                    key: "render_first_frame_timeout_ms",
                    phase: "render",
                    elapsed,
                    limit,
                });
            }
        }
        if !self.encode_done
            && let Some(start) = self.encode_start
        {
            let limit = budget_duration(self.budgets.encode_ms);
            let elapsed = self.active_since(start, now);
            if !limit.is_zero() && elapsed > limit {
                return Some(BudgetBreach {
                    key: "render_encode_timeout_ms",
                    phase: "encode",
                    elapsed,
                    limit,
                });
            }
        }
        let active_limit = budget_duration(self.budgets.active_ms);
        if !active_limit.is_zero() {
            let elapsed = self.active_since((self.started, Duration::ZERO), now);
            if elapsed > active_limit {
                return Some(BudgetBreach {
                    key: "render_active_timeout_ms",
                    phase: self.phase,
                    elapsed,
                    limit: active_limit,
                });
            }
        }
        None
    }

    /// Job-status diagnostics: phase, queued/active time, last meaningful progress
    /// and the effective limits, for the existing job-status JSON.
    pub(super) fn budget_status(&self, now: Duration) -> serde_json::Value {
        let queued_now = self.queued_total
            + self
                .paused_at
                .map_or(Duration::ZERO, |at| now.saturating_sub(at));
        let active = self.active_since((self.started, Duration::ZERO), now);
        let last_progress = now.saturating_sub(self.since.max(self.started));
        let ms = |d: Duration| (d.as_secs_f64() * 10_000.0).round() / 10.0;
        json!({
            "phase": self.phase,
            "queued_ms": ms(queued_now),
            "active_ms": ms(active),
            "last_progress_ms": ms(last_progress),
            "render_budgets": {
                "render_setup_timeout_ms": self.budgets.setup_ms,
                "render_first_frame_timeout_ms": self.budgets.first_frame_ms,
                "render_encode_timeout_ms": self.budgets.encode_ms,
                "render_active_timeout_ms": self.budgets.active_ms,
                "render_queue_timeout_ms": self.budgets.queue_ms,
            },
        })
    }

    /// The TIMEOUT a breached budget ends with: phase/reason/elapsed/limit details
    /// plus the preserved stall keys (this is a deadline, not a stall).
    pub(super) fn budget_timeout(
        &self,
        now: Duration,
        breach: BudgetBreach,
        pid: u32,
        log: Option<&Destination>,
    ) -> CommandError {
        let secs = |d: Duration| (d.as_secs_f64() * 10.0).round() / 10.0;
        let ms = |d: Duration| (d.as_secs_f64() * 10_000.0).round() / 10.0;
        let file = match log {
            Some(Destination::File(path)) => Some(path.clone()),
            _ => None,
        };
        CommandError::new(
            ErrorCode::Timeout,
            format!(
                "GPU render exceeded its {} budget in phase {} ({} ms > {} ms limit); stopped renderer {pid}. The authoring scene is intact.",
                breach.key,
                breach.phase,
                ms(breach.elapsed) as u64,
                breach.limit.as_millis()
            ),
        )
        .with_hint(
            "Raise the budget (config render_*_timeout_ms or per-job render_budget), or disable it with 0. The stall watchdog (render_stall_secs) still applies separately.",
        )
        .with_details(json!({
            "stalled": false,
            "reason": breach.key,
            "phase": breach.phase,
            "elapsed_ms": ms(breach.elapsed),
            "limit_ms": breach.limit.as_millis() as u64,
            "elapsed_secs": secs(breach.elapsed),
            "limit_secs": secs(breach.limit),
            "frame": self.frame(),
            "last_frame": self.last.as_ref().map(|e| e.frame),
            "frames_done": self.last.as_ref().map_or(0, |e| e.frames_done),
            "total_frames": self.last.as_ref().map(|e| e.total_frames),
            "no_progress_secs": secs(now.saturating_sub(self.since)),
            "worker_pid": pid,
            "worker_log": file,
            "stderr": match log {
                Some(Destination::File(_)) => "worker_log",
                Some(Destination::DaemonLog) => "daemon_log",
                None => "inherited",
            },
            "cleanup_state": "terminating",
        }))
    }
    /// A progress event from the renderer; `queued` while it waits for GPU admission. Admission
    /// and the encode pause the clock; a written frame sets the pace; any other step resets the
    /// clock without changing it.
    pub(super) fn progress(&mut self, now: Duration, event: &ProgressEvent, queued: bool) {
        #[cfg(feature = "farm")]
        match event.stage.as_str() {
            crate::farm::WAIT_STAGE => {
                self.farm_wait.get_or_insert(now);
                // Farm waits accumulate into the queue budget and pause the
                // active-work budgets like any other queue wait.
                self.pause_budgets(now);
                self.phase = "queued";
                return;
            }
            crate::farm::RESUME_STAGE => {
                if let Some(start) = self.farm_wait.take() {
                    // Preserve local work already timed and exclude only the
                    // broker wait, including from the slowest-frame estimate.
                    self.since += now.saturating_sub(start);
                }
                self.resume_budgets(now);
                return;
            }
            _ => {}
        }
        if queued {
            self.paused = true;
            self.pause_budgets(now);
            if self.phase != "encode" {
                self.phase = "queued";
            }
            return;
        }
        if event.stage == ENCODE_STAGE {
            // Encode timing runs between the explicit encode transitions; the
            // stall clock stays paused for the encode as before.
            if self.encode_start.is_none() && !self.encode_done {
                self.encode_start = Some(self.timer_start(now));
            }
            self.phase = "encode";
            self.paused = true;
            return;
        }
        self.paused = false;
        self.resume_budgets(now);
        if event.stage == "setup" {
            // The explicit setup-complete transition: setup stops, first-frame
            // timing starts. This event does not set the stall pace.
            self.setup_completed(now);
        } else if event.stage == ENCODED_STAGE {
            self.encode_done = true;
            self.phase = "done";
        } else if event.stage == "render" {
            self.first_frame_completed(now);
            if let Some(plan) = self.pending.as_mut()
                && let Ok(i) = plan.as_slice().binary_search(&event.frame)
            {
                // A failed native write may have skipped a callback.
                plan.nth(i);
            }
            self.slowest = self.slowest.max(now.saturating_sub(self.since));
            self.last = Some(event.clone());
        } else if event.stage == CACHE_HIT_STAGE
            && event.total_frames > 0
            && event.frames_done >= event.total_frames
        {
            // A hit cannot start the first real frame's deadline or set its
            // pace. A fully cached job can still stall in post-processing.
            // For budgets a verified fully cached result completes first-frame
            // timing without a newly rendered frame.
            self.first_frame_completed(now);
            self.last = Some(event.clone());
        }
        self.since = now;
    }
    fn limit(&self) -> Duration {
        self.floor.max(self.slowest * MULTIPLE)
    }
    /// Whether the render, past its first frame, has gone over its limit without progress.
    pub(super) fn expired(&self, now: Duration) -> bool {
        #[cfg(feature = "farm")]
        if self.farm_wait.is_some() {
            return false;
        }
        !self.floor.is_zero()
            && self.last.is_some()
            && !self.paused
            && now.saturating_sub(self.since) > self.limit()
    }
    /// Prefer the actual pending list, including a known-empty one.
    pub(super) fn frame(&self) -> Option<i32> {
        if let Some(plan) = &self.pending {
            return plan.as_slice().first().copied();
        }
        let last = self.last.as_ref()?;
        if last.total_frames > 0 && last.frames_done >= last.total_frames {
            return None;
        }
        let (_, step) = self.frames?;
        Some(last.frame.saturating_add(step))
    }
    /// The TIMEOUT a stalled render ends with.
    pub(super) fn stalled(
        &self,
        now: Duration,
        pid: u32,
        log: Option<&Destination>,
    ) -> CommandError {
        let secs = |d: Duration| (d.as_secs_f64() * 10.0).round() / 10.0;
        let quiet = now.saturating_sub(self.since);
        let frame = self.frame();
        let done = self
            .last
            .as_ref()
            .is_some_and(|e| e.total_frames > 0 && e.frames_done >= e.total_frames);
        let mut message = match frame {
            Some(frame) => format!("GPU render stalled on frame {frame}"),
            None if done => "GPU render stalled after its last frame".to_owned(),
            None => "GPU render stalled".to_owned(),
        };
        message += &format!(
            ": no progress for {} s (limit {} s)",
            secs(quiet),
            secs(self.limit())
        );
        if let Some(last) = &self.last {
            let action = if last.stage == CACHE_HIT_STAGE {
                "verified"
            } else {
                "written"
            };
            message += &format!(
                "; last frame {action}: {} ({} of {})",
                last.frame, last.frames_done, last.total_frames
            );
        }
        message += &format!(
            ", {} s into the render. Stopped renderer {pid}",
            secs(now.saturating_sub(self.started))
        );
        let file = match log {
            Some(Destination::File(path)) => {
                message += &format!("; its log: {}", path.display());
                Some(path)
            }
            Some(Destination::DaemonLog) => {
                message += &format!(
                    "; its stderr lines went to the daemon log, prefixed \"renderer {pid}:\""
                );
                None
            }
            None => None,
        };
        CommandError::new(ErrorCode::Timeout, message)
            .with_hint("The authoring scene is intact; a retry starts a fresh renderer. If its frames need longer, raise config render_stall_secs (0 disables).")
            .with_details(json!({
                "stalled": true,
                "frame": frame,
                "last_frame": self.last.as_ref().map(|e| e.frame),
                "frames_done": self.last.as_ref().map_or(0, |e| e.frames_done),
                "total_frames": self.last.as_ref().map(|e| e.total_frames),
                "no_progress_secs": secs(quiet),
                "limit_secs": secs(self.limit()),
                "elapsed_secs": secs(now.saturating_sub(self.started)),
                "worker_pid": pid,
                "worker_log": file,
                "stderr": match log {
                    Some(Destination::File(_)) => "worker_log",
                    Some(Destination::DaemonLog) => "daemon_log",
                    None => "inherited",
                },
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }
    fn event(stage: &str, frame: i32, done: i32) -> ProgressEvent {
        ProgressEvent {
            job_id: "render".into(),
            frame,
            frames_done: done,
            total_frames: 10,
            progress: done as f32 / 10.,
            stage: stage.into(),
        }
    }
    fn written(frame: i32, done: i32) -> ProgressEvent {
        event("render", frame, done)
    }

    #[test]
    fn nothing_before_the_first_frame_is_timed() {
        let mut w = Watch::new(secs(300), Some((255, 1)));
        w.begin(secs(0));
        // Loading, kernel compiles and an 8K first frame: no limit at all.
        assert!(!w.expired(secs(86_400)));
        w.progress(secs(100), &event("running", 0, 0), false);
        assert!(!w.expired(secs(86_400)));
    }

    #[test]
    fn after_the_first_frame_the_floor_or_ten_slowest_frames() {
        let mut w = Watch::new(secs(300), Some((255, 1)));
        w.begin(secs(0));
        // The first interval holds setup: it only lengthens the limit, to 1000 s.
        w.progress(secs(100), &written(255, 1), false);
        assert!(!w.expired(secs(1100)));
        assert!(w.expired(secs(1101)));
        let mut now = 100;
        for i in 0..8 {
            now += 4;
            w.progress(secs(now), &written(256 + i, 2 + i), false);
        }
        assert!(w.expired(secs(now + 1001)));
        let err = w.stalled(
            secs(now + 1001),
            42,
            Some(&Destination::File("/logs/s.renderer-42.log".into())),
        );
        assert_eq!(err.code, ErrorCode::Timeout);
        assert!(
            err.message.starts_with("GPU render stalled on frame 264:"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("last frame written: 263 (9 of 10)"),
            "{}",
            err.message
        );
        assert!(err.message.contains("/logs/s.renderer-42.log"));
        let details = err.details.unwrap();
        assert_eq!(details["frame"], 264);
        assert_eq!(details["worker_pid"], 42);
        assert_eq!(details["limit_secs"], 1000.0);
        assert_eq!(details["stderr"], "worker_log");
        // Its file could not be made: the message says where the lines went instead.
        let err = w.stalled(secs(now + 1001), 42, Some(&Destination::DaemonLog));
        assert!(
            err.message
                .ends_with("its stderr lines went to the daemon log, prefixed \"renderer 42:\""),
            "{}",
            err.message
        );
        let details = err.details.unwrap();
        assert_eq!(details["worker_log"], Value::Null);
        assert_eq!(details["stderr"], "daemon_log");
        // Cheap frames give the floor.
        let mut fast = Watch::new(secs(300), Some((1, 1)));
        fast.begin(secs(0));
        fast.progress(secs(2), &written(1, 1), false);
        assert!(!fast.expired(secs(2 + 300)));
        assert!(fast.expired(secs(2 + 301)));
    }

    #[test]
    fn work_after_the_last_frame_is_progress_without_setting_the_pace() {
        let mut w = Watch::new(secs(300), Some((1, 1)));
        w.begin(secs(0));
        w.progress(secs(10), &written(1, 9), false);
        w.progress(secs(20), &written(2, 10), false);
        // Frame stats far apart in total, each within the limit (300 s).
        let mut now = 20;
        for _ in 0..4 {
            now += 290;
            assert!(!w.expired(secs(now)));
            w.progress(secs(now), &event("stats", 2, 10), false);
        }
        assert_eq!(w.limit(), secs(300));
        // The encode reports nothing until it returns: a day of it is not timed.
        w.progress(secs(now), &event(ENCODE_STAGE, 2, 10), false);
        assert!(!w.expired(secs(now + 86_400)));
        now += 86_400;
        w.progress(secs(now), &event("encoded", 2, 10), false);
        assert!(!w.expired(secs(now + 300)));
        // Stuck after the encode: past the last frame, so no frame number.
        let err = w.stalled(secs(now + 301), 1, None);
        assert!(w.expired(secs(now + 301)));
        assert!(
            err.message
                .starts_with("GPU render stalled after its last frame:"),
            "{}",
            err.message
        );
    }

    #[test]
    #[cfg(feature = "farm")]
    fn remote_commits_pause_only_the_wait_not_local_rendering() {
        let mut w = Watch::new(secs(300), Some((1, 1)));
        w.begin(secs(0));
        w.progress(secs(5), &written(1, 1), false);
        w.progress(secs(25), &event(crate::farm::WAIT_STAGE, 1, 1), false);
        assert!(!w.expired(secs(86_425)));
        w.progress(secs(86_425), &event(crate::farm::RESUME_STAGE, 1, 1), false);
        assert!(!w.expired(secs(86_705)));
        assert!(w.expired(secs(86_706)));
        w.progress(secs(86_445), &written(2, 2), false);
        assert_eq!(w.limit(), secs(400));
    }

    fn budgets(
        setup_ms: u64,
        first_frame_ms: u64,
        encode_ms: u64,
        active_ms: u64,
        queue_ms: u64,
    ) -> ba_protocol::RenderBudgets {
        ba_protocol::RenderBudgets {
            setup_ms,
            first_frame_ms,
            encode_ms,
            active_ms,
            queue_ms,
        }
    }

    #[test]
    fn disabled_budgets_never_breach() {
        let mut w = Watch::with_budgets(secs(300), Some((1, 1)), budgets(0, 0, 0, 0, 0));
        w.begin(secs(0));
        // Even a day of silence breaches nothing when every budget is disabled;
        // the stall watchdog alone still applies after the first frame.
        assert!(w.budget_breach(secs(86_400)).is_none());
        w.progress(secs(10), &event("setup", 0, 0), false);
        w.progress(secs(20), &written(1, 1), false);
        assert!(w.budget_breach(secs(86_400)).is_none());
        assert!(w.expired(secs(20 + 301)), "stall watchdog unchanged");
    }

    #[test]
    fn setup_budget_needs_the_explicit_setup_transition() {
        let mut w = Watch::with_budgets(secs(300), Some((1, 1)), budgets(1000, 0, 0, 0, 0));
        w.begin(secs(0));
        assert!(w.budget_breach(secs(1)).is_none());
        let breach = w.budget_breach(secs(1) + Duration::from_millis(1)).unwrap();
        assert_eq!(breach.key, "render_setup_timeout_ms");
        assert_eq!(breach.phase, "setup");
        // Heartbeats/progress that are not the setup transition do not stop it.
        w.progress(secs(2), &event("running", 0, 0), false);
        assert!(w.budget_breach(secs(2)).is_some());
        w.progress(secs(3), &event("setup", 0, 0), false);
        assert!(w.budget_breach(secs(86_400)).is_none(), "setup completed");
        let status = w.budget_status(secs(86_400));
        assert_eq!(status["phase"], "render");
    }

    #[test]
    fn first_frame_budget_stops_at_first_frame_and_empty_plan_completes_it() {
        // By frame: setup ends at 1 s, budget 10 s, first frame at 5 s: fine.
        let mut w = Watch::with_budgets(secs(300), Some((1, 1)), budgets(0, 10_000, 0, 0, 0));
        w.begin(secs(0));
        w.progress(secs(1), &event("setup", 0, 0), false);
        assert!(w.budget_breach(secs(11)).is_none());
        w.progress(secs(5), &written(1, 1), false);
        assert!(
            w.budget_breach(secs(86_400)).is_none(),
            "first frame stopped the timer"
        );

        // No frame ever: breach past 10 s from setup-complete.
        let mut stuck = Watch::with_budgets(secs(300), Some((1, 1)), budgets(0, 10_000, 0, 0, 0));
        stuck.begin(secs(0));
        stuck.progress(secs(1), &event("setup", 0, 0), false);
        let breach = stuck.budget_breach(secs(12)).unwrap();
        assert_eq!(breach.key, "render_first_frame_timeout_ms");
        assert_eq!(breach.phase, "render");

        // Fully cached: an empty authoritative plan completes the timer.
        let mut cached = Watch::with_budgets(secs(300), Some((1, 1)), budgets(0, 10_000, 0, 0, 0));
        cached.begin(secs(0));
        cached.plan(vec![]);
        cached.progress(secs(1), &event("setup", 0, 0), false);
        assert!(
            cached.budget_breach(secs(86_400)).is_none(),
            "empty plan completed first-frame"
        );
    }

    #[test]
    fn encode_and_active_budgets_measure_their_phases() {
        let mut w = Watch::with_budgets(secs(300), Some((1, 1)), budgets(0, 0, 5000, 20_000, 0));
        w.begin(secs(0));
        w.progress(secs(1), &event("setup", 0, 0), false);
        w.progress(secs(2), &written(1, 10), false);
        w.progress(secs(3), &event(ENCODE_STAGE, 1, 10), false);
        assert!(
            w.budget_breach(secs(8)).is_none(),
            "exactly at the encode limit"
        );
        let breach = w.budget_breach(secs(9)).unwrap();
        assert_eq!(breach.key, "render_encode_timeout_ms");
        assert_eq!(breach.phase, "encode");
        w.progress(secs(9), &event(ENCODED_STAGE, 1, 10), false);
        assert!(
            w.budget_breach(secs(19)).is_none(),
            "encode done, active still inside 20 s"
        );
        let breach = w.budget_breach(secs(21)).unwrap();
        assert_eq!(breach.key, "render_active_timeout_ms");
    }

    #[test]
    fn queue_waits_pause_work_budgets_and_accumulate_into_queue_budget() {
        let mut w =
            Watch::with_budgets(secs(300), Some((1, 1)), budgets(10_000, 0, 0, 15_000, 5000));
        w.begin(secs(0));
        w.progress(secs(1), &event("setup", 0, 0), false);
        // 8 s queued for admission: setup/first/active pause, queue accumulates.
        w.progress(secs(2), &event("gpu_wait", 0, 0), true);
        assert!(w.budget_breach(secs(6)).is_none());
        let breach = w.budget_breach(secs(8)).unwrap();
        assert_eq!(breach.key, "render_queue_timeout_ms");
        assert_eq!(breach.phase, "queued");
        w.progress(secs(10), &written(1, 1), false);
        // Active time excludes the 8 s queue: 2 s in, well inside 15 s.
        assert!(w.budget_breach(secs(12)).is_none());
        let status = w.budget_status(secs(12));
        assert_eq!(status["phase"], "render");
        assert_eq!(status["queued_ms"], 8000.0);
        assert_eq!(status["active_ms"], 4000.0);
        assert_eq!(status["render_budgets"]["render_queue_timeout_ms"], 5000);
    }

    #[test]
    fn budget_timeout_preserves_stall_keys() {
        let mut w = Watch::with_budgets(secs(300), Some((1, 1)), budgets(1000, 0, 0, 0, 0));
        w.begin(secs(0));
        let breach = w.budget_breach(secs(2)).unwrap();
        let err = w.budget_timeout(secs(2), breach, 99, Some(&Destination::DaemonLog));
        assert_eq!(err.code, ErrorCode::Timeout);
        let details = err.details.unwrap();
        assert_eq!(details["reason"], "render_setup_timeout_ms");
        assert_eq!(details["phase"], "setup");
        assert_eq!(details["stalled"], false);
        assert_eq!(details["worker_pid"], 99);
        assert_eq!(details["frames_done"], 0);
        assert_eq!(details["stderr"], "daemon_log");
    }

    #[test]
    fn admission_waits_never_count_and_zero_disables() {
        let mut w = Watch::new(secs(300), Some((1, 2)));
        w.begin(secs(0));
        w.progress(secs(10), &written(1, 1), false);
        w.progress(secs(20), &event("gpu_wait", 1, 1), true);
        assert!(!w.expired(secs(20 + 86_400)));
        w.progress(secs(90_000), &event("running", 1, 1), false);
        assert!(!w.expired(secs(90_000 + 300)));
        assert!(w.expired(secs(90_000 + 301)));
        assert_eq!(w.frame(), Some(3));
        let mut off = Watch::new(Duration::ZERO, None);
        off.begin(secs(0));
        off.progress(secs(1), &written(1, 1), false);
        assert!(!off.expired(secs(u32::MAX as u64)));
    }
}
