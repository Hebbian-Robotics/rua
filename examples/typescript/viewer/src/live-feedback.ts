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
    observe(controlGroups: readonly FeedbackSample[]) {
      lastStateAt = now();
      const currentSamples = new Map<string, ObservedSample>();
      for (const {
        control_group: controlGroup,
        sampled_unix_nano: timestamp,
      } of controlGroups) {
        if (timestamp === null) continue;
        const previous = samples.get(controlGroup);
        currentSamples.set(
          controlGroup,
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
      controlGroup: string,
      maximumAge = LIVE_COMMAND_FEEDBACK_MILLISECONDS,
    ) {
      const sample = samples.get(controlGroup);
      return sample !== undefined && now() - sample.receivedAt < maximumAge;
    },
  };
}

export const viewerFeedback = createFeedbackTracker();
