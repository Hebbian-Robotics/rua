import { expect, test } from "vitest";
import {
  readViewerPreferencesOrDefault,
  writeViewerPreferencesIfAvailable,
} from "../src/features/settings/preferences.js";

function storage(
  initial: Record<string, string> = {},
): Pick<Storage, "getItem" | "setItem"> {
  const entries = new Map(Object.entries(initial));
  return {
    getItem: (key) => entries.get(key) ?? null,
    setItem: (key, value) => {
      entries.set(key, value);
    },
  };
}

test("viewer preferences follow the system theme and hide commanded joints by default", () => {
  expect(readViewerPreferencesOrDefault(storage())).toEqual({
    version: 1,
    motionLimits: {},
    theme: "system",
    showTargetJoints: true,
    showCommandedJoints: false,
    showCameraLabels: true,
    agentModelSelection: null,
    agentRunOptions: {
      reasoning: "high",
      preferredInferenceMode: "standard",
      cameras: {},
    },
    recordWithControl: true,
  });
});

test("saved preferences are shared and invalid or missing values get safe defaults", () => {
  const preferencesStorage = storage();
  const preferences = {
    version: 1 as const,
    theme: "light" as const,
    showTargetJoints: false,
    showCommandedJoints: true,
    showCameraLabels: false,
    agentModelSelection: {
      provider: "gemini" as const,
      model: "gemini-4-hydrogen",
    },
    agentRunOptions: {
      reasoning: "low" as const,
      preferredInferenceMode: "fast" as const,
      cameras: { overhead: "optional" as const, wrist: "off" as const },
    },
    motionLimits: {
      max_joint_speed: 0.55,
      max_joint_acceleration: 2,
      max_joint_jerk: 40,
    },
    recordWithControl: false,
  };
  writeViewerPreferencesIfAvailable(preferencesStorage, preferences);
  expect(readViewerPreferencesOrDefault(preferencesStorage)).toEqual(
    preferences,
  );
  const invalidStorage = storage({
    "hebbian-viewer-preferences": JSON.stringify({
      version: 1,
      theme: "light",
      showTargetJoints: "yes",
      showCommandedJoints: "yes",
      showCameraLabels: false,
      agentRunOptions: {
        reasoning: "low",
        preferredInferenceMode: "fast",
        cameras: { overhead: "optional" },
      },
      motionLimits: { max_joint_speed: 0.55 },
      recordWithControl: false,
    }),
  });
  expect(readViewerPreferencesOrDefault(invalidStorage)).toEqual({
    version: 1,
    theme: "light",
    showTargetJoints: true,
    showCommandedJoints: false,
    showCameraLabels: false,
    agentModelSelection: null,
    agentRunOptions: {
      reasoning: "low",
      preferredInferenceMode: "fast",
      cameras: { overhead: "optional" },
    },
    motionLimits: { max_joint_speed: 0.55 },
    recordWithControl: false,
  });
});

test("unavailable or corrupt storage does not prevent opening the viewer", () => {
  const unavailable = {
    getItem: () => {
      throw new Error("blocked");
    },
    setItem: () => {
      throw new Error("blocked");
    },
  };
  const preferences = readViewerPreferencesOrDefault(unavailable);
  expect(preferences.showTargetJoints).toBe(true);
  expect(() =>
    writeViewerPreferencesIfAvailable(unavailable, preferences),
  ).not.toThrow();
  expect(
    readViewerPreferencesOrDefault(
      storage({ "hebbian-viewer-preferences": "{" }),
    ).theme,
  ).toBe("system");
});
