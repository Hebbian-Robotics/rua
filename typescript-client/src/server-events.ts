import { Effect, Stream } from "effect";
import { createParser } from "eventsource-parser";
import { z } from "zod";

import { serverMessageSchema } from "./generated/api-schemas.js";
import type { ServerMessage } from "./server-types.js";

/** One decoded server-sent event. */
export interface ServerEvent {
  kind: string;
  data: string;
  id: string | null;
}

const serverMessageEnvelope = z.object({ kind: z.string() });
const snapshotEnvelope = z.object({
  server_instance_id: z.string().min(1),
  sequence: z.int().nonnegative(),
  run_sequence: z.int().nonnegative(),
  items: z.array(z.unknown()),
});
const serverMessagesByKind = new Map<
  string,
  (typeof serverMessageSchema.options)[number]
>(
  serverMessageSchema.options.flatMap((schema) =>
    schema.shape.kind.options.map((kind) => [kind, schema] as const),
  ),
);

export type IncomingServerMessage =
  | { kind: "known"; message: ServerMessage }
  | { kind: "resync_required" }
  | { kind: "ignored_frame" }
  | { kind: "unknown"; wireKind: string };

function parseServerMessage(payload: unknown): IncomingServerMessage {
  const { kind } = serverMessageEnvelope.parse(payload);
  if (kind === "resync_required") return { kind };
  // WHY: Control group frames are consumed by the Rust SDK. This SDK uses server state.
  if (kind === "frame") return { kind: "ignored_frame" };
  const schema = serverMessagesByKind.get(kind);
  if (schema === undefined) return { kind: "unknown", wireKind: kind };
  return { kind: "known", message: schema.parse(payload) };
}

export function parseServerEvent(event: ServerEvent) {
  switch (event.kind) {
    case "resync_required":
      return { kind: "resync_required" } as const;
    case "run":
    case "server":
      return parseServerMessage(JSON.parse(event.data));
    case "snapshot": {
      const snapshot = snapshotEnvelope.parse(JSON.parse(event.data));
      return {
        kind: "snapshot",
        runSequence: snapshot.run_sequence,
        serverInstanceId: snapshot.server_instance_id,
        messages: snapshot.items.map(parseServerMessage),
      } as const;
    }
    default:
      return { kind: "ignored_event", wireKind: event.kind } as const;
  }
}

/** Read events in order, awaiting application handling before reading more bytes. */
export function readServerEvents<Requirements>(
  bytes: Stream.Stream<Uint8Array, unknown>,
  handleEvent: (
    event: ServerEvent,
  ) => Effect.Effect<void, unknown, Requirements>,
  byteReadTimeoutMilliseconds?: number,
): Effect.Effect<void, unknown, Requirements> {
  return Effect.suspend(() => {
    let cursor: string | null = null;
    const pending: ServerEvent[] = [];
    const parser = createParser({
      onId: (id) => {
        cursor = id;
      },
      onEvent: (event) => {
        pending.push({
          kind: event.event || "message",
          data: event.data,
          id: cursor,
        });
      },
    });
    const timedBytes =
      byteReadTimeoutMilliseconds === undefined
        ? bytes
        : bytes.pipe(
            Stream.timeoutOrElse({
              duration: byteReadTimeoutMilliseconds,
              orElse: () =>
                Stream.fail(new Error("Server event stream went silent")),
            }),
          );
    return timedBytes.pipe(
      Stream.decodeText,
      Stream.runForEach((text) =>
        Effect.gen(function* () {
          yield* Effect.try({
            try: () => parser.feed(text),
            catch: (error) => error,
          });
          for (const event of pending) {
            yield* handleEvent(event);
          }
          pending.length = 0;
        }),
      ),
    );
  });
}
