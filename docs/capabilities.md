# Baku capabilities

What this build can do on this machine, and how to check it without starting
anything: `ba doctor --json` (exit 0 with a complete report; `--require NAME`
exits 5 unless NAME is demonstrably available, 2 for unknown names).

Each capability below is one row of the doctor report. States are `available`,
`unavailable`, `unknown` and `error`, always with a source, a reason and a
remediation. File presence is never reported as a loaded ABI or a verified
render, and renderer success is never inferred from a library's existence.

| Capability | Evidence required for `available` | When it is not available |
| --- | --- | --- |
| `blender-library` | The Blender native library file (`libbaku`) is present and non-empty in the install prefix or `BAKU_LIB_DIR`. Presence only: doctor does not load it. | Install from a release package, or point `BAKU_LIB_DIR` at a built lib directory. |
| `native-edit-codec` | `ba_edit::codec::identity()` loads the FFmpeg 8 edit bundle in-process and the loader verifies the ABI. | Use a package shipping `lib/edit/libba_media` (`.so`/`.dylib`), or set `BAKU_EDIT_LIB_DIR` to a directory with a matching bundle. Windows packages ship no bundle: project/history operations still work, native editor movies report unavailable. |
| `gpu-telemetry` | Dedicated GPU memory measurable through the NVML backend (first device answers). | No NVIDIA/NVML on this machine: admission reports VRAM as unknown and skips the VRAM check. |
| `host-memory` | Host available memory measurable from the native OS probe, in-process, no helper processes. | No probe on this OS (or `BAKU_HOST_MEMORY_PROBE=none`): the `host_min_available_mib` gate skips with its reason exposed. |
| `render-verified` | An attached running session reports a real GPU backend (`VULKAN`/`OPENGL`/`METAL`) in its own GPU state. Doctor itself never renders. | No attached session, or the session reports `lazy`/`NONE`: unproven (state `unknown`/`unavailable`), never guessed. |
| `session` | With `--session`: that session is running (supervisor status probe). Without: the logical session registry is readable. | The named session is stopped/missing (doctor never starts it), or the runtime registry is unreadable. |
| `extensions` | Extension trust is per-project opt-in; a diagnostic never grants it, so this stays `unknown` by design. | Inspect with `ba extension list/describe` inside the project. |

Notes:

- The edit codec loader caches a successful load per process (`OnceLock`); a
  relative `BAKU_EDIT_LIB_DIR`, a wrong-architecture library, missing symbols
  or a wrong FFmpeg ABI each fail with the loader's exact cause and no fallback
  to arbitrary host libraries. Those messages are text, not protocol error
  codes.
- Optional native movie codecs are not a prerequisite for project/history
  operations or for unrelated daemon rendering.
- Development builds may link a locally built codec bundle that no release
  package ships yet; doctor reports what this process can load, nothing more.
