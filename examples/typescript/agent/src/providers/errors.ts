import Anthropic from "@anthropic-ai/sdk";
import { ApiError as GeminiApiError } from "@google/genai";
import OpenAI from "openai";

export class ProviderResponseError extends Error {
  override name = "ProviderResponseError";
}

export function isProviderError(error: unknown): boolean {
  return (
    error instanceof Anthropic.APIError ||
    error instanceof OpenAI.APIError ||
    error instanceof GeminiApiError ||
    error instanceof ProviderResponseError
  );
}
