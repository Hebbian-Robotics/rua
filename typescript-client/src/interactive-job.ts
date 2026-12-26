import type {
  JobInputSchemaType,
  LivePoseSchemaType,
} from "./generated/api-schemas.js";

export type InteractiveRequest =
  | {
      kind: "start";
      control_group: string;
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
  control_group: string;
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
  let closed = false;
  let release: Promise<void> | undefined;
  const id = send({
    kind: "start",
    control_group: options.control_group,
    expected_revision: options.expectedRevision,
    max_joint_speed: options.maxJointSpeed,
  });
  let holding: Promise<void> | undefined;
  function finish(): Promise<void> {
    closed = true;
    latest = undefined;
    release ??= id
      .then(async (id) => {
        await send({ kind: "input", id, input: { kind: "finish" } });
      })
      .catch((error: unknown) => {
        release = undefined;
        throw error;
      });
    return release;
  }
  function fail(error: unknown) {
    if (closed) return;
    void finish().catch(() => {});
    options.onError(error);
  }
  async function drain() {
    try {
      const run = await id;
      while (latest && !closed && !holding) {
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
      if (closed) return;
      latest = target;
      if (!sending && !holding) sending = drain();
    },
    hold() {
      latest = undefined;
      if (closed) return finish();
      holding ??= Promise.all([id, sending])
        .then(async ([id]) => {
          if (closed) return;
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
