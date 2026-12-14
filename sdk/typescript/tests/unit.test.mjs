import assert from "node:assert/strict";
import { test } from "node:test";
import { BakuError, isJobAccepted, mapCallToolResult } from "../dist/index.js";

test("accepted background jobs are a distinct outcome", () => {
  const outcome = mapCallToolResult(
    {
      structuredContent: { accepted: true, background: true, job_id: "job-000007", cmd: "script.run" },
      content: [{ type: "text", text: "{}" }],
    },
    "script_run",
  );
  assert.equal(outcome.kind, "accepted");
  assert.equal(outcome.jobId, "job-000007");
  assert.equal(outcome.data.cmd, "script.run");
});

test("structured results pass through untouched", () => {
  const outcome = mapCallToolResult(
    { structuredContent: { pong: true, session_id: "s1" }, content: [] },
    "session_ping",
  );
  assert.equal(outcome.kind, "result");
  assert.deepEqual(outcome.data, { pong: true, session_id: "s1" });
});

test("text JSON is parsed, plain text preserved", () => {
  assert.deepEqual(
    mapCallToolResult({ content: [{ type: "text", text: '{"a":1}' }] }, "x").data,
    { a: 1 },
  );
  assert.equal(
    mapCallToolResult({ content: [{ type: "text", text: "hello" }] }, "x").data,
    "hello",
  );
});

test("image/content blocks without structured data are preserved, not dropped", () => {
  const blocks = [{ type: "image", data: "AAAA", mimeType: "image/png" }];
  const outcome = mapCallToolResult({ content: blocks }, "render_frame");
  assert.deepEqual(outcome.data, blocks);
});

test("missing or null payloads are never success", () => {
  for (const raw of [{}, { content: [] }, { content: null }, { structuredContent: null }, null]) {
    assert.throws(
      () => mapCallToolResult(raw, "session_ping"),
      (error) => error instanceof BakuError && error.code === "PROTOCOL_ERROR",
      `payload ${JSON.stringify(raw)} must not read as empty success`,
    );
  }
});

test("structured errors keep code, details and retryable flag", () => {
  assert.throws(
    () =>
      mapCallToolResult(
        {
          isError: true,
          structuredContent: {
            error: {
              code: "INVALID_STATE",
              message: "operation 'op-1' was already used for different arguments",
              details: { reason: "operation_key_mismatch", operation_id: "op-1" },
              retryable: false,
            },
          },
          content: [{ type: "text", text: "ignored" }],
        },
        "script_run",
      ),
    (error) => {
      assert.ok(error instanceof BakuError);
      assert.equal(error.code, "INVALID_STATE");
      assert.equal(error.details.reason, "operation_key_mismatch");
      assert.equal(error.retryable, false);
      return true;
    },
  );
});

test("isJobAccepted narrows structurally", () => {
  assert.equal(isJobAccepted({ accepted: true, job_id: "job-1" }), true);
  assert.equal(isJobAccepted({ accepted: true }), false);
  assert.equal(isJobAccepted({ job_id: "job-1" }), false);
  assert.equal(isJobAccepted(null), false);
});
