import type { JobOutcome, JobRun } from "./server-types.js";

/** Classify the server's job result while preserving all control group records. */
export function jobOutcome(run: JobRun): JobOutcome {
  const records = run.steps.flat();
  const phase = run.phase;
  if (phase.state !== "stopped") return { kind: phase.state, records };
  const { failure } = phase;
  if (
    failure.stage === "admission_unknown" ||
    failure.stage === "runtime" ||
    failure.stage === "authority" ||
    records.some(({ record }) => record.phase.kind === "outcome_unknown")
  ) {
    return { kind: "uncertain", records, failure };
  }
  if (records.length === 0 && "reason" in failure)
    return {
      kind: "refused",
      records,
      reason: failure.reason,
      detail: failure.detail,
    };
  return { kind: "stopped", records, failure };
}
