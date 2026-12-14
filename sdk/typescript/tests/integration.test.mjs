// Runtime tests against a real Baku stdio process.
//
// Tier 1 (always required): conventional initialized MCP handshake over
// `ba --session <name> --no-start mcp`, tools/list, offline
// session_operation lookup, and detach semantics. Needs only the `ba`
// binary (BAKU_SDK_TEST_BA, or `ba` on PATH); missing prerequisites fail
// the test instead of skipping.
//
// Tier 2 (daemon-backed): ping, a guarded script.run whose retry replays
// instead of re-running, outcome lookup, and reconnect-after-detach. These
// need a running session daemon (libbaku installed), so they run only when
// BAKU_SDK_TEST_BA_SESSION names an already-running session — the package
// smoke environment. CI's SDK job configures only the tier-1 prerequisites.
import assert from "node:assert/strict";
import { accessSync } from "node:fs";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { BakuClient } from "../dist/index.js";

const baPath = process.env.BAKU_SDK_TEST_BA ?? "ba";

function makeClient(session) {
  const runtime = mkdtempSync(join(tmpdir(), "baku-sdk-test-"));
  return new BakuClient({
    session,
    command: baPath,
    env: { ...process.env, BAKU_RUNTIME_DIR: runtime },
    stderr: "ignore",
  });
}

test("initialized handshake, tools/list, offline lookup, detach", async () => {
  // Tier-1 prerequisite, failed loudly rather than skipped.
  if (baPath.includes("/") || baPath.includes("\\")) {
    accessSync(baPath);
  }
  const client = makeClient("sdk-e2e");
  await client.connect();
  try {
    const tools = await client.listTools();
    assert.ok(tools.includes("session_ping"), `session_ping in ${tools.join(",")}`);
    assert.ok(tools.includes("session_operation"), `session_operation in ${tools.join(",")}`);

    const lookup = await client.operation("never-ran-anywhere");
    assert.equal(lookup.status, "not_found");
    assert.equal(lookup.scope, "mutation");
  } finally {
    await client.close();
  }
  // Detach semantics: after close the client refuses work locally; the
  // session itself was never shut down by disconnecting.
  await assert.rejects(
    () => client.call("session_ping", {}),
    (error) => error.code === "INVALID_STATE",
  );
});

test("daemon-backed ping, guarded replay, lookup, reconnect", async (t) => {
  const session = process.env.BAKU_SDK_TEST_BA_SESSION;
  if (!session) {
    t.skip(
      "BAKU_SDK_TEST_BA_SESSION unset: no running daemon session configured for tier-2 tests " +
        "(tier-1 handshake/lookup above still ran; see README)",
    );
    return;
  }
  const client = makeClient(session);
  await client.connect();
  try {
    const pong = await client.ping();
    assert.equal(pong.pong, true);

    const args = {
      code: "return 'sdk-probe';",
      operation: { id: "sdk-probe-1" },
    };
    const first = await client.call("script_run", args, { mutating: true });
    assert.equal(first.kind, "result");
    // Same key, same arguments: replayed, not re-executed.
    const second = await client.call("script_run", args, { mutating: true });
    assert.equal(second.kind, "result");
    assert.deepEqual(second.data, first.data);

    const lookup = await client.operation("sdk-probe-1");
    assert.equal(lookup.status, "complete");
    assert.equal(lookup.command, "script.run");
  } finally {
    await client.close();
  }
  // Reconnect after detach: the session survived the disconnect.
  const again = makeClient(session);
  await again.connect();
  try {
    const pong = await again.ping();
    assert.equal(pong.pong, true);
  } finally {
    await again.close();
  }
});
