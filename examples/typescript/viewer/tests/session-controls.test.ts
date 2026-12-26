// @vitest-environment jsdom

import type { CommandRecord, RobotState } from "hebbian-rua";
import { act } from "react";
import { expect, test, vi } from "vitest";
import { manualRequest, type ViewerEvent } from "../shared/manual-session.js";

vi.mock("../src/features/robot-scene/robot-scene.js", () => ({
  RobotScene: () => null,
}));

// CONSTRAINT: The test imports the whole viewer app, which a cold, busy CI
// runner can take longer than Vitest's default 5 s to transform. Its own steps
// run on fake timers, so the longer limit covers only that import.
const VIEWER_IMPORT_TIMEOUT_MS = 30_000;

test(
  "the viewer connects before enabling a control group, and records unless the preference is off",
  async () => {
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
    const control_group: RobotState["control_groups"][number] = {
      control_group: "follower",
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
      control_groups: [control_group],
      description: null,
      jaw_closing_axis: "x",
      joint_names: ["joint"],
      max_joint_speed: 1,
      robot: null,
      surface_guard: null,
    };

    const requests: string[] = [];
    const recordChoices: { by: "connect" | "run"; record: unknown }[] = [];
    const powerActions: string[] = [];
    function emit(event: ViewerEvent) {
      if (!stream?.onmessage)
        throw new Error("The viewer stream has not started");
      stream.onmessage(
        new MessageEvent("message", { data: JSON.stringify(event) }),
      );
    }
    const publishState = () => emit({ kind: "state", state });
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
          recordChoices.push({
            by: "run",
            record: JSON.parse(String(init?.body)).record,
          });
          return Response.json(
            { detail: "Test endpoint received the task" },
            { status: 409 },
          );
        case "/api/capabilities":
          return Response.json({
            recording: true,
            recording_required: false,
            remote_cameras: true,
          });
        case "/api/recording/status":
          return Response.json({ state: "idle" });
        case "/api/session":
          return Response.json(null);
        case "/api/manual/request": {
          const request = manualRequest.parse(JSON.parse(String(init?.body)));
          if (request.kind === "connect") {
            recordChoices.push({ by: "connect", record: request.record });
            emit({ kind: "robot_connection", connectedToRobot: true });
          }
          if (request.kind === "disconnect")
            emit({ kind: "robot_connection", connectedToRobot: false });
          if (request.kind === "power") powerActions.push(request.action);
          if (
            request.kind === "power" &&
            (request.action === "enable" || request.action === "disable")
          ) {
            const record: CommandRecord = {
              command_id: String(powerActions.length),
              label: request.action,
              accepted_unix_nano: "1",
              command: { kind: "control", action: request.action },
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
            control_group.last_command = record;
            control_group.mode =
              request.action === "enable" ? "holding" : "disabled";
            publishState();
            return Response.json({
              status: "accepted",
              records: [{ control_group: control_group.control_group, record }],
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
    try {
      document.body.innerHTML = '<div id="root"></div>';
      localStorage.setItem(
        "hebbian-viewer-preferences",
        JSON.stringify({
          version: 1,
          agentModelSelection: { provider: "openai", model: "test-model" },
        }),
      );
      localStorage.setItem(
        "hebbian-agent-task:v1",
        "Describe the control group",
      );

      await act(async () => {
        await import("../src/app/main.js");
      });
      await interact(() => {});
      await interact(() => {
        emit({ kind: "session", id: sessionId });
        emit({ kind: "connected", connected: true });
        publishState();
      });
      const enable = document.getElementById("enable-control-group");
      if (!(enable instanceof HTMLButtonElement))
        throw new Error("Missing the enable button");
      expect(enable.disabled).toBe(false);

      await interact(() => button("Connect & Enable").click());
      expect(document.body.textContent).toContain("holding");
      expect(powerActions).toEqual(["enable"]);
      await interact(() => button("Send").click());
      expect(recordChoices).toEqual([
        { by: "connect", record: true },
        { by: "run", record: true },
      ]);

      await interact(() => button("Disable & Disconnect").click());
      expect(powerActions).toEqual(["enable", "disable"]);
      await interact(() => {
        location.hash = "#settings";
      });
      await interact(() => {
        const preference = document.getElementById("record-with-control");
        if (!preference) throw new Error("Missing the recording preference");
        preference.click();
      });
      await interact(() => {
        location.hash = "";
      });
      await interact(() => button("Connect & Enable").click());
      await interact(() => button("Send").click());
      expect(recordChoices.slice(2)).toEqual([
        { by: "connect", record: false },
        { by: "run", record: false },
      ]);
      const secondControlGroup: RobotState["control_groups"][number] = {
        ...control_group,
        control_group: "second",
        mode: "disconnected",
      };
      await interact(() => {
        state.control_groups.push(secondControlGroup);
        publishState();
      });
      await interact(() => button("Disable control group").click());
      for (const mode of ["holding", "moving"] as const) {
        await interact(() => {
          secondControlGroup.mode = mode;
          publishState();
        });
        expect(
          Array.from(document.querySelectorAll("button")).some(
            (control) => control.textContent === "Disconnect",
          ),
        ).toBe(false);
      }
      await interact(() => {
        secondControlGroup.mode = "disconnected";
        publishState();
      });
      expect(button("Disconnect")).toBeDefined();
      for (const mode of ["faulted", "disconnected"] as const) {
        await interact(() => {
          control_group.mode = mode;
          publishState();
        });
        expect(button("Disconnect")).toBeDefined();
      }
      await interact(() => button("Disconnect").click());
      expect(document.body.textContent).toContain("Connect & Enable");
    } finally {
      vi.clearAllTimers();
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  },
  VIEWER_IMPORT_TIMEOUT_MS,
);
