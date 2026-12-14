pub mod asset;
pub mod bake;
pub mod bulk;
pub mod config;
pub mod image;
pub mod jobs;
pub mod mesh;
pub mod render;
pub mod scene;
pub mod schema;
pub mod script;
pub mod session;
pub mod snapshot;
pub mod spatial;

use crate::job_options;
use crate::schema::CommandSpec;

/// Fast single-command lookup that constructs only the matching module's specs
/// instead of allocating all 35 command schemas on every CLI invocation.
pub fn find_spec(name: &str) -> Option<CommandSpec> {
    let prefix = name.split('.').next()?;
    let candidates: Vec<CommandSpec> = match prefix {
        "session" => session::specs(),
        "snapshot" => snapshot::specs(),
        "scene" => {
            let mut all = scene::specs();
            all.extend(spatial::specs());
            all
        }
        "camera" => spatial::specs(),
        "config" => config::specs(),
        "job" => jobs::specs(),
        "mesh" => mesh::specs(),
        "render" => render::specs(),
        "bake" => bake::specs(),
        "asset" => asset::specs(),
        "image" => image::specs(),
        "schema" => schema::specs(),
        "script" => script::specs(),
        _ => return None,
    };
    candidates
        .into_iter()
        .find(|s| s.name == name)
        .map(with_render_status)
        .map(decorate_controls)
        .map(job_options::merge_into)
}

/// script.run's functions with an argument schema (bulk.*): described like commands, never
/// dispatched as one.
pub fn script_functions() -> Vec<CommandSpec> {
    bulk::specs()
}

pub fn all_specs() -> Vec<CommandSpec> {
    let mut out = Vec::new();
    out.extend(session::specs());
    out.extend(snapshot::specs());
    out.extend(scene::specs());
    out.extend(config::specs());
    out.extend(jobs::specs());
    out.extend(mesh::specs());
    out.extend(render::specs());
    out.extend(bake::specs());
    out.extend(asset::specs());
    out.extend(image::specs());
    out.extend(schema::specs());
    out.extend(script::specs());
    out.extend(spatial::specs());
    out.into_iter()
        .map(with_render_status)
        .map(decorate_controls)
        .map(job_options::merge_into)
        .collect()
}

/// Whether `spec` takes the guarded-mutation `operation` control: a scene-plane
/// command with mutating effects (`script.run`, `session.open`, `session.reset`, …).
/// `config.*` is excluded: it is answered on the control path, which never enters
/// the scene run the revision guard protects.
pub fn accepts_operation(spec: &CommandSpec) -> bool {
    spec.plane == crate::schema::CommandPlane::Scene
        && spec.mutating
        && !spec.name.starts_with("config.")
}

/// Commands that take the per-job `render_budget` control.
pub const RENDER_BUDGET_COMMANDS: &[&str] =
    &["render.frame", "render.contact_sheet", "render.sequence"];

/// The `operation` parameter schema: idempotency key and/or expected-revision guard
/// for one top-level live mutation. Either field may be sent alone; both may be sent
/// together; unknown fields are rejected by `admit` before queueing.
fn operation_property() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "description": "Guard for this one live mutation, extracted before the handler runs (never a scene parameter). id: durable idempotency key (1-128 printable ASCII); a retry with the same id and arguments replays the recorded outcome instead of running again. expected_revision: opaque <generation>:<counter> token from session.info scene_revision; a mismatch refuses before effects with INVALID_STATE/revision_conflict.",
        "properties": {
            "id": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Operation id: the durable idempotency key for this mutation."},
            "expected_revision": {"type": "string", "description": "Expected public scene revision (<generation>:<counter>) this mutation guards on."}
        },
        "additionalProperties": false
    })
}

/// The `render_budget` parameter schema: per-job overrides of the five opt-in
/// render-budget config keys. An omitted field inherits the config; explicit 0
/// disables that budget for this job.
fn render_budget_property() -> serde_json::Value {
    let budget = |description: &str| {
        serde_json::json!({
            "type": "integer", "minimum": 0, "maximum": 86400000,
            "description": description,
        })
    };
    serde_json::json!({
        "type": "object",
        "description": "Per-job render budgets in ms (0 disables that budget for this job; omitted inherits config). Enforced only on the isolated renderer.",
        "properties": {
            "render_setup_timeout_ms": budget("Setup budget: residency admission to the explicit setup-complete transition, scene synchronisation included."),
            "render_first_frame_timeout_ms": budget("First-frame budget: setup-complete to the first completed frame (a fully cached plan completes it without a new frame)."),
            "render_encode_timeout_ms": budget("Encode budget: between the explicit encode transitions."),
            "render_active_timeout_ms": budget("Active-total budget: setup + render + encode, pausing while queued."),
            "render_queue_timeout_ms": budget("Queue budget: from acceptance, accumulating scheduler/residency/slot/farm waits.")
        },
        "additionalProperties": false
    })
}

/// Decorate both the fast `find_spec` lookup and the full registry with the
/// `operation` / `render_budget` controls, so CLI lookup and MCP schemas expose
/// identical controls. Command metadata stays the only source of truth for which
/// commands take them. A base schema that already declares either key is a
/// collision and fails loudly instead of being silently shadowed.
fn decorate_controls(mut spec: CommandSpec) -> CommandSpec {
    let mut extra = serde_json::Map::new();
    if accepts_operation(&spec) {
        extra.insert("operation".into(), operation_property());
    }
    if RENDER_BUDGET_COMMANDS.contains(&spec.name.as_str()) {
        extra.insert("render_budget".into(), render_budget_property());
    }
    if extra.is_empty() {
        return spec;
    }
    fn declares(schema: &serde_json::Value, key: &str) -> bool {
        match schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            Some(props) => props.contains_key(key),
            None => match schema.get("anyOf").and_then(serde_json::Value::as_array) {
                Some(branches) => branches.iter().any(|b| declares(b, key)),
                None => false,
            },
        }
    }
    for key in extra.keys() {
        assert!(
            !declares(&spec.params_schema, key),
            "spec {} already declares a top-level '{key}' parameter; refusing to shadow it",
            spec.name
        );
    }
    job_options::add_properties(&mut spec.params_schema, &extra);
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_prop(spec: &CommandSpec, key: &str) -> bool {
        spec.params_schema["properties"]
            .as_object()
            .is_some_and(|props| props.contains_key(key))
    }

    #[test]
    fn decoration_is_identical_on_both_lookup_paths() {
        for name in [
            "script.run",
            "session.open",
            "session.reset",
            "render.frame",
            "session.info",
            "config.set",
            "job.wait",
        ] {
            let fast = find_spec(name).unwrap_or_else(|| panic!("{name} in find_spec"));
            let full = all_specs()
                .into_iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} in all_specs"));
            assert_eq!(
                has_prop(&fast, "operation"),
                has_prop(&full, "operation"),
                "{name}: operation decoration differs between lookup paths"
            );
            assert_eq!(
                has_prop(&fast, "render_budget"),
                has_prop(&full, "render_budget"),
                "{name}: render_budget decoration differs between lookup paths"
            );
        }
    }

    #[test]
    fn operation_only_decorates_scene_mutating_commands() {
        for spec in all_specs() {
            let decorated = has_prop(&spec, "operation");
            assert_eq!(
                decorated,
                accepts_operation(&spec),
                "{}: operation decoration {} eligibility",
                spec.name,
                if decorated { "exceeds" } else { "misses" }
            );
            assert_eq!(
                has_prop(&spec, "render_budget"),
                RENDER_BUDGET_COMMANDS.contains(&spec.name.as_str()),
                "{}: render_budget decoration",
                spec.name
            );
        }
        // The named examples from the contract.
        for name in ["script.run", "session.open", "session.reset"] {
            assert!(has_prop(&find_spec(name).unwrap(), "operation"), "{name}");
        }
        assert!(!has_prop(&find_spec("config.set").unwrap(), "operation"));
        assert!(!has_prop(&find_spec("session.info").unwrap(), "operation"));
    }
}

/// Commands that can render on the GPU, and so take a GPU slot in GPU sessions (see
/// `ba_commands::handlers::gpu`).
pub const GPU_SLOT_COMMANDS: &[&str] = &["render.frame", "render.contact_sheet", "render.sequence"];

/// Add the optional renderer fields on just the commands that can return them.
fn with_render_status(mut spec: CommandSpec) -> CommandSpec {
    let inspect = matches!(
        spec.name.as_str(),
        "session.open" | "session.reset" | "session.save" | "snapshot.restore" | "asset.load"
    );
    if !inspect && !GPU_SLOT_COMMANDS.contains(&spec.name.as_str()) {
        return spec;
    }
    // The top-level properties, or each oneOf branch's.
    let schema = &mut spec.result_schema;
    let branches: Vec<&mut serde_json::Value> = match schema.get("oneOf") {
        Some(_) => schema["oneOf"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .collect(),
        None => vec![schema],
    };
    for branch in branches {
        let Some(props) = branch
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if inspect {
            props.insert("render_input_error".into(),serde_json::json!({"type":"string","description":"Input inspection failed. Editing succeeded but GPU rendering is unavailable."}));
            continue;
        }
        props.insert(
            "gpu_wait_ms".into(),
            serde_json::json!({
                "type": "number",
                "description": "Time queued for a GPU slot and free VRAM. Excludes renderer startup, residency wait and scene sync. Absent without slot admission."
            }),
        );
        props.insert(
            "gpu_slot".into(),
            serde_json::json!({
                "type": "object",
                "description": "The GPU slot held while rendering, released when the call returned. Present with gpu_wait_ms.",
                "properties": {
                    "slot": {"type": "integer", "minimum": 1, "description": "1-based slot number."},
                    "slots": {"type": "integer", "minimum": 1, "description": "config.gpu_slots."},
                    "lock": {"type": "string", "description": "Slot lock file ('<gpu_slot_prefix>-<slot>.lock')."},
                    "waited_for": {"type": ["string", "null"], "enum": ["slot", "vram", "host_mem", null], "description": "What it queued for last. slot: all slots taken. vram: free VRAM below gpu_min_free_mib. host_mem: host available memory below host_min_available_mib. null: granted at once."},
                    "min_free_mib": {"type": "integer", "description": "config.gpu_min_free_mib."},
                    "free_vram_mib": {"type": ["integer", "null"], "description": "Free VRAM of the card when the slot was granted; null when not checked."},
                    "reserved_mib": {"type": ["integer", "null"], "description": "VRAM this render reserved: the session's expected peak minus what it already held. null when not checked."},
                    "others_reserved_mib": {"type": ["integer", "null"], "description": "VRAM the other running renders still had reserved when this one was admitted. null when not checked."},
                    "vram_check": {"type": "string", "enum": ["off", "ok", "unknown"], "description": "off: gpu_min_free_mib is 0. ok: free VRAM reached it. unknown: VRAM not measurable on this machine, so not checked."},
                    "host_available_mib": {"type": ["integer", "null"], "description": "Host available memory (MiB) when the host gate judged admission; null when off, skipped without a reading, or not checked."},
                    "host_check": {"type": "string", "enum": ["off", "ok", "skipped"], "description": "off: host_min_available_mib is 0. ok: a fresh known reading reached the reserve. skipped: probe unavailable/unsupported/failed/stale, so only the host gate was skipped (see host_reason)."},
                    "host_reason": {"type": ["string", "null"], "description": "Why the host gate was skipped (unavailable or stale); null unless skipped."},
                    "warnings": {"type": "array", "items": {"type": "object"}, "description": "VRAM_UNKNOWN once per daemon when gpu_min_free_mib is set but VRAM cannot be measured."}
                },
                "required": ["slot", "slots", "lock", "waited_for", "min_free_mib", "free_vram_mib", "reserved_mib", "others_reserved_mib", "vram_check", "warnings"],
                "additionalProperties": false
            }),
        );
    }
    spec
}
