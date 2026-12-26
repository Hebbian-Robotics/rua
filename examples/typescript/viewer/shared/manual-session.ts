import {
  jobInputSchema,
  jobRunSchema,
  liveRunSchema,
  previewPoseSchema,
  robotCommandSchema,
  robotStateSchema,
} from "hebbian-rua";
import { z } from "zod";

const operationId = z.uuid();
const controlGroup = z.string();
export const DEMONSTRATION_LABEL_LIMIT = 200;
const demonstrationLabel = z
  .string()
  .trim()
  .min(1)
  .max(DEMONSTRATION_LABEL_LIMIT)
  .optional();
export const manualRequest = z.discriminatedUnion("kind", [
  z.object({
    kind: z.literal("interactive"),
    input: z.discriminatedUnion("kind", [
      z.object({
        kind: z.literal("start"),
        control_group: controlGroup,
        expected_revision: z.int().nonnegative(),
        max_joint_speed: z.number().positive().nullish(),
      }),
      z.object({
        kind: z.literal("input"),
        id: operationId,
        input: jobInputSchema,
      }),
    ]),
  }),
  z.object({ kind: z.literal("heartbeat") }),
  z.object({ kind: z.literal("connect"), record: z.boolean() }),
  z.object({ kind: z.literal("disconnect") }),
  z.object({ kind: z.literal("disconnect_everyone") }),
  z.object({ kind: z.literal("cancel"), operationId }),
  z.object({
    kind: z.literal("send"),
    control_group: controlGroup,
    operationId,
    command: robotCommandSchema,
    expectedRevision: z.int().nonnegative().optional(),
    gripperOpening: z.number().min(0).max(1).optional(),
    demonstrationLabel,
  }),
  z.object({
    kind: z.literal("power"),
    control_group: controlGroup,
    waitForOutcome: z.boolean().optional(),
    action: z.enum([
      "enable",
      "disable",
      "disableImmediately",
      "clearFault",
      "approveRecovery",
      "stop",
    ]),
  }),
  z.object({
    kind: z.literal("preview"),
    control_group: controlGroup,
    pose: previewPoseSchema,
  }),
]);
export type ManualRequest = z.input<typeof manualRequest>;

export const viewerEvent = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("session"), id: z.uuid() }),
  z.object({ kind: z.literal("heartbeat") }),
  z.object({ kind: z.literal("connected"), connected: z.boolean() }),
  z.object({
    kind: z.literal("robot_connection"),
    connectedToRobot: z.boolean(),
  }),
  z.object({ kind: z.literal("state"), state: robotStateSchema }),
  z.object({ kind: z.literal("run"), run: liveRunSchema }),
  z.object({
    kind: z.literal("sequence"),
    sequence: jobRunSchema.nullable(),
  }),
]);
export type ViewerEvent = z.output<typeof viewerEvent>;
