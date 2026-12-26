import type { ControlGroupState } from "hebbian-rua";

type FeedbackSample = Pick<
  ControlGroupState,
  "control_group" | "sampled_unix_nano"
>;
type ObservedSample = { timestamp: string; receivedAt: number };

const LIVE_COMMAND_FEEDBACK_MILLISECONDS = 500;
const STATE_UPDATE_MILLISECONDS = 2_000;

export function createFeedbackTracker(
  now: () => number = () => performance.now(),
) {
  let lastStateAt = -Infinity;
  let samples = new Map<string, ObservedSample>();

  return {
    observe(control_groups: readonly FeedbackSample[]) {
      lastStateAt = now();
      const currentSamples = new Map<string, ObservedSample>();
      for (const {
        control_group,
        sampled_unix_nano: timestamp,
      } of control_groups) {
        if (timestamp === null) continue;
        const previous = samples.get(control_group);
        currentSamples.set(
          control_group,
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
      control_group: string,
      maximumAge = LIVE_COMMAND_FEEDBACK_MILLISECONDS,
    ) {
      const sample = samples.get(control_group);
      return sample !== undefined && now() - sample.receivedAt < maximumAge;
    },
  };
}

export const viewerFeedback = createFeedbackTracker();
