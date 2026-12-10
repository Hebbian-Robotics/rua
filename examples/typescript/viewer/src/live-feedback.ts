import type { ArmState } from "hebbian-rua";

type FeedbackSample = Pick<ArmState, "arm" | "sampled_unix_nano">;
type ObservedSample = { timestamp: string; receivedAt: number };

const LIVE_COMMAND_FEEDBACK_MILLISECONDS = 500;
const STATE_UPDATE_MILLISECONDS = 2_000;

export function createFeedbackTracker(
  now: () => number = () => performance.now(),
) {
  let lastStateAt = -Infinity;
  let samples = new Map<string, ObservedSample>();

  return {
    observe(arms: readonly FeedbackSample[]) {
      lastStateAt = now();
      const currentSamples = new Map<string, ObservedSample>();
      for (const { arm, sampled_unix_nano: timestamp } of arms) {
        if (timestamp === null) continue;
        const previous = samples.get(arm);
        currentSamples.set(
          arm,
          previous?.timestamp === timestamp
            ? previous
            : { timestamp, receivedAt: lastStateAt },
        );
      }
      samples = currentSamples;
    },
    reset() {
      lastStateAt = -Infinity;
      samples.clear();
    },
    receivingState() {
      return now() - lastStateAt < STATE_UPDATE_MILLISECONDS;
    },
    hasRecentSample(
      arm: string,
      maximumAge = LIVE_COMMAND_FEEDBACK_MILLISECONDS,
    ) {
      const sample = samples.get(arm);
      return sample !== undefined && now() - sample.receivedAt < maximumAge;
    },
  };
}

export const viewerFeedback = createFeedbackTracker();
