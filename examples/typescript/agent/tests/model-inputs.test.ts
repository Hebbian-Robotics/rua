import type { RobotToolResult } from "hebbian-rua";
import { afterEach, expect, test, vi } from "vitest";
import { ClaudeConversation } from "../src/providers/claude.js";
import { GeminiConversation } from "../src/providers/gemini.js";
import { OpenAIConversation } from "../src/providers/openai.js";
import { OpenAIChatConversation } from "../src/providers/openai-chat.js";
import {
  type Observation,
  PROVIDERS,
  type Provider,
} from "../src/providers/types.js";

const testModelIds = {
  anthropic: "claude-fable-5-2",
  openai: "gpt-6.2-astra",
  openai_chat: "local-model",
  gemini: "gemini-4-neon",
};

afterEach(() => {
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

type ImageBlock = {
  type: string;
  source?: { data: string };
  image_url?: string | { url: string };
  data?: string;
};

type RequestWithImages = {
  messages?: { role: string; content: ImageBlock[] }[];
  input?: { content?: ImageBlock[] }[];
};

function submittedImages(
  provider: Provider,
  request: RequestWithImages,
): Buffer[] {
  const messages = request.messages ?? [];
  const newMessages = messages.slice(
    messages.findLastIndex((message) => message.role === "assistant") + 1,
  );
  const blocks =
    provider === "anthropic"
      ? messages.findLast((message) => message.role === "user")?.content
      : provider === "openai_chat"
        ? newMessages.flatMap((message) =>
            Array.isArray(message.content) ? message.content : [],
          )
        : request.input?.flatMap((item) => item.content ?? []);
  return (blocks ?? []).flatMap((block) => {
    const encoded =
      block.source?.data ??
      (typeof block.image_url === "string"
        ? block.image_url
        : block.image_url?.url
      )?.split(",")[1] ??
      (block.type === "image" ? block.data : undefined);
    return encoded === undefined ? [] : [Buffer.from(encoded, "base64")];
  });
}

function modelReply(provider: Provider, turn: number): Response {
  switch (provider) {
    case "openai":
      return Response.json({
        id: `response-${turn}`,
        status: "completed",
        output: [],
      });
    case "openai_chat": {
      // INVARIANT: Each reply calls the tools whose results the test adds next.
      const callIds =
        [["inspect-left", "inspect-right"], ["no-images"]][turn - 1] ?? [];
      return Response.json({
        id: `completion-${turn}`,
        object: "chat.completion",
        created: 0,
        model: testModelIds.openai_chat,
        choices: [
          {
            index: 0,
            finish_reason: callIds.length > 0 ? "tool_calls" : "stop",
            message: {
              role: "assistant",
              content: null,
              refusal: null,
              tool_calls: callIds.map((id) => ({
                id,
                type: "function",
                function: { name: "observe_robot", arguments: "{}" },
              })),
            },
          },
        ],
      });
    }
    case "gemini":
      return Response.json({
        id: `interaction-${turn}`,
        status: "completed",
        steps: [],
      });
    case "anthropic": {
      const events = [
        {
          type: "message_start",
          message: {
            id: `message-${turn}`,
            type: "message",
            role: "assistant",
            content: [],
            model: testModelIds.anthropic,
            stop_reason: null,
            stop_sequence: null,
            usage: { input_tokens: 1, output_tokens: 0 },
          },
        },
        {
          type: "message_delta",
          delta: { stop_reason: "end_turn", stop_sequence: null },
          usage: { output_tokens: 1 },
        },
        { type: "message_stop" },
      ];
      return new Response(
        events
          .map(
            (event) =>
              `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`,
          )
          .join(""),
        { headers: { "Content-Type": "text/event-stream" } },
      );
    }
  }
}

function observation(cameras: Record<string, number[]>): Observation {
  return {
    text: "Server observation",
    cameras: Object.fromEntries(
      Object.entries(cameras).map(([name, bytes]) => [
        name,
        Buffer.from(bytes),
      ]),
    ),
  };
}

function observationResult(
  id: string,
  cameras: Record<string, number[]>,
): RobotToolResult {
  return {
    call: { id, name: "observe_robot", arguments: {} },
    text: "Camera observations",
    data: null,
    modelData: null,
    isError: false,
    halt: false,
    interrupted: false,
    cameras: observation(cameras).cameras,
  };
}

test.each(PROVIDERS)(
  "%s retains the provider input with camera images in request order",
  async (provider) => {
    vi.stubEnv("ANTHROPIC_BASE_URL", "http://model.test");
    vi.stubEnv("OPENAI_BASE_URL", "http://model.test");
    vi.stubEnv("GOOGLE_GEMINI_BASE_URL", "http://model.test");
    const requests: RequestWithImages[] = [];
    vi.stubGlobal(
      "fetch",
      async (input: string | URL | Request, init?: RequestInit) => {
        const request = new Request(input, init);
        expect(new URL(request.url).host).toBe("model.test");
        requests.push((await request.json()) as RequestWithImages);
        return modelReply(provider, requests.length);
      },
    );
    const Conversation = {
      anthropic: ClaudeConversation,
      openai: OpenAIConversation,
      openai_chat: OpenAIChatConversation,
      gemini: GeminiConversation,
    }[provider];

    const exchanges: unknown[] = [];
    const conversation = new Conversation({
      apiKey: "local-test-key",
      model: testModelIds[provider],
      systemPrompt: "Inspect the server",
      firstObservation: {
        ...observation({ wrist: [1, 2] }),
        referenceImagesJpeg: [Buffer.from([13, 14])],
      },
      tools: [],
      reasoningEffort: "high",
    });
    exchanges.push((await conversation.nextTurn()).exchange?.input);
    conversation.addToolResults(
      [
        observationResult("inspect-left", { left: [3, 4], right: [5, 6] }),
        observationResult("inspect-right", { wrist: [7, 8] }),
      ],
      observation({ overhead: [9, 10] }),
    );
    exchanges.push((await conversation.nextTurn()).exchange?.input);
    conversation.addToolResults([observationResult("no-images", {})]);
    exchanges.push((await conversation.nextTurn()).exchange?.input);
    conversation.addObservation(observation({ right: [11, 12] }));
    exchanges.push((await conversation.nextTurn()).exchange?.input);

    const expected = [
      [
        [1, 2],
        [13, 14],
      ],
      [
        [3, 4],
        [5, 6],
        [7, 8],
        [9, 10],
      ],
      [],
      [[11, 12]],
    ];
    expect(
      requests.map((request) => submittedImages(provider, request)),
    ).toEqual(expected.map((turn) => turn.map((bytes) => Buffer.from(bytes))));
    expect(
      exchanges.map((input) =>
        submittedImages(provider, input as RequestWithImages),
      ),
    ).toEqual(expected.map((turn) => turn.map((bytes) => Buffer.from(bytes))));
    if (provider === "openai_chat") {
      const roles = (requests[1]?.messages ?? []).map(
        (message) => message.role,
      );
      // INVARIANT: Every tool result answers its call before images follow.
      expect(roles).toEqual([
        "system",
        "user",
        "assistant",
        "tool",
        "tool",
        "user",
        "user",
        "user",
      ]);
      const frame = (bytes: number[]) => Buffer.from(bytes).toString("base64");
      // INVARIANT: A turn that adds no frame keeps the newest camera view.
      expect(JSON.stringify(requests[2])).toContain(frame([3, 4]));
      // INVARIANT: Older frames are dropped, while the first observation stays.
      const fourth = JSON.stringify(requests[3]);
      expect(fourth).toContain(frame([1, 2]));
      expect(fourth).toContain(frame([11, 12]));
      expect(fourth).not.toContain(frame([3, 4]));
    }
  },
);

test("a chat conversation releases superseded frames from the history it keeps", async () => {
  vi.stubEnv("OPENAI_BASE_URL", "http://model.test");
  const callIds = [["first-look"], ["second-look"], ["text-only"], []];
  let turn = 0;
  vi.stubGlobal("fetch", async () => {
    const ids = callIds[turn] ?? [];
    turn += 1;
    return Response.json({
      id: `completion-${turn}`,
      object: "chat.completion",
      created: 0,
      model: testModelIds.openai_chat,
      choices: [
        {
          index: 0,
          finish_reason: ids.length > 0 ? "tool_calls" : "stop",
          message: {
            role: "assistant",
            content: ids.length > 0 ? null : "Done",
            refusal: null,
            tool_calls: ids.map((id) => ({
              id,
              type: "function",
              function: { name: "observe_robot", arguments: "{}" },
            })),
          },
        },
      ],
    });
  });
  const conversation = new OpenAIChatConversation({
    apiKey: "local-test-key",
    model: testModelIds.openai_chat,
    systemPrompt: "Inspect the server",
    firstObservation: observation({ wrist: [1, 2] }),
    tools: [],
    reasoningEffort: "high",
  });
  const inputs: unknown[] = [];
  inputs.push((await conversation.nextTurn()).exchange?.input);
  conversation.addToolResults([
    observationResult("first-look", { wrist: [3, 4] }),
  ]);
  inputs.push((await conversation.nextTurn()).exchange?.input);
  conversation.addToolResults([
    observationResult("second-look", { wrist: [5, 6] }),
  ]);
  inputs.push((await conversation.nextTurn()).exchange?.input);
  conversation.addToolResults([observationResult("text-only", {})]);
  inputs.push((await conversation.nextTurn()).exchange?.input);

  const retained = (
    conversation as unknown as {
      messages: {
        role: string;
        tool_call_id?: string;
        tool_calls?: { id: string }[];
      }[];
    }
  ).messages;
  const frame = (bytes: number[]) => Buffer.from(bytes).toString("base64");
  const kept = JSON.stringify(retained);
  // INVARIANT: The kept history drops the middle frame but keeps the first and latest views.
  expect(kept).toContain(frame([1, 2]));
  expect(kept).toContain(frame([5, 6]));
  expect(kept).not.toContain(frame([3, 4]));
  // INVARIANT: Every tool reply still follows the call it answers.
  const answered = new Set<string>();
  for (const message of retained) {
    for (const call of message.tool_calls ?? []) answered.add(call.id);
    if (message.role === "tool")
      expect(answered.has(message.tool_call_id ?? "")).toBe(true);
  }
  expect(retained.filter((message) => message.role === "tool")).toHaveLength(3);
  // INVARIANT: A recorded request is a snapshot that later turns cannot change.
  expect(JSON.stringify(inputs[1])).toContain(frame([3, 4]));
  expect(JSON.stringify(inputs[1])).not.toContain("second-look");
});
