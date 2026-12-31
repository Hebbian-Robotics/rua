import type { RobotToolResult } from "hebbian-rua";
import OpenAI from "openai";
import type {
  ChatCompletion,
  ChatCompletionContentPart,
  ChatCompletionCreateParamsNonStreaming,
  ChatCompletionFunctionTool,
  ChatCompletionMessageParam,
} from "openai/resources/chat/completions";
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

export function openaiChatUsage(completion: ChatCompletion): TokenUsage | null {
  const { usage } = completion;
  if (!usage) return null;
  return {
    model: completion.model,
    inputTokens: usage.prompt_tokens,
    cachedInputTokens: usage.prompt_tokens_details?.cached_tokens ?? 0,
    outputTokens: usage.completion_tokens,
    reasoningTokens: usage.completion_tokens_details?.reasoning_tokens ?? 0,
    cacheWriteTokens: 0,
  };
}

export function openaiChatTurn(
  completion: ChatCompletion,
): ModelTurn | ModelRefusal {
  const [choice, ...extra] = completion.choices;
  if (choice === undefined || extra.length > 0)
    throw new OpenAIResponseError(
      `Expected one completion choice, got ${completion.choices.length}`,
    );
  const usage = openaiChatUsage(completion);
  if (choice.finish_reason === "content_filter" || choice.message.refusal)
    return { kind: "refusal", usage };
  // WHY: Many compatible servers report "stop" even when the reply has tool calls.
  if (choice.finish_reason !== "tool_calls" && choice.finish_reason !== "stop")
    throw new OpenAIResponseError(
      `OpenAI chat completion incomplete: ${choice.finish_reason}`,
    );
  return {
    kind: "turn",
    toolCalls: (choice.message.tool_calls ?? []).flatMap((call) =>
      call.type === "function"
        ? [
            {
              id: call.id,
              name: call.function.name,
              arguments: parsedJsonArguments(call.function.arguments),
            },
          ]
        : [],
    ),
    reasoningSummaries: [],
    usage,
  };
}

function observationMessage(
  observation: Observation,
): ChatCompletionMessageParam {
  const content: ChatCompletionContentPart[] = [
    ...observationImages(observation).flatMap(
      ({ label, jpeg }): ChatCompletionContentPart[] => [
        { type: "text", text: label },
        {
          type: "image_url",
          image_url: {
            url: `data:image/jpeg;base64,${encodedJpeg(jpeg)}`,
            detail: "auto",
          },
        },
      ],
    ),
    { type: "text", text: observation.text },
  ];
  return { role: "user", content };
}

// INVARIANT: The request is a copy of the kept history, so appending later
// replies to the kept history cannot change a request that was recorded.
export function nextChatRequest(messages: ChatCompletionMessageParam[]): {
  retained: ChatCompletionMessageParam[];
  request: ChatCompletionMessageParam[];
} {
  const retained = withoutOlderImages(messages);
  return { retained, request: [...retained] };
}

// WHY: The client resends the whole history, so camera frames from turns the
// model has already answered would grow every request without bound. Keep the
// first observation and the newest frames, even when later turns added none,
// and replace the frames in between with a note.
function withoutOlderImages(
  messages: ChatCompletionMessageParam[],
): ChatCompletionMessageParam[] {
  const hasImage = (message: ChatCompletionMessageParam) =>
    message.role === "user" &&
    Array.isArray(message.content) &&
    message.content.some((part) => part.type === "image_url");
  const first = messages.findIndex((message) => message.role === "assistant");
  const newestImage = messages.findLastIndex(hasImage);
  const newestFrames = messages.findLastIndex(
    (message, index) => index < newestImage && message.role === "assistant",
  );
  return messages.map((message, index) =>
    index > first &&
    index < newestFrames &&
    message.role === "user" &&
    Array.isArray(message.content)
      ? {
          ...message,
          content: message.content.map((part) =>
            part.type === "image_url"
              ? { type: "text", text: "(Earlier camera image omitted.)" }
              : part,
          ),
        }
      : message,
  );
}

// CONSTRAINT: Chat Completions keeps no history on the server, so every request
// resends the whole conversation. Point it at a compatible server (Ollama, vLLM,
// OpenRouter) with OPENAI_BASE_URL. Reasoning effort and inference mode are not
// sent, since compatible servers differ in what they accept.
export class OpenAIChatConversation implements ModelConversation {
  private readonly client: OpenAI;
  private readonly settings: ConversationSettings;
  private readonly tools: ChatCompletionFunctionTool[];
  private messages: ChatCompletionMessageParam[];

  constructor(settings: ConversationSettings, client?: OpenAI) {
    if (settings.reasoningEffort === "persistent")
      throw new Error("Persistent reasoning requires the OpenAI Responses API");
    this.client = client ?? new OpenAI({ apiKey: settings.apiKey });
    this.settings = settings;
    this.tools = settings.tools.map((tool) => ({
      type: "function",
      function: {
        name: tool.name,
        description: tool.description,
        parameters: tool.parametersSchema,
      },
    }));
    this.messages = [
      { role: "system", content: settings.systemPrompt },
      observationMessage(settings.firstObservation),
    ];
  }

  async nextTurn(signal?: AbortSignal): Promise<ModelTurn | ModelRefusal> {
    // WHY: Keep the trimmed history, so superseded frames are released instead
    // of only being left out of the request.
    const next = nextChatRequest(this.messages);
    this.messages = next.retained;
    const request: ChatCompletionCreateParamsNonStreaming = {
      model: this.settings.model,
      messages: next.request,
      ...(this.tools.length > 0 ? { tools: this.tools } : {}),
    };
    const completion = await this.client.chat.completions.create(request, {
      signal,
    });
    const turn = openaiChatTurn(completion);
    const message = completion.choices[0]?.message;
    // CONSTRAINT: Replay the assistant message so each tool result follows its call.
    if (turn.kind === "turn" && message)
      this.messages.push({
        role: "assistant",
        content: message.content,
        ...(message.tool_calls && message.tool_calls.length > 0
          ? { tool_calls: message.tool_calls }
          : {}),
      });
    return {
      ...turn,
      exchange: {
        responseId: completion.id,
        input: request,
        output: completion,
      },
    };
  }

  addToolResults(results: RobotToolResult[], observation?: Observation): void {
    // CONSTRAINT: Tool messages carry text only; images follow as user messages
    // once every call has its result.
    for (const result of results)
      this.messages.push({
        role: "tool",
        tool_call_id: result.call.id,
        content: result.isError ? `Error: ${result.text}` : result.text,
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
    this.messages.push(observationMessage(observation));
  }
}
