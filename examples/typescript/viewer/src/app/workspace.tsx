import type { LiveRun, RobotState } from "hebbian-rua";
import { commandPlan, commandWasLimited } from "hebbian-rua";
import { BotIcon, HandIcon, TriangleAlertIcon, XIcon } from "lucide-react";
import {
  type ReactNode,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Alert } from "@/components/ui/alert.js";
import { Button } from "@/components/ui/button.js";
import { Card } from "@/components/ui/card.js";
import {
  browserStorageIfAvailable,
  readBrowserStorageItemIfAvailable,
  writeBrowserStorageItemIfAvailable,
} from "@/lib/browser-storage.js";
import { agentApi } from "../agent-api.js";
import { errorMessage } from "../errors.js";
import { AgentControl } from "../features/agent/agent-control.js";
import { useAgentRun } from "../features/agent/use-agent-run.js";
import { CameraInviteSetup } from "../features/cameras/camera-invite-setup.js";
import {
  type CameraRoomState,
  CameraView,
} from "../features/cameras/live-cameras.js";
import { useMediaStatus } from "../features/cameras/use-media-status.js";
import { controlModeLockReason } from "../features/control/control-mode.js";
import {
  ControllerConnectionStatus,
  ControllerRecovery,
  useControllerGroups,
} from "../features/control/controller-recovery.js";
import { GroupControl } from "../features/control/group-control.js";
import { ManualControl } from "../features/control/manual-control.js";
import { HistoryPanel } from "../features/history/history-panel.js";
import {
  RobotScene,
  type SceneProjection,
} from "../features/robot-scene/robot-scene.js";
import { RunPanels } from "../features/run/run-panels.js";
import {
  type RecordingPolicy,
  SessionControls,
  useRobotSession,
} from "../features/session/session-controls.js";
import { SettingsPage } from "../features/settings/settings-page.js";
import type { useViewerPreferences } from "../features/settings/use-viewer-preferences.js";
import { LiveTelemetry } from "../features/telemetry/joint-charts.js";
import { viewerFeedback } from "../live-feedback.js";
import { groupControl } from "../manual-jobs.js";
import { isRunActive, type RunRequest } from "../run-logic.js";
import { formatMotionDetail } from "../shared/measurements.js";
import {
  type ViewerNavigationLink,
  ViewerShell,
} from "../shared/navigation.js";
import { useServerState } from "../use-server-state.js";
import { serverConnection } from "../viewer-connection.js";
import "./ui.css";
import "./workspace.css";

type Position = [number, number, number];
const CONTROL_MODES = [
  { value: "agent", label: "Agent", Icon: BotIcon },
  { value: "manual", label: "Manual", Icon: HandIcon },
] as const;
type ControlMode = (typeof CONTROL_MODES)[number]["value"];
const CONTROL_MODE_KEY = "hebbian-viewer-control-mode:v1";
const EMPTY_SPANS: LiveRun["spans"] = [];
const noSeek = (): void => {};

function RecoveryControls({ state }: { state: RobotState | null }) {
  const [messages, setMessages] = useState<Record<string, string>>({});
  const [pending, setPending] = useState<string | null>(null);
  async function recover(controlGroupName: string): Promise<void> {
    const controlGroup = state?.control_groups.find(
      (candidate) => candidate.control_group === controlGroupName,
    );
    if (controlGroup?.mode !== "faulted") return;
    const fresh = viewerFeedback.hasRecentSample(controlGroupName, 1_000);
    if (!fresh || pending !== null) return;
    setMessages((previous) => ({ ...previous, [controlGroupName]: "" }));
    setPending(controlGroupName);
    try {
      const answer = await groupControl(controlGroupName).clearFault();
      if (answer.status === "refused") throw new Error(answer.detail);
    } catch (error: unknown) {
      setMessages((previous) => ({
        ...previous,
        [controlGroupName]: `Could not clear fault: ${errorMessage(error)}`,
      }));
    } finally {
      setPending(null);
    }
  }
  return (
    <div className="recovery">
      {state?.control_groups.map((controlGroup) => {
        const fresh = viewerFeedback.hasRecentSample(
          controlGroup.control_group,
          1_000,
        );
        const issue = controlGroup.fault || controlGroup.active_trip;
        const error = messages[controlGroup.control_group];
        return (
          (issue || error || controlGroup.mode === "faulted") && (
            <Alert
              key={controlGroup.control_group}
              role="status"
              variant="destructive"
              className="flex flex-wrap items-center gap-3"
            >
              {(issue || controlGroup.mode === "faulted") && (
                <p className="m-0">
                  {controlGroup.control_group}:{" "}
                  {formatMotionDetail(issue || "Control group faulted.")}{" "}
                  {fresh
                    ? "Address the reported fault before clearing it."
                    : "Check the control group’s power and controller connection. Wait for live feedback before clearing the fault."}
                </p>
              )}
              {error && <p className="m-0">{formatMotionDetail(error)}</p>}
              {controlGroup.mode === "faulted" && (
                <Button
                  variant="outline"
                  disabled={pending !== null || !fresh}
                  onClick={() => void recover(controlGroup.control_group)}
                >
                  {pending === controlGroup.control_group
                    ? "Checking…"
                    : `Clear fault: ${controlGroup.control_group}`}
                </Button>
              )}
            </Alert>
          )
        );
      })}
    </div>
  );
}

type WorkspaceAppProps = {
  viewerPreferences: ReturnType<typeof useViewerPreferences>;
  cameras: CameraRoomState;
  navigationLinks?: readonly ViewerNavigationLink[];
  statusIndicator?: ReactNode;
  recordingPolicy: RecordingPolicy;
  record: boolean;
};

export function WorkspaceApp({
  viewerPreferences,
  cameras,
  navigationLinks,
  statusIndicator,
  recordingPolicy,
  record,
}: WorkspaceAppProps) {
  const controllerQuery = useControllerGroups();
  const controllerGroups = controllerQuery.isError
    ? undefined
    : controllerQuery.data;
  const [route, setRoute] = useState(() => location.hash);
  const navigatedWithinViewer = useRef(false);
  const [routePage, settingsSection] = route.split("/");
  const page = routePage === "#settings" ? "settings" : "workspace";
  const [exampleBannerDismissed, setExampleBannerDismissed] = useState(false);
  const workspacePage = useRef<HTMLElement>(null);
  const measureExampleBanner = useCallback((banner: HTMLElement | null) => {
    const workspace = banner?.parentElement;
    if (!banner || !workspace) return;
    const updateBannerHeight = () => {
      workspace.style.setProperty(
        "--example-banner-height",
        `${banner.offsetHeight}px`,
      );
    };
    updateBannerHeight();
    const observer = new ResizeObserver(updateBannerHeight);
    observer.observe(banner);
    return () => {
      observer.disconnect();
      workspace.style.removeProperty("--example-banner-height");
    };
  }, []);
  const [controlMode, setControlMode] = useState<ControlMode>(() => {
    const storage = browserStorageIfAvailable("sessionStorage");
    return storage !== null &&
      readBrowserStorageItemIfAvailable(storage, CONTROL_MODE_KEY) === "manual"
      ? "manual"
      : "agent";
  });
  const [selectedControlGroup, setSelectedControlGroup] = useState("");
  const [telemetryOpen, setTelemetryOpen] = useState(false);
  const { serverState, connected } = useServerState();
  const robotSession = useRobotSession(record);
  const [liveRun, setLiveRun] = useState<LiveRun | null>(null);
  const [currentTime, setCurrentTime] = useState(() => Date.now() / 1000);
  const [target, setTarget] = useState<Position | null>(null);
  const [projection, setProjectionState] = useState<SceneProjection | null>(
    null,
  );
  const [projectionEvaluation, setProjectionEvaluation] = useState<{
    projection: SceneProjection;
    valid: boolean;
  } | null>(null);
  const [dragging, setDragging] = useState(false);
  const [runError, setRunError] = useState("");
  const [startingRun, setStartingRun] = useState(false);
  const [clearedActivityRunId, setClearedActivityRunId] = useState<
    string | null
  >(null);
  const [changingControlGroupPower, setChangingControlGroupPower] =
    useState(false);
  const [stoppingRun, setStoppingRun] = useState(false);
  const { preferences, updatePreferences, colorScheme } = viewerPreferences;
  const agentUrl = globalThis.location.origin;
  const agent = useAgentRun(agentUrl);
  const { run, setRun } = agent;
  const runActive = isRunActive(run);
  const controlModeLocked = controlModeLockReason(
    connected ? (serverState?.control_groups ?? []) : [],
    startingRun || runActive,
    changingControlGroupPower,
  );
  const controlGroupNames =
    serverState?.control_groups.map(
      (controlGroup) => controlGroup.control_group,
    ) ?? [];
  const controlGroupName = controlGroupNames.includes(selectedControlGroup)
    ? selectedControlGroup
    : (controlGroupNames[0] ?? "");
  const selectedController = serverState?.control_groups.find(
    (group) => group.control_group === controlGroupName,
  )?.controller;
  const cameraNames = useMemo(
    () => cameras.feeds.map((feed) => feed.name),
    [cameras.feeds],
  );
  const mediaStatus = useMediaStatus();
  const setProjection = useCallback((next: SceneProjection | null) => {
    setProjectionState(next);
  }, []);
  const onProjectionValidityChange = useCallback(
    (valid: boolean) => {
      if (!projection) return;
      setProjectionEvaluation((previous) =>
        previous?.projection === projection && previous.valid === valid
          ? previous
          : { projection, valid },
      );
    },
    [projection],
  );
  useEffect(() => {
    const unsubscribeRun = serverConnection.onRun(setLiveRun);
    const interval = setInterval(() => setCurrentTime(Date.now() / 1000), 1000);
    const onHashChange = () => {
      navigatedWithinViewer.current = true;
      const nextRoute = location.hash;
      setRoute(nextRoute);
    };
    window.addEventListener("hashchange", onHashChange);
    return () => {
      unsubscribeRun();
      clearInterval(interval);
      window.removeEventListener("hashchange", onHashChange);
    };
  }, []);
  useEffect(() => {
    if (!route.startsWith("#workspace")) return;
    if (!navigatedWithinViewer.current && route === "#workspace") return;
    const fragmentTarget = document.getElementById(route.slice(1));
    if (
      fragmentTarget?.classList.contains("workspace-jump-target") &&
      document.activeElement !== fragmentTarget
    ) {
      fragmentTarget.scrollIntoView();
      fragmentTarget.focus({ preventScroll: true });
    }
  }, [route]);
  useEffect(() => {
    if (!connected) {
      setTarget(null);
      setProjection(null);
    }
  }, [connected, setProjection]);

  function selectControlGroup(name: string): void {
    if (changingControlGroupPower) return;
    setTarget(null);
    setProjection(null);
    setSelectedControlGroup(name);
  }

  function selectControlMode(value: unknown): void {
    if (value !== "agent" && value !== "manual") return;
    if (
      value === controlMode ||
      controlModeLockReason(
        serverConnection.isConnected()
          ? (serverConnection.getState()?.control_groups ?? [])
          : [],
        startingRun || runActive,
        changingControlGroupPower,
      )
    )
      return;

    rememberControlMode(value);
  }

  function rememberControlMode(value: ControlMode): void {
    setControlMode(value);
    const storage = browserStorageIfAvailable("sessionStorage");
    if (storage !== null)
      writeBrowserStorageItemIfAvailable(storage, CONTROL_MODE_KEY, value);
  }

  async function startRun(request: RunRequest): Promise<boolean> {
    if (startingRun || runActive) return false;
    setStartingRun(true);
    setRunError("");
    try {
      const runControlGroups = request.control_groups ?? [
        request.control_group,
      ];
      const useMotionLimits = serverState?.control_groups.some(
        ({ control_group: controlGroup, controller }) =>
          runControlGroups.includes(controlGroup) &&
          (controller === "ik" || controller === "joints"),
      );
      setRun(
        await agentApi.startRun(
          agentUrl,
          {
            ...request,
            record,
            ...(useMotionLimits
              ? { motionLimits: preferences.motionLimits }
              : {}),
          },
          agent.browserKey(request.settings.provider),
        ),
      );
      return true;
    } catch (error: unknown) {
      setRunError(`Could not start the run: ${errorMessage(error)}`);
      return false;
    } finally {
      setStartingRun(false);
    }
  }

  async function stopRun(): Promise<void> {
    if (!run || stoppingRun) return;
    setStoppingRun(true);
    setRunError("");
    try {
      if (isRunActive(run)) setRun(await agentApi.stopRun(agentUrl, run.id));
    } catch (error: unknown) {
      setRunError(`Could not stop the run: ${errorMessage(error)}`);
    } finally {
      setStoppingRun(false);
    }
  }
  return (
    <ViewerShell
      current={page}
      navigationLinks={navigationLinks}
      statusIndicator={
        <>
          {connected && (
            <ControllerConnectionStatus
              groups={controllerGroups}
              statusUnavailable={controllerQuery.isError}
            />
          )}
          {statusIndicator}
        </>
      }
      groupControls={(stopControl, stopFeedback) => (
        <>
          <SessionControls
            recordingPolicy={recordingPolicy}
            robotSession={robotSession}
            serverConnected={connected}
            robotBusy={changingControlGroupPower}
          />
          <GroupControl
            stopControl={stopControl}
            stopFeedback={stopFeedback}
            robotSession={robotSession}
            serverState={connected ? serverState : null}
            controlGroupName={controlGroupName}
            onSelectControlGroup={selectControlGroup}
            runActive={startingRun || runActive}
            onPowerTransition={setChangingControlGroupPower}
          />
        </>
      )}
    >
      <ControllerRecovery groups={controllerGroups} />
      {connected && serverState && !viewerFeedback.receivingState() && (
        <Alert role="status" variant="destructive">
          The viewer stopped receiving robot state updates. Check your network
          and the viewer terminal. Wait for live updates before sending
          commands.
        </Alert>
      )}
      <RecoveryControls state={connected ? serverState : null} />
      <main
        ref={workspacePage}
        hidden={page !== "workspace"}
        className="workspace-page"
        tabIndex={-1}
      >
        <h1 id="workspace" className="workspace-jump-target" tabIndex={-1}>
          Workspace
        </h1>
        {!exampleBannerDismissed && (
          <aside
            ref={measureExampleBanner}
            aria-label="Viewer example"
            className="workspace-example-banner mb-4 flex items-start gap-3 rounded-lg border bg-card px-4 py-3 text-sm text-card-foreground"
          >
            <p className="m-0">
              <strong>Example viewer.</strong> This only runs a simple agent
              loop. Sessions are recorded by default and use disk space; change
              in <a href="#settings/recording">Settings</a>. See the{" "}
              <a
                className="underline"
                href="https://github.com/Hebbian-Robotics/rua/tree/main/examples/typescript/agent"
              >
                example SDK usage
              </a>{" "}
              to extend or build your own.
            </p>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="ms-auto"
              aria-label="Dismiss example viewer banner"
              onClick={() => {
                workspacePage.current?.focus({ preventScroll: true });
                setExampleBannerDismissed(true);
              }}
            >
              <XIcon aria-hidden="true" />
            </Button>
          </aside>
        )}
        <nav
          className="workspace-section-links"
          aria-label="Workspace sections"
        >
          <a href="#workspace-cameras">Cameras</a>
          <a href="#workspace-control">Control</a>
          <a href="#workspace-telemetry">Joint telemetry</a>
          <a href="#workspace-activity">Run details</a>
        </nav>
        <div className="workspace-layout">
          <div className="workspace-visuals">
            <section
              className="grid min-w-0 gap-3"
              aria-labelledby="workspace-cameras"
            >
              <h2
                id="workspace-cameras"
                className="workspace-jump-target"
                tabIndex={-1}
              >
                Cameras
              </h2>
              <p className="workspace-camera-status" role="status">
                {cameras.status}
                {mediaStatus && <span className="block">{mediaStatus}</span>}
              </p>
              <details className="camera-setup">
                <summary>Camera setup</summary>
                <div className="grid gap-3">
                  <div className="grid gap-1">
                    <h3>Local camera</h3>
                    <p className="m-0 text-sm text-muted-foreground">
                      The server detects the registered wrist camera
                      automatically. For another camera, run{" "}
                      <code>hebbian-rua-server camera devices</code> on the
                      server host and pass <code>--camera wrist=DEVICE</code> at
                      startup.
                    </p>
                  </div>
                  {!cameras.localCamerasOnly && (
                    <div className="grid gap-2 border-t border-border pt-3">
                      <h3>Remote camera</h3>
                      <p className="m-0 text-sm text-muted-foreground">
                        Create a LiveKit invite for a phone, tablet, or laptop
                        webcam to stream from another angle.
                      </p>
                      <CameraInviteSetup />
                    </div>
                  )}
                </div>
              </details>
              {cameras.localCamerasOnly && (
                <Alert role="status" variant="destructive">
                  <TriangleAlertIcon aria-hidden="true" />
                  <p className="m-0">
                    <strong>Local camera fallback.</strong> The server was
                    started with <code>--local-only-no-remote-cameras</code>,
                    which is only for when LiveKit is unavailable. Prefer
                    LiveKit whenever possible: set <code>LIVEKIT_URL</code>,{" "}
                    <code>LIVEKIT_API_KEY</code>, and{" "}
                    <code>LIVEKIT_API_SECRET</code> on the RUA server for
                    LiveKit Cloud or a local <code>livekit-server</code>, then
                    restart it without that flag.
                  </p>
                </Alert>
              )}
              {cameras.feeds.length > 0 && (
                <div className="camera-grid">
                  {cameras.feeds.map((feed) => (
                    <CameraView
                      key={feed.name}
                      feed={feed}
                      showLabel={preferences.showCameraLabels}
                    />
                  ))}
                </div>
              )}
            </section>
            <RobotScene
              colorScheme={colorScheme}
              jointNames={serverState?.joint_names ?? []}
              controlGroups={
                serverState?.control_groups.map((controlGroup) => ({
                  controlGroup: controlGroup.control_group,
                  basePose: controlGroup.base_pose,
                  measuredJoints: controlGroup.measured_joints,
                  commandedJoints: controlGroup.commanded_joints,
                  destinationJoints:
                    commandPlan(controlGroup.active_command)
                      ?.destination_joints ?? null,
                  destinationLimited: commandWasLimited(
                    controlGroup.active_command,
                  ),
                  gripperOpening: controlGroup.gripper_opening,
                })) ?? []
              }
              showTarget={preferences.showTargetJoints}
              showCommanded={preferences.showCommandedJoints}
              target={target}
              projection={projection}
              surfaceGuard={serverState?.surface_guard ?? null}
              onTargetChange={setTarget}
              onTargetDrag={setDragging}
              onProjectionValidityChange={onProjectionValidityChange}
            />
          </div>
          <Card
            role="complementary"
            aria-label="Control"
            id="workspace-control"
            tabIndex={-1}
            className="workspace-jump-target control-panel gap-0 py-0"
          >
            <div className="grid gap-2 p-4">
              <fieldset
                className="control-mode-picker"
                aria-describedby="control-mode-hint"
                disabled={controlModeLocked !== null}
              >
                <legend>
                  Control mode{" "}
                  <span className="font-normal text-xs text-muted-foreground">
                    (disable the selected group before changing)
                  </span>
                </legend>
                <div className="control-mode-toggle">
                  {CONTROL_MODES.map(({ value, label, Icon }) => (
                    <label key={value} className="control-mode-option">
                      <input
                        className="sr-only"
                        type="radio"
                        name="control-mode"
                        value={value}
                        checked={controlMode === value}
                        onChange={() => selectControlMode(value)}
                      />
                      <span className="control-mode-label">
                        <Icon
                          className="control-mode-icon"
                          aria-hidden="true"
                        />
                        {label}
                      </span>
                    </label>
                  ))}
                </div>
              </fieldset>
              <p
                id="control-mode-hint"
                role="status"
                className="m-0 text-xs text-muted-foreground"
              >
                {controlModeLocked ??
                  "Choose a control mode, then enable the control group."}
              </p>
            </div>
            <div hidden={controlMode !== "agent"}>
              <AgentControl
                agent={agent}
                startingRun={startingRun}
                onStartRun={startRun}
                runError={runError}
                controlGroupName={controlGroupName}
                onRequestEnable={selectControlGroup}
                controlGroupSelectionLocked={changingControlGroupPower}
                modelSelection={preferences.agentModelSelection}
                onModelSelectionChange={(agentModelSelection) =>
                  updatePreferences({ ...preferences, agentModelSelection })
                }
                runOptions={preferences.agentRunOptions}
                onRunOptionsChange={(agentRunOptions) =>
                  updatePreferences({ ...preferences, agentRunOptions })
                }
                onStopRun={stopRun}
                stoppingRun={stoppingRun}
                showRunActivity={
                  !!run && !startingRun && run.id !== clearedActivityRunId
                }
                runSpans={
                  run && liveRun?.usage?.run_id === run.id
                    ? liveRun.spans
                    : EMPTY_SPANS
                }
                onClearActivity={() => setClearedActivityRunId(run?.id ?? null)}
                onViewRunDetails={() => {
                  const heading = document.getElementById("workspace-activity");
                  if (heading?.parentElement instanceof HTMLDetailsElement) {
                    heading.parentElement.open = true;
                    heading.focus();
                    heading.scrollIntoView({ block: "start" });
                  }
                }}
                serverState={connected ? serverState : null}
                cameraNames={cameraNames}
              />
            </div>
            <div hidden={controlMode !== "manual"}>
              {!connected ? (
                <p className="manual-unavailable">
                  Connect to the RUA server to use manual controls.
                </p>
              ) : selectedController === "joints" ? (
                <p className="manual-unavailable">
                  This control group has no tool frame for manual pose control.
                  If it accepts joint moves, use the CLI or SDK.
                </p>
              ) : !robotSession.connectedToRobot ? (
                <p className="manual-unavailable">
                  Select Connect &amp; Enable in the sidebar to use manual
                  controls.
                </p>
              ) : (
                <ManualControl
                  key={controlGroupName}
                  motionLimits={preferences.motionLimits}
                  controlGroupName={controlGroupName}
                  changingControlGroupPower={changingControlGroupPower}
                  active={controlMode === "manual"}
                  serverState={serverState}
                  target={target}
                  setTarget={setTarget}
                  projection={projection}
                  setProjection={setProjection}
                  projectionValidity={
                    projection !== null &&
                    projectionEvaluation?.projection === projection
                      ? projectionEvaluation.valid
                      : null
                  }
                  dragging={dragging}
                />
              )}
            </div>
          </Card>
        </div>
        <details
          className="telemetry-panel"
          onToggle={(event) => setTelemetryOpen(event.currentTarget.open)}
        >
          <summary id="workspace-telemetry" className="workspace-jump-target">
            Joint telemetry <span>Last 30 seconds</span>
          </summary>
          <LiveTelemetry
            visible={telemetryOpen}
            showTarget={preferences.showTargetJoints}
            showCommanded={preferences.showCommandedJoints}
          />
        </details>
        <details className="run-diagnostics">
          <summary id="workspace-activity" className="workspace-jump-target">
            Run details <span>Plan, notes, robot actions and trace</span>
          </summary>
          <RunPanels
            traceOnly
            showRunDetails
            agentRun={run}
            spans={liveRun?.spans ?? EMPTY_SPANS}
            memory={liveRun?.memory ?? null}
            usage={liveRun?.usage ?? null}
            time={currentTime}
            onSeek={noSeek}
            live
          />
        </details>
        <HistoryPanel />
      </main>
      {page === "settings" && (
        <SettingsPage
          recordingPolicy={recordingPolicy}
          focusOnMount={navigatedWithinViewer.current}
          preferences={preferences}
          update={updatePreferences}
          controlGroups={
            connected ? (serverState?.control_groups ?? null) : null
          }
          agent={agent}
          section={settingsSection}
        />
      )}
    </ViewerShell>
  );
}
