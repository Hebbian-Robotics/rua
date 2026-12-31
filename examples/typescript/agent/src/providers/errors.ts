import Anthropic from "@anthropic-ai/sdk";
import { ApiError as GeminiApiError } from "@google/genai";
import OpenAI from "openai";

import type { TokenUsage } from "./types.js";

export class ProviderResponseError extends Error {
  override name = "ProviderResponseError";

  constructor(
    message: string,
    readonly usage: TokenUsage | null,
  ) {
    super(message);
  }
}

export function isProviderError(error: unknown): boolean {
  return (
    error instanceof Anthropic.APIError ||
    error instanceof OpenAI.APIError ||
    error instanceof GeminiApiError ||
    error instanceof ProviderResponseError
  );
}
