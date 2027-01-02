import type { BetaMessage } from "@anthropic-ai/sdk/resources/beta/messages";
import OpenAI from "openai";
import type { ChatCompletion } from "openai/resources/chat/completions";
import type { Response } from "openai/resources/responses/responses";
import { expect, test, vi } from "vitest";
import { claudeTurn, claudeUsage } from "../src/providers/claude.js";
import {
  type GeminiInteraction,
  geminiTurn,
  geminiUsage,
} from "../src/providers/gemini.js";
import {
  OpenAIConversation,
  openaiTurn,
  openaiUsage,
} from "../src/providers/openai.js";
import {
  openaiChatTurn,
  openaiChatUsage,
} from "../src/providers/openai-chat.js";
import { estimateModelCost } from "../src/usage.js";

function claudeMessage(overrides: Record<string, unknown>): BetaMessage {
  return {
    model: "claude-answered",
    stop_reason: "tool_use",
    usage: {
      input_tokens: 10,
      output_tokens: 7,
      cache_read_input_tokens: 5,
      cache_creation_input_tokens: 3,
    },
    content: [],
    ...overrides,
  } as unknown as BetaMessage;
}

test("Claude input tokens include cache reads and writes", () => {
  expect(claudeUsage(claudeMessage({}))).toEqual({
    model: "claude-answered",
    inputTokens: 18,
    cachedInputTokens: 5,
    outputTokens: 7,
    reasoningTokens: 0,
    cacheWriteTokens: 3,
  });
  const bare = claudeMessage({
    usage: {
      input_tokens: 1,
      output_tokens: 2,
      cache_read_input_tokens: null,
      cache_creation_input_tokens: null,
    },
  });
  expect(claudeUsage(bare).inputTokens).toBe(1);
});

test("Claude returns tool calls and thinking summaries only for valid turns", () => {
  const message = claudeMessage({
    content: [
      { type: "thinking", thinking: "plan it", signature: "s" },
      { type: "thinking", thinking: "", signature: "s" },
      { type: "text", text: "ok" },
      { type: "tool_use", id: "t1", name: "stop", input: {} },
    ],
  });
  expect(claudeTurn(message)).toMatchObject({
    kind: "turn",
    toolCalls: [{ id: "t1", name: "stop", arguments: {} }],
    reasoningSummaries: ["plan it"],
  });
  expect(claudeTurn({ ...message, stop_reason: "refusal" }).kind).toBe(
    "refusal",
  );
  expect(
    claudeTurn({ ...message, stop_reason: "schema_enforcement_failed" }),
  ).toEqual({
    kind: "failed",
    message: "Claude response failed schema enforcement",
    usage: expect.objectContaining({ inputTokens: 18, outputTokens: 7 }),
  });
});

function openaiResponse(overrides: Record<string, unknown>): Response {
  return {
    id: "resp_1",
    model: "gpt-answered",
    status: "completed",
    usage: {
      input_tokens: 100,
      input_tokens_details: { cached_tokens: 40, cache_write_tokens: 15 },
      output_tokens: 30,
      output_tokens_details: { reasoning_tokens: 12 },
    },
    output: [],
    ...overrides,
  } as unknown as Response;
}

test("OpenAI usage reports cache reads, cache writes and reasoning tokens", () => {
  expect(openaiUsage(openaiResponse({}))).toEqual({
    model: "gpt-answered",
    inputTokens: 100,
    cachedInputTokens: 40,
    outputTokens: 30,
    reasoningTokens: 12,
    cacheWriteTokens: 15,
  });
  expect(openaiUsage(openaiResponse({ usage: undefined }))).toBeNull();
});

test("OpenAI cost follows the served tier, including a downgrade", async () => {
  const estimate = (serviceTier?: string) => {
    const usage = openaiUsage(
      openaiResponse({ model: "gpt-6.2-astra", service_tier: serviceTier }),
    );
    if (!usage) throw new Error("Expected usage");
    return estimateModelCost("openai", usage, "fast");
  };
  const [standard, fast, ultrafast, unreported] = await Promise.all([
    estimate("default"),
    estimate("fast"),
    estimate("ultrafast"),
    estimate(),
  ]);
  expect(standard).toBeGreaterThan(0);
  expect(fast).toBeGreaterThan(standard ?? Number.POSITIVE_INFINITY);
  expect(ultrafast).toBeGreaterThan(fast ?? Number.POSITIVE_INFINITY);
  expect(unreported).toBe(fast);
});

test("Claude fast usage is billed at fast rates", async () => {
  const message = claudeMessage({ model: "claude-fable-5-2" });
  const standard = await estimateModelCost("anthropic", claudeUsage(message));
  const fast = await estimateModelCost(
    "anthropic",
    claudeUsage({ ...message, usage: { ...message.usage, speed: "fast" } }),
  );
  expect(standard).toBeGreaterThan(0);
  expect(fast).toBeGreaterThan(standard ?? Number.POSITIVE_INFINITY);
});

test("a Gemini Priority turn with no available tier rate is unpriced", async () => {
  vi.stubGlobal("fetch", async () => new Response(null, { status: 503 }));
  try {
    const interaction: GeminiInteraction = {
      id: "i1",
      status: "completed",
      model: "gemini-3.1-pro-preview",
      usage: { total_input_tokens: 100, total_output_tokens: 20 },
    };
    const standard = geminiUsage("fallback", {
      ...interaction,
      service_tier: "standard",
    });
    const priority = geminiUsage("fallback", {
      ...interaction,
      service_tier: "priority",
    });
    if (!standard || !priority) throw new Error("Expected usage");
    expect(await estimateModelCost("gemini", standard)).toBeGreaterThan(0);
    expect(await estimateModelCost("gemini", priority)).toBeNull();
  } finally {
    vi.unstubAllGlobals();
  }
});

test("OpenAI returns tool calls only for usable responses and preserves incomplete usage", () => {
  const turn = openaiTurn(
    openaiResponse({
      output: [
        {
          type: "reasoning",
          summary: [{ type: "summary_text", text: "thought" }],
        },
        { type: "function_call", call_id: "c1", name: "stop", arguments: "{}" },
        {
          type: "function_call",
          call_id: "c2",
          name: "stop",
          arguments: "{oops",
        },
      ],
    }),
  );
  expect(turn).toMatchObject({
    kind: "turn",
    toolCalls: [
      { id: "c1", name: "stop", arguments: {} },
      { id: "c2", name: "stop", arguments: "{oops" },
    ],
    reasoningSummaries: ["thought"],
  });
  const refusal = openaiResponse({
    output: [
      { type: "message", content: [{ type: "refusal", refusal: "no" }] },
    ],
  });
  expect(openaiTurn(refusal).kind).toBe("refusal");
  expect(
    openaiTurn(
      openaiResponse({
        status: "incomplete",
        output: [
          {
            type: "function_call",
            call_id: "c1",
            name: "stop",
            arguments: "{}",
          },
        ],
        incomplete_details: { reason: "max_output_tokens" },
      }),
    ),
  ).toEqual({
    kind: "failed",
    message: expect.stringContaining("max_output_tokens"),
    usage: expect.objectContaining({ inputTokens: 100, outputTokens: 30 }),
  });
});

test("Gemini output tokens add the thought tokens, which are the reasoning tokens", () => {
  const interaction: GeminiInteraction = {
    id: "i1",
    status: "requires_action",
    model: "gemini-answered",
    usage: {
      total_input_tokens: 50,
      total_cached_tokens: 20,
      total_output_tokens: 9,
      total_thought_tokens: 6,
    },
    steps: [
      {
        type: "thought",
        summary: [{ type: "text", text: "hmm" }, { type: "image" }],
      },
      { type: "function_call", id: "g1", name: "stop", arguments: {} },
    ],
  };
  expect(geminiUsage("fallback", interaction)).toEqual({
    model: "gemini-answered",
    inputTokens: 50,
    cachedInputTokens: 20,
    outputTokens: 15,
    reasoningTokens: 6,
    cacheWriteTokens: 0,
  });
  expect(geminiTurn("fallback", interaction)).toMatchObject({
    toolCalls: [{ id: "g1", name: "stop", arguments: {} }],
    reasoningSummaries: ["hmm"],
  });
  expect(geminiTurn("m", { ...interaction, status: "failed" })).toEqual({
    kind: "failed",
    message: expect.stringContaining("Gemini interaction failed: failed"),
    usage: expect.objectContaining({ inputTokens: 50, outputTokens: 15 }),
  });
});

test.each(["completed", "poll error", "aborted"] as const)(
  "persistent OpenAI request handles a background response that is %s",
  async (outcome) => {
    const controller = new AbortController();
    const requests: string[] = [];
    const requestBodies: unknown[] = [];
    const client = new OpenAI({
      apiKey: "test",
      baseURL: "https://openai.test/v1",
      maxRetries: 0,
      fetch: async (input, init) => {
        const path = new URL(String(input)).pathname;
        requests.push(`${init?.method} ${path}`);
        if (path === "/v1/responses") {
          requestBodies.push(JSON.parse(String(init?.body)));
          return Response.json(openaiResponse({ status: "queued" }));
        }
        if (path.endsWith("/cancel"))
          return Response.json(openaiResponse({ status: "cancelled" }));
        if (outcome === "poll error")
          return Response.json(
            { error: { message: "Poll failed" } },
            { status: 500 },
          );
        if (outcome === "aborted") {
          controller.abort();
          throw controller.signal.reason;
        }
        return Response.json(
          openaiResponse({
            output: [
              {
                type: "reasoning",
                summary: [
                  { type: "summary_text", text: "Checked the workspace" },
                ],
              },
              {
                type: "function_call",
                name: "observe_robot",
                call_id: "observe",
                arguments: "{}",
              },
            ],
          }),
        );
      },
    });
    const conversation = new OpenAIConversation(
      {
        model: "gpt-6.3-astra",
        systemPrompt: "Inspect the robot.",
        tools: [
          {
            name: "observe_robot",
            description: "Observe",
            parametersSchema: { type: "object" },
          },
        ],
        firstObservation: { text: "Observe the workspace", cameras: {} },
        reasoningEffort: "persistent",
      },
      client,
    );
    const turn = conversation.nextTurn(controller.signal);
    if (outcome === "completed") {
      expect(await turn).toMatchObject({
        toolCalls: [{ id: "observe", name: "observe_robot", arguments: {} }],
        reasoningSummaries: ["Checked the workspace"],
      });
    } else {
      await expect(turn).rejects.toThrow(
        outcome === "poll error" ? "Poll failed" : /abort/i,
      );
    }

    expect(requestBodies).toMatchObject([
      {
        model: "gpt-6.3-astra",
        background: true,
        tools: [{ type: "function", name: "observe_robot" }, { type: "clock" }],
        reasoning: {
          summary: "auto",
          experimental: { persistent: { deadline: "24h" } },
        },
      },
    ]);
    expect(requestBodies[0]).not.toHaveProperty("reasoning.effort");
    expect(requests).toEqual([
      "POST /v1/responses",
      "GET /v1/responses/resp_1",
      ...(outcome === "completed" ? [] : ["POST /v1/responses/resp_1/cancel"]),
    ]);
  },
);

function chatCompletion(
  choice: Record<string, unknown>,
  overrides: Record<string, unknown> = {},
): ChatCompletion {
  return {
    id: "completion-1",
    object: "chat.completion",
    created: 0,
    model: "local-model",
    choices: [
      {
        index: 0,
        finish_reason: "tool_calls",
        logprobs: null,
        ...choice,
        message: {
          role: "assistant",
          content: null,
          refusal: null,
          tool_calls: [
            {
              id: "c1",
              type: "function",
              function: { name: "stop", arguments: "{}" },
            },
            {
              id: "c2",
              type: "function",
              function: { name: "stop", arguments: "{oops" },
            },
          ],
          ...(choice["message"] as Record<string, unknown> | undefined),
        },
      },
    ],
    ...overrides,
  } as ChatCompletion;
}

test("a chat completion becomes calls or a refusal; an incomplete one throws", () => {
  const expectedCalls = [
    { id: "c1", name: "stop", arguments: {} },
    { id: "c2", name: "stop", arguments: "{oops" },
  ];
  expect(openaiChatTurn(chatCompletion({}))).toMatchObject({
    kind: "turn",
    toolCalls: expectedCalls,
  });
  // WHY: Compatible servers often finish with "stop" even when they call tools.
  expect(
    openaiChatTurn(chatCompletion({ finish_reason: "stop" })),
  ).toMatchObject({ kind: "turn", toolCalls: expectedCalls });
  expect(
    openaiChatTurn(chatCompletion({ finish_reason: "content_filter" })).kind,
  ).toBe("refusal");
  expect(
    openaiChatTurn(chatCompletion({ message: { refusal: "no" } })).kind,
  ).toBe("refusal");
  const usage = {
    prompt_tokens: 10,
    completion_tokens: 4,
    total_tokens: 14,
  };
  expect(
    openaiChatTurn(chatCompletion({ finish_reason: "length" }, { usage })),
  ).toEqual({
    kind: "failed",
    message: "OpenAI chat completion incomplete: length",
    usage: {
      model: "local-model",
      inputTokens: 10,
      cachedInputTokens: 0,
      outputTokens: 4,
      reasoningTokens: 0,
      cacheWriteTokens: 0,
    },
  });
  const twoChoices = chatCompletion({});
  expect(
    openaiChatTurn({
      ...twoChoices,
      choices: [...twoChoices.choices, ...twoChoices.choices],
    }),
  ).toMatchObject({
    kind: "failed",
    message: "Expected one completion choice, got 2",
  });
});

test("chat completion usage reads optional token details", () => {
  expect(openaiChatUsage(chatCompletion({}))).toBeNull();
  expect(
    openaiChatUsage(
      chatCompletion(
        {},
        {
          usage: {
            prompt_tokens: 10,
            completion_tokens: 4,
            total_tokens: 14,
            prompt_tokens_details: { cached_tokens: 6 },
          },
        },
      ),
    ),
  ).toEqual({
    model: "local-model",
    inputTokens: 10,
    cachedInputTokens: 6,
    outputTokens: 4,
    reasoningTokens: 0,
    cacheWriteTokens: 0,
  });
});
