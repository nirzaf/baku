import type { IOType } from "node:child_process";
import type { Stream } from "node:stream";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import type { JobAccepted } from "./schema.js";

/**
 * Runtime client for Baku over the official MCP TypeScript SDK, using the
 * conventional initialized stdio transport: one explicit Baku session per
 * client/transport, attached with `ba --session <session> --no-start mcp`
 * (argument array, never shell interpolation). Attaching never creates or
 * resets a scene; disconnecting detaches, and shutdown stays an explicit
 * operation. This client never mixes initialized requests with the separate
 * stateless per-call-session protocol.
 */

export interface BakuClientOptions {
  /** The one Baku session this transport is bound to. */
  session: string;
  /** Executable to launch (default: `ba` on PATH). */
  command?: string;
  cwd?: string;
  env?: Record<string, string>;
  /** Where the server process's stderr goes (default: inherited). */
  stderr?: IOType | Stream | number;
}

export class BakuError extends Error {
  readonly code: string;
  readonly details?: unknown;
  readonly retryable?: boolean;

  constructor(code: string, message: string, details?: unknown, retryable?: boolean) {
    super(message);
    this.name = "BakuError";
    this.code = code;
    this.details = details;
    this.retryable = retryable;
  }
}

/**
 * Outcome of one tool call. Background submissions return the distinct
 * `accepted` outcome carrying the job id; follow them with `waitJob` — a wait
 * timeout never resubmits the original mutation. Everything else is a
 * `result`. Errors throw {@link BakuError} with structured details preserved.
 */
export type CallOutcome<T = unknown> =
  | { kind: "accepted"; jobId: string; data: JobAccepted & Record<string, unknown> }
  | { kind: "result"; data: T };

export function isJobAccepted(data: unknown): data is JobAccepted {
  return (
    typeof data === "object" &&
    data !== null &&
    (data as { accepted?: unknown }).accepted === true &&
    typeof (data as { job_id?: unknown }).job_id === "string"
  );
}

interface RawToolResult {
  content?: unknown;
  structuredContent?: unknown;
  isError?: boolean;
}

function textOf(raw: RawToolResult): string | undefined {
  if (!Array.isArray(raw.content)) return undefined;
  const texts = raw.content
    .filter(
      (block): block is { type: "text"; text: string } =>
        typeof block === "object" &&
        block !== null &&
        (block as { type?: unknown }).type === "text" &&
        typeof (block as { text?: unknown }).text === "string",
    )
    .map((block) => block.text);
  return texts.length ? texts.join("\n") : undefined;
}

function errorFrom(raw: RawToolResult, tool: string): BakuError {
  const structured = raw.structuredContent as
    | { code?: unknown; message?: unknown; details?: unknown; retryable?: unknown; error?: Record<string, unknown> }
    | undefined;
  const body = (structured?.error ?? structured) as
    | { code?: unknown; message?: unknown; details?: unknown; retryable?: unknown }
    | undefined;
  const code = typeof body?.code === "string" ? body.code : "DAEMON_ERROR";
  const message =
    typeof body?.message === "string"
      ? body.message
      : (textOf(raw) ?? `tool ${tool} failed`);
  return new BakuError(
    code,
    message,
    body?.details ?? structured,
    typeof body?.retryable === "boolean" ? body.retryable : undefined,
  );
}

/**
 * Map a raw MCP tool result to a {@link CallOutcome}, preserving text/image
 * content blocks, structured error details and file-backed results. A null or
 * missing payload is never interpreted as successful empty output.
 */
export function mapCallToolResult<T = unknown>(raw: RawToolResult, tool: string): CallOutcome<T> {
  if (!raw || typeof raw !== "object") {
    throw new BakuError("PROTOCOL_ERROR", `empty result from tool ${tool}`);
  }
  if (raw.isError) {
    throw errorFrom(raw, tool);
  }
  const structured = raw.structuredContent;
  if (isJobAccepted(structured)) {
    return {
      kind: "accepted",
      jobId: structured.job_id,
      data: structured as JobAccepted & Record<string, unknown>,
    };
  }
  if (structured !== undefined && structured !== null) {
    return { kind: "result", data: structured as T };
  }
  const text = textOf(raw);
  if (text !== undefined) {
    try {
      return { kind: "result", data: JSON.parse(text) as T };
    } catch {
      return { kind: "result", data: text as T };
    }
  }
  if (Array.isArray(raw.content) && raw.content.length > 0) {
    // Image/file content blocks with no structured payload: preserved as-is.
    return { kind: "result", data: raw.content as T };
  }
  throw new BakuError(
    "PROTOCOL_ERROR",
    `tool ${tool} returned no content; refusing to treat missing output as success`,
  );
}

export interface CallOptions {
  onProgress?: (update: { progress: number; total?: number; message?: string }) => void;
  timeoutMs?: number;
  signal?: AbortSignal;
  /**
   * Whether this call mutates. Transport failures during a mutation surface
   * as OUTCOME_UNKNOWN (the operation may have run; look it up with
   * `operation()` instead of retrying); other transport failures surface as
   * TRANSPORT_ERROR. This client never retries a mutation automatically.
   */
  mutating?: boolean;
}

export class BakuClient {
  readonly session: string;
  private readonly options: BakuClientOptions;
  private client: Client | null = null;
  private transport: StdioClientTransport | null = null;

  constructor(options: BakuClientOptions) {
    if (!options.session) throw new BakuError("VALIDATION_ERROR", "session is required");
    this.options = options;
    this.session = options.session;
  }

  async connect(): Promise<void> {
    if (this.client) return;
    this.transport = new StdioClientTransport({
      command: this.options.command ?? "ba",
      args: ["--session", this.session, "--no-start", "mcp"],
      cwd: this.options.cwd,
      env: this.options.env,
      stderr: this.options.stderr ?? "inherit",
    });
    this.client = new Client({ name: "baku-typescript-sdk", version: "0.1.0" }, {});
    await this.client.connect(this.transport);
  }

  /** Detach only: closing the transport never shuts the session down. */
  async close(): Promise<void> {
    const client = this.client;
    this.client = null;
    this.transport = null;
    if (client) await client.close().catch(() => undefined);
  }

  async listTools(): Promise<string[]> {
    const client = this.requireClient();
    const listed = await client.listTools();
    return listed.tools.map((tool) => tool.name);
  }

  async call<T = unknown>(
    tool: string,
    args: Record<string, unknown>,
    opts: CallOptions = {},
  ): Promise<CallOutcome<T>> {
    const client = this.requireClient();
    let raw: unknown;
    try {
      raw = await client.callTool(
        { name: tool, arguments: args },
        undefined,
        {
          onprogress: opts.onProgress,
          timeout: opts.timeoutMs,
          signal: opts.signal,
          resetTimeoutOnProgress: opts.onProgress !== undefined,
        },
      );
    } catch (error) {
      if (error instanceof BakuError) throw error;
      const aborted = error instanceof Error && error.name === "AbortError";
      if (opts.mutating && !aborted) {
        throw new BakuError(
          "OUTCOME_UNKNOWN",
          `transport failed during ${tool}; the mutation may have run — resolve it with operation() before any retry`,
          { cause: error instanceof Error ? error.message : String(error) },
          false,
        );
      }
      throw new BakuError(
        aborted ? "JOB_CANCELLED" : "TRANSPORT_ERROR",
        error instanceof Error ? error.message : String(error),
        undefined,
        false,
      );
    }
    return mapCallToolResult<T>(raw as RawToolResult, tool);
  }

  /** Convenience for the common result-only shape; accepted jobs throw. */
  async callResult<T = unknown>(
    tool: string,
    args: Record<string, unknown>,
    opts: CallOptions = {},
  ): Promise<T> {
    const outcome = await this.call<T>(tool, args, opts);
    if (outcome.kind === "accepted") {
      throw new BakuError(
        "PROTOCOL_ERROR",
        `${tool} was accepted as background job ${outcome.jobId}; use waitJob() for its result`,
      );
    }
    return outcome.data;
  }

  async ping(): Promise<unknown> {
    return this.callResult("session_ping", {});
  }

  /**
   * Wait for a background job. A wait timeout throws and never resubmits the
   * original mutation; call again with the same job id to keep waiting.
   */
  async waitJob(jobId: string, opts: CallOptions = {}): Promise<unknown> {
    return this.callResult("job_wait", { job_id: jobId }, opts);
  }

  /**
   * Explicit receipt/outcome lookup via `session.operation`. Never replaces
   * an existing operation id during recovery and never retries the mutation.
   */
  async operation(id: string, scope: "mutation" | "creation" = "mutation"): Promise<unknown> {
    return this.callResult("session_operation", { id, scope });
  }

  private requireClient(): Client {
    if (!this.client) {
      throw new BakuError("INVALID_STATE", "BakuClient is not connected; call connect() first");
    }
    return this.client;
  }
}
