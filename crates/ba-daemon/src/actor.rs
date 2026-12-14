//! Main-thread actor: the only thread allowed to touch Blender (RS-15).
//!
//! Blender may be initialised and used from exactly one OS thread, so the daemon
//! initialises it on its main thread and this loop is the only caller of command
//! handlers. Client threads deliver `ActorMsg::Dispatch` and wait for a reply.
//!
//! Jobs: the actor drains the queue, running each queued job (in submission
//! order) to completion with a `JobScope` installed. The scope fans progress events
//! out to `job.wait` subscribers and lets cancel requests interrupt a render.
//! Before each synchronous (scene-plane) request the queue is drained, so the
//! request runs after every job queued before it, even when that job's `Wake` is
//! still behind it in the channel. Control-plane commands never get here; the
//! connection threads answer them (see `server.rs`).
//!
//! Idle: `idle_shutdown_secs` after the last work (a command on this thread or a
//! job), with no request in flight and no job queued or running, the loop returns,
//! the engine is dropped (`ba_shutdown`) and VRAM is released; the socket file is
//! removed by `serve_session_with`. Liveness and monitoring calls answered on the
//! control plane (`session.ping`, `config.get`, `job.*`) are not
//! work and an open but silent connection is not either, so neither `ba daemon
//! status`/`ba daemon list` polling nor a connected-but-unused client keeps a
//! session (and its VRAM) alive.

use crate::ServerOptions;
use crate::jobs::{JobKind, JobOutcome, JobQueue, JobRecord};
use crate::server::{ActorMsg, Shared};
use ba_commands::handlers::{self, jobs as cmd_jobs};
use ba_commands::{Admitted, CommandContext, HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode, Request, Response};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

struct Actor {
    engine: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    config: BaConfig,
    /// The live config generation `config` reflects (handlers::config::live_config).
    config_generation: u64,
    queue: Arc<JobQueue>,
    opts: ServerOptions,
    /// When a refused project-mode idle park may be retried (30 s backoff), and the
    /// work sequence at the refusal: a meaningful state change retries sooner.
    park_retry_at: Option<Instant>,
    park_retry_seq: u64,
}

enum JournalStart {
    Plain,
    Pending(ba_supervisor::operations::PendingOp),
    Replay(Result<Value, CommandError>),
}

static LOG_QUIET: AtomicBool = AtomicBool::new(false);

pub(crate) fn log(label: &str) {
    if !LOG_QUIET.load(Ordering::Relaxed) {
        eprintln!("[ba-daemon] {}", label);
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

impl Actor {
    /// Take up a changed config file: every running daemon uses the file as it is now, under
    /// the keys this session set without persist.
    fn refresh_config(&mut self, shared: &Shared) {
        let Some((generation, next)) = handlers::config::live_config() else {
            return;
        };
        if generation == self.config_generation {
            return;
        }
        self.config_generation = generation;
        #[cfg(feature = "farm")]
        if next.farm != self.config.farm {
            if next.farm {
                crate::farm::install(&self.opts.runtime_root, &self.opts.session_id);
            } else {
                ba_commands::render_plan::install(None);
            }
        }
        if next.cycles_device != self.config.cycles_device
            && self.engine.gpu_enabled()
            && let Err(error) =
                handlers::render::activate_cycles_device(&self.engine, &next.cycles_device)
        {
            log(&format!(
                "config: Cycles device '{}' rejected ({}); keeping '{}'",
                next.cycles_device, error.message, self.config.cycles_device
            ));
        }
        LOG_QUIET.store(next.log_level == "error", Ordering::Relaxed);
        log(&format!(
            "config: {} changed; applied",
            handlers::config::config_path().display()
        ));
        self.config = next;
        shared.publish_config(&self.config);
    }

    fn idle_limit(&self) -> Duration {
        match self.opts.idle_shutdown {
            Some(limit) => limit,
            None => Duration::from_secs(self.config.idle_shutdown_secs),
        }
    }

    /// Idle: no request in flight on any connection (a `script.run` counts from its arrival to
    /// its reply, every render and wait inside it included), no job queued or running, and no
    /// thread at work.
    fn is_idle(&self, shared: &Shared) -> bool {
        shared.in_flight.load(Ordering::SeqCst) == 0
            && self.queue.pending() == 0
            && self.queue.running() == 0
            && !handlers::session::working()
    }

    fn should_idle_shutdown(&self, shared: &Shared) -> bool {
        let limit = self.idle_limit();
        !limit.is_zero() && self.is_idle(shared) && shared.idle_for() >= limit
    }

    /// A session started eagerly for a caller that has not used it (`BAKU_UNCLAIMED`) is not
    /// kept: the lease promises to start work at once, not to warm a worker nobody asked for.
    /// Any real operation claims it (`Shared::claim`), so an unclaimed session that expires here
    /// never had one; no job is ever expired, since a queued or running job keeps the daemon
    /// through [`Self::is_idle`]. A caller that leaves does not end a session either (EOF only
    /// closes its connection): that ownership decision is the client's.
    fn unclaimed_exit(&self, shared: &Shared) -> Option<&'static str> {
        if Instant::now() < shared.unclaimed()?
            || !self.is_idle(shared)
            || shared.idle_for() < shared.lease?
        {
            return None;
        }
        Some("unclaimed: its start lease ended before its first operation")
    }

    /// Under protected-capacity pressure (a refused project checkpoint left this
    /// session recovery-required), new resource-consuming work is refused with
    /// `SESSION_CAPACITY` before any effect; information, save, recovery inspection
    /// and explicit replacement/shutdown stay callable.
    fn recovery_gate(&self, cmd: &str) -> Result<(), CommandError> {
        if !self.state.recovery_required {
            return Ok(());
        }
        let allowed = matches!(
            cmd,
            "session.info"
                | "session.save"
                | "session.open"
                | "session.reset"
                | "session.operation"
                | "config.get"
                | "config.set"
        );
        if allowed {
            return Ok(());
        }
        Err(CommandError::new(
            ErrorCode::SessionCapacity,
            format!(
                "session '{}' is recovery-required ({}); '{cmd}' refused before effects",
                self.state.session_id,
                self.state.recovery_reason.as_deref().unwrap_or("checkpoint refused")
            ),
        )
        .with_hint(
            "Inspect with session.info, save with session.save, or discard/shut down explicitly; new resource-consuming work waits for recovery.",
        )
        .with_details(json!({
            "reason": "recovery_required",
            "recovery_reason": self.state.recovery_reason,
        })))
    }

    fn check_revision_guard(&self, expected: &str) -> Result<(), CommandError> {
        self.state.check_expected_revision(expected).map_err(|why| {
            let validation = why.starts_with("VALIDATION_ERROR");
            let error = if validation {
                CommandError::new(ErrorCode::ValidationError, why)
            } else {
                CommandError::new(
                    ErrorCode::InvalidState,
                    format!("Guarded mutation refused before effects: {why}"),
                )
                .with_details(json!({
                    "reason": "revision_conflict",
                    "expected_revision": expected,
                    "actual_revision": self.state.public_revision(),
                }))
            };
            error
        })
    }

    /// Resolve the operation journal for one top-level execution, on the actor thread
    /// immediately before effects: a matching retained terminal record replays, a
    /// fresh key persists its intent, an expected-revision guard is checked against
    /// the live revision (admission-time checks alone are not enough for queued work).
    fn journal_start(
        &mut self,
        admitted: &Admitted,
        job_id: Option<&str>,
    ) -> Result<JournalStart, CommandError> {
        let Some(operation) = admitted.operation() else {
            return Ok(JournalStart::Plain);
        };
        let expected = operation.expected_revision.as_deref();
        let Some(id) = operation.id.clone() else {
            if let Some(expected) = expected {
                self.check_revision_guard(expected)?;
            }
            return Ok(JournalStart::Plain);
        };
        let incarnation = ba_supervisor::operations::incarnation_of(
            &self.opts.runtime_root,
            &self.opts.session_id,
        )
        .map_err(|e| CommandError::new(ErrorCode::InvalidState, e))?;
        let limits = ba_supervisor::operations::Limits::from_config(&self.config);
        match ba_supervisor::operations::begin(
            &self.opts.runtime_root,
            &self.opts.session_id,
            &incarnation,
            &id,
            admitted.cmd(),
            admitted.params(),
            expected,
            limits,
        ) {
            Err(error) => Err(match error.reason() {
                "session_capacity" => {
                    CommandError::new(ErrorCode::SessionCapacity, error.to_string()).with_details(
                        json!({
                            "reason": "session_capacity",
                            "operation_id": id,
                        }),
                    )
                }
                "operation_key_mismatch" | "operation_expired" | "operation_outcome_unknown" => {
                    crate::server::journal_refusal(error.reason(), &id, error.record())
                }
                _ => CommandError::new(ErrorCode::InvalidState, error.to_string()),
            }),
            Ok(ba_supervisor::operations::Begin::Replay(record)) => Ok(JournalStart::Replay(
                crate::server::journal_replay_outcome(&record),
            )),
            Ok(ba_supervisor::operations::Begin::Fresh(mut pending)) => {
                if let Some(expected) = expected
                    && let Err(conflict) = self.check_revision_guard(expected)
                {
                    // Refused without running: release the key for a genuine retry.
                    let _ = pending.discard();
                    return Err(conflict);
                }
                let generation_before = self.state.scene_generation.clone();
                pending
                    .mark_running(job_id, Some(&generation_before))
                    .map_err(|e| {
                        CommandError::new(ErrorCode::InvalidState, e.to_string()).with_details(
                            json!({
                                "reason": "operation_outcome_unknown",
                                "operation_id": id,
                            }),
                        )
                    })?;
                Ok(JournalStart::Pending(pending))
            }
        }
    }

    /// Persist the terminal outcome before the reply/finish is delivered, so a lost
    /// reply resolves through lookup or replay. A persistence failure replaces the
    /// outcome with an unknown-outcome refusal rather than a reply that cannot replay.
    fn journal_finish(
        &self,
        pending: ba_supervisor::operations::PendingOp,
        result: &Result<Value, CommandError>,
    ) -> Result<(), CommandError> {
        let id = pending.record.id.clone();
        let stored = match result {
            Ok(value) => json!({"ok": true, "result": value}),
            Err(error) => json!({"ok": false, "error": error.to_body()}),
        };
        let rolled_back = result.as_ref().is_err_and(|error| {
            error
                .details
                .as_ref()
                .and_then(|details| details.get("rolled_back"))
                .and_then(Value::as_bool)
                == Some(true)
        });
        // The resulting state is proven recovered only when it is the live scene
        // (success) or a verified complete rollback put the prior scene back.
        let recovered = result.is_ok() || rolled_back;
        let generation_after = self.state.scene_generation.clone();
        let finished = if result.is_ok() {
            pending.complete(stored, Some(&generation_after), recovered)
        } else {
            pending.fail(stored, Some(&generation_after), recovered)
        };
        finished.map_err(|_| crate::server::journal_refusal("operation_outcome_unknown", &id, None))
    }

    /// A refused project-mode idle checkpoint: reopen admission, keep the dirty
    /// author and its owned scratch live, retire the renderer, and retry parking
    /// only after a meaningful change or a 30-second backoff (never every tick).
    fn park_refused_recovery(&mut self, shared: &Shared, reason: &str) {
        shared.abort_park();
        self.park_retry_at = Some(Instant::now() + Duration::from_secs(30));
        self.park_retry_seq = shared.work_sequence();
        let renderer = if ba_commands::render_executor::retire() {
            "renderer retired (exit observed)"
        } else {
            "renderer retirement requested but cleanup is incomplete (its handle and leases are retained)"
        };
        self.state.note_recovery_required(format!(
            "idle checkpoint refused: {reason}; the live author and its owned scratch are \
             retained and the {renderer}. No exact recovery copy exists \
             yet: save, inspect, or discard explicitly."
        ));
        log(&format!(
            "parking refused ({reason}); recovery required: author kept live, retry after backoff or state change"
        ));
    }

    /// `admitted` was validated as the request arrived (`server::admit`); nothing here checks it
    /// again.
    fn dispatch(&mut self, req: &Request, admitted: &Admitted) -> Response {
        let started = Instant::now();
        let prev_ext = std::mem::replace(
            &mut self.state.extensions_project,
            req.extensions
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from),
        );
        if let Err(error) = self.recovery_gate(admitted.cmd()) {
            self.state.extensions_project = prev_ext;
            return Response::err(
                req.id.clone(),
                error.to_body(),
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        let journal = match self.journal_start(admitted, None) {
            Ok(JournalStart::Plain) => None,
            Ok(JournalStart::Pending(pending)) => Some(pending),
            Ok(JournalStart::Replay(outcome)) => {
                self.state.extensions_project = prev_ext;
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                return match outcome {
                    Ok(value) => Response::ok(req.id.clone(), value, elapsed),
                    Err(error) => Response::err(req.id.clone(), error.to_body(), elapsed),
                };
            }
            Err(error) => {
                self.state.extensions_project = prev_ext;
                return Response::err(
                    req.id.clone(),
                    error.to_body(),
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
        };
        let result = if handlers::config::is_control(admitted.cmd()) {
            // Config commands may consult scene state: evaluate what is pending first.
            if let Err(error) = ba_commands::eval::flush(&self.engine, &mut self.state) {
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                return Response::err(req.id.clone(), error.to_body(), elapsed);
            }
            let names = self.handlers.names();
            let gpu = handlers::gpu::settings(&self.config, self.engine.gpu_enabled());
            let mut ctx = CommandContext {
                engine: &self.engine,
                state: &mut self.state,
                config: &mut self.config,
                registry: &self.specs,
                registered_commands: &names,
            };
            handlers::gpu::run_command(gpu, || {
                handlers::config::control(admitted, &mut ctx).unwrap_or_else(|| {
                    Err(CommandError::new(
                        ErrorCode::InternalError,
                        format!("No control handler for '{}'", req.cmd),
                    ))
                })
            })
        } else {
            self.handlers.run(
                admitted,
                &self.engine,
                &mut self.state,
                &mut self.config,
                &self.specs,
            )
        };
        if let Some(pending) = journal
            && let Err(error) = self.journal_finish(pending, &result)
        {
            self.state.extensions_project = prev_ext;
            return Response::err(
                req.id.clone(),
                error.to_body(),
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        if result.is_ok() && admitted.cmd() == "session.save" {
            // A successful save resets the failed-park backoff with the recovery flag.
            self.park_retry_at = None;
        }
        self.state.extensions_project = prev_ext;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok(value) => Response::ok(req.id.clone(), value, elapsed),
            Err(error) => Response::err(req.id.clone(), error.to_body(), elapsed),
        }
    }

    fn execute_kind(&mut self, job: &JobRecord) -> Result<Value, CommandError> {
        let prev_ext = self.state.extensions_project.clone();
        if let Some(ref ext_dir) = job.extensions {
            self.state.extensions_project = Some(ext_dir.clone());
        }
        let outcome = match &job.kind {
            JobKind::Command(admitted) => {
                if let Err(error) = self.recovery_gate(admitted.cmd()) {
                    Err(error)
                } else {
                    // The revision guard and journal resolve here, at execution: a
                    // queued mutation whose expected revision went stale while it
                    // waited is refused before effects, and a duplicate keyed job
                    // replays its recorded outcome instead of running again.
                    match self.journal_start(admitted, Some(&job.id)) {
                        Err(error) => Err(error),
                        Ok(JournalStart::Replay(outcome)) => outcome,
                        Ok(JournalStart::Plain) => self.handlers.run(
                            admitted,
                            &self.engine,
                            &mut self.state,
                            &mut self.config,
                            &self.specs,
                        ),
                        Ok(JournalStart::Pending(pending)) => {
                            let result = self.handlers.run(
                                admitted,
                                &self.engine,
                                &mut self.state,
                                &mut self.config,
                                &self.specs,
                            );
                            match self.journal_finish(pending, &result) {
                                Ok(()) => result,
                                Err(error) => Err(error),
                            }
                        }
                    }
                }
            }
            JobKind::SelfTest { steps, step_ms } => self.selftest(*steps, *step_ms),
        };
        if outcome.is_ok()
            && matches!(&job.kind, JobKind::Command(admitted) if admitted.cmd() == "session.save")
        {
            self.park_retry_at = None;
        }
        self.state.extensions_project = prev_ext;
        outcome
    }

    /// GPU-free job used by diagnostics/tests to exercise progress and cancel.
    fn selftest(&mut self, steps: i32, step_ms: u64) -> Result<Value, CommandError> {
        let total = steps.max(1);
        let step_sleep = Duration::from_millis(step_ms.min(2000));
        let started = Instant::now();
        for step in 1..=total {
            if cmd_jobs::is_cancelled() {
                return Err(CommandError::new(
                    ErrorCode::JobCancelled,
                    "daemon.selftest cancelled",
                ));
            }
            std::thread::sleep(step_sleep);
            if let Some(scope) = cmd_jobs::current_scope() {
                scope.record_progress(step, total, step as f32 / total as f32, "step");
            }
        }
        Ok(json!({
            "steps": total,
            "step_ms": step_ms,
            "elapsed_ms": round3(started.elapsed().as_secs_f64() * 1000.0),
            "gpu": false,
        }))
    }

    fn run_job(&mut self, job: JobRecord) {
        let job_id = job.id.clone();
        let cancel = self
            .queue
            .cancel_flag(&job_id)
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let queue = Arc::clone(&self.queue);
        // Effective render budgets for a render job, resolved at execution from
        // the admitted overrides over the live config (recorded for job status).
        let effective_budget = match &job.kind {
            JobKind::Command(admitted)
                if matches!(
                    admitted.cmd(),
                    "render.frame" | "render.sequence" | "render.contact_sheet"
                ) =>
            {
                let budget = admitted
                    .render_budget()
                    .map(|overrides| overrides.resolve(&self.config))
                    .unwrap_or_else(|| ba_protocol::RenderBudgets::from_config(&self.config));
                self.queue.set_render_budget(&job_id, Some(budget));
                Some(budget)
            }
            _ => None,
        };
        // Queue budget: measured from acceptance (the record's creation), so
        // scheduler/residency/slot/farm waiting behind earlier work counts. A
        // job already past it at execution never runs.
        if let Some(budget) = effective_budget
            && budget.queue_ms > 0
        {
            let queued_ms = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64())
                - job.created_at)
                * 1000.0;
            if queued_ms > budget.queue_ms as f64 {
                let error = CommandError::new(
                    ErrorCode::Timeout,
                    format!(
                        "render job exceeded its render_queue_timeout_ms budget while queued ({} ms > {} ms limit); it never ran",
                        queued_ms as u64, budget.queue_ms
                    ),
                )
                .with_details(json!({
                    "stalled": false,
                    "reason": "render_queue_timeout_ms",
                    "phase": "queued",
                    "elapsed_ms": queued_ms,
                    "limit_ms": budget.queue_ms,
                    "frames_done": 0,
                    "total_frames": job.total_frames,
                    "cleanup_state": "complete",
                }));
                log(&format!(
                    "job {} refused at execution: {}",
                    job_id, error.message
                ));
                self.queue
                    .finish(&job_id, JobOutcome::Failed(error.to_body()));
                return;
            }
        }
        let budget_queue = Arc::clone(&self.queue);
        let budget_job = job_id.clone();
        let scope = Arc::new(
            cmd_jobs::JobScope::new(job_id.clone(), Arc::clone(&cancel), move |event| {
                queue.progress_event(event)
            })
            .with_budget_sink(move |status| budget_queue.budget_status(&budget_job, status))
            .with_total_frames(job.total_frames),
        );
        log(&format!("job {} started: {}", job_id, job.cmd));
        let started = Instant::now();
        handlers::session::work_started();
        let outcome = cmd_jobs::with_job_scope(Arc::clone(&scope), || self.execute_kind(&job));
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        let cancelled = cancel.load(Ordering::Relaxed) || self.queue.is_cancel_requested(&job_id);
        // A cancel that loses the race against a command that already finished is
        // reported honestly: the work succeeded, and cancel_requested stays true
        // on the record. Cancelled renders/scripts return an error instead.
        let outcome = match outcome {
            Ok(value) => JobOutcome::Succeeded(value),
            Err(error) => {
                if cancelled || error.code == ErrorCode::JobCancelled {
                    JobOutcome::Cancelled(error.message)
                } else {
                    JobOutcome::Failed(error.to_body())
                }
            }
        };
        let label = match &outcome {
            JobOutcome::Succeeded(_) => "succeeded",
            JobOutcome::Failed(_) => "failed",
            JobOutcome::Cancelled(_) => "cancelled",
        };
        self.queue.finish(&job_id, outcome);
        // The job is work until here: a client asking meanwhile saw 0, and the idle
        // window restarts when it finished (see `handlers::session::work_started`).
        handlers::session::work_finished();
        log(&format!("job {} {} in {:.1} ms", job_id, label, elapsed));
    }
}

/// The answer to a request the actor will not run because the daemon is stopping.
fn refused(req: &Request) -> Response {
    Response::err(
        req.id.clone(),
        crate::server::stopping_error().to_body(),
        0.0,
    )
    .with_build(crate::server::build())
}

fn stopping(actor: &Actor, shared: &Shared) -> bool {
    actor.state.shutdown_requested
        || shared.stop_requested.load(Ordering::SeqCst)
        || shared.shutdown.load(Ordering::SeqCst)
}

/// Run queued jobs back to back until the queue is empty or shutdown is requested.
fn drain_jobs(actor: &mut Actor, shared: &Shared) {
    while !stopping(actor, shared) {
        let Some(job) = actor.queue.take_next() else {
            break;
        };
        actor.refresh_config(shared);
        actor.run_job(job);
        shared.publish_config(&actor.config);
        shared.publish_scene_generation(&actor.state.scene_generation);
    }
}

fn handle_msg(actor: &mut Actor, shared: &Shared, msg: ActorMsg) {
    match msg {
        // A wake is only a nudge to look at the queue: it changes nothing, so it is not activity.
        ActorMsg::Wake => {}
        msg @ ActorMsg::Dispatch { .. } => {
            // A real message ends the session's idle advertisement before any of its work runs,
            // whether it arrived first or was drained after a Wake. A dispatch can queue and run
            // jobs for minutes, and nothing may still tell a supervisor (and a waiting peer
            // choosing a parking victim) that this session is idle.
            handlers::session::work_started();
            handle_dispatch(actor, shared, msg);
            handlers::session::work_finished();
        }
    }
}

fn handle_dispatch(actor: &mut Actor, shared: &Shared, msg: ActorMsg) {
    let ActorMsg::Dispatch {
        req,
        admitted,
        reply,
        gone,
        scene_replace,
    } = msg
    else {
        return;
    };
    actor.refresh_config(shared);
    // It has started: a job submitted from here is queued after it (server::submit_job
    // refuses jobs while it waits in the channel).
    if scene_replace {
        shared.end_scene_replace();
    }
    // Jobs queued before this request was accepted run first (documented order),
    // even when their Wake is still behind other messages in the channel. A
    // scene-replacing open/reset is the exception: it was admitted while no job was
    // queued, so every job queued since belongs after it, never before it.
    if !scene_replace {
        drain_jobs(actor, shared);
    }
    // A stopping daemon runs nothing more; the client starts a fresh one for it.
    if stopping(actor, shared) {
        let _ = reply.send(refused(&req));
        return;
    }
    *shared.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::server::Running {
        gone: Arc::clone(&gone),
        command: req.cmd.clone(),
        since: Instant::now(),
    });
    let resp = if gone.load(Ordering::SeqCst) {
        let error = CommandError::new(
            ErrorCode::JobCancelled,
            "Cancelled before it ran: the client disconnected",
        );
        Response::err(req.id.clone(), error.to_body(), 0.0)
    } else {
        cmd_jobs::with_request_cancel(gone, || actor.dispatch(&req, &admitted))
    };
    *shared.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    shared.publish_config(&actor.config);
    shared.publish_scene_generation(&actor.state.scene_generation);
    let _ = reply.send(resp);
}

/// The session's config, read once at start (with the --log-level override), and Cycles'
/// compute device resolved from it, so scene.cycles.device decides every Cycles render from the
/// first call. It takes no GPU slot. Runs before the socket is bound: every answer, the control
/// plane's session.ping included, then reports the resolved device.
pub(crate) fn start(
    engine: &BlenderEngine,
    opts: &ServerOptions,
) -> (BaConfig, handlers::config::ConfigStatus) {
    // --log-level is this session's own setting, kept over config file changes.
    let mut overrides = std::collections::BTreeMap::new();
    if let Some(level) = &opts.log_level
        && let Ok(value) = serde_json::to_value(level)
    {
        overrides.insert("log_level".to_string(), value);
    }
    let (config, status) = handlers::config::live_start(overrides);
    #[cfg(feature = "farm")]
    if config.farm {
        crate::farm::install(&opts.runtime_root, &opts.session_id);
    }
    LOG_QUIET.store(config.log_level == "error", Ordering::Relaxed);
    for line in handlers::config::status_warnings(&status) {
        log(&line);
    }
    handlers::render::init_cycles_device(engine, &config);
    (config, status)
}

/// Run the actor loop until shutdown, idle timeout or channel close.
pub(crate) fn run(
    engine: BlenderEngine,
    opts: ServerOptions,
    (config, status): (BaConfig, handlers::config::ConfigStatus),
    state: SessionState,
    shared: Arc<Shared>,
    rx: Receiver<ActorMsg>,
    park_on_idle: bool,
) -> Result<Option<ba_supervisor::FileLock>, String> {
    cmd_jobs::set_engine_ready(true);

    let mut actor = Actor {
        engine,
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state,
        config,
        config_generation: 0,
        queue: Arc::clone(&shared.queue),
        opts: opts.clone(),
        park_retry_at: None,
        park_retry_seq: 0,
    };
    log(&format!(
        "session '{}' ready (gpu={}, idle_shutdown={:?}, config={})",
        opts.session_id,
        opts.gpu,
        actor.idle_limit(),
        status.path.display()
    ));
    shared.publish_config(&actor.config);
    shared.publish_scene_generation(&actor.state.scene_generation);

    let mut handoff = None;
    let reason: &str = loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(msg) => handle_msg(&mut actor, &shared, msg),
            Err(RecvTimeoutError::Timeout) => actor.refresh_config(&shared),
            Err(RecvTimeoutError::Disconnected) => break "all clients closed",
        }
        while let Ok(msg) = rx.try_recv() {
            handle_msg(&mut actor, &shared, msg);
        }
        if actor.state.shutdown_requested || shared.stop_requested.load(Ordering::SeqCst) {
            break "session.shutdown";
        }
        if shared.shutdown.load(Ordering::SeqCst) {
            break "server shutdown";
        }

        drain_jobs(&mut actor, &shared);
        if actor.state.shutdown_requested || shared.stop_requested.load(Ordering::SeqCst) {
            break "session.shutdown";
        }
        ba_commands::render_executor::tick();
        if let Some(reason) = actor.unclaimed_exit(&shared) {
            break reason;
        }
        if actor.should_idle_shutdown(&shared) {
            // A refused project park backs off: retry only after a meaningful
            // state/config/storage change (work sequence moved) or 30 s, never
            // on every actor tick.
            if actor.state.recovery_required
                && actor
                    .park_retry_at
                    .is_some_and(|deadline| Instant::now() < deadline)
                && shared.work_sequence() == actor.park_retry_seq
            {
                continue;
            }
            if !(park_on_idle || opts.gpu) || shared.unclaimed().is_some() {
                if shared.begin_idle_exit() {
                    break "idle timeout";
                }
                continue;
            }
            let epoch = shared.work_sequence();
            let transition =
                match ba_supervisor::parking::transition(&opts.runtime_root, &opts.session_id) {
                    Ok(lock) => lock,
                    Err(e) => {
                        if actor.state.retention_mode == ba_protocol::RetentionMode::Project {
                            actor.park_refused_recovery(&shared, &e);
                            continue;
                        }
                        log(&format!("parking refused: {e}"));
                        if shared.begin_idle_exit() {
                            break "idle timeout";
                        }
                        continue;
                    }
                };
            if !shared.begin_park() {
                continue;
            }

            if shared.work_sequence() != epoch || stopping(&actor, &shared) {
                shared.abort_park();
                continue;
            }
            let result = ba_supervisor::parking::commit(
                &opts.runtime_root,
                &opts.session_id,
                &actor.config,
                actor.state.dirty || !actor.state.snapshots.is_empty(),
                |dir| {
                    let mut history = actor.queue.checkpoint()?;
                    ba_supervisor::parking::stage_previews(
                        &mut history,
                        &actor.state.scratch_dir,
                        dir,
                    )?;
                    // Returned scratch paths would expire on exit; leave their
                    // owner resident until a durable equivalent exists.
                    for entry in
                        std::fs::read_dir(&actor.state.scratch_dir).map_err(|e| e.to_string())?
                    {
                        let entry = entry.map_err(|e| e.to_string())?;
                        if entry.path().is_file()
                            && !entry.file_name().to_string_lossy().starts_with('.')
                            && !ba_supervisor::parking::preview_cache(&entry.file_name())
                            && !actor
                                .state
                                .snapshots
                                .values()
                                .any(|s| s.path == entry.path())
                        {
                            return Err("live session scratch output cannot be relocated".into());
                        }
                    }
                    let mut meta =
                        ba_commands::checkpoint::save(dir, &actor.engine, &mut actor.state)?;
                    meta["gpu_capable"] = json!(opts.gpu);
                    meta["overrides"] = json!(handlers::config::session_overrides());
                    meta["job_history"] = history;
                    let file =
                        std::fs::File::create(dir.join("state.json")).map_err(|e| e.to_string())?;
                    serde_json::to_writer(file, &meta).map_err(|e| e.to_string())?;
                    Ok(
                        json!({"file":meta["file"],"dirty":meta["dirty"],"gpu_capable":meta["gpu_capable"]}),
                    )
                },
            );
            match result {
                Ok(()) => {
                    // A shutdown acknowledged during checkpointing ends
                    // this document instead of leaving a parked copy.
                    if shared.stop_requested.load(Ordering::SeqCst) {
                        ba_supervisor::parking::close(&opts.runtime_root, &opts.session_id)?;
                    }
                    handoff = Some(transition);
                    break "parked on idle timeout";
                }
                Err(reason) => {
                    if actor.state.retention_mode == ba_protocol::RetentionMode::Project {
                        // Project mode: the live author is the only copy of the
                        // work. Keep it (and its owned scratch) serving, retire
                        // the renderer, and report recovery-required instead of
                        // exiting and losing the scene. Admission was reopened by
                        // abort_park inside park_refused_recovery.
                        actor.park_refused_recovery(&shared, &reason);
                        continue;
                    }
                    log(&format!("parking refused: {reason}"));
                    shared.stop_requested.store(true, Ordering::SeqCst);
                    break "idle timeout";
                }
            }
        }
    };
    // Whatever comes in from here on is refused unrun, and so is every request still queued.
    shared.stop_requested.store(true, Ordering::SeqCst);
    while let Ok(msg) = rx.try_recv() {
        if let ActorMsg::Dispatch { req, reply, .. } = msg {
            let _ = reply.send(refused(&req));
        }
    }
    while let Some(job) = actor.queue.take_next() {
        actor.queue.finish(
            &job.id,
            JobOutcome::Cancelled("Daemon shut down before the job could run".to_string()),
        );
    }
    // Stop honouring cross-thread cancel before the engine is dropped below.
    cmd_jobs::set_engine_ready(false);
    log(&format!(
        "shutting down ({}) - dropping Blender to release VRAM",
        reason
    ));
    Ok(handoff)
}
