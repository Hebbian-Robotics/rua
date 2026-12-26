import type { JobOutcome, RobotState, TraceContext } from "./server-types.js";

export interface RobotToolCall {
  id: string;
  name: string;
  arguments: unknown;
}

export interface RobotToolResult {
  jobOutcome?: JobOutcome;
  call: RobotToolCall;
  text: string;
  /** Complete payload in original server units and precision. */
  data: unknown;
  /** Selected model text parsed as JSON when possible. */
  readonly modelData: unknown;
  isError: boolean;
  halt: boolean;
  interrupted: boolean;
  /** Images explicitly requested by an observe call, labelled for model messages. */
  cameras?: Record<string, Uint8Array>;
  jobImages?: JobImageHistory;
}

export interface RobotObservation {
  /** Complete server state in original units and precision. */
  data: RobotState;
  text: string;
  cameras: Record<string, Uint8Array>;
  /** Each control group's revision when observed; commands carry it as `expected_revision`. */
  revisions: Record<string, number>;
}

/** What an observation's text carries above the robot's state: extra lines, then a note. */
export interface ObservationText {
  note?: string;
  extraLines?: readonly string[];
}

/**
 * Runs one tool call. `run` takes the W3C trace context its server commands
 * should be parented to; a loop uses this to put each call in a span.
 */
export type ToolCallWrapper = (
  call: RobotToolCall,
  run: (
    traceContext?: TraceContext,
    historyContext?: Pick<
      import("./rua-client.js").JobTraceContext,
      "task_id" | "turn_id"
    >,
  ) => Promise<RobotToolResult>,
) => Promise<RobotToolResult>;

/** A camera sample retrieved during a model job; timing is measured at the server. */
export interface JobImage {
  camera: string;
  jpeg: Uint8Array;
  retrievedBetweenUnixSeconds: readonly [number, number];
  elapsedSeconds: number;
  boundary: "start" | "motion" | "step" | "end";
}

/** Bounded visual evidence, independent of server recording and motion outcomes. */
export interface JobImageHistory {
  callId: string;
  images: readonly JobImage[];
  missedSamples: number;
  truncated: boolean;
}
