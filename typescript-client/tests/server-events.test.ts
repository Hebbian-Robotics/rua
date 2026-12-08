import { Effect, Stream } from "effect";
import { expect, test } from "vitest";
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
