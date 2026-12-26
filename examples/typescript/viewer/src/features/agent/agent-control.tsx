import {
  AssistantRuntimeProvider,
  AttachmentPrimitive,
  ComposerPrimitive,
  MessageNotSentError,
  type ThreadMessageLike,
  ThreadPrimitive,
  useExternalStoreRuntime,
} from "@assistant-ui/react";
import type { RobotState } from "hebbian-rua";
import { ArrowUp, ImagePlus, Square } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button.js";
import { Input } from "@/components/ui/input.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { Switch } from "@/components/ui/switch.js";
import { Tooltip } from "@/components/ui/tooltip.js";
import {
  browserStorageIfAvailable,
  readBrowserStorageItemIfAvailable,
  writeBrowserStorageItemIfAvailable,
} from "@/lib/browser-storage.js";
import {
  DEFAULT_INFERENCE_MODE,
  DEFAULT_OPENAI_MODEL,
  DEFAULT_REASONING_EFFORT,
} from "../../../../agent/src/providers/types.js";
import {
  inferenceModeSchema,
  MAX_RUN_REQUEST_BYTES,
  providerSchema,
  reasoningEffortSchema,
} from "../../../shared/run-api.js";
import { errorMessage } from "../../errors.js";
import {
  decideStart,
  defaultRunControlGroups,
  inferenceModeOptions,
  isRunActive,
  isRunControlGroupEnabled,
  type RunFormValues,
  type RunRequest,
  runStatusLine,
} from "../../run-logic.js";
import type { TraceSpan } from "../../span-time.js";
import type {
  AgentModelSelection,
  AgentRunOptions,
} from "../settings/preferences.js";
import {
  JPEG_DATA_URL_PREFIX,
  PROMPT_IMAGE_TYPES,
  preparePromptImage,
} from "./prompt-image.js";
import { TaskThread, taskMessages } from "./task-thread.js";
import type { useAgentRun } from "./use-agent-run.js";

const CUSTOM_MODEL_OPTION = "__custom__";

export function AgentControl({
  serverState,
  cameraNames,
  agent,
  startingRun,
  onStartRun,
  runError,
  controlGroupName,
  onRequestEnable,
  controlGroupSelectionLocked = false,
  modelSelection,
  onModelSelectionChange,
  runOptions,
  onRunOptionsChange,
  onStopRun,
  stoppingRun,
  runSpans,
  showRunActivity,
  onClearActivity,
  onViewRunDetails,
}: {
  serverState: RobotState | null;
  cameraNames: string[];
  agent: ReturnType<typeof useAgentRun>;
  startingRun: boolean;
  onStartRun: (request: RunRequest) => Promise<boolean>;
  runError: string;
  controlGroupName: string;
  onRequestEnable: (controlGroup: string) => void;
  controlGroupSelectionLocked?: boolean;
  modelSelection: AgentModelSelection;
  onModelSelectionChange: (selection: AgentModelSelection) => void;
  runOptions: AgentRunOptions;
  onRunOptionsChange: (options: AgentRunOptions) => void;
  onStopRun: () => Promise<void>;
  stoppingRun: boolean;
  runSpans: TraceSpan[];
  showRunActivity: boolean;
  onClearActivity?: () => void;
  onViewRunDetails?: () => void;
}) {
  const [task, setTask] = useState(() => {
    const storage = browserStorageIfAvailable("localStorage");
    return storage === null
      ? ""
      : (readBrowserStorageItemIfAvailable(storage, "hebbian-agent-task:v1") ??
          "");
  });
  const sendBlockerNotice = useRef<HTMLParagraphElement>(null);
  const lastCompositionEnd = useRef<number | null>(null);
  const {
    reasoning: preferredReasoning,
    preferredInferenceMode,
    cameras,
  } = runOptions;
  const [preparingImages, setPreparingImages] = useState(0);
  const preparingPromptImage = preparingImages > 0;
  const [promptImageError, setPromptImageError] = useState("");
  const { run, status, providers, providersError } = agent;
  const usableProviders =
    providers?.filter(
      ({ available, provider }) => available || !!agent.browserKey(provider),
    ) ?? [];
  const currentProvider = usableProviders.find(
    ({ provider }) => provider === modelSelection?.provider,
  );
  const selectedProvider = currentProvider?.provider;
  const customModelSelected =
    currentProvider !== undefined && modelSelection?.custom === true;
  const requestedPreset =
    modelSelection?.model ??
    (selectedProvider === "openai" ? DEFAULT_OPENAI_MODEL : undefined);
  const presetModel =
    currentProvider?.models.find(({ id }) => id === requestedPreset)?.id ?? "";
  const model = customModelSelected
    ? (modelSelection.model ?? "")
    : presetModel;
  const supportsPersistent =
    selectedProvider === "openai" && model === DEFAULT_OPENAI_MODEL;
  const reasoning =
    preferredReasoning === "persistent" && !supportsPersistent
      ? DEFAULT_REASONING_EFFORT
      : preferredReasoning;
  const inferenceModes = inferenceModeOptions(currentProvider?.provider);
  const preferredInferenceModeIsSupported = inferenceModes.some(
    ({ value }) => value === preferredInferenceMode,
  );
  const inferenceMode = preferredInferenceModeIsSupported
    ? preferredInferenceMode
    : DEFAULT_INFERENCE_MODE;
  const [selectedRunControlGroups, setSelectedRunControlGroups] = useState<
    string[] | null
  >(null);
  const controllerControlGroups = serverState?.control_groups ?? [];
  const controlGroupNames = controllerControlGroups.map(
    ({ control_group: controlGroup }) => controlGroup,
  );
  const hasControlGroupPicker = controlGroupNames.length > 0;
  const runControlGroups =
    selectedRunControlGroups ??
    defaultRunControlGroups(controllerControlGroups);
  const unavailableControlGroup =
    controllerControlGroups.find(
      (controlGroup) =>
        runControlGroups.includes(controlGroup.control_group) &&
        controlGroup.mode !== "holding",
    ) ??
    (runControlGroups.length === 0 &&
    controllerControlGroups.every(({ mode }) => !isRunControlGroupEnabled(mode))
      ? (controllerControlGroups.find(
          (controlGroup) => controlGroup.control_group === controlGroupName,
        ) ?? controllerControlGroups[0])
      : undefined);
  const form: RunFormValues = {
    task,
    controlGroup: runControlGroups[0] ?? "",
    ...(runControlGroups.length > 1 ? { controlGroups: runControlGroups } : {}),
    cameras: cameraNames.filter((name) => cameras[name] ?? true).join(","),
    provider: selectedProvider ?? "",
    model,
    reasoningEffort: reasoning,
    inferenceMode,
  };
  const decision = decideStart(form, run, controlGroupNames, startingRun);
  const active = isRunActive(run);
  const runStopping = stoppingRun || run?.phase.state === "stopping";
  const settingsLocked = startingRun || active;
  const controlGroupNeedsEnable =
    unavailableControlGroup?.mode === "disabled" ||
    unavailableControlGroup?.mode === "reconnected";
  let unavailable = "";
  if (!serverState) {
    unavailable = "Connect to the RUA server to start a task.";
  } else if (status === "unreachable") {
    unavailable = "Agent server unavailable.";
  } else if (providersError) {
    unavailable = `Could not load model providers: ${providersError}`;
  } else if (providers === null) {
    unavailable = "Checking model providers…";
  } else if (unavailableControlGroup) {
    const label =
      controlGroupNames.length > 1
        ? unavailableControlGroup.control_group
        : "the control group";
    if (
      unavailableControlGroup.mode === "disconnected" ||
      unavailableControlGroup.sampled_unix_nano === null
    ) {
      unavailable = `No live feedback from ${label}. Check the controller connection.`;
    } else if (unavailableControlGroup.mode === "faulted") {
      unavailable = `Clear the fault on ${label} before starting a task.`;
    } else {
      unavailable = controlGroupNeedsEnable
        ? `Enable ${label} to start a task.`
        : `Wait for ${label} to hold before starting a task.`;
    }
  }
  const noProviders = providers !== null && usableProviders.length === 0;
  const startBlocker =
    unavailable ||
    (noProviders ? "Add a model API key to send a task." : "") ||
    (preparingPromptImage ? "Preparing image…" : "");
  const sendBlocker =
    startBlocker || (decision.kind === "blocked" ? decision.reason : "");
  const blockerLink =
    controlGroupNeedsEnable &&
    unavailableControlGroup?.control_group === controlGroupName &&
    startBlocker === unavailable
      ? { label: "Open group controls", href: "#enable-control-group" }
      : status === "unreachable" && serverState
        ? { label: "Connection settings", href: "#settings/agent" }
        : noProviders && !unavailable
          ? { label: "Add API key", href: "#settings/model-keys" }
          : undefined;
  const blockerField =
    startBlocker || settingsLocked
      ? undefined
      : !task.trim()
        ? { label: "Write task", id: "agent-task" }
        : !selectedProvider
          ? { label: "Choose provider", id: "agent-provider" }
          : !model.trim()
            ? {
                label: "Choose model",
                id: customModelSelected ? "agent-custom-model" : "agent-model",
              }
            : undefined;
  const runtime = useExternalStoreRuntime<ThreadMessageLike>({
    messages: showRunActivity ? taskMessages(run, runSpans) : [],
    convertMessage: (message) => message,
    isRunning: active,
    isSendDisabled: !!sendBlocker,
    onCancel: onStopRun,
    // CONSTRAINT: Task submission belongs to the form. If Assistant UI attempts a chat send,
    // reject it so the library keeps the draft.
    onNew: async () => {
      throw new MessageNotSentError();
    },
    adapters: {
      attachments: {
        accept: PROMPT_IMAGE_TYPES,
        add: async ({ file }) => {
          setPreparingImages((count) => count + 1);
          setPromptImageError("");
          try {
            const image = await preparePromptImage(file);
            return {
              id: crypto.randomUUID(),
              type: "image",
              name: image.filename,
              contentType: "image/jpeg",
              file,
              content: [
                {
                  type: "image",
                  image: JPEG_DATA_URL_PREFIX + image.jpegBase64,
                },
              ],
              status: { type: "requires-action", reason: "composer-send" },
            };
          } catch (error: unknown) {
            setPromptImageError(errorMessage(error));
            throw error;
          } finally {
            setPreparingImages((count) => count - 1);
          }
        },
        remove: async () => {
          setPromptImageError("");
        },
        send: async (attachment) => ({
          ...attachment,
          content: attachment.content ?? [],
          status: { type: "complete" },
        }),
      },
    },
  });

  async function submitTask(): Promise<void> {
    if (sendBlocker || decision.kind === "blocked") return;
    const promptImages = runtime.thread.composer
      .getState()
      .attachments.flatMap((attachment) => {
        const image = attachment.content?.find((part) => part.type === "image");
        return image?.image.startsWith(JPEG_DATA_URL_PREFIX)
          ? [
              {
                filename: attachment.name,
                jpegBase64: image.image.slice(JPEG_DATA_URL_PREFIX.length),
              },
            ]
          : [];
      });
    const request = promptImages.length
      ? { ...decision.request, promptImages }
      : decision.request;
    const requestSize = new TextEncoder().encode(
      JSON.stringify(request),
    ).byteLength;
    if (requestSize > MAX_RUN_REQUEST_BYTES - 64 * 1024) {
      setPromptImageError(
        "The task and images are too large. Remove some images and try again.",
      );
      return;
    }
    await onStartRun(request);
  }

  useEffect(() => {
    runtime.thread.composer.setText(task);
  }, [runtime, task]);
  return (
    <section className="agent-control" aria-label="Agent control">
      <AssistantRuntimeProvider runtime={runtime}>
        <ThreadPrimitive.Root>
          {showRunActivity && run && (
            <>
              <div className="flex items-center justify-between gap-2">
                <h3>Task activity</h3>
                <div className="flex flex-wrap gap-1">
                  <Button
                    type="button"
                    variant="ghost"
                    onClick={onViewRunDetails}
                  >
                    View run details
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    onClick={onClearActivity}
                  >
                    Clear activity
                  </Button>
                </div>
              </div>
              <TaskThread />
            </>
          )}
          <ComposerPrimitive.Root
            aria-label="Run a task"
            className="grid gap-3"
            onSubmit={(event) => {
              // WHY: Assistant UI clears the draft when it handles the submit event.
              event.preventDefault();
              void submitTask();
            }}
          >
            {hasControlGroupPicker && (
              <fieldset
                className="flex flex-wrap gap-x-4 gap-y-2 text-sm"
                disabled={settingsLocked}
              >
                <legend className="mb-1 font-medium">
                  Control groups for this run
                </legend>
                {controllerControlGroups.map(
                  ({ control_group: controlGroup, mode }) => {
                    const checked = runControlGroups.includes(controlGroup);
                    if (!checked && !isRunControlGroupEnabled(mode)) {
                      const canEnable =
                        mode === "disabled" || mode === "reconnected";
                      return (
                        <button
                          key={controlGroup}
                          type="button"
                          aria-label={
                            canEnable
                              ? `Enable ${controlGroup} before selecting it`
                              : controlGroup
                          }
                          disabled={!canEnable || controlGroupSelectionLocked}
                          data-reveal-enable-control-group={
                            canEnable ? "" : undefined
                          }
                          className="flex items-center gap-2 disabled:opacity-50"
                          onClick={() => onRequestEnable(controlGroup)}
                        >
                          <span
                            aria-hidden="true"
                            className="size-3.5 rounded-sm border border-input"
                          />
                          {controlGroup}
                        </button>
                      );
                    }
                    return (
                      <label
                        key={controlGroup}
                        className="flex items-center gap-2"
                      >
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={(event) => {
                            setSelectedRunControlGroups(
                              event.currentTarget.checked
                                ? [...runControlGroups, controlGroup]
                                : runControlGroups.filter(
                                    (name) => name !== controlGroup,
                                  ),
                            );
                          }}
                        />
                        {controlGroup}
                      </label>
                    );
                  },
                )}
              </fieldset>
            )}
            <label className="sr-only" htmlFor="agent-task">
              Task
            </label>
            <div className="grid gap-2 rounded-xl border border-border bg-background p-2 focus-within:ring-2 focus-within:ring-ring/50">
              <ComposerPrimitive.Input
                id="agent-task"
                value={task}
                className="min-h-20 resize-y border-0 bg-transparent shadow-none focus-visible:ring-0"
                disabled={settingsLocked}
                onChange={(event) => {
                  const taskDraft = event.currentTarget.value;
                  setTask(taskDraft);
                  const storage = browserStorageIfAvailable("localStorage");
                  if (storage !== null) {
                    writeBrowserStorageItemIfAvailable(
                      storage,
                      "hebbian-agent-task:v1",
                      taskDraft,
                    );
                  }
                }}
                submitMode="enter"
                unstable_insertNewlineOnTouchEnter
                onCompositionEnd={(event) => {
                  lastCompositionEnd.current = event.timeStamp;
                }}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    lastCompositionEnd.current !== null &&
                    Math.abs(event.timeStamp - lastCompositionEnd.current) < 50
                  ) {
                    event.preventDefault();
                  }
                }}
                placeholder="Describe what the robot should do"
              />
              <ComposerPrimitive.Attachments>
                {({ attachment }) => (
                  <div className="flex min-w-0 items-center gap-2">
                    {attachment.content?.[0]?.type === "image" && (
                      <img
                        className="h-12 w-12 shrink-0 rounded object-contain"
                        src={attachment.content[0].image}
                        alt=""
                      />
                    )}
                    <span className="min-w-0 break-all">
                      <AttachmentPrimitive.Name />
                    </span>
                    <AttachmentPrimitive.Remove
                      type="button"
                      className="text-sm underline"
                      disabled={settingsLocked || preparingPromptImage}
                    >
                      Remove image
                    </AttachmentPrimitive.Remove>
                  </div>
                )}
              </ComposerPrimitive.Attachments>
              <p className="empty:hidden" role="status">
                {preparingPromptImage ? "Preparing image…" : promptImageError}
              </p>
              <div className="flex items-center justify-between gap-2">
                <Tooltip
                  text="Attach image"
                  disabled={settingsLocked || preparingPromptImage}
                  className="inline-flex"
                >
                  <ComposerPrimitive.AddAttachment
                    type="button"
                    className="inline-flex size-8 items-center justify-center rounded-lg hover:bg-muted disabled:opacity-50"
                    aria-label="Attach image"
                    disabled={settingsLocked || preparingPromptImage}
                    multiple
                  >
                    <ImagePlus aria-hidden="true" className="size-4" />
                  </ComposerPrimitive.AddAttachment>
                </Tooltip>
                {active ? (
                  <Tooltip
                    text={runStopping ? "Stopping run…" : "Stop run"}
                    disabled={runStopping}
                    className="inline-flex"
                  >
                    <ComposerPrimitive.Cancel
                      type="button"
                      className="inline-flex size-8 items-center justify-center rounded-lg bg-destructive-soft text-destructive disabled:opacity-50"
                      aria-label={runStopping ? "Stopping run" : "Stop run"}
                      disabled={runStopping}
                    >
                      <Square
                        aria-hidden="true"
                        className="size-4 fill-current"
                      />
                    </ComposerPrimitive.Cancel>
                  </Tooltip>
                ) : blockerField ? (
                  <Button
                    type="button"
                    aria-describedby="agent-send-blocker"
                    onClick={() =>
                      document.getElementById(blockerField.id)?.focus()
                    }
                  >
                    {blockerField.label}
                  </Button>
                ) : sendBlocker && !startingRun ? (
                  <Button
                    type="button"
                    variant="outline"
                    size="lg"
                    aria-label="Send unavailable. Show why"
                    aria-describedby="agent-send-blocker"
                    onClick={() => sendBlockerNotice.current?.focus()}
                  >
                    <ArrowUp aria-hidden="true" className="size-4" />
                    Send
                  </Button>
                ) : (
                  <button
                    className="inline-flex min-h-9 items-center justify-center gap-2 rounded-lg bg-primary px-3 text-sm font-medium text-primary-foreground disabled:bg-disabled disabled:text-disabled-foreground"
                    type="submit"
                    aria-describedby={
                      sendBlocker ? "agent-send-blocker" : undefined
                    }
                    disabled={!!sendBlocker}
                  >
                    <ArrowUp aria-hidden="true" className="size-4" />
                    {startingRun ? "Sending…" : "Send"}
                  </button>
                )}
              </div>
            </div>
            <div
              hidden={!sendBlocker || active}
              className="not-hidden:flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1 rounded-lg border border-border bg-background px-3 py-2 focus-within:outline-2 focus-within:outline-offset-2 focus-within:outline-current"
            >
              <p
                id="agent-send-blocker"
                ref={sendBlockerNotice}
                tabIndex={-1}
                className="text-sm text-foreground empty:hidden"
                role="status"
              >
                {active ? "" : sendBlocker}
              </p>
              {blockerLink && !active && !startingRun && (
                <a
                  className="text-sm font-semibold underline underline-offset-4"
                  href={blockerLink.href}
                  aria-describedby="agent-send-blocker"
                >
                  {blockerLink.label}
                </a>
              )}
            </div>
            <fieldset
              className="grid gap-4 border-0 sm:grid-cols-2"
              disabled={settingsLocked}
            >
              <legend className="sr-only">Model selection</legend>
              <label htmlFor="agent-provider">
                Provider
                <NativeSelect
                  id="agent-provider"
                  name="provider"
                  required
                  disabled={usableProviders.length === 0}
                  value={selectedProvider ?? ""}
                  onChange={(event) => {
                    onModelSelectionChange({
                      provider: providerSchema.parse(event.currentTarget.value),
                      model: null,
                    });
                  }}
                >
                  <NativeSelectOption value="" disabled>
                    {providers === null
                      ? "Loading providers…"
                      : noProviders
                        ? "No providers configured"
                        : "Select a provider"}
                  </NativeSelectOption>
                  {usableProviders.map(({ provider, label }) => (
                    <NativeSelectOption key={provider} value={provider}>
                      {label}
                    </NativeSelectOption>
                  ))}
                </NativeSelect>
              </label>
              <label htmlFor="agent-model">
                Model
                <NativeSelect
                  id="agent-model"
                  name="model"
                  required
                  disabled={!currentProvider}
                  value={
                    customModelSelected ? CUSTOM_MODEL_OPTION : presetModel
                  }
                  onChange={(event) => {
                    if (!currentProvider) return;
                    const { value } = event.currentTarget;
                    const provider = currentProvider.provider;
                    onModelSelectionChange(
                      value === CUSTOM_MODEL_OPTION
                        ? { provider, model: null, custom: true }
                        : { provider, model: value },
                    );
                  }}
                >
                  <NativeSelectOption value="" disabled>
                    Select a model
                  </NativeSelectOption>
                  {currentProvider?.models.map(({ id, label }) => (
                    <NativeSelectOption key={id} value={id}>
                      {label}
                    </NativeSelectOption>
                  ))}
                  <NativeSelectOption value={CUSTOM_MODEL_OPTION}>
                    Other
                  </NativeSelectOption>
                </NativeSelect>
              </label>
              <a
                className="w-fit text-sm underline underline-offset-2 sm:col-span-2"
                href="#settings/model-keys"
              >
                {usableProviders.length > 0
                  ? "Add more providers in Settings"
                  : "Add providers in Settings"}
              </a>
              {customModelSelected && (
                <label className="sm:col-span-2" htmlFor="agent-custom-model">
                  Model ID
                  <Input
                    id="agent-custom-model"
                    name="customModel"
                    type="text"
                    required
                    disabled={!currentProvider}
                    autoComplete="off"
                    autoCapitalize="none"
                    autoCorrect="off"
                    spellCheck={false}
                    value={model}
                    onChange={(event) => {
                      onModelSelectionChange({
                        provider: modelSelection.provider,
                        model: event.currentTarget.value || null,
                        custom: true,
                      });
                    }}
                  />
                </label>
              )}
            </fieldset>
            <details className="control-options">
              <summary>Run options</summary>
              <fieldset
                className="grid gap-3 border-0"
                disabled={settingsLocked}
              >
                <legend className="sr-only">Run options</legend>
                <div className="grid gap-4 sm:grid-cols-2">
                  <label htmlFor="agent-reasoning">
                    Reasoning
                    <NativeSelect
                      id="agent-reasoning"
                      value={reasoning}
                      onChange={(event) =>
                        onRunOptionsChange({
                          ...runOptions,
                          reasoning: reasoningEffortSchema.parse(
                            event.currentTarget.value,
                          ),
                        })
                      }
                    >
                      <NativeSelectOption value="low">Low</NativeSelectOption>
                      <NativeSelectOption value="medium">
                        Medium
                      </NativeSelectOption>
                      <NativeSelectOption value="high">High</NativeSelectOption>
                      <NativeSelectOption value="xhigh">
                        Extra high
                      </NativeSelectOption>
                      <NativeSelectOption
                        value="persistent"
                        disabled={!supportsPersistent}
                      >
                        Persistent
                      </NativeSelectOption>
                    </NativeSelect>
                  </label>
                  <label htmlFor="agent-inference-mode">
                    Inference mode
                    <NativeSelect
                      id="agent-inference-mode"
                      value={inferenceMode}
                      onChange={(event) =>
                        onRunOptionsChange({
                          ...runOptions,
                          preferredInferenceMode: inferenceModeSchema.parse(
                            event.currentTarget.value,
                          ),
                        })
                      }
                    >
                      {inferenceModes.map(({ value, label }) => (
                        <NativeSelectOption key={value} value={value}>
                          {label}
                        </NativeSelectOption>
                      ))}
                    </NativeSelect>
                  </label>
                </div>
                <fieldset className="grid gap-2 border-0">
                  <legend className="font-medium">Cameras for the agent</legend>
                  {cameraNames.length > 0 ? (
                    <p>Robot motion continues if a camera disconnects.</p>
                  ) : (
                    <p>No live feeds. See Cameras in Workspace.</p>
                  )}
                  {cameraNames.map((name) => (
                    <label
                      key={name}
                      className="setting-switch"
                      htmlFor={`agent-camera-${encodeURIComponent(name)}`}
                    >
                      {name}
                      <Switch
                        id={`agent-camera-${encodeURIComponent(name)}`}
                        checked={cameras[name] ?? true}
                        onCheckedChange={(enabled) =>
                          onRunOptionsChange({
                            ...runOptions,
                            cameras: { ...cameras, [name]: enabled },
                          })
                        }
                      />
                    </label>
                  ))}
                </fieldset>
              </fieldset>
            </details>
          </ComposerPrimitive.Root>
        </ThreadPrimitive.Root>
      </AssistantRuntimeProvider>
      <p className="empty:hidden" role="status">
        {runError}
      </p>
      {run && !runStopping && (
        <p className="first-letter:uppercase">
          {runStatusLine(run, Date.now() / 1000)}
        </p>
      )}
    </section>
  );
}
