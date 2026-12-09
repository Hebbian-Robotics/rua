import { Effect, Stream } from "effect";
import { expect, expectTypeOf, test } from "vitest";
import { eventSchema, type FrameSchemaType } from "../src/index.js";
import { readServerEvents } from "../src/server-events.js";

test("an event without an ID retains the previous server cursor", async () => {
  const bytes = new TextEncoder().encode(
    "id: server:7\nevent: server\ndata: {}\n\nevent: server\ndata: {}\n\n",
  );
  const cursors: (string | null)[] = [];
  await Effect.runPromise(
    readServerEvents(Stream.make(bytes), (event) =>
      Effect.sync(() => {
        cursors.push(event.id);
      }),
    ),
  );

  expect(cursors).toEqual(["server:7", "server:7"]);
});

test("the wire schema retains and validates state inside a recursive frame", () => {
  const stateEvent = {
    kind: "state",
    mode: "disabled",
    cycle: 7,
    cycle_seconds: 0.02,
    positions: [1],
    velocities: [0],
    efforts: [0],
    temperatures_celsius: [],
    voltages_volts: [],
    active_command: null,
    active_trip: null,
    commanded_positions: null,
    fault: null,
    gripper_angle: null,
    hold_pose: null,
    recovery_issue: null,
    rest_pose: null,
    segment: null,
  };
  const stateFrame = { emitted_unix_nano: "1", event: stateEvent, seq: null };
  const snapshot = {
    kind: "snapshot",
    seq: 1,
    mode: "disabled",
    records: [],
    log: [stateFrame],
    sample: null,
    fault: null,
  };

  const parsed = eventSchema.parse(snapshot);
  expectTypeOf<FrameSchemaType["event"]>().toEqualTypeOf(parsed);
  expectTypeOf<
    Extract<typeof parsed, { kind: "state" }>["positions"]
  >().toEqualTypeOf<number[]>();
  expect(parsed).toMatchObject({
    seq: 1,
    log: [{ event: { kind: "state", positions: [1] } }],
  });
  expect(
    eventSchema.safeParse({
      ...snapshot,
      log: [
        { ...stateFrame, event: { ...stateEvent, positions: ["invalid"] } },
      ],
    }).success,
  ).toBe(false);
});
