# Benchmarks

`ba-bench` is the only benchmark framework. Results are distributions over
repeated observations with the environment recorded, never a single number.

## Procedure

- 20 timed observations per reported distribution (`--repeat 20`); reports
  carry the raw samples plus nearest-rank p50 and p95.
- Warm distributions exclude an explicitly recorded warm-up; cold samples
  spawn a fresh process each.
- Correctness gates run first: a workload whose outputs differ in correctness
  or quality is a failed gate, and its timings are not comparable.
- Baseline/candidate comparisons use matching fixtures and settings,
  alternating order, on the same host; hardware/backend groups stay separate.
  Performance comparisons are informational until a hardware-matched baseline
  is recorded — there is no universal time target and no cross-workload
  speedup claim.
- `--toy-only` runs are GPU-free unless `--gpu` is passed; a GPU-free run is
  never reported as render coverage, and the tiny edit-card harness
  (`crates/ba-bench/fast`, Tier A) is never reported as full 3D rendering
  performance. Paid Tier B is not run.

## Recorded metadata

Every machine-readable report records: Baku commit/build, native library
version, OS/architecture, CPU model and core count, GPU identity/backend when
measured, scene digest, seed, resolution, samples, cache state, concurrency
and each metric's measurement source. Unknown resource measurements are
recorded as unavailable, with the reason, separately from passed workloads.

## Commands

- CPU-only drift check:
  `cargo run --locked --release -p ba-bench -- --toy-only --json --repeat 20`
- GPU renders (only with a verified available device):
  `cargo run --locked --release -p ba-bench -- --toy-only --gpu --cycles --json --repeat 20`
- Fast harness (Linux prerequisites apply):
  from `crates/ba-bench/fast`, `./fast-bench --check`, then Tier A `./fast-bench`.

Unavailable workloads (no GPU, no scene, no native edit bundle) appear as
skipped with reasons; they never pass silently and never fail a run whose
measured metrics all pass.
