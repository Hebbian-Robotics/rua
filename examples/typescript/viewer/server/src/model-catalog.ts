import {
  DEFAULT_OPENAI_MODEL,
  PROVIDERS,
} from "../../../agent/src/providers/types.js";
import type { Provider } from "../../shared/run-api.js";

// WHY: Chat Completions models depend on the server at OPENAI_BASE_URL, so there
// are no presets to offer. Run that provider from the agent CLI instead.
type ViewerProvider = Exclude<Provider, "openai_chat">;
export const VIEWER_PROVIDERS = PROVIDERS.filter(
  (provider): provider is ViewerProvider => provider !== "openai_chat",
);

export const viewerModelCatalog = {
  openai: {
    label: "OpenAI",
    models: [
      { id: DEFAULT_OPENAI_MODEL, label: "GPT-6.3 Astra" },
      { id: "gpt-6.2-astra", label: "GPT-6.2 Astra" },
      { id: "gpt-6-astra", label: "GPT-6 Astra" },
    ],
  },
  gemini: {
    label: "Gemini",
    models: [
      { id: "gemini-4-neon", label: "Gemini 4 Neon" },
      { id: "gemini-4-hydrogen", label: "Gemini 4 Hydrogen" },
      { id: "gemini-4-carbon", label: "Gemini 4 Carbon" },
    ],
  },
  anthropic: {
    label: "Anthropic",
    models: [
      { id: "claude-fable-5-2", label: "Claude Fable 5.2" },
      { id: "claude-opus-5-5", label: "Claude Opus 5.5" },
    ],
  },
} satisfies Record<
  ViewerProvider,
  { label: string; models: { id: string; label: string }[] }
>;
