import { type ArmState, type CommandAnswer, newOperationId } from "hebbian-rua";
import { createActor } from "xstate";
import { errorMessage } from "./errors.js";
import { createLatestOnly } from "./lib/latest-only.js";
import { STALE_FEEDBACK_SECONDS } from "./live-feedback.js";
import { createLivePoseFollowMachine } from "./live-pose-follow-machine.js";
import { armMotion, manualLease } from "./manual-lease.js";

export type FollowArm = Pick<ArmState, "arm" | "mode"> & {
  sampled_unix_nano?: string | null;
};

// CONSTRAINT: The station ends a stream that gets no goal for `stream_goal_timeout_seconds`
// (0.5 s). A held drag has nothing new to say once the arm catches up, so the
// newest goal is repeated well inside that deadline to keep the stream open.
const GOAL_KEEPALIVE_MILLISECONDS = 200;
const GOAL_REFUSALS_FOLLOW_SURVIVES: ReadonlySet<string> = new Set([
  "stream_ended",
  "invalid_target",
  "unreachable",
]);

export function createLivePoseFollow(
  getArm: () => FollowArm | undefined,
  report: (message: string) => void,
  getJointSpeed: () => number | undefined = () => undefined,
  onDisarmed: () => void = () => {},
) {
  const lifecycle = createActor(
    createLivePoseFollowMachine(stopMotion, finishMotion),
  ).start();
  let stream: {
    arm: string;
    operationId: string;
    nextGoalSequence: number;
    lifetime: AbortController;
    admission: Promise<CommandAnswer>;
  } | null = null;
  let releasing: {
    lifetime: AbortController;
    completion: Promise<void>;
  } | null = null;
  let newestGoal: { arm: string; joints: number[] } | null = null;
  let keepAlive: ReturnType<typeof setInterval> | null = null;
  // INVARIANT: Bumped when streaming ends: an answer from an older epoch is ignored.
  let epoch = 0;

  const isFollowing = () =>
    lifecycle.getSnapshot().matches({ control: "armed", pointer: "dragging" });

  const latestGoal = createLatestOnly<{ arm: string; joints: number[] }>(
    async (goal) => {
      const goalEpoch = epoch;
      if (releasing) await releasing.completion;
      if (goalEpoch !== epoch) return;
      const arm = getArm();
      if (!isFollowing() || !arm) return;
      if (goal.arm !== arm.arm) {
        disarm("Follow stopped: the selected arm changed.");
        return;
      }
      if (stream !== null && stream.arm !== arm.arm) {
        disarm("Follow stopped: the selected arm changed.");
        return;
      }
      const mode = arm.mode;
      if (mode !== "holding" && !(stream !== null && mode === "moving")) return;
      if (
        arm.sampled_unix_nano != null &&
        Date.now() / 1000 - Number(arm.sampled_unix_nano) / 1e9 >
          STALE_FEEDBACK_SECONDS
      ) {
        disarm("Follow stopped: robot feedback is stale.");
        return;
      }
      const sentInEpoch = epoch;
      const existingStream = stream;
      const operation = existingStream ?? startStream();
      function startStream() {
        const operationId = newOperationId();
        const lifetime = new AbortController();
        return {
          arm: goal.arm,
          operationId,
          nextGoalSequence: 1,
          lifetime,
          admission: armMotion(
            goal.arm,
            lifetime.signal,
            operationId,
          ).streamJoints(goal.joints, undefined, getJointSpeed()),
        };
      }
      stream = operation;
      const answer = await (existingStream
        ? manualLease.updateStreamGoal(
            operation.operationId,
            {
              sequence: operation.nextGoalSequence++,
              joints: goal.joints,
            },
            operation.lifetime.signal,
          )
        : operation.admission
      ).catch((error: unknown) => {
        if (sentInEpoch !== epoch) return null;
        throw error;
      });
      if (sentInEpoch !== epoch || answer === null) return;
      if (answer.status === "refused") {
        // WHY: The goal or the stream ended, but follow itself can go on: the next
        // goal the drag produces starts a new stream. Anything else (a lost
        // lease, an interlock, a disabled arm) is not the drag's to retry.
        if (!GOAL_REFUSALS_FOLLOW_SURVIVES.has(answer.reason))
          throw new Error(answer.detail);
        endStream();
        report(`Follow paused: ${answer.detail}. Keep dragging to continue.`);
        return;
      }
      const record = answer.records[0]?.record;
      if (!record) throw new Error("The server accepted no stream");
      keepAlive ??= setInterval(() => {
        if (isFollowing() && newestGoal) latestGoal.push(newestGoal);
      }, GOAL_KEEPALIVE_MILLISECONDS);
      report(
        "Following the reachable preview. Release the drag to stop and hold.",
      );
    },
    (error) => disarm(`Follow stopped: ${errorMessage(error)}`),
  );

  function takeStream() {
    if (keepAlive !== null) clearInterval(keepAlive);
    keepAlive = null;
    const operation = stream;
    stream = null;
    return operation;
  }

  function endStream(): void {
    takeStream()?.lifetime.abort();
  }

  function stopMotion(): void {
    epoch += 1;
    latestGoal.cancel();
    endStream();
    releasing?.lifetime.abort();
  }

  function finishMotion(): void {
    epoch += 1;
    latestGoal.cancel();
    const operation = takeStream();
    if (!operation) return;
    const { lifetime } = operation;
    if (getArm()?.arm !== operation.arm) {
      lifetime.abort();
      return;
    }
    const completion = operation.admission
      .then(async (admission) => {
        if (lifetime.signal.aborted || admission.status === "refused") return;
        const answer = await manualLease.finishStream(
          operation.operationId,
          lifetime.signal,
        );
        if (answer.status === "refused" && answer.reason !== "stream_ended")
          throw new Error(answer.detail);
      })
      .catch((error: unknown) => {
        if (lifetime.signal.aborted) return;
        lifetime.abort();
        disarm(`Could not finish follow: ${errorMessage(error)}`);
      })
      .finally(() => {
        if (releasing?.lifetime === lifetime) releasing = null;
      });
    releasing = { lifetime, completion };
  }

  function disarm(reason: string): void {
    lifecycle.send({ type: "DISABLE" });
    report(reason);
    onDisarmed();
  }

  function suspend(): void {
    if (lifecycle.getSnapshot().matches({ control: "armed" }))
      disarm("Follow stopped: the viewer lost focus.");
    lifecycle.send({ type: "DRAG_END" });
  }
  window.addEventListener("blur", suspend);
  function onVisibilityChange(): void {
    if (document.hidden) suspend();
  }
  document.addEventListener("visibilitychange", onVisibilityChange);

  return {
    destroy(): void {
      window.removeEventListener("blur", suspend);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      lifecycle.send({ type: "STOP" });
      lifecycle.stop();
    },
    setEnabled(value: boolean): void {
      lifecycle.send({ type: value ? "ENABLE" : "DISABLE" });
      if (value)
        report(
          "Follow mode armed. Drag a reachable goal to move. Release to stop.",
        );
    },
    setDragging(value: boolean): void {
      lifecycle.send({ type: value ? "DRAG_START" : "DRAG_END" });
    },
    setGoal(joints: number[] | null): void {
      const arm = getArm();
      newestGoal = joints && arm ? { arm: arm.arm, joints } : null;
      if (!newestGoal) {
        lifecycle.send({ type: "STOP" });
        return;
      }
      if (isFollowing()) latestGoal.push(newestGoal);
    },
    disarm,
    stop: () => lifecycle.send({ type: "STOP" }),
  };
}
