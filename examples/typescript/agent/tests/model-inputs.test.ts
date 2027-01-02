import type { RobotToolResult } from "hebbian-rua";
import { afterEach, expect, test, vi } from "vitest";
import { ClaudeConversation } from "../src/providers/claude.js";
import { GeminiConversation } from "../src/providers/gemini.js";
import { OpenAIConversation } from "../src/providers/openai.js";
import {
  nextChatRequest,
  OpenAIChatConversation,
} from "../src/providers/openai-chat.js";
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

function modelReply(
  provider: Provider,
  turn: number,
  calls?: RobotToolResult["call"][],
): Response {
  switch (provider) {
    case "openai":
      return Response.json({
        id: `response-${turn}`,
        status: "completed",
        output: [],
      });
    case "openai_chat": {
      // INVARIANT: Each reply calls the tools whose results the test adds next.
      const toolCalls =
        calls ??
        (
          [["inspect-left", "inspect-right"], ["no-images"]][turn - 1] ?? []
        ).map((id) => ({ id, name: "observe_robot", arguments: {} }));
      return Response.json({
        id: `completion-${turn}`,
        object: "chat.completion",
        created: 0,
        model: testModelIds.openai_chat,
        choices: [
          {
            index: 0,
            finish_reason: toolCalls.length > 0 ? "tool_calls" : "stop",
            message: {
              role: "assistant",
              content: null,
              refusal: null,
              tool_calls: toolCalls.map((call) => ({
                id: call.id,
                type: "function",
                function: {
                  name: call.name,
                  arguments: JSON.stringify(call.arguments),
                },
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

test("chat replays job images alongside the last live view", async () => {
  const live = observationResult("live", { wrist: [2] });
  const review = observationResult("review", { "Job run move": [3] });
  review.call.arguments = { source: "last_job_run" };
  review.jobImages = {
    callId: "move",
    images: [
      {
        camera: "wrist",
        jpeg: Buffer.from([3]),
        retrievedBetweenUnixSeconds: [2, 2.1],
        elapsedSeconds: 0.1,
        boundary: "motion",
      },
    ],
    missedSamples: 0,
    truncated: false,
  };
  const fresh = observationResult("refresh", { wrist: [4] });
  const results = [live, review, fresh];
  const requests: RequestWithImages[] = [];
  vi.stubEnv("OPENAI_BASE_URL", "http://model.test");
  vi.stubGlobal(
    "fetch",
    async (input: RequestInfo | URL, init?: RequestInit) => {
      const request = new Request(input, init);
      expect(new URL(request.url).host).toBe("model.test");
      const result = results[requests.length];
      requests.push((await request.json()) as RequestWithImages);
      return modelReply(
        "openai_chat",
        requests.length,
        result ? [result.call] : [],
      );
    },
  );
  const conversation = new OpenAIChatConversation({
    apiKey: "local-test-key",
    model: testModelIds.openai_chat,
    systemPrompt: "Inspect the grip",
    firstObservation: observation({ wrist: [1] }),
    tools: [],
    reasoningEffort: "high",
  });
  await conversation.nextTurn();
  for (const result of results) {
    conversation.addToolResults([result]);
    await conversation.nextTurn();
  }
  expect(
    requests.map(({ messages }) =>
      submittedImages("openai_chat", {
        messages: (messages ?? []).filter((message) => message.role === "user"),
      }).map((image) => image[0]),
    ),
  ).toEqual([[1], [1, 2], [1, 2, 3], [1, 4]]);
});

test("the next chat request drops superseded frames from the kept history", () => {
  const frame = (data: string) => ({
    role: "user" as const,
    content: [
      {
        type: "image_url" as const,
        image_url: { url: `data:image/jpeg;base64,${data}` },
      },
    ],
  });
  const reply = (id: string) => ({
    role: "assistant" as const,
    content: null,
    tool_calls: [
      {
        id,
        type: "function" as const,
        function: { name: "observe_robot", arguments: "{}" },
      },
    ],
  });
  const toolReply = (id: string) => ({
    role: "tool" as const,
    tool_call_id: id,
    content: "ok",
  });
  const history = [
    { role: "system" as const, content: "Inspect the server" },
    frame("Zmlyc3Q="),
    reply("first"),
    toolReply("first"),
    frame("bWlkZGxl"),
    reply("middle"),
    toolReply("middle"),
    frame("bGF0ZXN0"),
    reply("text-only"),
    toolReply("text-only"),
  ];
  const { retained, request } = nextChatRequest(history);
  const sent = JSON.stringify(request);
  retained.push({ role: "assistant", content: "Done", refusal: null });

  const kept = JSON.stringify(retained);
  expect(kept).toContain("Zmlyc3Q=");
  expect(kept).toContain("bGF0ZXN0");
  expect(kept).not.toContain("bWlkZGxl");
  // INVARIANT: Appending to the kept history leaves the request unchanged.
  expect(JSON.stringify(request)).toBe(sent);
});
