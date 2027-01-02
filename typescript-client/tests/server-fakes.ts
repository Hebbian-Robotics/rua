import { vi } from "vitest";
import { jobSchema } from "../src/generated/api-schemas.js";
import type {
  CommandAnswer,
  CommandOutcomeSchemaType,
  CommandRecord,
  Job,
  JobRun,
  RuaClient,
} from "../src/index.js";
export function commandRecord(
  commandId: string,
  finishedAt: number | null = null,
  outcome: CommandOutcomeSchemaType = "completed",
): CommandRecord {
  return {
    command_id: commandId,
    label: "enable",
    accepted_unix_nano: "1000000000",
    command: { kind: "control", action: "enable" },
    phase:
      finishedAt === null
        ? { kind: "pending" }
        : outcome === "interrupted"
          ? {
              kind: "outcome_unknown",
              finished_unix_nano: String(finishedAt * 1e9),
              detail: null,
            }
          : {
              kind: "finished",
              achieved: null,
              completion: {
                outcome,
                finished_unix_nano: String(finishedAt * 1e9),
                detail: null,
                gripper: null,
              },
            },
    checkpoints: [],
    trace_context: null,
  };
}

export interface ControlGroupOptions {
  controlGroup?: string;
  sourceFrameId?: string | null;
  mode?: string;
  sampledAt?: number | null;
  activeCommandId?: string;
  lastCommandId?: string;
  gripperOpening?: number | null;
  revision?: number;
}

function controlGroupState(options: ControlGroupOptions) {
  return {
    active_command: options.activeCommandId
      ? commandRecord(options.activeCommandId)
      : null,
    active_trip: null,
    control_group: options.controlGroup ?? "follower",
    description: null,
    jaw_closing_axis: "x",
    joint_names: [],
    max_joint_speed: 1,
    profile: null,
    surface_guard: null,
    base_pose: null,
    commanded_joints: null,
    controller: "ik",
    fault: null,
    gripper_opening: options.gripperOpening ?? null,
    last_command: options.lastCommandId
      ? commandRecord(options.lastCommandId, 2)
      : null,
    fixed_joint_origins: [],
    measured_joint_efforts: [],
    measured_joint_velocities: [],
    measured_joints: [],
    mode: options.mode ?? "holding",
    recovery_issue: null,
    rest_pose: null,
    sampled_unix_nano:
      options.sampledAt == null ? null : String(options.sampledAt * 1e9),
    segment: null,
    tool: null,
    interlocks: [],
    revision: options.revision ?? 0,
    source_frame_id: options.sourceFrameId ?? null,
  };
}

export function stateMessage(controlGroups: ControlGroupOptions[]) {
  return {
    kind: "state",
    state: {
      control_groups: controlGroups.map(controlGroupState),
    },
  };
}

export function stubMotionJob(
  connection: RuaClient,
  respond: (job: Job) => CommandAnswer | Promise<CommandAnswer>,
) {
  return vi
    .spyOn(connection, "startJobExecution")
    .mockImplementation(async (job, _purpose, _capture, options) => {
      const id = options?.operationId ?? "run";
      const answer = await respond(job);
      const run: JobRun = {
        id,
        compilation_id: "compilation",
        continuation: null,
        control_groups: Object.keys(job.steps[0]?.control_groups ?? {}),
        requested_steps: jobSchema.parse(job).steps,
        phase:
          answer.status === "accepted"
            ? { state: "completed" }
            : {
                state: "stopped",
                failure: {
                  stage: "admission",
                  step: 0,
                  reason: answer.reason,
                  detail: answer.detail,
                },
              },
        steps: answer.status === "accepted" ? [answer.records] : [],
      };
      return {
        id,
        wait: async () => run,
        status: async () => run,
        cancel: async () => {},
      };
    });
}
