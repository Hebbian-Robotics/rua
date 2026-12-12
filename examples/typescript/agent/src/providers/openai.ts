import { randomUUID } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import type { RobotToolResult } from "hebbian-rua";
import OpenAI from "openai";
import type {
  FunctionTool,
  Response,
  ResponseCreateParamsNonStreaming,
  ResponseInputContent,
  ResponseInputItem,
} from "openai/resources/responses/responses";
import { OpenAIResponseError } from "./errors.js";
import {
  type ConversationSettings,
  encodedJpeg,
  type ModelConversation,
  type ModelRefusal,
  type ModelTurn,
  type Observation,
  observationImages,
  parsedJsonArguments,
  type TokenUsage,
} from "./types.js";

export function openaiUsage(response: Response): TokenUsage | null {
  const { usage, service_tier: serviceTier } = response;
  if (!usage) return null;
  return {
    model: response.model,
    inputTokens: usage.input_tokens,
    cachedInputTokens: usage.input_tokens_details.cached_tokens,
    outputTokens: usage.output_tokens,
    reasoningTokens: usage.output_tokens_details.reasoning_tokens,
    cacheWriteTokens: usage.input_tokens_details.cache_write_tokens ?? 0,
    ...(serviceTier && serviceTier !== "auto"
      ? { priceContext: { service_tier: serviceTier } }
      : {}),
  };
}

export function openaiTurn(response: Response): ModelTurn | ModelRefusal {
  if (
    response.status === "failed" ||
    response.status === "incomplete" ||
    response.status === "cancelled"
  ) {
    const detail = response.incomplete_details ?? response.error;
    throw new OpenAIResponseError(
      `OpenAI response ${response.status}: ${JSON.stringify(detail)}`,
    );
  }
  const usage = openaiUsage(response);
  const toolCalls = response.output.flatMap((item) =>
    item.type === "function_call"
      ? [
          {
            id: item.call_id,
            name: item.name,
            arguments: parsedJsonArguments(item.arguments),
          },
        ]
      : [],
  );
  const refused = response.output.some(
    (item) =>
      item.type === "message" &&
      item.content.some((part) => part.type === "refusal"),
  );
  if (refused && toolCalls.length === 0) return { kind: "refusal", usage };
  return {
    kind: "turn",
    toolCalls,
    reasoningSummaries: response.output.flatMap((item) =>
      item.type === "reasoning" ? item.summary.map((part) => part.text) : [],
    ),
    usage,
  };
}

function observationMessage(observation: Observation): ResponseInputItem {
  const content: ResponseInputContent[] = [
    ...observationImages(observation).flatMap(
      ({ label, jpeg }): ResponseInputContent[] => [
        { type: "input_text", text: label },
        {
          type: "input_image",
          image_url: `data:image/jpeg;base64,${encodedJpeg(jpeg)}`,
          detail: "auto",
        },
      ],
    ),
    { type: "input_text", text: observation.text },
  ];
  return { role: "user", content };
}

// CONSTRAINT: Responses history is chained by response ID; dropping old observation images
// would require resending the history.
export class OpenAIConversation implements ModelConversation {
  private readonly client: OpenAI;
  private readonly settings: ConversationSettings;
  private readonly tools: FunctionTool[];
  private previousResponseId: string | null = null;
  // WHY: Routes every turn of this run to the same cache; the prefix is already stable.
  private readonly promptCacheKey = `hebbian-agent-${randomUUID()}`;
  private pendingInput: ResponseInputItem[];

  constructor(settings: ConversationSettings, client?: OpenAI) {
    this.client =
      client ??
      new OpenAI({
        apiKey: settings.apiKey,
      });
    this.settings = settings;
    this.tools = settings.tools.map((tool) => ({
      type: "function",
      name: tool.name,
      description: tool.description,
      parameters: tool.parametersSchema,
      // CONSTRAINT: Strict mode needs every property required; the loop validates.
      strict: false,
    }));
    this.pendingInput = [observationMessage(settings.firstObservation)];
  }

  async nextTurn(signal?: AbortSignal): Promise<ModelTurn | ModelRefusal> {
    const { reasoningEffort } = this.settings;
    const request: ResponseCreateParamsNonStreaming = {
      model: this.settings.model,
      // CONSTRAINT: Instructions do not carry over a previous_response_id chain.
      instructions: this.settings.systemPrompt,
      input: this.pendingInput,
      tools: this.tools,
      ...(this.previousResponseId === null
        ? {}
        : { previous_response_id: this.previousResponseId }),
      // CONSTRAINT: The server keeps the history and its reasoning items for previous_response_id.
      store: true,
      context_management: [{ type: "compaction" }],
      prompt_cache_key: this.promptCacheKey,
      ...(reasoningEffort === "persistent"
        ? {}
        : { reasoning: { effort: reasoningEffort, summary: "auto" } }),
      // CONSTRAINT: Standard omits the field, leaving the project's default tier.
      ...(this.settings.inferenceMode === "fast" ||
      this.settings.inferenceMode === "ultrafast"
        ? { service_tier: this.settings.inferenceMode }
        : {}),
    };
    const persistentRequest =
      reasoningEffort === "persistent"
        ? {
            ...request,
            background: true,
            tools: [...this.tools, { type: "clock" }],
            reasoning: {
              summary: "auto",
              experimental: { persistent: { deadline: "24h" } },
            },
          }
        : null;
    // CONSTRAINT: The pinned SDK does not yet type the beta clock and deadline fields.
    let response =
      persistentRequest === null
        ? await this.client.responses.create(request, { signal })
        : await this.client.post<Response>("/responses", {
            body: persistentRequest,
            signal,
          });
    try {
      while (
        response.status === "queued" ||
        response.status === "in_progress"
      ) {
        await delay(1000, undefined, { signal });
        response = await this.client.responses.retrieve(response.id, {
          signal,
        });
      }
    } finally {
      if (response.status === "queued" || response.status === "in_progress")
        await this.client.responses
          .cancel(response.id, { timeout: 5000, maxRetries: 0 })
          .catch(() => undefined);
    }
    signal?.throwIfAborted();
    const turn = openaiTurn(response);
    this.previousResponseId = response.id;
    this.pendingInput = [];
    return {
      ...turn,
      exchange: {
        responseId: response.id,
        input: persistentRequest ?? request,
        output: response,
      },
    };
  }

  addToolResults(results: RobotToolResult[], observation?: Observation): void {
    // CONSTRAINT: The output has no error flag; the text says rejected or invalid.
    for (const result of results)
      this.pendingInput.push({
        type: "function_call_output",
        call_id: result.call.id,
        output: result.text,
      });
    for (const result of results) {
      if (result.cameras && Object.keys(result.cameras).length > 0)
        this.addObservation({
          text: `Images requested by tool call ${result.call.id}.\n${result.text}`,
          cameras: result.cameras,
        });
    }
    if (observation) this.addObservation(observation);
  }

  addObservation(observation: Observation): void {
    this.pendingInput.push(observationMessage(observation));
  }
}
