// CONSTRAINT: Vitest reads the environment directive to provide browser globals.
// @vitest-environment jsdom

import type { CommandRecord, RobotState } from "hebbian-rua";
import { act } from "react";
import { expect, test, vi } from "vitest";
import { manualRequest, type ViewerEvent } from "../shared/manual-session.js";

vi.mock("../src/features/robot-scene/robot-scene.js", () => ({
  RobotScene: () => null,
}));

test("manual control leaves recording idle until requested, and agent tasks honor the preference", async () => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
  vi.stubGlobal("matchMedia", () => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  }));

  let stream: { onmessage?: (message: MessageEvent) => void } | undefined;
  vi.stubGlobal(
    "EventSource",
    class {
      onmessage?: (message: MessageEvent) => void;

      constructor(url: string) {
        if (url === "/api/manual/events") stream = this;
      }
      close() {}
    },
  );

  const sessionId = "ea636106-13d8-4e1d-9a95-54f4284b4652";
  let leaseId = crypto.randomUUID();
  const arm: RobotState["arms"][number] = {
    arm: "follower",
    controller: "ik",
    mode: "disabled",
    base_pose: null,
    active_command: null,
    active_trip: null,
    commanded_joints: null,
    fixed_joint_origins: [],
    fault: null,
    gripper_opening: null,
    interlocks: [],
    last_command: null,
    measured_joint_efforts: [0],
    measured_joint_velocities: [0],
    measured_joints: [0],
    recovery_issue: null,
    rest_pose: [0],
    revision: 0,
    sampled_unix_nano: "1",
    segment: null,
    tool: null,
  };
  const state: RobotState = {
    arms: [arm],
    description: null,
    jaw_closing_axis: "x",
    joint_names: ["joint"],
    lease: null,
    max_joint_speed: 1,
    robot: null,
    surface_guard: null,
  };

  const requests: string[] = [];
  let recording = false;
  function emit(event: ViewerEvent) {
    if (!stream?.onmessage)
      throw new Error("The viewer stream has not started");
    stream.onmessage(
      new MessageEvent("message", { data: JSON.stringify(event) }),
    );
  }
  const publishState = () => emit({ kind: "state", state });
  const leaseStatus = (label: string): NonNullable<RobotState["lease"]> => ({
    holder: "manual",
    label,
    expires_in_seconds: 15,
    on_interruption: "wait_for_approval",
    required_cameras: [],
  });
  vi.stubGlobal("fetch", async (input: string | URL, init?: RequestInit) => {
    const path = new URL(input, location.href).pathname;
    requests.push(path);
    switch (path) {
      case "/api/health":
        return Response.json({ ok: true });
      case "/api/model-providers":
        return Response.json([
          {
            provider: "openai",
            label: "OpenAI",
            available: true,
            models: [{ id: "test-model", label: "Test model" }],
          },
        ]);
      case "/api/runs/current":
        return Response.json(null);
      case "/api/runs":
        return Response.json(
          { detail: "Test endpoint received the task" },
          { status: 409 },
        );
      case "/api/recording/enabled":
        return Response.json(true);
      case "/api/recording/status":
        return Response.json(
          recording
            ? { state: "recording", name: "test-recording" }
            : { state: "idle" },
        );
      case "/api/recording/start":
        recording = true;
        return Response.json("test-recording");
      case "/api/recording/stop":
        recording = false;
        return Response.json(null);
      case "/api/manual/request": {
        const request = manualRequest.parse(JSON.parse(String(init?.body)));
        if (request.kind === "acquire") {
          leaseId = crypto.randomUUID();
          state.lease = leaseStatus(request.label);
          publishState();
          return Response.json({ leaseId, leaseSeconds: 15 });
        }
        if (request.kind === "return") {
          state.lease = null;
          publishState();
          return Response.json(null);
        }
        if (request.kind === "power" && request.action === "enable") {
          const record: CommandRecord = {
            command_id: "enable-1",
            label: "enable",
            accepted_unix_nano: "1",
            command: { kind: "control", action: "enable" },
            checkpoints: [],
            phase: {
              kind: "finished",
              achieved: null,
              completion: {
                outcome: "completed",
                detail: null,
                finished_unix_nano: "2",
                gripper: null,
              },
            },
            trace_context: null,
          };
          arm.last_command = record;
          arm.mode = "holding";
          publishState();
          return Response.json({
            status: "accepted",
            records: [{ arm: arm.arm, record }],
          });
        }
        return Response.json(null);
      }
      default:
        return Response.json(null, { status: 404 });
    }
  });

  function button(
    label: string,
    root: ParentNode = document,
  ): HTMLButtonElement {
    const control = [...root.querySelectorAll("button")].find(
      (item) => item.textContent?.trim() === label,
    );
    if (!control) throw new Error(`Missing button: ${label}`);
    expect(control.disabled).toBe(false);
    return control;
  }
  async function interact(action: () => void) {
    await act(async () => action());
    await act(async () => vi.advanceTimersByTimeAsync(35));
  }
  function chooseMode(mode: "manual" | "agent") {
    const input = document.querySelector<HTMLInputElement>(
      `input[name="control-mode"][value="${mode}"]`,
    );
    if (!input) throw new Error(`Missing control mode: ${mode}`);
    input.click();
    expect(input.checked).toBe(true);
  }
  function dropLease() {
    state.lease = null;
    emit({ kind: "leaseLost", leaseId });
    publishState();
  }
  const recordingStarts = () =>
    requests.filter((path) => path === "/api/recording/start").length;

  try {
    document.body.innerHTML = '<div id="root"></div>';
    localStorage.setItem(
      "hebbian-viewer-preferences",
      JSON.stringify({
        version: 1,
        recordWithControl: true,
        agentModelSelection: { provider: "openai", model: "test-model" },
      }),
    );
    localStorage.setItem("hebbian-agent-task:v1", "Describe the arm");

    await act(async () => {
      await import("../src/app/main.js");
    });
    await interact(() => {});
    await interact(() => {
      emit({ kind: "session", id: sessionId });
      emit({ kind: "connected", connected: true });
      publishState();
    });
    await interact(() => chooseMode("manual"));
    expect(recordingStarts()).toBe(0);

    await interact(() => button("Enable arm").click());
    expect(document.body.textContent).toContain("holding");
    expect(recordingStarts()).toBe(0);

    await interact(dropLease);
    await interact(() => button("Reconnect manual control").click());
    expect(document.body.textContent).not.toContain("Reconnect manual control");
    expect(recordingStarts()).toBe(0);

    await interact(() => {
      dropLease();
      state.lease = leaseStatus("Another operator");
      publishState();
    });
    await interact(() => button("Take control").click());
    await interact(() => {
      const dialog = document.querySelector(
        '[role="alertdialog"], [role="dialog"]',
      );
      if (!dialog) throw new Error("Missing take-control confirmation");
      button("Take control", dialog).click();
    });
    expect(document.body.textContent).toContain("You now hold manual control.");
    expect(recordingStarts()).toBe(0);

    await interact(() => button("Record now").click());
    expect(recordingStarts()).toBe(1);
    await interact(() => button("Stop recording").click());

    await interact(() => {
      dropLease();
      arm.mode = "disabled";
      publishState();
    });
    await interact(() => chooseMode("agent"));
    await interact(() => button("Enable arm").click());
    await interact(() => button("Send").click());
    expect(requests.filter((path) => path === "/api/runs")).toHaveLength(1);
    expect(recordingStarts()).toBe(2);

    await interact(() => button("Stop recording").click());
    await interact(() => {
      location.hash = "#settings";
    });
    await interact(() => {
      const preference = document.getElementById("record-with-control");
      if (!preference) throw new Error("Missing auto-record preference");
      preference.click();
    });
    await interact(() => {
      location.hash = "";
    });
    await interact(() => button("Send").click());
    expect(requests.filter((path) => path === "/api/runs")).toHaveLength(2);
    expect(recordingStarts()).toBe(2);
  } finally {
    vi.clearAllTimers();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  }
});
