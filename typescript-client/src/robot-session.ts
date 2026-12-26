import { Effect } from "effect";
import { HttpClient } from "effect/http";
import type { z } from "zod";
import {
  type RobotSessionSchemaType,
  robotSessionSchema,
  type SessionMatchesSchemaType,
  type sessionQuerySchema,
} from "./generated/api-schemas.js";
import type { createServerEffectApi } from "./generated/http-routes.js";
import { attempt, startBackground } from "./sdk-effect.js";
import { RuaConnectionError, RuaHttpError } from "./server-errors.js";
import { readServerEvents } from "./server-events.js";
import {
  type createServerTransport,
  serverRouteUrl,
} from "./server-request.js";

const LIVE_HANDSHAKE_TIMEOUT_MILLISECONDS = 10_000;
const LIVE_READ_TIMEOUT_MILLISECONDS = 30_000;
const LIVE_RETRY_INTERVAL_MILLISECONDS = 1_000;
const DEFAULT_CLIENT_NAME = "TypeScript client";
const HTTP_GONE = 410;

export interface ConnectOptions {
  /** How you appear to everyone else connected to the robot. */
  readonly client?: string;
  /**
   * Record a session that this client starts (default). Connecting fails when
   * recording is unavailable. An active session keeps the choice it started with.
   */
  readonly record?: boolean;
}

export interface RobotConnection {
  /**
   * Connect to the robot, starting a session if none is active. Enabling control groups and
   * running jobs need a connection. It stays up until `disconnectFromRobot` or
   * `close`. A client that is already connected returns its session.
   * The session also ends after 30 minutes without use.
   */
  connectToRobot(options?: ConnectOptions): Promise<RobotSessionSchemaType>;
  /**
   * Disconnect this client. The session ends when the last client disconnects.
   * A running job finishes first, and control groups keep their power.
   */
  disconnectFromRobot(): Promise<RobotSessionSchemaType | null>;
  /** Disconnect every client and end the active session. */
  disconnectEveryone(): Promise<RobotSessionSchemaType | null>;
  /** Connect while `run` is pending. See `connectToRobot`. */
  withSession<Result>(
    options: ConnectOptions,
    run: (session: RobotSessionSchemaType) => Promise<Result>,
  ): Promise<Result>;
  isConnectedToRobot(): boolean;
  /** Called with the latest session, or null once this client is disconnected. */
  onRobotSession(
    listener: (session: RobotSessionSchemaType | null) => void,
  ): () => void;
  /** The active session and its clients, else the most recent one. */
  getSession(): Promise<RobotSessionSchemaType | null>;
  /** List saved sessions in a time range, newest first. */
  searchSessions(
    query?: z.input<typeof sessionQuerySchema>,
  ): Promise<SessionMatchesSchemaType>;
}

interface HeldConnection {
  readonly id: string;
  readonly liveStream: AbortController;
  session: RobotSessionSchemaType;
}

type LiveStreamEnd = "interrupted" | "client_removed";

/** Holds this client's connection to the robot and keeps its live stream open. */
export function createRobotConnection(
  serverAddress: string,
  api: ReturnType<typeof createServerEffectApi>,
  transport: ReturnType<typeof createServerTransport>,
  requestSignal: (signal?: AbortSignal) => AbortSignal,
): RobotConnection & { connectionId(): string | undefined } {
  const sessionListeners = new Set<
    (session: RobotSessionSchemaType | null) => void
  >();
  let held: HeldConnection | null = null;
  // INVARIANT: Connects and disconnects run one at a time, so overlapping calls
  // cannot leave a second connection behind.
  let lastChange: Promise<unknown> = Promise.resolve();

  function inOrder<Result>(change: () => Promise<Result>): Promise<Result> {
    const result = lastChange.then(change);
    lastChange = result.catch(() => undefined);
    return result;
  }

  function notify(session: RobotSessionSchemaType | null): void {
    for (const listener of [...sessionListeners]) listener(session);
  }

  function release(connection: HeldConnection): void {
    if (held !== connection) return;
    held = null;
    connection.liveStream.abort();
    notify(null);
  }

  function readLiveStream(
    connection: HeldConnection,
  ): Effect.Effect<LiveStreamEnd, unknown> {
    const url = serverRouteUrl(
      serverAddress,
      `/session/connections/${encodeURIComponent(connection.id)}/live`,
    );
    return Effect.gen(function* () {
      const client = HttpClient.withScope(yield* HttpClient.HttpClient);
      const response = yield* client.get(url).pipe(
        Effect.timeoutOrElse({
          duration: LIVE_HANDSHAKE_TIMEOUT_MILLISECONDS,
          orElse: () =>
            Effect.fail(new RuaConnectionError("Live stream timed out")),
        }),
      );
      if (response.status === HTTP_GONE) return "client_removed" as const;
      if (response.status < 200 || response.status >= 300)
        return yield* Effect.fail(
          new RuaHttpError(
            response.status,
            "",
            `Live stream returned ${response.status}`,
          ),
        );
      yield* readServerEvents(
        response.stream,
        (event) =>
          event.kind === "session"
            ? attempt(() => {
                connection.session = robotSessionSchema.parse(
                  JSON.parse(event.data),
                );
                if (held === connection) notify(connection.session);
              })
            : Effect.void,
        LIVE_READ_TIMEOUT_MILLISECONDS,
      );
      return "interrupted" as const;
    }).pipe(
      Effect.scoped,
      Effect.provideService(HttpClient.TracerPropagationEnabled, false),
      transport.provide,
    );
  }

  function keepConnected(connection: HeldConnection): void {
    const stayConnected = Effect.gen(function* () {
      while (true) {
        const openedAt = performance.now();
        const end = yield* readLiveStream(connection).pipe(
          Effect.orElseSucceed(() => "interrupted" as const),
        );
        if (end === "client_removed") return;
        // WHY: A healthy stream ends regularly. Wait only after a failure.
        if (performance.now() - openedAt < LIVE_RETRY_INTERVAL_MILLISECONDS)
          yield* Effect.sleep(LIVE_RETRY_INTERVAL_MILLISECONDS);
      }
    });
    const fiber = startBackground(
      stayConnected,
      "Robot connection stopped",
      requestSignal(connection.liveStream.signal),
    );
    fiber.addObserver(() => release(connection));
  }

  const getSession = () => transport.run(api.getSession(), requestSignal());

  const connectToRobot: RobotConnection["connectToRobot"] = (options = {}) =>
    inOrder(async () => {
      if (held) return held.session;
      const { connection_id: id, session } = await transport.run(
        api.connectToRobotHttp({
          client: options.client ?? DEFAULT_CLIENT_NAME,
          record: options.record ?? true,
        }),
        requestSignal(),
      );
      const connection = { id, session, liveStream: new AbortController() };
      held = connection;
      notify(session);
      keepConnected(connection);
      return session;
    });

  const disconnectFromRobot = () =>
    inOrder(async () => {
      const connection = held;
      if (!connection) return getSession();
      const session = await transport.run(
        api.disconnectFromRobotHttp({ connection_id: connection.id }),
        requestSignal(),
      );
      release(connection);
      return session;
    });

  return {
    connectionId: () => held?.id,
    connectToRobot,
    disconnectFromRobot,
    async disconnectEveryone() {
      const session = await getSession();
      return session?.phase.state === "active"
        ? transport.run(
            api.endSession({ session_id: session.id }),
            requestSignal(),
          )
        : session;
    },
    async withSession(options, run) {
      const session = await connectToRobot(options);
      try {
        return await run(session);
      } finally {
        // WHY: The server disconnects an unreachable client by itself, so a
        // failure here must not hide how the work ended.
        await disconnectFromRobot().catch((error: unknown) => {
          console.warn("Could not disconnect from the robot", error);
        });
      }
    },
    isConnectedToRobot: () => held !== null,
    onRobotSession(listener) {
      listener(held?.session ?? null);
      sessionListeners.add(listener);
      return () => {
        sessionListeners.delete(listener);
      };
    },
    getSession,
    searchSessions: (query = {}) =>
      transport.run(api.searchSessions(query), requestSignal()),
  };
}
