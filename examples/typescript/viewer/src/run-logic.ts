import type { ControlGroupState } from "hebbian-rua";
import { match } from "ts-pattern";
import {
  type InferenceMode,
  PROVIDER_INFERENCE_MODES,
  type Provider,
  type ReasoningEffort,
  unsupportedInferenceMode,
  unsupportedReasoningEffort,
} from "../../agent/src/providers/types.js";
import { isRunActive, type Run, type RunRequest } from "../shared/run-api.js";

export { isRunActive, type Run, type RunRequest };

type RunState =
  | "running"
  | "stopping"
  | "completed"
  | "incomplete"
  | "failed"
  | "stopped"
  | "interrupted";

const MILLISECONDS_PER_SECOND = 1000;

function runState(run: Run): RunState {
  return match(run.phase)
    .with({ state: "running" }, () => "running" as const)
    .with({ state: "stopping" }, () => "stopping" as const)
    .with({ state: "ended" }, ({ outcome }) => outcome.kind)
    .exhaustive();
}

export function isRunControlGroupEnabled(
  mode: ControlGroupState["mode"],
): boolean {
  return mode === "holding" || mode === "moving";
}

export function defaultRunControlGroups(
  controlGroups: readonly Pick<ControlGroupState, "control_group" | "mode">[],
): string[] {
  return controlGroups
    .filter(({ mode }) => isRunControlGroupEnabled(mode))
    .map(({ control_group: controlGroup }) => controlGroup);
}

export interface RunFormValues {
  task: string;
  controlGroup: string;
  controlGroups?: string[];
  cameras: string;
  provider: Provider | "";
  model: string;
  reasoningEffort: ReasoningEffort;
  inferenceMode: InferenceMode;
}

const INFERENCE_MODE_LABELS: Record<InferenceMode, string> = {
  standard: "Standard",
  fast: "Fast",
  ultrafast: "Ultrafast",
};

export function inferenceModeOptions(
  provider: Provider | undefined,
): { value: InferenceMode; label: string }[] {
  const modes: readonly InferenceMode[] = provider
    ? PROVIDER_INFERENCE_MODES[provider]
    : ["standard"];
  return modes.map((value) => ({
    value,
    label:
      provider === "gemini" && value === "fast"
        ? "Priority"
        : INFERENCE_MODE_LABELS[value],
  }));
}

export type StartDecision =
  | { kind: "allowed"; request: RunRequest }
  | { kind: "blocked"; reason: string };

export function decideStart(
  form: RunFormValues,
  run: Run | null,
  controlGroupNames: string[],
  startPending: boolean,
): StartDecision {
  if (startPending) return { kind: "blocked", reason: "Starting the run…" };
  if (run !== null && isRunActive(run))
    return {
      kind: "blocked",
      reason: `A run is ${runState(run)}: ${run.request.task}`,
    };
  if (form.task.trim() === "")
    return { kind: "blocked", reason: "Describe the task first." };
  if (!controlGroupNames.includes(form.controlGroup))
    return {
      kind: "blocked",
      reason:
        controlGroupNames.length === 0
          ? "Waiting for the robot's control groups."
          : "Choose a control group.",
    };
  if (form.controlGroups?.some((name) => !controlGroupNames.includes(name)))
    return {
      kind: "blocked",
      reason: "Wait for all selected control groups to connect.",
    };
  if (!form.provider)
    return { kind: "blocked", reason: "Choose a model provider." };
  if (!form.model.trim()) return { kind: "blocked", reason: "Choose a model." };
  const request = buildRunRequest({ ...form, provider: form.provider });
  const { provider, model } = request.settings;
  const settingsProblem =
    unsupportedReasoningEffort(provider, model, form.reasoningEffort) ??
    unsupportedInferenceMode(provider, model, form.inferenceMode);
  if (settingsProblem !== null)
    return { kind: "blocked", reason: settingsProblem };
  return { kind: "allowed", request };
}

function splitNames(names: string): string[] {
  return names
    .split(",")
    .map((name) => name.trim())
    .filter((name) => name !== "");
}

function buildRunRequest(
  form: RunFormValues & { provider: Provider },
): RunRequest {
  return {
    control_group: form.controlGroup,
    ...(form.controlGroups ? { control_groups: form.controlGroups } : {}),
    task: form.task.trim(),
    cameras: splitNames(form.cameras),
    settings: {
      provider: form.provider,
      model: form.model.trim(),
      reasoningEffort: form.reasoningEffort,
      inferenceMode: form.inferenceMode,
    },
  };
}

function formatElapsed(totalSeconds: number): string {
  const seconds = Math.max(0, Math.floor(totalSeconds));
  if (seconds < 60) return `${seconds} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60)
    return `${minutes} min ${String(seconds % 60).padStart(2, "0")} s`;
  return `${Math.floor(minutes / 60)} h ${String(minutes % 60).padStart(2, "0")} min`;
}

function elapsedSeconds(run: Run, nowSeconds: number): number | null {
  return match(run.phase)
    .with(
      { state: "running" },
      { state: "stopping" },
      ({ startedAt }) => nowSeconds - startedAt / MILLISECONDS_PER_SECOND,
    )
    .with({ state: "ended" }, ({ startedAt, endedAt }) =>
      startedAt === null
        ? null
        : (endedAt - startedAt) / MILLISECONDS_PER_SECOND,
    )
    .exhaustive();
}

export function runStatusLine(run: Run | null, nowSeconds: number): string {
  if (run === null) return "No run yet.";
  const elapsed = elapsedSeconds(run, nowSeconds);
  const label =
    run.phase.state === "ended" ? `Last run ${runState(run)}` : runState(run);
  return `${label}${elapsed === null ? "" : ` · ${formatElapsed(elapsed)}`}`;
}
