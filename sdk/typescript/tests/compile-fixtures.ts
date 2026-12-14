// Compile fixtures: typechecking this file (npm run typecheck) proves the
// generated types keep required fields, enums and error variants honest.
// Expect-error directives below fail the typecheck if an expected error stops.
import {
  isJobAccepted,
  type ErrorCode,
  type JobAccepted,
  type SessionOpenParams,
  type SessionOperationParams,
  type SessionResetParams,
} from "../src/index.js";

// Required fields stay required.
const open: SessionOpenParams = { path: "/film/a.blend" };
void open;

// @ts-expect-error path is required on SessionOpenParams
const missingPath: SessionOpenParams = {};
void missingPath;

const reset: SessionResetParams = { width: 640 };
void reset;

// Enums stay closed.
const lookup: SessionOperationParams = { id: "shot-03-take1", scope: "mutation" };
void lookup;

// @ts-expect-error scope is "mutation" | "creation"
const badScope: SessionOperationParams = { id: "shot-03-take1", scope: "bogus" };
void badScope;

// Operation control shape: id and/or expected_revision, nothing else enforced
// here beyond the generated object shape (the server validates deeply).
const guarded: SessionOpenParams = {
  path: "/film/a.blend",
  operation: { id: "open-1", expected_revision: "abc123:4" },
};
void guarded;

// Error variants are the catalogue's closed set.
const code: ErrorCode = "VALIDATION_ERROR";
const lostReply: ErrorCode = "OUTCOME_UNKNOWN";
void code;
void lostReply;

// @ts-expect-error not a catalogued error code
const badCode: ErrorCode = "NOT_A_CODE";
void badCode;

// Job acceptance is a distinct outcome shape.
const accepted: JobAccepted = { accepted: true, background: true, job_id: "job-000001" };
void accepted;
const narrowed = isJobAccepted(accepted);
if (narrowed) {
  const jobId: string = accepted.job_id;
  void jobId;
}
