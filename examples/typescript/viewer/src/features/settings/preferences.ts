import { z } from "zod";
import {
  readBrowserStorageItemIfAvailable,
  writeBrowserStorageItemIfAvailable,
} from "@/lib/browser-storage.js";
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

// WHY: Keep cameras disabled when loading an older saved "off" setting.
const cameraEnabledSchema = z.preprocess(
  (value) => (value === "off" ? false : value),
  z.boolean().catch(true),
);

const agentRunOptionsSchema = z.object({
  reasoning: reasoningEffortSchema
    .catch(DEFAULT_REASONING_EFFORT)
    .default(DEFAULT_REASONING_EFFORT),
  preferredInferenceMode: inferenceModeSchema
    .catch(DEFAULT_INFERENCE_MODE)
    .default(DEFAULT_INFERENCE_MODE),
  cameras: z.record(z.string(), cameraEnabledSchema).catch({}).default({}),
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

export function readViewerPreferencesOrDefault(
  storage: PreferenceStorage,
): ViewerPreferences {
  const serialized = readBrowserStorageItemIfAvailable(
    storage,
    VIEWER_PREFERENCES_KEY,
  );
  if (serialized !== null) {
    try {
      const result = preferencesSchema.safeParse(JSON.parse(serialized));
      if (result.success) return result.data;
    } catch {
      return defaultViewerPreferences();
    }
  }
  return defaultViewerPreferences();
}

export function writeViewerPreferencesIfAvailable(
  storage: PreferenceStorage,
  preferences: ViewerPreferences,
): void {
  writeBrowserStorageItemIfAvailable(
    storage,
    VIEWER_PREFERENCES_KEY,
    JSON.stringify(preferences),
  );
}
