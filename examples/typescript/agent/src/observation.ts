import {
  type RobotObservation,
  type RobotToolResult,
  robotStateSchema,
} from "hebbian-rua";
import { type RunEnvironment, reportEvent } from "./environment.js";
import type { Observation } from "./providers/types.js";
import { isProgressTool } from "./tools.js";
import { KIND_ATTRIBUTE } from "./tracing.js";

export interface RevisedObservation {
  observation: Observation;
  revisions: Record<string, number>;
}

export function cameraNames(cameras: string | undefined): string[] {
  if (cameras === undefined) return [];
  const names = cameras
    .split(",")
    .map((name) => name.trim())
    .filter((name) => name !== "");
  if (new Set(names).size !== names.length)
    throw new Error(`Camera names repeat: ${cameras}`);
  return names;
}

export function reuseBatchObservation(results: RobotToolResult[]): {
  captured?: RobotObservation;
  results: RobotToolResult[];
} {
  let observationIndex: number | undefined;
  for (const [index, result] of results.entries()) {
    const name = result.call.name;
    if (name === "preview_pose" || isProgressTool(name)) continue;
    if (name !== "observe_robot") return { results };
    if (result.isError || result.jobImages) continue;
    if (observationIndex !== undefined) return { results };
    observationIndex = index;
  }
  const observation =
    observationIndex === undefined ? undefined : results[observationIndex];
  if (observation === undefined) return { results };
  const parsed = robotStateSchema.safeParse(observation.data);
  if (!parsed.success) return { results };

  return {
    captured: {
      data: parsed.data,
      text: observation.text,
      cameras: observation.cameras ?? {},
      revisions: Object.fromEntries(
        parsed.data.control_groups.map((control_group) => [
          control_group.control_group,
          control_group.revision,
        ]),
      ),
    },
    results: results.map((result, index) =>
      index === observationIndex
        ? { ...result, text: "ok", data: "ok", cameras: {} }
        : result,
    ),
  };
}

export async function observe(
  environment: RunEnvironment,
  note: string,
  alreadyCaptured?: RobotObservation,
): Promise<RevisedObservation> {
  const { robot, withSpan, progress } = environment;
  const captured = await withSpan(
    "observe_robot",
    {
      [KIND_ATTRIBUTE]: "observe_robot",
      "hebbian.control_group": environment.control_group,
      "hebbian.cameras": environment.cameras.join(","),
      "hebbian.observation.note": note,
      "hebbian.progress": progress.viewerSnapshot(),
    },
    () =>
      alreadyCaptured
        ? Promise.resolve({
            ...alreadyCaptured,
            text: [note, alreadyCaptured.text].join("\n"),
          })
        : robot.observeWhenReady({ note }),
  );
  reportEvent(environment.connection, {
    type: "observation",
    text: captured.text,
    cameras: Object.fromEntries(
      Object.entries(captured.cameras).map(([name, jpeg]) => [
        name,
        Buffer.from(jpeg).toString("base64"),
      ]),
    ),
  });
  return {
    observation: { text: captured.text, cameras: captured.cameras },
    revisions: captured.revisions,
  };
}
