//! Deterministic full-schema export for the generated TypeScript SDK.
//!
//! Prints one JSON object: every command's full spec (parameter schema as
//! authored, output schema via `tools::full_output_schema` — the single Rust
//! definition of the job-acceptance/result union), its MCP tool name, and the
//! shared error catalogue. Output order is fixed (tools sorted by MCP name,
//! commands by name), so regeneration is byte-stable for a clean-tree check.
//! Types are never derived from `tools/list`, whose output schemas are
//! intentionally compacted.

use ba_mcp::result::error_catalog;
use ba_mcp::tools::{ToolIndex, full_output_schema};
use ba_spec::SpecRegistry;
use serde_json::{Value, json};

fn main() {
    let registry = SpecRegistry::load_all();
    let index = match ToolIndex::from_registry(&registry) {
        Ok(index) => index,
        Err(error) => {
            eprintln!("ba-sdk-schema: {error}");
            std::process::exit(1);
        }
    };
    let mut commands: Vec<Value> = index
        .entries()
        .iter()
        .map(|entry| {
            let spec = &entry.spec;
            json!({
                "name": spec.name,
                "mcp_name": entry.mcp_name,
                "summary": spec.summary,
                "description": spec.description,
                "mutating": spec.mutating,
                "plane": spec.plane.as_str(),
                "returns_image": spec.returns_image,
                "params_schema": spec.params_schema,
                "result_schema": full_output_schema(spec),
            })
        })
        .collect();
    commands.sort_by(|a, b| a["mcp_name"].as_str().cmp(&b["mcp_name"].as_str()));
    let out = json!({
        "schema_version": 1,
        "protocol_version": ba_protocol::PROTOCOL_VERSION,
        "commands": commands,
        "error_catalog": error_catalog(),
    });
    match serde_json::to_string_pretty(&out) {
        Ok(text) => println!("{text}"),
        Err(error) => {
            eprintln!("ba-sdk-schema: {error}");
            std::process::exit(1);
        }
    }
}
