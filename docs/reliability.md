# Reliability: recovery, guarded mutations and renderer supervision

Contracts for the failure boundaries agents actually hit: lost replies, stale
guards, refused checkpoints, capacity exhaustion and unreaped renderers.

## Protected project recovery

Host config `retention_mode` is `project` (default) or `scratch`, read only
from the host config file. The mode is captured when a logical session is
created and persisted in its checkpoint metadata and manifest; later
host-default changes apply to new sessions only and never downgrade an
existing protected checkpoint. Downgrade limitation: an older binary that
predates the manifest field ignores it and applies its own TTL — do not share
one runtime between pre- and post-retention binaries for parked work.

- `project`: the last dirty/unsaved state and protected snapshots are exempt
  from TTL expiry and quota eviction. Clean, replaceable saved checkpoints
  stay eligible for both. `max_parked_bytes` is a committed-payload limit, not
  a peak physical-disk guarantee (staging writes are cleaned up on failure and
  the previous committed checkpoint is kept).
- `scratch`: the previous behaviour — every parked entry is TTL-eligible.
- Legacy manifests without a recorded mode follow the current host mode, so
  existing dirty work migrates to project protection under the default.
  Corrupt or unsupported manifests are quarantined, never collected.

When a project-mode idle checkpoint is refused (for example the committed
payload budget is consumed by protected entries, returning
`SESSION_CAPACITY`), the daemon does not exit and lose the scene: it reopens
admission, keeps the dirty author and its owned scratch, requests renderer
retirement (reporting whether the exit was observed), and retries parking
after a meaningful change or a 30-second backoff. `session.info` exposes
`recovery_state` (`normal`/`required`) and `recovery_reason` with the concrete
refusal — no exact recovery copy is claimed while required. While
recovery-required, new resource-consuming work is refused with
`SESSION_CAPACITY`; information, save, recovery inspection and explicit
open/reset/shutdown stay callable. A successful save clears the episode.

## Guarded live mutations

Scene-mutating commands (`script.run`, `session.open`, `session.reset`, scene
writes) accept a nested `params.operation` control with two optional fields
(at least one required, unknown fields rejected, extracted before queueing —
it never reaches a handler or Blender):

- `id`: a durable idempotency key (1–128 printable ASCII). A retry with the
  same key, command, canonical parameters and expected revision replays the
  recorded terminal response without executing again — including after a lost
  reply. The same key with different arguments is refused with
  `INVALID_STATE` / `details.reason = "operation_key_mismatch"`.
- `expected_revision`: the opaque `<generation>:<counter>` token from
  `session.info`'s `scene_revision`. It is checked on the actor thread
  immediately before effects (queued work included); a mismatch is refused
  before effects with `INVALID_STATE` / `revision_conflict`.

The public generation/counter is separate from producer-cache state and from
transport request ids. It advances once per top-level operation that changes
or may have left changes, never for a verified complete rollback (`details.rolled_back`),
a read, or a replay. A verified exact park/wake preserves it; explicit
document replacement mints a new generation; crash restoration without proven
continuity mints a new generation too. Historical receipts keep their recorded
generations, and `result_state_recovered` says whether the recorded resulting
scene state is proven recovered — a replay never implies it restored the scene,
and `OUTCOME_UNKNOWN` replies stay non-retryable everywhere.

The journal is per logical-session incarnation (closing and recreating the
session fences old records). Intent is persisted before effects and the
terminal outcome before the reply. Terminal results replay for 24 hours;
afterwards a tombstone keeps the key spent (`operation_expired`) instead of
letting it look fresh. A key whose execution cannot be proven reports
`operation_outcome_unknown` and is never re-executed. Host limits
`operation_max_records` (default 4096) and `operation_max_bytes` (default
64 MiB) bound intents, retained results and tombstones per logical session;
a new keyed mutation is refused with `SESSION_CAPACITY` before effects when
no capacity can be reserved, while reads, lookup and recovery stay available.

Resolve outcomes with `session.operation`:

- `scope: "mutation"` (default): the live-operation journal by operation id.
- `scope: "creation"`: creator receipts (`session.open`/`session.reset`
  request keys), read without `begin` and without changing fence or expiry
  state. Creator replies finish in the client/router, so a lost reply can
  remain `unknown` there — no actor-level guarantee is invented.

`session.operation` is read-only: it answers from durable records on the
daemon control plane and offline (CLI/MCP) without starting, waking or
resetting Blender, including for dead or parked sessions. Status values:
`accepted`, `running`, `complete`, `unknown`, `expired`, `not_found`, with
command, job identity, generations before/after, timestamps, expiry and the
preserved terminal response when complete.

Creator mapping: on `session.open`/`session.reset`, `operation.id` is the
creator receipt key (it must agree with `request_key` and
`baku.dev/operationId` when several are supplied), is stripped from the
canonical receipt input and the forwarded params, and creates no second
journal entry. A creator `expected_revision` with no existing scene addressed
is rejected before allocation — no lazy-reset pending descriptor is returned
for an unenforced guard. Nested `script.run` calls reject explicit operation
controls and inherit the outer operation; partial-effect details
(`rolled_back`, `changed`, `saved`, `files`, `pixels_not_restored`,
`committed`, `recovery_file`) are preserved, never read as zero effects.

The CLI maps `--request-key` to `operation.id` on non-creator scene
mutations (the two spellings must agree). Client-side `OUTCOME_UNKNOWN` and
`REPLY_TOO_LARGE` stay non-retryable and are never mapped to success or
auto-resubmitted.

## Host-memory admission

Host config `host_min_available_mib` (default 0 = disabled) reserves host RAM:
a fresh known reading below it defers new render admission in the existing
fair queue (`waited_for: "host_mem"`, cancellation responsive). Unknown,
unsupported, failed or stale readings (>2 s old; polls at most once per
second) skip only this gate with `host_reason` exposed in the admission
report — slot limits, fair ordering, reservations and resident-worker caps
stay active. Dedicated GPU memory, per-process GPU usage and host available
memory are separate quantities; unavailable measurements are never reported
as zero. A failed or partial per-device NVML process query makes that reading
unknown rather than empty, and admission subtracts only first-device usage
from the first device's capacity.

## Renderer budgets and cleanup

Opt-in budgets (config and per-job `render_budget` on `render.frame`,
`render.contact_sheet`, `render.sequence`; explicit 0 disables per job,
omitted inherits config): `render_setup_timeout_ms`,
`render_first_frame_timeout_ms`, `render_encode_timeout_ms`,
`render_active_timeout_ms`, `render_queue_timeout_ms`, each 0..=86_400_000 ms,
default 0. With budgets disabled, `render_stall_secs` watchdog behaviour is
unchanged; `default_timeout_ms` remains the separate script budget.

Deadlines are phase-specific `TIMEOUT`s with `phase`/`reason`/`elapsed_ms`/
`limit_ms` details plus the preserved stall keys. Setup runs from residency
admission (scene synchronisation included) to the explicit `setup` stage;
first-frame runs to the first completed frame, and an empty plan or a
verified fully cached result completes it without a new frame. Queue time
accumulates scheduler, residency, slot and farm waits and pauses the work
budgets. Budgets are enforced only on the isolated renderer — never by
killing the author for an inline operation.

Reaping is bounded: one absolute 2-second nonblocking deadline shared by
terminate, drop, retire, error and shutdown paths, with no second blocking
wait from `Drop`. Resources release only after exit is observed. While the
author lives, a still-running child's handle is retained, reaped from the
renderer tick, and no replacement renderer is reserved for that session;
its owned reservation/staging is protected. Before author teardown an
unreaped renderer leaves a cleanup lease (verified process identity,
associated scratch/staging); the supervisor reconciles leases during session
cleanup using process-state checks — never identity by pid alone — and
retains the data while exit cannot be proven. Job status exposes `phase`,
`queued_ms`, `active_ms`, `last_progress_ms`, effective `render_budget` and
`cleanup_state`.
