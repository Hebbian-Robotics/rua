import { Effect } from "effect";
import { match } from "ts-pattern";
import { robotStateSchema } from "./generated/api-schemas.js";
import { modelOutcomes, robotToolContext } from "./generated/robot-tools.js";
import { type JobImageSelection, JobImages } from "./job-images.js";
import { jobOutcome } from "./job-outcome.js";
import {
  defaultFormatter,
  type OutputFormatter,
  parseModelData,
  type RobotOutput,
} from "./output-format.js";
import { modelResponse } from "./response-format.js";
import { parseRobotToolCall } from "./robot-tool-input.js";
import type {
  JobImageHistory,
  ObservationText,
  RobotObservation,
  RobotToolCall,
  RobotToolResult,
  ToolCallWrapper,
} from "./robot-tool-types.js";
import {
  type JobTraceContext,
  newOperationId,
  type RuaClient,
} from "./rua-client.js";
import { attempt, fromPromise, runSdkEffect } from "./sdk-effect.js";
import {
  CommandRefusedError,
  ControlGroupRecoveryEndedError,
  RuaTimeoutError,
} from "./server-errors.js";
import {
  type CommandAnswer,
  type CommandRecord,
  type ControlGroupState,
  commandResult,
  commandWasLimited,
  type Job,
  type JobOutcome,
  type JobRun,
  type PreviewPose,
  type RobotState,
} from "./server-types.js";
import {
  configurationFromCapabilities,
  createRobotToolCatalog,
  type RobotToolCatalogConfiguration,
  type ToolTransformation,
} from "./tool-catalog.js";

class RequiredCameraUnavailable extends Error {
  constructor(public readonly camera: string) {
    super(`Required camera ${camera} is unavailable`);
  }
}

class ObservationWaitTimedOut extends Error {}

class ObservationChanged extends Error {
  constructor(controlGroup: string) {
    super(`Control group ${controlGroup} changed during observation`);
  }
}

type ObservationMode = "immediate" | "ready";
type ToolCompletion = "returned" | "incomplete";
type ToolInterruption =
  "none" | "faulted" | "interrupted" | "faulted_and_interrupted";

function toolInterruption(
  faulted: boolean,
  interrupted: boolean,
): ToolInterruption {
  if (faulted) return interrupted ? "faulted_and_interrupted" : "faulted";
  return interrupted ? "interrupted" : "none";
}

function result(
  call: RobotToolCall,
  value: unknown,
  completion: ToolCompletion = "returned",
  options: {
    interruption?: ToolInterruption;
    cameras?: Record<string, Uint8Array>;
    jobImages?: JobImageHistory;
    jobOutcome?: JobOutcome;
  } = {},
): RobotToolResult {
  const { interruption = "none", jobOutcome, ...images } = options;
  const content = defaultFormatter({
    kind: "result",
    data: value,
    call,
    ...images,
  });
  return {
    call,
    ...(jobOutcome === undefined ? {} : { jobOutcome }),
    cameras: content.cameras,
    jobImages: images.jobImages,
    text: content.text,
    data: value,
    get modelData() {
      return parseModelData(this.text);
    },
    isError: completion === "incomplete",
    halt:
      interruption === "faulted" || interruption === "faulted_and_interrupted",
    interrupted:
      interruption === "interrupted" ||
      interruption === "faulted_and_interrupted",
  };
}

function modelRecordRule(record: CommandRecord) {
  return modelOutcomes.commands[commandResult(record)?.outcome ?? "pending"];
}

function toolCommandResult(
  call: RobotToolCall,
  answer: CommandAnswer,
): RobotToolResult {
  if (answer.status === "refused")
    return result(call, answer, "incomplete", {
      interruption: toolInterruption(
        answer.reason === "faulted",
        ["stale_revision", "interlocked"].includes(answer.reason),
      ),
    });
  const records = answer.records.map(({ record }) => record);
  const outcomes = records.map((record) => modelRecordRule(record).class);
  const targets = new Set(
    records.map(
      (record) =>
        modelRecordRule(record)[
          commandWasLimited(record) ? "limited_target" : "target"
        ],
    ),
  );
  const status =
    modelOutcomes.status_priority.findLast((target) => targets.has(target)) ??
    "partial";
  return result(
    call,
    records.length === 1 ? records[0] : records,
    status === "reached" ? "returned" : "incomplete",
    {
      interruption: toolInterruption(
        outcomes.includes("faulted"),
        outcomes.includes("interrupted"),
      ),
    },
  );
}

const motionLimitKeys = [
  "max_joint_speed",
  "max_joint_acceleration",
  "max_joint_jerk",
] as const;

type MotionCaps = Pick<PreviewPose, (typeof motionLimitKeys)[number]>;

function capMotion(request: MotionCaps, limits: MotionCaps): MotionCaps {
  const capped: MotionCaps = {};
  for (const key of motionLimitKeys) {
    const limit = limits[key];
    const requested = request[key];
    if (limit != null)
      capped[key] = requested == null ? limit : Math.min(requested, limit);
  }
  return capped;
}

function capJob(request: Job, limits: MotionCaps | undefined): Job {
  if (limits === undefined) return request;
  return {
    ...request,
    steps: request.steps.map((step) => ({
      ...step,
      control_groups: Object.fromEntries(
        Object.entries(step.control_groups).map(([controlGroup, action]) => [
          controlGroup,
          action.kind === "move"
            ? { ...action, ...capMotion(action, limits) }
            : action,
        ]),
      ),
    })),
  };
}

export type RobotToolsOptions = {
  readonly connection: RuaClient;
  readonly controlGroup: string;

  /** Sample available images without blocking observations or motion. */
  readonly cameras?: readonly string[];
  /** Require these feeds for observations and throughout motion. */
  readonly requiredCameras?: readonly string[];
  /** Additional best-effort cameras. */
  readonly optionalCameras?: readonly string[];
  readonly signal?: AbortSignal;
  readonly taskId?: string;
  readonly motionLimits?: MotionCaps;
  readonly descriptions?: Readonly<Record<string, string>>;
} & RobotToolCatalogConfiguration;

type ToolTracking = {
  pendingJobs: Map<string, () => Promise<void>>;
  close: () => void;
  jobImages: JobImages;
};
export type RobotToolView = ReturnType<typeof createRobotToolsCore> & {
  mapTools: (transform: ToolTransformation) => RobotToolView;
  /** Return a view sharing tool tracking with the new formatter. */
  withOutputFormatter: (formatter: OutputFormatter) => RobotToolView;
};

/** Model-facing tools backed by server-owned jobs. */
export function createRobotTools(options: RobotToolsOptions): RobotToolView {
  const catalog = createRobotToolCatalog(options);
  const jobImages = new JobImages();
  return createRobotToolView(options, catalog, {
    pendingJobs: new Map(),
    close: () => jobImages.clear(),
    jobImages,
  });
}

function createRobotToolView(
  options: RobotToolsOptions,
  catalog: ReturnType<typeof createRobotToolCatalog>,
  tracking: ToolTracking,
  formatter: OutputFormatter = defaultFormatter,
): RobotToolView {
  const capabilities = catalog.capabilities;
  return {
    ...createRobotToolsCore(options, catalog, tracking, formatter),
    withOutputFormatter(nextFormatter) {
      return createRobotToolView(options, catalog, tracking, nextFormatter);
    },
    mapTools(transform) {
      const configuration = configurationFromCapabilities(
        transform(structuredClone(capabilities)),
        catalog.jobScope,
      );
      const mappedOptions = { ...options, ...configuration };
      const mappedCatalog = createRobotToolCatalog(mappedOptions);
      return createRobotToolView(
        mappedOptions,
        mappedCatalog,
        tracking,
        formatter,
      );
    },
  };
}

function createRobotToolsCore(
  options: RobotToolsOptions,
  catalog: ReturnType<typeof createRobotToolCatalog>,
  tracking: ToolTracking,
  formatter: OutputFormatter,
) {
  const { connection, controlGroup } = options;
  const signal = options.signal;
  const availableToolNames = new Map(
    catalog.tools.map(({ name }) => [name, name]),
  );
  const requiredCameras = options.requiredCameras ?? [];
  const optionalCameras = [
    ...(options.cameras ?? []),
    ...(options.optionalCameras ?? []),
  ];
  const captureCameras = [...requiredCameras, ...optionalCameras];
  if (new Set(captureCameras).size !== captureCameras.length)
    throw new Error("Camera names must be unique");
  function refreshJobImages(selection: JobImageSelection) {
    return fromPromise(async (requestSignal) =>
      connection.getJobCameraHistory?.(selection.executionId, requestSignal),
    ).pipe(
      Effect.tap((history) =>
        attempt(() => {
          if (history) tracking.jobImages.cache(selection, history);
        }),
      ),
      Effect.timeout(2000),
      // WHY: Optional camera evidence cannot change the operation's outcome.
      Effect.ignore,
    );
  }

  function serverState() {
    return fromPromise((signal) =>
      connection.waitForState(() => true, {
        signal,
        timeoutMilliseconds: 10_000,
      }),
    );
  }

  function controlGroupOf(state: RobotState): ControlGroupState {
    const selected = state.control_groups.find(
      (candidate) => candidate.control_group === controlGroup,
    );
    if (!selected)
      throw new Error(`The server has no control group ${controlGroup}`);
    return selected;
  }

  function requireNoInterlock(selected: ControlGroupState) {
    const blocking = selected.interlocks;
    if (blocking.length > 0)
      throw new Error(
        `Control group ${controlGroup} is interlocked: ${blocking.map((interlock) => interlock.kind).join(", ")}`,
      );
  }

  function captureObservation(mode: ObservationMode) {
    return Effect.gen(function* () {
      const selection = {
        control_groups:
          catalog.jobScope.kind === "named"
            ? [...catalog.jobScope.controlGroups]
            : [],
        required_cameras: [...requiredCameras],
        optional_cameras: [...optionalCameras],
      };
      const capture = yield* fromPromise((signal) =>
        mode === "ready"
          ? connection.captureObservation(
              {
                ...selection,
                wait: {
                  control_group: controlGroup,
                  timeout_milliseconds: 5000,
                },
              },
              signal,
            )
          : connection.captureObservation(selection, signal),
      );
      switch (capture.status) {
        case "observation_required_camera_unavailable":
          throw new RequiredCameraUnavailable(capture.camera);
        case "observation_control_group_disconnected":
          throw new Error(
            `Control group ${capture.control_group} is disconnected`,
          );
        case "observation_revision_changed":
          throw new ObservationChanged(capture.control_group);
        case "observation_wait_timed_out":
          return yield* Effect.fail(new ObservationWaitTimedOut());
        case "observation_recovery_ended":
          throw new ControlGroupRecoveryEndedError(
            `Control group ${capture.control_group} is ${capture.mode}`,
          );
        case "observation_captured": {
          const state = robotStateSchema.parse(capture.state);
          requireNoInterlock(controlGroupOf(state));
          return {
            data: state,
            cameras: Object.fromEntries(
              Object.entries(capture.cameras).map(([name, frame]) => [
                name,
                Uint8Array.from(atob(frame.jpeg_base64), (character) =>
                  character.charCodeAt(0),
                ),
              ]),
            ),
            missingOptionalCameras: capture.missing_optional_cameras,
          };
        }
      }
      throw new Error(
        `Unknown capture result ${JSON.stringify(capture satisfies never)}`,
      );
    });
  }

  function observe(
    text: ObservationText = {},
    mode: ObservationMode = "immediate",
  ) {
    return captureObservation(mode).pipe(
      Effect.map((capture) => {
        const output: RobotOutput = {
          ...capture,
          kind: "observation",
          selectedControlGroup: controlGroup,
          notes: [
            ...(text.extraLines ?? []),
            ...(text.note ? [text.note] : []),
          ],
        };
        const content = formatter(structuredClone(output));
        return {
          data: capture.data,
          text: content.text,
          cameras: content.cameras ?? {},
          revisions: Object.fromEntries(
            capture.data.control_groups.map((candidate) => [
              candidate.control_group,
              candidate.revision,
            ]),
          ),
        };
      }),
    );
  }

  /**
   * Wait through control group recovery and required-camera interlocks, then observe
   * again. Throws `ControlGroupRecoveryEndedError` when the control group is disabled or faulted.
   */
  function observeWhenReady(text: ObservationText = {}) {
    return Effect.gen(function* () {
      while (true) {
        const observation = yield* observe(text, "ready").pipe(
          Effect.catch((error) =>
            error instanceof ObservationWaitTimedOut
              ? Effect.succeed(null)
              : Effect.fail(error),
          ),
        );
        if (observation === null) continue;
        const latest = controlGroupOf(yield* serverState());
        const revision = observation.revisions[controlGroup];
        if (revision !== undefined && latest.revision <= revision)
          return observation;
      }
    });
  }

  /** Factual conventions and the current server's robot description. */
  const context = serverState().pipe(
    Effect.map((state) => ({
      conventions: { ...robotToolContext },
      control_groups: state.control_groups.map((item) => ({
        name: item.control_group,
        profile: item.profile,
        description: item.description,
        jointNames: item.joint_names,
        maxJointSpeedDegreesPerSecond: (item.max_joint_speed * 180) / Math.PI,
        jawClosingAxis: item.jaw_closing_axis,
        surfaceGuard: modelResponse(item.surface_guard),
        hasGripper: item.gripper_opening !== null,
        fixedJointOrigins: item.fixed_joint_origins.map((origin) => ({
          joint: origin.joint,
          originMm: origin.origin_meters.map((coordinate) => coordinate * 1000),
        })),
      })),
      modelResultUnits:
        "Fields ending in _mm use millimeters and fields ending in _degrees use degrees; speeds use degrees per second in both inputs and outputs.",
    })),
  );

  function beginJob(
    job: Job,
    purpose: string,
    signal: AbortSignal,
    options: Parameters<RuaClient["startJobExecution"]>[3] = {},
    captureCameras?: readonly string[],
  ) {
    const operationId = newOperationId();
    return connection
      .startJobExecution(job, purpose, captureCameras, {
        ...options,
        operationId,
        onSubmission: (cancel) => tracking.pendingJobs.set(operationId, cancel),
        signal,
        requiredCameras,
      })
      .catch((error: unknown) => {
        if (error instanceof CommandRefusedError)
          tracking.pendingJobs.delete(operationId);
        throw error;
      });
  }

  async function runMotionStep(
    step: Job["steps"][number],
    expectedRevisions: Readonly<Record<string, number>> | undefined,
    purpose: string,
    signal: AbortSignal,
    traceContext: JobTraceContext,
  ): Promise<JobRun> {
    const execution = await beginJob({ steps: [step] }, purpose, signal, {
      traceContext,
      expectedRevisions,
    });
    const run = await execution.wait({ signal });
    tracking.pendingJobs.delete(execution.id);
    return run;
  }

  function motionStepResult(call: RobotToolCall, run: JobRun): RobotToolResult {
    const outcome = jobOutcome(run);
    if (outcome.kind === "refused") {
      return {
        ...toolCommandResult(call, {
          status: "refused",
          reason: outcome.reason,
          detail: outcome.detail,
        }),
        jobOutcome: outcome,
      };
    }
    if (outcome.kind === "uncertain" || outcome.records.length === 0) {
      return result(call, run, "incomplete", {
        jobOutcome: outcome,
        interruption: toolInterruption(
          outcome.records.some(
            ({ record }) => modelRecordRule(record).class === "faulted",
          ),
          outcome.kind === "uncertain",
        ),
      });
    }
    return {
      ...toolCommandResult(call, {
        status: "accepted",
        records: outcome.records,
      }),
      jobOutcome: outcome,
    };
  }

  function executeCall(
    item: ReturnType<typeof parseRobotToolCall>,
    revisions: Readonly<Record<string, number>> | undefined,
    traceContext: Parameters<Parameters<ToolCallWrapper>[1]>[0],
    historyContext: Parameters<Parameters<ToolCallWrapper>[1]>[1],
  ) {
    const jobTrace = {
      task_id: options.taskId ?? historyContext?.task_id ?? null,
      turn_id: historyContext?.turn_id ?? null,
      tool_call_id: item.call.id,
      trace: traceContext
        ? {
            traceparent: traceContext.traceparent,
            tracestate: traceContext.tracestate ?? null,
          }
        : undefined,
    };
    return match(item)
      .with({ kind: "invalid" }, ({ call, error }) =>
        Effect.sync(() => result(call, error, "incomplete")),
      )
      .with({ kind: "preview" }, (item) =>
        Effect.gen(function* () {
          const previewBatch = {
            control_group: item.controlGroup,
            poses: item.poses.map((pose) => ({
              ...pose,
              pose: {
                ...pose.pose,
                ...capMotion(pose.pose, options.motionLimits ?? {}),
              },
              id: newOperationId(),
            })),
          };
          const response = yield* fromPromise((signal) =>
            connection.previewPoses(previewBatch, signal),
          );
          const answersById = new Map(
            response.results.map((candidate) => [
              candidate.id,
              candidate.answer,
            ]),
          );
          return result(item.call, {
            results: previewBatch.poses.map((candidate) => {
              const answer = answersById.get(candidate.id);
              if (answer === undefined)
                throw new Error("Missing preview candidate result");
              return { answer };
            }),
          });
        }),
      )
      .with({ kind: "observe_robot" }, (item) =>
        Effect.gen(function* () {
          yield* Effect.sleep(item.wait * 1000);
          if (item.source === "last_job_run") {
            const selection = tracking.jobImages.selection();
            if (selection && !tracking.jobImages.snapshot())
              yield* refreshJobImages(selection);
            const history = tracking.jobImages.snapshot();
            if (!history)
              return result(
                item.call,
                "No job image history is available; none was captured or it expired.",
                "incomplete",
              );
            return result(
              item.call,
              {
                source: "last_job_run",
                job_call_id: history.callId,
                missed_samples: history.missedSamples,
                truncated: history.truncated,
                images: history.images.map((image) => ({
                  camera: image.camera,
                  elapsed_seconds: image.elapsedSeconds,
                  retrieved_between_unix_seconds:
                    image.retrievedBetweenUnixSeconds,
                  boundary: image.boundary,
                })),
              },
              "returned",
              { jobImages: history },
            );
          }
          const observation = yield* captureObservation("immediate");
          return result(item.call, observation.data, "returned", {
            cameras: observation.cameras,
          });
        }),
      )
      .with({ kind: "rehome" }, (item) =>
        fromPromise((signal) =>
          runMotionStep(
            { control_groups: { [item.controlGroup]: { kind: "rehome" } } },
            revisions,
            "Return the control group to its saved home pose.",
            signal,
            jobTrace,
          ),
        ).pipe(Effect.map((run) => motionStepResult(item.call, run))),
      )
      .with({ kind: "stop" }, ({ controlGroup, call }) =>
        fromPromise((signal) =>
          connection
            .controlGroup(controlGroup, { signal, traceContext })
            .stop()
            .then((answer) => toolCommandResult(call, answer)),
        ),
      )
      .with({ kind: "run_job" }, ({ call, job, purpose }) =>
        Effect.gen(function* () {
          const submission = tracking.jobImages.beginSubmission(call.id);
          const { execution, selection } = yield* fromPromise((signal) =>
            beginJob(
              capJob(job, options.motionLimits),
              purpose,
              signal,
              {
                expectedRevisions: revisions,
                operator: { holder: "agent", label: "Agent" },
                traceContext: jobTrace,
              },
              captureCameras,
            ),
          ).pipe(
            Effect.map((execution) => ({
              execution,
              selection: tracking.jobImages.finishSubmission(
                submission,
                captureCameras.length ? execution.id : undefined,
              ),
            })),
            Effect.ensuring(
              Effect.sync(() => {
                tracking.jobImages.finishSubmission(submission);
              }),
            ),
          );
          const sequence = yield* fromPromise((signal) =>
            execution.wait({ signal }),
          );
          tracking.pendingJobs.delete(execution.id);
          if (selection) yield* refreshJobImages(selection);
          const outcome = jobOutcome(sequence);
          const outcomes = sequence.steps
            .flat()
            .map(({ record }) => modelRecordRule(record).class);
          const state = yield* serverState().pipe(
            Effect.catch((error) =>
              error instanceof RuaTimeoutError
                ? Effect.succeed(null)
                : Effect.fail(error),
            ),
          );
          const modes = (state?.control_groups ?? [])
            .filter((candidate) =>
              sequence.control_groups.includes(candidate.control_group),
            )
            .map((candidate) => candidate.mode);
          return result(
            call,
            sequence,
            outcome.kind === "completed" ? "returned" : "incomplete",
            {
              jobOutcome: outcome,
              interruption: toolInterruption(
                outcomes.includes("faulted") || modes.includes("faulted"),
                state === null ||
                  outcome.kind === "uncertain" ||
                  outcomes.includes("interrupted") ||
                  modes.includes("disconnected") ||
                  modes.includes("reconnected"),
              ),
            },
          );
        }),
      )
      .exhaustive();
  }

  function execute(
    calls: readonly RobotToolCall[],
    revisions?: Readonly<Record<string, number>>,
    wrap: ToolCallWrapper = (_call, run) => run(),
  ) {
    return Effect.gen(function* () {
      const parsed = calls.map((call) =>
        parseRobotToolCall(call, {
          controlGroup,
          jobScope: catalog.jobScope,
          jobActions: catalog.jobActions,
          hasJointLimits: motionLimitKeys.some(
            (key) => options.motionLimits?.[key] != null,
          ),
          availableToolNames,
        }),
      );
      const results = yield* Effect.forEach(
        parsed,
        (item) => {
          let started = false;
          return fromPromise((wrapperSignal) =>
            wrap(item.call, async (traceContext, historyContext) => {
              wrapperSignal.throwIfAborted();
              if (started)
                throw new Error("A tool wrapper may run its call only once");
              started = true;
              try {
                return await runSdkEffect(
                  executeCall(item, revisions, traceContext, historyContext),
                  wrapperSignal,
                );
              } catch (error) {
                if (error instanceof CommandRefusedError)
                  return result(item.call, error.detail, "incomplete");
                throw error;
              }
            }),
          ).pipe(
            Effect.catch((error) =>
              Effect.sync(() =>
                result(
                  item.call,
                  `Tool call failed; its outcome may be unknown: ${String(error)}`,
                  "incomplete",
                  { interruption: "interrupted" },
                ),
              ),
            ),
          );
        },
        { concurrency: "unbounded" },
      );
      if (formatter === defaultFormatter) return results;
      // WHY: Format after execution and error classification. A callback failure must
      // propagate without retrying a command or being treated as a robot failure.
      return results.map((result): RobotToolResult => {
        const content = formatter(
          structuredClone({
            kind: "result",
            data: result.data,
            call: result.call,
            cameras: result.jobImages ? {} : result.cameras,
            jobImages: result.jobImages,
          }),
        );
        return {
          ...result,
          text: content.text,
          cameras: content.cameras,
          get modelData() {
            return parseModelData(this.text);
          },
        };
      });
    });
  }

  /**
   * Wait until the control group holds again with no interlock of its own after a
   * disconnect or a recovery approval. False when the control group is disabled or faulted first.
   */
  const waitForControlGroupRecovery = Effect.gen(function* () {
    while (true) {
      const selected = controlGroupOf(yield* serverState());
      if (selected.mode === "faulted" || selected.mode === "disabled")
        return false;
      if (selected.mode === "holding" && selected.interlocks.length === 0)
        return true;
      // WHY: A fresh frame wakes recovery immediately. The timeout is a liveness backstop.
      yield* fromPromise((signal) =>
        connection.waitForState(() => true, {
          signal,
          fresh: true,
          timeoutMilliseconds: 1000,
        }),
      ).pipe(
        Effect.catch((error) =>
          error instanceof RuaTimeoutError ? Effect.void : Effect.fail(error),
        ),
      );
    }
  });

  return {
    tools: catalog.tools.map((tool) => ({
      ...structuredClone(tool),
      description: options.descriptions?.[tool.name] ?? tool.description,
    })),
    observe: (text?: ObservationText): Promise<RobotObservation> =>
      runSdkEffect(observe(text), signal),
    observeWhenReady: (text?: ObservationText): Promise<RobotObservation> =>
      runSdkEffect(observeWhenReady(text), signal),
    context: () => runSdkEffect(context, signal),
    execute: (
      calls: readonly RobotToolCall[],
      revisions?: Readonly<Record<string, number>>,
      wrap?: ToolCallWrapper,
    ) => runSdkEffect(execute(calls, revisions, wrap), signal),
    waitForControlGroupRecovery: () =>
      runSdkEffect(waitForControlGroupRecovery, signal),
    /** Selected images from the latest job run, retained for at most five minutes. */
    jobImages: () => tracking.jobImages.snapshot(),
    async cancelActiveJobs(): Promise<void> {
      const cancellations = await Promise.allSettled(
        [...tracking.pendingJobs].map(async ([id, cancel]) => {
          await cancel();
          tracking.pendingJobs.delete(id);
        }),
      );
      const errors = cancellations.flatMap((cancellation) =>
        cancellation.status === "rejected" ? [String(cancellation.reason)] : [],
      );
      if (errors.length) throw new Error(errors.join(", "));
    },
    close: tracking.close,
  };
}
