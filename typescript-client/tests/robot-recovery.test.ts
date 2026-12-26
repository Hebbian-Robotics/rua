import { afterEach, expect, test, vi } from "vitest";
import {
  observationAnswerSchema,
  robotStateSchema,
} from "../src/generated/api-schemas.js";
import {
  createRobotTools,
  createRuaClient,
  type RobotState,
  type RuaClient,
} from "../src/index.js";
import { stateMessage } from "./server-fakes.js";

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

type Mode = "holding" | "disconnected" | "faulted";

/** A connection whose state is whatever the test sets, and wakes state waiters on demand. */
function steerableConnection() {
  const connection: RuaClient = createRuaClient("http://server");
  let mode: Mode = "holding";
  let interlocks: { kind: string }[] = [];
  const listeners = new Set<(state: RobotState) => void>();
  const currentState = () =>
    robotStateSchema.parse({
      ...stateMessage([{ mode }]).state,
      control_groups: stateMessage([{ mode }]).state.control_groups.map(
        (controlGroup) => ({
          ...controlGroup,
          profile: "sim",
          interlocks: interlocks.map(({ kind }) => ({ kind, motors: [] })),
        }),
      ),
    });
  vi.spyOn(connection, "captureObservation").mockImplementation(
    async (selection) => {
      return observationAnswerSchema.parse({
        status: "observation_captured",
        state: currentState(),
        cameras: {},
        missing_optional_cameras: selection.optional_cameras,
      });
    },
  );
  vi.spyOn(connection, "getState").mockImplementation(currentState);
  vi.spyOn(connection, "waitForState").mockImplementation(
    async (predicate, options) => {
      const state = currentState();
      if (!options?.fresh && predicate(state)) return state;
      return new Promise((resolve) => {
        const listener = (next: RobotState) => {
          if (!predicate(next)) return;
          listeners.delete(listener);
          resolve(next);
        };
        listeners.add(listener);
      });
    },
  );
  return {
    connection,
    setMode(next: Mode, nextInterlocks: { kind: string }[] = []) {
      mode = next;
      interlocks = nextInterlocks;
      for (const listener of listeners) listener(currentState());
    },
  };
}

function stubCameras() {
  vi.stubGlobal("fetch", async (input: URL | string) => {
    const url = new URL(String(input));
    if (url.pathname.startsWith("/cameras/"))
      return new Response(null, { status: 503 });
    throw new Error(`Unexpected URL ${url}`);
  });
}

function toolsFor(connection: RuaClient) {
  return createRobotTools({
    connection,
    controlGroup: "follower",
  });
}

test("waiting for control group recovery ends when the control group holds again", async () => {
  const { connection, setMode } = steerableConnection();
  setMode("disconnected", [{ kind: "control_group_disconnected" }]);
  stubCameras();
  const robot = toolsFor(connection);
  const recovered = robot.waitForControlGroupRecovery();
  let settled = false;
  void recovered.then(() => {
    settled = true;
  });
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(settled).toBe(false);
  setMode("holding", [{ kind: "recovery_approval_required" }]);
  await new Promise<void>((resolve) => setImmediate(resolve));
  expect(settled).toBe(false);
  setMode("holding");
  expect(await recovered).toBe(true);
  robot.close();
});

test("waiting for control group recovery gives up when the control group faulted", async () => {
  const faulted = steerableConnection();
  faulted.setMode("faulted");
  stubCameras();
  const robot = toolsFor(faulted.connection);
  expect(await robot.waitForControlGroupRecovery()).toBe(false);
  robot.close();
});

test("an observation carries the note and extra lines above the state, and names missing optional cameras", async () => {
  const { connection } = steerableConnection();
  stubCameras();
  const robot = createRobotTools({
    connection,
    controlGroup: "follower",
    cameras: ["phone"],
  });
  const observation = await robot.observe({
    note: "After the tools ran.",
    extraLines: ["Notes:", "- red block"],
  });
  const lines = observation.text.split("\n");
  expect(lines.slice(0, 2)).toEqual(["Notes:", "- red block"]);
  expect(lines[2]).toBe("After the tools ran.");
  expect(lines[3]).toBe("Selected control group: follower.");
  const stateLine = lines.find((line) =>
    line.startsWith("Control group state: "),
  );
  expect(stateLine).toBeDefined();
  const modelState = JSON.parse(
    stateLine?.slice("Control group state: ".length) ?? "{}",
  );
  expect(modelState.control_groups[0].profile).toBe("sim");
  expect(
    modelState.control_groups.map(
      (sample: { control_group: string }) => sample.control_group,
    ),
  ).toEqual(["follower"]);
  expect(
    lines.filter((line) => line.includes('"control_groups"')),
  ).toHaveLength(1);
  expect(lines.at(-1)).toBe("Optional cameras unavailable: phone");
  robot.close();
});
