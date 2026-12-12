import { z } from "zod";
import {
  DEFAULT_INFERENCE_MODE,
  DEFAULT_REASONING_EFFORT,
} from "../../../../agent/src/providers/types.js";
import {
  inferenceModeSchema,
  motionLimitsSchema,
  providerSchema,
  reasoningEffortSchema,
} from "../../../shared/run-api.js";

export const cameraModeSchema = z.enum(["required", "optional", "off"]);

const agentRunOptionsSchema = z.object({
  reasoning: reasoningEffortSchema
    .catch(DEFAULT_REASONING_EFFORT)
    .default(DEFAULT_REASONING_EFFORT),
  preferredInferenceMode: inferenceModeSchema
    .catch(DEFAULT_INFERENCE_MODE)
    .default(DEFAULT_INFERENCE_MODE),
  cameras: z
    .record(z.string(), cameraModeSchema.catch("required"))
    .catch({})
    .default({}),
});

const VIEWER_PREFERENCES_KEY = "hebbian-viewer-preferences";

const preferencesSchema = z.object({
  version: z.literal(1),
  theme: z.enum(["system", "light", "dark"]).catch("system").default("system"),
  showTargetJoints: z.boolean().catch(true).default(true),
  showCommandedJoints: z.boolean().catch(false).default(false),
  showCameraLabels: z.boolean().catch(true).default(true),
  agentModelSelection: z
    .object({
      provider: providerSchema,
      model: z.string().min(1).nullable(),
      custom: z.literal(true).optional(),
    })
    .nullable()
    .catch(null)
    .default(null),
  agentRunOptions: agentRunOptionsSchema
    .catch(() => agentRunOptionsSchema.parse({}))
    .prefault({}),
  motionLimits: motionLimitsSchema.catch({}).default({}),
  recordWithControl: z.boolean().catch(true).default(true),
});

export type ViewerPreferences = z.output<typeof preferencesSchema>;
export type AgentRunOptions = ViewerPreferences["agentRunOptions"];
export type AgentModelSelection = ViewerPreferences["agentModelSelection"];
export type ViewerColorScheme = Exclude<ViewerPreferences["theme"], "system">;

export function defaultViewerPreferences(): ViewerPreferences {
  return preferencesSchema.parse({ version: 1 });
}

type PreferenceStorage = Pick<Storage, "getItem" | "setItem">;

export function readViewerPreferences(
  storage: PreferenceStorage,
): ViewerPreferences {
  try {
    const serialized = storage.getItem(VIEWER_PREFERENCES_KEY);
    if (serialized !== null) {
      const result = preferencesSchema.safeParse(JSON.parse(serialized));
      if (result.success) return result.data;
    }
  } catch {
    // WHY: Blocked storage or corrupt JSON falls back to defaults.
  }
  return defaultViewerPreferences();
}

// WHY: Keep preferences usable in memory when browser storage is unavailable.
export function writeViewerPreferences(
  storage: PreferenceStorage,
  preferences: ViewerPreferences,
): void {
  try {
    storage.setItem(VIEWER_PREFERENCES_KEY, JSON.stringify(preferences));
  } catch {
    // WHY: Private browsing or a full storage quota need not prevent using the viewer.
  }
}
