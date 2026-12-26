import type {
  JobRun,
  RobotControlGroupCapabilitiesSchemaType,
  RobotSessionSchemaType,
  RobotToolCall,
  RobotToolResult,
} from "hebbian-rua";
import { vi } from "vitest";
import {
  commandRecord,
  stateMessage,
} from "../../../../typescript-client/tests/server-fakes.js";
import type {
  ModelConversation,
  ModelRefusal,
  ModelTurn,
  Observation,
} from "../src/providers/types.js";
import type { WireSpan } from "../src/tracing.js";

const MAXIMUM_PUMPS = 5000;
const SERVER_INSTANCE = "11111111-1111-4111-8111-111111111111";

const CONNECTION_ID = "33333333-3333-4333-8333-333333333333";

function closeEventStreamBestEffort(
  stream: ReadableStreamDefaultController<Uint8Array> | null,
): void {
  try {
    stream?.close();
  } catch {
    return;
  }
}

function scriptedSession(record: boolean): RobotSessionSchemaType {
  return {
    id: "22222222-2222-4222-8222-222222222222",
    robot_id: null,
    workspace_id: null,
    devices: [],
    started_unix_nano: "1",
    recording: record ? "recording" : null,
    clients: [],
    phase: { state: "active" },
  };
}

export interface SentCommand {
  control_group: string;
  command: { kind: string };
  trace_context?: { traceparent: string };
}

export class ScriptedServer {
  controlGroupNames = ["follower"];
  readonly capabilities = new Map<
    string,
    RobotControlGroupCapabilitiesSchemaType
  >();
  revision = 0;
  controlGroupMode = "holding";
  readonly controlGroupModes = new Map<string, string>();
  controlGroupSampledAt: number | null = 1;
  events: Record<string, unknown>[] = [];
  spans: WireSpan[] = [];
  commands: SentCommand[] = [];
  historyEvents: Record<string, unknown>[] = [];
  jobCompletion?: Pick<JobRun, "phase" | "steps">;
  jobSubmissions = new Map<string, Record<string, unknown>>();

  requests: string[] = [];

  private completions = new Map<string, unknown>();
  private lastCommandId: string | undefined;
  private stream: ReadableStreamDefaultController<Uint8Array> | null = null;
  private eventSequence = 0;

  install(): void {
    vi.stubGlobal("fetch", async (input: string | URL, init?: RequestInit) =>
      this.route(new URL(input), init),
    );
  }

  private emit(kind: string, payload: unknown): void {
    this.eventSequence += 1;
    try {
      this.stream?.enqueue(
        new TextEncoder().encode(
          `id: ${SERVER_INSTANCE}:${this.eventSequence}\nevent: ${kind}\ndata: ${JSON.stringify(payload)}\n\n`,
        ),
      );
    } catch {
      this.stream = null;
    }
  }

  private serverStateMessage() {
    return stateMessage(
      this.controlGroupNames.map((controlGroup) => ({
        controlGroup,
        mode: this.controlGroupModes.get(controlGroup) ?? this.controlGroupMode,
        sampledAt: this.controlGroupSampledAt,
        revision: this.revision,
        ...(this.lastCommandId ? { lastCommandId: this.lastCommandId } : {}),
      })),
    );
  }

  emitState(): void {
    this.emit("server", this.serverStateMessage());
  }

  async run<Result>(work: Promise<Result>): Promise<Result> {
    let finished = false;
    const markFinished = () => {
      finished = true;
    };
    void work.then(markFinished, markFinished);
    for (let pumps = 0; !finished; pumps += 1) {
      if (pumps > MAXIMUM_PUMPS) throw new Error("The loop did not finish");
      await new Promise<void>((resolve) => setImmediate(resolve));
      this.emitState();
    }
    return work;
  }

  eventsOfType(type: string): Record<string, unknown>[] {
    return this.events.filter((event) => event["type"] === type);
  }

  finishedSpans(): WireSpan[] {
    return this.spans.filter(
      (span) => span.attributes["hebbian.active"] !== true,
    );
  }

  recordedSessions: boolean[] = [];
  connectionRefusal: string | null = null;

  private route(url: URL, init?: RequestInit): Response {
    const method = init?.method ?? "GET";
    this.requests.push(`${method} ${url.pathname}`);
    const path = url.pathname;
    const body = init?.body
      ? (JSON.parse(String(init.body)) as Record<string, unknown>)
      : {};
    if (path === "/robot") {
      const arm = {
        joint_count: 5,
        joint_names: ["pan", "lift", "elbow", "pitch", "roll"],
        supports_joint_moves: true,
        supports_pose_moves: true,
        gripper_access: "commandable",
      } satisfies RobotControlGroupCapabilitiesSchemaType;
      return Response.json({
        control_groups: Object.fromEntries(
          this.controlGroupNames.map((name) => [
            name,
            this.capabilities.get(name) ?? arm,
          ]),
        ),
      });
    }
    if (path === "/events") {
      const stream = new ReadableStream<Uint8Array>({
        start: (controller) => {
          this.stream = controller;
          this.emit("snapshot", {
            server_instance_id: SERVER_INSTANCE,
            sequence: 0,
            run_sequence: 0,
            items: [this.serverStateMessage()],
          });
        },
        cancel: () => {
          this.stream = null;
        },
      });
      init?.signal?.addEventListener(
        "abort",
        () => {
          closeEventStreamBestEffort(this.stream);
          this.stream = null;
        },
        { once: true },
      );
      return new Response(stream, {
        headers: {
          "Content-Type": "text/event-stream",
          "X-RUA-Run-Cursor": SERVER_INSTANCE,
        },
      });
    }
    if (path === "/instance")
      return Response.json({
        id: SERVER_INSTANCE,
      });
    if (path === "/pose_previews") {
      const poses = body["poses"] as { id: string }[];
      return Response.json({
        results: poses.map((candidate) => ({
          id: candidate.id,
          label: null,
          answer: {
            status: "refused",
            reason: "unreachable",
            detail: "No reachable pose",
          },
        })),
      });
    }
    if (path === "/observations") {
      if (
        body["wait"] &&
        (this.controlGroupMode === "disabled" ||
          this.controlGroupMode === "faulted")
      ) {
        return Response.json({
          status: "observation_recovery_ended",
          control_group: "follower",
          mode: this.controlGroupMode,
        });
      }
      const names = [
        ...((body["required_cameras"] ?? []) as string[]),
        ...((body["optional_cameras"] ?? []) as string[]),
      ];
      return Response.json({
        status: "observation_captured",
        state: this.serverStateMessage().state,
        cameras: Object.fromEntries(
          names.map((name) => [
            name,
            {
              jpeg_base64: "AQID",
              captured_at_unix_ns: null,
              retrieved_between_unix_seconds: [0, 0],
            },
          ]),
        ),
        missing_optional_cameras: [],
      });
    }
    if (path === "/commands") {
      const command = body as unknown as SentCommand;
      this.commands.push(command);
      const id = `command-${this.commands.length}`;
      this.lastCommandId = id;
      this.emitState();
      const operationId = String(body["operation_id"]);
      this.completions.set(operationId, {
        records: [
          {
            control_group: command.control_group,
            record: commandRecord(id, 2),
          },
        ],
        state_sequence: String(this.eventSequence),
      });
      return Response.json({
        status: "accepted",
        records: [
          { control_group: command.control_group, record: commandRecord(id) },
        ],
      });
    }
    if (path === "/job-runs") {
      const id = String(body["request_id"]);
      this.jobSubmissions.set(id, body);
      return Response.json(id);
    }
    const jobCompletion = path.match(/^\/job-runs\/([^/]+)\/completion$/);
    if (jobCompletion) {
      const id = jobCompletion[1] ?? "";
      const submission = this.jobSubmissions.get(id);
      if (!submission) return new Response(null, { status: 404 });
      const { job } = submission["program"] as { job: { steps: unknown[] } };
      return Response.json({
        id,
        compilation_id: "compilation",
        continuation: null,
        control_groups: this.controlGroupNames,
        requested_steps: job.steps,
        steps: [],
        phase: { state: "completed" },
        ...this.jobCompletion,
      });
    }
    const completion = path.match(/^\/operations\/([^/]+)\/completion$/);
    if (completion) {
      const outcome = this.completions.get(completion[1] ?? "");
      return outcome
        ? Response.json(outcome)
        : new Response(null, { status: 404 });
    }
    if (path === "/run/events") {
      this.events.push(body);
      return new Response(null, { status: 204 });
    }
    if (path === "/history/events") {
      this.historyEvents.push(body);
      return new Response(null, { status: 204 });
    }
    if (path === "/session/connect") {
      if (this.connectionRefusal !== null)
        return Response.json(
          { detail: this.connectionRefusal },
          { status: 409 },
        );
      const record = body["record"] === true;
      this.recordedSessions.push(record);
      return Response.json({
        connection_id: CONNECTION_ID,
        session: scriptedSession(record),
        started: true,
      });
    }
    if (path === `/session/connections/${CONNECTION_ID}/live`)
      return new Response(new ReadableStream(), {
        headers: { "Content-Type": "text/event-stream" },
      });
    if (path === "/session/disconnect")
      return Response.json(scriptedSession(false));
    if (path === "/run/spans") {
      this.spans.push(...(body["spans"] as WireSpan[]));
      return new Response(null, { status: 204 });
    }

    if (path.startsWith("/cameras/"))
      return new Response(new Uint8Array([1, 2, 3]));
    return new Response("not found", { status: 404 });
  }
}

type Step =
  | ModelTurn
  | ModelRefusal
  | Error
  | ((conversation: ScriptedConversation) => ModelTurn | ModelRefusal);

export type Received =
  | {
      kind: "results";
      calls: RobotToolCall[];
      texts: string[];
      errors: boolean[];
      observation: Observation | undefined;
    }
  | { kind: "observation"; observation: Observation };

export class ScriptedConversation implements ModelConversation {
  readonly received: Received[] = [];
  private position = 0;

  constructor(private readonly steps: Step[]) {}

  async nextTurn(): Promise<ModelTurn | ModelRefusal> {
    const step = this.steps[this.position];
    this.position += 1;
    if (step === undefined) throw new Error("The script ran out of turns");
    if (step instanceof Error) throw step;
    if (typeof step !== "function") return step;
    const scriptedTurn = step(this);
    await letServerEventsArrive();
    return scriptedTurn;
  }

  addToolResults(results: RobotToolResult[], observation?: Observation): void {
    this.received.push({
      kind: "results",
      calls: results.map((result) => result.call),
      texts: results.map((result) => result.text),
      errors: results.map((result) => result.isError),
      observation,
    });
  }

  addObservation(observation: Observation): void {
    this.received.push({ kind: "observation", observation });
  }
}

const MODEL_TURN_EVENT_LOOP_TURNS = 20;

// WHY: A real model turn takes seconds, so server events emitted during it reach
// the connection before the turn ends. Yield to the event loop to model that.
async function letServerEventsArrive(): Promise<void> {
  for (let turns = 0; turns < MODEL_TURN_EVENT_LOOP_TURNS; turns += 1)
    await new Promise<void>((resolve) => setImmediate(resolve));
}

export function turn(...calls: [string, unknown][]): ModelTurn {
  return {
    kind: "turn",
    toolCalls: calls.map(([name, argumentsValue], index) => ({
      id: `call-${name}-${index}`,
      name,
      arguments: argumentsValue,
    })),
    reasoningSummaries: [],
    usage: {
      model: "scripted",
      inputTokens: 10,
      cachedInputTokens: 4,
      outputTokens: 5,
      reasoningTokens: 2,
      cacheWriteTokens: 0,
    },
  };
}
