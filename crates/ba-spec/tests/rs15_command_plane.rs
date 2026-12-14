//! Every command declares its plane on purpose (BUG-4 follow-up).
//!
//! Scene commands run on the Blender actor after every job queued before them;
//! control commands are answered by the daemon's connection threads without
//! waiting for jobs. Moving a command between planes changes the job-ordering
//! contract `ba describe` states (plane), so the control set is pinned here and a new command
//! has to be added to the right list.

use ba_spec::{CommandPlane, SpecRegistry};

/// Commands the daemon answers off the actor. Keep in sync with
/// `control_plane` in crates/ba-daemon/src/server.rs.
const CONTROL: &[&str] = &[
    "config.get",
    "job.cancel",
    "job.list",
    "job.status",
    "job.wait",
    "session.operation",
    "session.ping",
    "session.shutdown",
];

#[test]
fn every_command_has_its_intended_plane() {
    let registry = SpecRegistry::load_all();
    let mut wrong = Vec::new();
    for spec in registry.all() {
        let expected = if CONTROL.contains(&spec.name.as_str()) {
            CommandPlane::Control
        } else {
            CommandPlane::Scene
        };
        if spec.plane != expected {
            wrong.push(format!(
                "{}: {:?}, expected {:?}",
                spec.name, spec.plane, expected
            ));
        }
    }
    assert!(wrong.is_empty(), "commands on the wrong plane: {wrong:?}");
    for name in CONTROL {
        assert!(
            registry.get(name).is_some(),
            "control command {name} is not registered"
        );
    }
}

#[test]
fn plane_is_serialized_in_lowercase() {
    let spec = SpecRegistry::find_command("session.ping").expect("session.ping");
    let value = serde_json::to_value(&spec).expect("spec serializes");
    assert_eq!(value["plane"], "control");
    let spec = SpecRegistry::find_command("scene.inspect").expect("scene.inspect");
    assert_eq!(serde_json::to_value(&spec).expect("spec")["plane"], "scene");
}
