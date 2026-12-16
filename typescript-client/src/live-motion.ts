import type {
  LiveMotionReceiptSchemaType,
  LiveMotionRequestSchemaType,
  LivePoseSchemaType,
} from "./generated/api-schemas.js";

export type LiveMotionInput =
  | Omit<
      Extract<LiveMotionRequestSchemaType, { kind: "open" }>,
      "server_instance_id"
    >
  | Exclude<LiveMotionRequestSchemaType, { kind: "open" }>;

export interface LiveMotion {
  /** Replace any pending target. Supply fresh input while the operator is active. */
  update(target: LivePoseSchemaType): void;
  /** Discard pending targets and release the arm, even during opening. */
  finish(): Promise<void>;
}

export interface LiveMotionOptions {
  arm: string;
  expectedRevision: number;
  maxJointSpeed?: number | undefined;
  onError(error: unknown): void;
}

/** Share latest-only target delivery between direct clients and browser relays. */
export function createLiveMotion(
  send: (input: LiveMotionInput) => Promise<LiveMotionReceiptSchemaType>,
  options: LiveMotionOptions,
): LiveMotion {
  let latest: LivePoseSchemaType | undefined;
  let sequence = 0;
  let sending = false;
  let release: Promise<void> | undefined;
  const opening = send({
    kind: "open",
    arm: options.arm,
    expected_revision: options.expectedRevision,
    max_joint_speed: options.maxJointSpeed,
  });
  function finish(): Promise<void> {
    latest = undefined;
    release ??= opening.then(async ({ motion_id }) => {
      await send({ kind: "finish", motion_id });
    });
    return release;
  }
  async function drain() {
    sending = true;
    try {
      const { motion_id } = await opening;
      while (latest && !release) {
        const target = latest;
        latest = undefined;
        await send({ kind: "update", motion_id, sequence: ++sequence, target });
      }
    } catch (error) {
      if (!release) {
        void finish().catch(() => {});
        options.onError(error);
      }
    } finally {
      sending = false;
    }
  }
  void drain();
  return {
    update(target) {
      if (release) return;
      latest = target;
      if (!sending) void drain();
    },
    finish,
  };
}
