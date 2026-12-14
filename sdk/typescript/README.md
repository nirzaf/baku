# Baku TypeScript SDK (optional)

Generated TypeScript client for Baku over the official MCP TypeScript SDK
(`@modelcontextprotocol/sdk`, initialized stdio transport). This package is
optional: the Rust CLI and renderer never depend on Node, and nothing here is
required to use Baku from `ba` or any other MCP client.

```ts
import { BakuClient } from "baku-typescript-sdk";

const client = new BakuClient({ session: "shot04" });
await client.connect();
try {
  const pong = await client.ping();
  // Background submission comes back as a distinct outcome, never a result:
  const run = await client.call("script_run", { code: "..." }, { mutating: true });
  if (run.kind === "accepted") {
    const done = await client.waitJob(run.jobId); // timeouts never resubmit
  }
  // Resolve a lost reply by operation id instead of retrying the mutation:
  const lookup = await client.operation("shot-03-take1");
} finally {
  await client.close(); // detaches only; shutdown stays an explicit operation
}
```

Transport contract:

- Launches `ba --session <session> --no-start mcp` with an argument array
  (no shell interpolation). One explicit Baku session per client/transport.
- Uses the server's existing initialized MCP negotiation (protocol
  2025-11-25) — never the separate stateless per-call-session protocol.
- Attaching never creates or resets a scene (`--no-start`); disconnecting
  detaches. Session shutdown remains an explicit `session.shutdown` call.
- Mutations are never auto-retried: transport failures during a mutating
  call surface as `OUTCOME_UNKNOWN` (resolve with `client.operation(id)`),
  oversized replies and revision conflicts propagate unchanged, and a
  `job.wait` timeout never resubmits the original mutation.
- Receipt/outcome recovery uses `session.operation` (`scope: "mutation"` for
  the live-operation journal, `"creation"` for creator receipts). An existing
  operation id is never replaced during recovery.
- MCP text/image/content blocks, structured error details and file-backed
  results are preserved: missing or null payloads throw instead of reading
  as successful empty output.

Generated types (`src/schema.ts`) come from `ba-sdk-schema`
(`crates/ba-mcp/src/bin/ba-sdk-schema.rs`): full parameter schemas, full
result schemas with the job-acceptance union (one Rust definition in
`ba-mcp::tools::full_output_schema`), command→tool mappings and the error
catalogue — never from the intentionally compacted `tools/list` projection.
Unsupported/dynamic schema fragments are `unknown`; the server validates.

Development:

- `npm ci` — install the pinned lockfile.
- `npm run generate` — regenerate `src/schema.ts` from the Rust exporter.
- `npm run generate:check` — verify the committed file is fresh.
- `npm run typecheck` — `tsc` over sources plus compile fixtures.
- `npm test` — build, then unit + runtime tests. Runtime tier 1 (handshake,
  tools/list, offline `session_operation`, detach) needs only the `ba`
  binary (`BAKU_SDK_TEST_BA` or `ba` on PATH) and fails hard without it.
  Tier 2 (daemon-backed ping/guarded replay/reconnect) additionally needs a
  running session daemon: set `BAKU_SDK_TEST_BA_SESSION` to its name in an
  environment with libbaku installed (e.g. an extracted package).

Requires Node ≥ 18 (the MCP SDK's floor). In stateless routing (another
client's per-call sessions) tool arguments also carry `session`; this
client's initialized fixed-session transport never needs it.
