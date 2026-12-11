import {
  type BearerToken,
  createRecordingClient,
  RuaHttpError,
} from "hebbian-rua";
import { type ActorRefFrom, createActor } from "xstate";
import {
  type AgentOutcome,
  configuredApiKey,
  DEFAULT_INFERENCE_MODE,
  DEFAULT_REASONING_EFFORT,
  type RunAgentOptions,
  runAgent,
  unsupportedInferenceMode,
  unsupportedReasoningEffort,
  unsupportedRunMotionLimits,
} from "../../../agent/src/index.js";
import {
  type ParsedRunRequest,
  RUN_OUTPUT_LINE_LIMIT,
  type Run,
  type RunEvent,
  type RunPhase,
} from "../../shared/run-api.js";

import {
  runLifecycle,
  type TerminalRunOutcome,
  terminalRunOutcome,
} from "./run-lifecycle.js";

export class RunConflictError extends Error {}
export class RunNotFoundError extends Error {}
export class RunSettingsError extends Error {}

export interface RunManagerOptions {
  serverUrl: string;
  bearerToken?: BearerToken;

  environment: NodeJS.ProcessEnv;

  now: () => number;
  newId: () => string;

  openConversation?: RunAgentOptions["openConversation"];
}

interface LiveRun {
  run: Run;

  abort: AbortController;

  finished: Promise<void> | null;
  lifecycle: ActorRefFrom<typeof runLifecycle>;
  listeners: Set<(event: RunEvent) => void>;
}

function resolveSettings(settings: ParsedRunRequest["settings"]) {
  const { provider, model } = settings;
  return {
    provider,
    model,
    reasoningEffort: settings.reasoningEffort ?? DEFAULT_REASONING_EFFORT,
    inferenceMode: settings.inferenceMode ?? DEFAULT_INFERENCE_MODE,
  };
}

type RunnableRequest = Omit<ParsedRunRequest, "settings"> & {
  settings: ReturnType<typeof resolveSettings>;
};

export class RunManager {
  private latest: LiveRun | null = null;

  constructor(private readonly options: RunManagerOptions) {}

  start(request: ParsedRunRequest, browserApiKey?: string): Run {
    if (this.activeRun() !== null)
      throw new RunConflictError("A run is already active");
    const { promptImages, ...historyRequest } = request;
    const settings = resolveSettings(request.settings);
    const { provider, model, reasoningEffort, inferenceMode } = settings;
    const settingsProblem =
      unsupportedReasoningEffort(provider, model, reasoningEffort) ??
      unsupportedInferenceMode(provider, model, inferenceMode) ??
      unsupportedRunMotionLimits(request);
    if (settingsProblem !== null) throw new RunSettingsError(settingsProblem);
    const apiKey =
      configuredApiKey(provider, this.options.environment) ??
      browserApiKey?.trim();
    if (!apiKey)
      throw new RunSettingsError(
        `Set a ${provider} API key in viewer Settings.`,
      );
    const now = this.options.now();
    const run: Run = {
      id: this.options.newId(),
      createdAt: now,
      request: {
        ...historyRequest,
        ...(promptImages?.length
          ? {
              attachmentFilenames: promptImages.map(({ filename }) => filename),
            }
          : {}),
        settings,
      },
      phase: { state: "running", startedAt: now },
      output: [],
    };
    const entry = this.live(run);
    this.latest = entry;
    const started = entry.run;
    entry.finished = this.execute(entry, { ...request, settings }, apiKey);
    return started;
  }

  // CONSTRAINT: Cancellation targets the jobs submitted by this run.
  stop(id: string): Run {
    const entry = this.entry(id);
    if (entry.run.phase.state !== "running") return entry.run;
    entry.lifecycle.send({ type: "STOP" });
    const stopping = entry.run;
    entry.abort.abort();
    return stopping;
  }

  current(): Run | null {
    return this.latest?.run ?? null;
  }

  get(id: string): Run {
    return this.entry(id).run;
  }

  subscribe(id: string, listener: (event: RunEvent) => void): () => void {
    const { listeners } = this.entry(id);
    listeners.add(listener);
    return () => listeners.delete(listener);
  }

  async shutdown(): Promise<void> {
    const active = this.activeRun();
    if (active !== null) {
      active.lifecycle.send({ type: "SHUTDOWN" });
      active.abort.abort();
      await active.finished;
    }
  }

  private live(run: Run): LiveRun {
    const lifecycle = createActor(runLifecycle, {
      input: { phase: run.phase },
    });
    const entry: LiveRun = {
      run,
      abort: new AbortController(),
      finished: null,
      lifecycle,
      listeners: new Set(),
    };
    lifecycle.subscribe((snapshot) => {
      if (snapshot.context.phase !== entry.run.phase)
        this.setPhase(entry, snapshot.context.phase);
    });
    lifecycle.start();
    return entry;
  }

  private entry(id: string): LiveRun {
    const entry = this.latest;
    if (entry?.run.id !== id) throw new RunNotFoundError(`No run ${id}`);
    return entry;
  }

  private activeRun(): LiveRun | null {
    return this.latest?.run.phase.state === "ended" ? null : this.latest;
  }

  private emit(entry: LiveRun, event: RunEvent): void {
    for (const listener of entry.listeners) listener(event);
  }

  private setPhase(entry: LiveRun, phase: RunPhase): void {
    entry.run = { ...entry.run, phase };
    this.emit(entry, { type: "phase", phase });
  }

  private appendLine(entry: LiveRun, line: string): void {
    entry.run.output.push(line);
    if (entry.run.output.length > RUN_OUTPUT_LINE_LIMIT)
      entry.run.output.shift();
    this.emit(entry, { type: "output", line });
  }

  private async execute(
    entry: LiveRun,
    request: RunnableRequest,
    apiKey: string,
  ): Promise<void> {
    const { provider, model, reasoningEffort, inferenceMode } =
      request.settings;
    const recording = createRecordingClient(
      this.options.serverUrl,
      this.options,
    );
    let ownedRecording: string | undefined;
    let outcome: AgentOutcome;
    try {
      if (request.autoRecord) {
        try {
          ownedRecording = await recording.start();
        } catch (error) {
          if (
            !(
              error instanceof RuaHttpError &&
              error.status === 409 &&
              (await recording.status()).state === "recording"
            )
          )
            throw error;
        }
      }
      outcome = await runAgent(
        {
          runId: entry.run.id,
          arm: request.arm,
          ...(request.arms ? { arms: request.arms } : {}),
          task: request.task,
          ...(request.promptImages?.length
            ? {
                referenceImagesJpeg: request.promptImages.map(
                  ({ jpegBase64 }) => Buffer.from(jpegBase64, "base64"),
                ),
              }
            : {}),
          cameras: request.cameras,
          optionalCameras: request.optionalCameras,
          ...(request.motionLimits === undefined
            ? {}
            : { motionLimits: request.motionLimits }),
          provider,
          model,
          reasoningEffort,
          inferenceMode,
          record: false,
          serverUrl: this.options.serverUrl,
          ...(this.options.bearerToken === undefined
            ? {}
            : { bearerToken: this.options.bearerToken }),
          apiKey,
        },
        {
          signal: entry.abort.signal,
          onEvent: (event) => this.appendLine(entry, event.line),
          ...(this.options.openConversation === undefined
            ? {}
            : { openConversation: this.options.openConversation }),
        },
      );
    } catch (error: unknown) {
      outcome = {
        kind: "failed",
        reason: error instanceof Error ? error.message : String(error),
        cause: error,
      };
    } finally {
      if (ownedRecording !== undefined) {
        try {
          await recording.stop(ownedRecording);
        } catch (error) {
          this.appendLine(
            entry,
            `Recording stop failed: ${ownedRecording}: ${String(error)}`,
          );
        }
      }
    }
    if (outcome.kind !== "failed") {
      entry.run = { ...entry.run, usage: outcome.usage };
      this.appendLine(entry, outcome.result);
    }
    this.end(
      entry,
      terminalRunOutcome(entry.lifecycle.getSnapshot().value, outcome),
    );
  }

  private end(entry: LiveRun, terminal: TerminalRunOutcome): void {
    const startedAt =
      entry.run.phase.state === "ended" ? null : entry.run.phase.startedAt;
    entry.lifecycle.send({
      type: "END",
      phase: {
        state: "ended",
        startedAt,
        endedAt: this.options.now(),
        ...terminal,
      },
    });
  }
}
