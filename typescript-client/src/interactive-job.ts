import type {
  JobInputSchemaType,
  LivePoseSchemaType,
} from "./generated/api-schemas.js";

export type InteractiveRequest =
  | {
      kind: "start";
      arm: string;
      expected_revision: number;
      max_joint_speed?: number | null | undefined;
    }
  | { kind: "input"; id: string; input: JobInputSchemaType };

export interface InteractiveJob {
  readonly id: Promise<string>;
  update(target: LivePoseSchemaType): void;
  hold(): Promise<void>;
  finish(): Promise<void>;
}

export interface InteractiveJobOptions {
  arm: string;
  expectedRevision: number;
  maxJointSpeed?: number | undefined;
  onError(error: unknown): void;
}

/** Deliver only the latest unsent target, preserving explicit hold boundaries. */
export function createInteractiveJob(
  send: (request: InteractiveRequest) => Promise<string>,
  options: InteractiveJobOptions,
): InteractiveJob {
  let latest: LivePoseSchemaType | undefined;
  let sequence = 0;
  let sending: Promise<void> | undefined;
  let release: Promise<void> | undefined;
  const id = send({
    kind: "start",
    arm: options.arm,
    expected_revision: options.expectedRevision,
    max_joint_speed: options.maxJointSpeed,
  });
  let holding: Promise<void> | undefined;
  function finish(): Promise<void> {
    latest = undefined;
    release ??= id.then(async (id) => {
      await send({ kind: "input", id, input: { kind: "finish" } });
    });
    return release;
  }
  function fail(error: unknown) {
    if (release) return;
    void finish().catch(() => {});
    options.onError(error);
  }
  async function drain() {
    try {
      const run = await id;
      while (latest && !release && !holding) {
        const target = latest;
        latest = undefined;
        await send({
          kind: "input",
          id: run,
          input: { kind: "target", sequence: ++sequence, target },
        });
      }
    } catch (error) {
      fail(error);
    } finally {
      sending = undefined;
    }
  }
  sending = drain();
  return {
    id,
    update(target) {
      if (release) return;
      latest = target;
      if (!sending && !holding) sending = drain();
    },
    hold() {
      latest = undefined;
      if (release) return release;
      holding ??= Promise.all([id, sending])
        .then(async ([id]) => {
          if (release) return;
          await send({
            kind: "input",
            id,
            input: { kind: "hold", sequence: ++sequence },
          });
        })
        .finally(() => {
          holding = undefined;
        });
      void holding.then(() => {
        if (latest && !sending) sending = drain();
      }, fail);
      return holding;
    },
    finish,
  };
}
