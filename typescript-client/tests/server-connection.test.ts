import assert from "node:assert/strict";
import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { setImmediate } from "node:timers/promises";
import { expect, test, vi } from "vitest";
import {
  createRobotTools,
  createRuaClient,
  type JobRun,
  type RobotSessionSchemaType,
  RuaTimeoutError,
} from "../src/index.js";
import { commandRecord, stateMessage } from "./server-fakes.js";

function eventStreamHeaders(instance: string) {
  return { "Content-Type": "text/event-stream", "X-RUA-Run-Cursor": instance };
}

test("a cancelled acceptance-only command rejects with its abort reason", async () => {
  const connection = createRuaClient("http://127.0.0.1:1");
  const reason = new Error("Operator cancelled before sending the command");
  try {
    await expect(
      connection
        .controlGroup("follower", {
          waitForOutcome: false,
          signal: AbortSignal.abort(reason),
        })
        .enable(),
    ).rejects.toBe(reason);
  } finally {
    connection.close();
  }
});

test("a stalled command request times out and cancels its transport", async () => {
  let notifyCommandStarted: () => void = () => {};
  const commandStarted = new Promise<void>((resolve) => {
    notifyCommandStarted = resolve;
  });
  let transportAborted = false;
  const fetchSpy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation(async (input, options) => {
      if (String(input).endsWith("/instance")) {
        return Response.json({
          id: "11111111-1111-4111-8111-111111111111",
        });
      }
      notifyCommandStarted();
      return new Promise<Response>((_resolve, reject) => {
        options?.signal?.addEventListener(
          "abort",
          () => {
            transportAborted = true;
            reject(options.signal?.reason);
          },
          { once: true },
        );
      });
    });
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const connection = createRuaClient("http://127.0.0.1:1");
  try {
    const result = expect(
      connection.controlGroup("follower", { waitForOutcome: false }).enable(),
    ).rejects.toBeInstanceOf(RuaTimeoutError);
    await commandStarted;
    await vi.advanceTimersByTimeAsync(30_000);
    await result;
    expect(transportAborted).toBe(true);
  } finally {
    connection.close();
    vi.useRealTimers();
    fetchSpy.mockRestore();
  }
});

test.each(["idle timeout", "planned rotation"] as const)(
  "an authenticated event stream preserves its token and cursor after %s",
  async (reconnect) => {
    const instance = "11111111-1111-4111-8111-111111111111";
    const cursor = `${instance}:1`;
    let firstStream: ServerResponse | undefined;
    const requestedCursors: (string | string[] | undefined)[] = [];
    const bearerToken = "test-team-token";
    let onFreshSnapshotRequest: () => void = () => {};
    const freshSnapshotRequested = new Promise<void>((resolve) => {
      onFreshSnapshotRequest = resolve;
    });
    const server = createServer((request, response) => {
      if (request.headers.authorization !== `Bearer ${bearerToken}`) {
        response.writeHead(401).end();
        return;
      }
      requestedCursors.push(request.headers["last-event-id"]);
      response.writeHead(200, eventStreamHeaders(instance));
      response.write(
        `id: ${cursor}\nevent: snapshot\ndata: ${JSON.stringify({ server_instance_id: instance, sequence: 1, run_sequence: 0, items: [stateMessage([{}])] })}\n\n`,
      );
      if (requestedCursors.length === 2) onFreshSnapshotRequest();
      else firstStream = response;
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(`http://127.0.0.1:${address.port}`, {
      bearerToken,
    });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      connection.start();
      await connection.waitUntilConnected();
      if (reconnect === "planned rotation") {
        assert(firstStream);
        firstStream.end("event: rua_stream_rotate\ndata: {}\n\n");
      } else {
        await vi.advanceTimersByTimeAsync(30_000);
      }
      await freshSnapshotRequested;
      expect(requestedCursors).toEqual([undefined, cursor]);
      await connection.waitUntilConnected();
    } finally {
      connection.close();
      vi.useRealTimers();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);

test("the event stream keeps the server URL path prefix", async () => {
  const requestedPaths: Array<string | undefined> = [];
  const server = createServer((request, response) => {
    requestedPaths.push(request.url);
    response.writeHead(200, eventStreamHeaders("server"));
    response.write(
      `event: snapshot\ndata: ${JSON.stringify({ server_instance_id: "server", sequence: 1, run_sequence: 0, items: [stateMessage([{}])] })}\n\n`,
    );
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}/rua/`);
  try {
    connection.start();
    await connection.waitUntilConnected();
    expect(requestedPaths).toEqual(["/rua/events"]);
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test.each(["after receiving state", "inside a state listener"] as const)(
  "closing and restarting %s replaces the old event stream",
  async (timing) => {
    const cursors: (string | string[] | undefined)[] = [];
    let notifyFirstStreamClosed: () => void = () => {};
    const firstStreamClosed = new Promise<void>((resolve) => {
      notifyFirstStreamClosed = resolve;
    });
    const server = createServer((request, response) => {
      cursors.push(request.headers["last-event-id"]);
      const currentRequest = cursors.length;
      if (currentRequest === 1) response.on("close", notifyFirstStreamClosed);
      response.writeHead(200, eventStreamHeaders("server"));
      const items = [stateMessage([{ revision: currentRequest }])];
      if (timing === "inside a state listener" && currentRequest === 1)
        items.push(stateMessage([{ revision: 100 }]));
      response.write(
        `id: server:1\nevent: snapshot\ndata: ${JSON.stringify({ server_instance_id: "server", sequence: 1, run_sequence: 0, items })}\n\n`,
      );
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
    try {
      const observedRevisions: number[] = [];
      connection.onState((state) => {
        const revision = state.control_groups[0]?.revision;
        if (revision === undefined) return;
        observedRevisions.push(revision);
        if (timing === "inside a state listener" && revision === 1) {
          connection.close();
          connection.start();
        }
      });
      connection.start();
      if (timing === "after receiving state") {
        await connection.waitForState(
          (state) => state.control_groups[0]?.revision === 1,
        );
        connection.close();
        connection.start();
      }
      await firstStreamClosed;
      const state = await connection.waitForState(
        (current) => current.control_groups[0]?.revision === 2,
      );
      expect(state.control_groups[0]?.revision).toBe(2);
      expect(cursors).toEqual([undefined, undefined]);
      expect(observedRevisions).toEqual([1, 2]);
    } finally {
      connection.close();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);

test("an aborted state wait stops observing later server updates", async () => {
  let stream: ServerResponse | undefined;
  const server = createServer((_request, response) => {
    stream = response;
    response.writeHead(200, eventStreamHeaders("server"));
    response.write(
      `event: snapshot\ndata: ${JSON.stringify({ server_instance_id: "server", sequence: 1, run_sequence: 0, items: [stateMessage([{ revision: 1 }])] })}\n\n`,
    );
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
  const controller = new AbortController();
  let evaluations = 0;
  try {
    await connection.waitUntilConnected();
    await expect(
      connection.waitForState(
        (state) => state.control_groups[0]?.revision === 1,
        {
          timeoutMilliseconds: 0,
        },
      ),
    ).resolves.toBeDefined();
    const waiting = connection.waitForState(
      () => {
        evaluations += 1;
        return false;
      },
      { signal: controller.signal },
    );
    const rejected = expect(waiting).rejects.toThrow("Stop waiting");
    controller.abort(new Error("Stop waiting"));
    await rejected;
    const evaluationsAfterAbort = evaluations;
    stream?.write(
      `event: server\ndata: ${JSON.stringify(stateMessage([{ revision: 2 }]))}\n\n`,
    );
    await connection.waitForState(
      (state) => state.control_groups[0]?.revision === 2,
    );
    expect(evaluationsAfterAbort).toBeGreaterThan(0);
    expect(evaluations).toBe(evaluationsAfterAbort);
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("delivers the snapshot and deduplicated run replay on one stream", async () => {
  const delivered: string[] = [];
  const instance = "11111111-1111-4111-8111-111111111111";
  let requestedRunCursor: string | string[] | undefined;
  const server = createServer((request, response) => {
    if (request.url !== "/events") {
      response.writeHead(404).end();
      return;
    }
    requestedRunCursor = request.headers["x-rua-run-cursor"];
    response.writeHead(200, eventStreamHeaders(instance));
    response.write(
      `id: ${instance}:1\nevent: snapshot\ndata: ${JSON.stringify({ server_instance_id: instance, sequence: 1, run_sequence: 2, items: [stateMessage([{ revision: 1 }])] })}\n\n`,
    );
    for (const sequence of [1, 1, 2]) {
      response.write(
        `event: run\ndata: ${JSON.stringify({ kind: "run_event", seq: sequence, received_unix_nano: "1", event: { label: "replayed" } })}\n\n`,
      );
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(
    `http://127.0.0.1:${address.port}`,

    { runAfter: 0 },
  );
  connection.onRunRecord((record) => {
    if (record.kind === "run_event") delivered.push(`run:${record.seq}`);
  });
  connection.onState(() => delivered.push("state"));
  try {
    connection.start();
    await connection.waitForState(
      (state) => state.control_groups[0]?.revision === 1,
    );
    await vi.waitFor(() =>
      expect(delivered).toEqual(["state", "run:1", "run:2"]),
    );
    expect(requestedRunCursor).toBe("0");
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a malformed snapshot never publishes its state before reconnecting", async () => {
  const instance = "11111111-1111-4111-8111-111111111111";
  const cursor = `${instance}:1`;
  let sentMalformedSnapshot = false;
  const server = createServer((_request, response) => {
    const items = sentMalformedSnapshot
      ? [{ kind: "future_event" }, stateMessage([{ revision: 2 }])]
      : [stateMessage([{ revision: 1 }]), { kind: "state", state: null }];
    sentMalformedSnapshot = true;
    response.writeHead(200, eventStreamHeaders(instance));
    response.write(
      `id: ${cursor}\nevent: snapshot\ndata: ${JSON.stringify({ server_instance_id: instance, sequence: 1, run_sequence: 0, items })}\n\n`,
    );
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
  const revisions: (number | undefined)[] = [];
  connection.onState((state) =>
    revisions.push(state.control_groups[0]?.revision),
  );
  const disconnected = new Promise<void>((resolve) => {
    connection.onConnectionChange((connected) => {
      if (!connected) resolve();
    });
  });
  try {
    connection.start();
    await disconnected;
    expect(revisions).toEqual([]);
    const state = await connection.waitForState(
      (state) => state.control_groups[0]?.revision === 2,
    );
    expect(state.control_groups[0]?.revision).toBe(2);
    expect(revisions).toEqual([2]);
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a handshake timeout backs off even when a listener asks to reconnect", async () => {
  let signalFirstRequest: () => void = () => {};
  let signalRetry: (startedAt: number) => void = () => {};
  let signalDisconnect: () => void = () => {};
  const firstRequest = new Promise<void>((resolve) => {
    signalFirstRequest = resolve;
  });
  const retryStarted = new Promise<number>((resolve) => {
    signalRetry = resolve;
  });
  const disconnected = new Promise<void>((resolve) => {
    signalDisconnect = resolve;
  });
  let firstAttempt = true;
  let disconnects = 0;
  const server = createServer((request, response) => {
    if (request.url !== "/events") {
      response.writeHead(404).end();
      return;
    }
    if (firstAttempt) {
      firstAttempt = false;
      signalFirstRequest();
    } else {
      signalRetry(Date.now());
      response.writeHead(503).end();
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  const unsubscribe = connection.onConnectionChange((connected) => {
    if (connected) return;
    connection.start();
    disconnects += 1;
    if (disconnects === 1) signalDisconnect();
  });
  try {
    connection.start();
    await firstRequest;
    await vi.advanceTimersByTimeAsync(10_000);
    await disconnected;
    const timedOutAt = Date.now();
    await vi.advanceTimersByTimeAsync(99);
    const earlyRequest = await Promise.race([
      retryStarted,
      setImmediate().then(() => undefined),
    ]);
    expect(earlyRequest).toBeUndefined();
    await vi.advanceTimersByTimeAsync(101);
    await expect(retryStarted).resolves.toBeGreaterThanOrEqual(
      timedOutAt + 100,
    );
    expect(disconnects).toBe(1);
  } finally {
    unsubscribe();
    connection.close();
    vi.useRealTimers();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a job wait can expire or be aborted", async () => {
  const connection = createRuaClient("http://127.0.0.1:1");
  const cancellation = new AbortController();
  try {
    const cancelled = expect(
      connection.waitForJobRun("sequence", {
        signal: cancellation.signal,
      }),
    ).rejects.toThrow("Run canceled");
    cancellation.abort(new Error("Run canceled"));
    await cancelled;
    await expect(
      connection.waitForJobRun("sequence", { timeoutMilliseconds: 5 }),
    ).rejects.toThrow("Timed out waiting for job sequence");
  } finally {
    connection.close();
  }
});

test("aborting a job wait interrupts a network retry delay", async () => {
  let notifyFailedRequest: () => void = () => {};
  const failedRequest = new Promise<void>((resolve) => {
    notifyFailedRequest = resolve;
  });
  const fetchSpy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation(async () => {
      notifyFailedRequest();
      throw new TypeError("Network unavailable");
    });
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const cancellation = new AbortController();
  const reason = new Error("Run canceled during retry");
  const connection = createRuaClient("http://127.0.0.1:1");
  try {
    const result = connection
      .waitForJobRun("sequence", {
        signal: cancellation.signal,
      })
      .then(
        () => undefined,
        (error: unknown) => error,
      );
    await failedRequest;
    await setImmediate();
    cancellation.abort(reason);
    const actual = await Promise.race([
      result,
      (async () => {
        for (let turn = 0; turn < 10; turn += 1) await setImmediate();
        return undefined;
      })(),
    ]);
    expect(actual).toBe(reason);
  } finally {
    connection.close();
    vi.useRealTimers();
    fetchSpy.mockRestore();
  }
});

test.each(["before", "after"] as const)(
  "job waits started %s closing reject instead of hanging",
  async (timing) => {
    const connection = createRuaClient("http://127.0.0.1:1");
    if (timing === "after") connection.close();
    const rejected = expect(
      connection.waitForJobRun("sequence"),
    ).rejects.toThrow(/connection.*closed/);
    if (timing === "before") connection.close();
    await rejected;
  },
);

test.each(["still running", "retained", "close during wait"] as const)(
  "job waits handle %s results",
  async (delivery) => {
    const completed: JobRun = {
      control_groups: ["follower"],
      id: "sequence",
      phase: { state: "completed" },
      requested_steps: [
        {
          control_groups: {
            follower: {
              kind: "move",
              goal: { kind: "joints", joints: [1] },
              waypoints: [{ at: { kind: "joints", joints: [0.5] } }],
              gripper_opening: null,
              max_joint_speed: null,
            },
          },
        },
      ],
      compilation_id: "compilation",
      continuation: null,
      steps: [],
    };
    let sentPending = false;
    let lookupRequested: (() => void) | undefined;
    const requested = new Promise<void>((resolve) => {
      lookupRequested = resolve;
    });
    const server = createServer((request, response) => {
      if (request.url === "/job-runs/sequence/completion") {
        lookupRequested?.();
        if (delivery === "close during wait") return;
        const body =
          delivery === "still running" && !sentPending ? null : completed;
        sentPending = true;
        response
          .writeHead(200, { "Content-Type": "application/json" })
          .end(JSON.stringify(body));
      } else response.writeHead(404).end();
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
    try {
      const waiting = connection.waitForJobRun("sequence");
      if (delivery === "close during wait") {
        const rejected = expect(waiting).rejects.toThrow(/connection.*closed/);
        await requested;
        connection.close();
        await rejected;
      } else {
        await expect(waiting).resolves.toEqual(completed);
      }
    } finally {
      connection.close();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);

test.each(["completed", "uncertain", "stopped"] as const)(
  "run_job keeps the %s outcome when the live state times out",
  async (kind) => {
    const instance = "11111111-1111-4111-8111-111111111111";
    const faulted = kind === "stopped";
    const failure = {
      stage: faulted ? "execution" : "admission_unknown",
      step: 0,
      detail: faulted ? "Control group faulted" : "No dispatch receipt",
    } as const;
    const run: JobRun = {
      id: "sequence",
      control_groups: ["follower"],
      compilation_id: "compilation",
      continuation: null,
      requested_steps: [
        {
          control_groups: {
            follower: {
              kind: "move",
              goal: { kind: "joints", joints: [0] },
              waypoints: [],
            },
          },
        },
      ],
      phase:
        kind === "completed"
          ? { state: "completed" }
          : { state: "stopped", failure },
      steps: faulted
        ? [
            [
              {
                control_group: "follower",
                record: commandRecord("command", 2, "faulted"),
              },
            ],
          ]
        : [],
    };
    let submissions = 0;
    let streaming = false;
    const server = createServer((request, response) => {
      request.resume();
      const json = (body: unknown) =>
        response
          .writeHead(200, { "Content-Type": "application/json" })
          .end(JSON.stringify(body));
      if (request.url === "/instance") json({ id: instance });
      else if (request.method === "POST" && request.url === "/job-runs") {
        submissions++;
        json("sequence");
      } else if (request.url === "/job-runs/sequence/completion") json(run);
      else if (request.url === "/events") {
        response.writeHead(200, eventStreamHeaders(instance));
        response.write(": connected\n\n");
        streaming = true;
      } else response.writeHead(404).end();
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
    const robot = createRobotTools({ connection, controlGroup: "follower" });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const pending = robot.execute([
        {
          id: "move",
          name: "run_job",
          arguments: {
            purpose: "Test job completion",
            steps: [{ goal: { joints_degrees: [0] } }],
          },
        },
      ]);
      await vi.waitFor(() => expect(streaming).toBe(true));
      await vi.advanceTimersByTimeAsync(10_000);
      const [result] = await pending;
      expect(submissions).toBe(1);
      expect(result).toMatchObject({
        data: run,
        jobOutcome: kind === "completed" ? { kind } : { kind, failure },
        interrupted: true,
        isError: kind !== "completed",
        halt: faulted,
      });
    } finally {
      robot.close();
      connection.close();
      vi.useRealTimers();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);

test("HTTP completion waits for the server's state cursor to reach the cache", async () => {
  const instance = "11111111-1111-4111-8111-111111111111";
  let stream: ServerResponse | undefined;
  let completionReceived: (() => void) | undefined;
  const received = new Promise<void>((resolve) => {
    completionReceived = resolve;
  });
  const commandId = "completed-command";
  const publish = (sequence: number, kind: string, data: unknown) =>
    stream?.write(
      `id: ${instance}:${sequence}\nevent: ${kind}\ndata: ${JSON.stringify(data)}\n\n`,
    );
  const server = createServer((request, response) => {
    const json = (body: unknown) =>
      response
        .writeHead(200, { "Content-Type": "application/json" })
        .end(JSON.stringify(body));
    if (request.url === "/events") {
      stream = response;
      response.writeHead(200, eventStreamHeaders(instance));
      publish(1, "snapshot", {
        server_instance_id: instance,
        sequence: 1,
        run_sequence: 0,
        items: [stateMessage([{}])],
      });
    } else if (request.url === "/commands") {
      request.resume();
      json({
        status: "accepted",
        records: [
          { control_group: "follower", record: commandRecord(commandId) },
        ],
      });
    } else if (request.url?.endsWith("/completion")) {
      request.resume();
      json({
        records: [
          { control_group: "follower", record: commandRecord(commandId, 2) },
        ],
        state_sequence: "3",
      });
      completionReceived?.();
    } else response.writeHead(404).end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
  try {
    await connection.waitUntilConnected();
    let finished = false;
    const command = connection
      .controlGroup("follower")
      .enable()
      .then((answer) => {
        finished = true;
        return answer;
      });
    await received;
    publish(2, "server", stateMessage([{ sampledAt: 2 }]));
    await connection.waitForState(
      (state) => state.control_groups[0]?.sampled_unix_nano === "2000000000",
    );
    await setImmediate();
    expect(finished).toBe(false);
    publish(
      3,
      "server",
      stateMessage([{ sampledAt: 3, lastCommandId: commandId }]),
    );
    const answer = await command;
    assert.equal(answer.status, "accepted");
    expect(answer.records[0]?.record.phase.kind).toBe("finished");
    expect(
      connection.getState()?.control_groups[0]?.last_command?.command_id,
    ).toBe(commandId);
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("job completion can precede the resting state frame and waitForState resolves the settled gripper opening", async () => {
  const instance = "11111111-1111-4111-8111-111111111111";
  let stream: ServerResponse | undefined;
  const rehomeRecord = commandRecord("rehome-1", 2);
  const shortRehomeRecord = commandRecord("rehome-2", 4);
  const rehomeJob = (
    id: string,
    record: ReturnType<typeof commandRecord>,
  ): JobRun => ({
    id,
    control_groups: ["arm"],
    compilation_id: "compilation",
    continuation: null,
    requested_steps: [{ control_groups: { arm: { kind: "rehome" } } }],
    phase: { state: "completed" },
    steps: [[{ control_group: "arm", record }]],
  });
  const publish = (sequence: number, kind: string, data: unknown) =>
    stream?.write(
      `id: ${instance}:${sequence}\nevent: ${kind}\ndata: ${JSON.stringify(data)}\n\n`,
    );
  const server = createServer((request, response) => {
    const json = (body: unknown) =>
      response
        .writeHead(200, { "Content-Type": "application/json" })
        .end(JSON.stringify(body));
    if (request.url === "/events") {
      stream = response;
      response.writeHead(200, eventStreamHeaders(instance));
      publish(1, "snapshot", {
        server_instance_id: instance,
        sequence: 1,
        run_sequence: 0,
        items: [
          stateMessage([
            {
              controlGroup: "arm",
              sampledAt: 1,
              activeCommandId: rehomeRecord.command_id,
              lastCommandId: "move-1",
              gripperOpening: 0.05,
            },
          ]),
        ],
      });
    } else if (request.url === "/job-runs/rehome-job/completion") {
      json(rehomeJob("rehome-job", rehomeRecord));
    } else if (request.url === "/job-runs/rehome-short-job/completion") {
      json(rehomeJob("rehome-short-job", shortRehomeRecord));
    } else response.writeHead(404).end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
  try {
    await connection.waitUntilConnected();
    const completed = await connection.waitForJobRun("rehome-job");
    expect(completed.phase.state).toBe("completed");

    // WHY: Reading cached state immediately can still see the in-progress frame.
    const cached = (await connection.state()).control_groups.find(
      (controlGroup) => controlGroup.control_group === "arm",
    );
    expect(cached?.active_command?.command_id).toBe(rehomeRecord.command_id);
    expect(cached?.gripper_opening).toBe(0.05);

    let settled = false;
    const waitSettled = connection
      .waitForState((state) => {
        const arm = state.control_groups.find(
          (controlGroup) => controlGroup.control_group === "arm",
        );
        return (
          arm !== undefined &&
          arm.active_command?.command_id !== rehomeRecord.command_id &&
          arm.last_command?.command_id === rehomeRecord.command_id
        );
      })
      .then((state) => {
        settled = true;
        return state;
      });
    publish(
      2,
      "server",
      stateMessage([
        {
          controlGroup: "arm",
          sampledAt: 2,
          activeCommandId: rehomeRecord.command_id,
          lastCommandId: "move-1",
          gripperOpening: 0.01,
        },
      ]),
    );
    await connection.waitForState(
      (state) => state.control_groups[0]?.sampled_unix_nano === "2000000000",
    );
    await setImmediate();
    expect(settled).toBe(false);

    publish(
      3,
      "server",
      stateMessage([
        {
          controlGroup: "arm",
          sampledAt: 3,
          lastCommandId: rehomeRecord.command_id,
          gripperOpening: 0.0,
        },
      ]),
    );
    const rehomedState = await waitSettled;
    const rehomedOpening = rehomedState.control_groups.find(
      (controlGroup) => controlGroup.control_group === "arm",
    )?.gripper_opening;
    expect(rehomedOpening).toBe(0.0);
    expect(Math.abs((rehomedOpening ?? 1) - 0.0)).toBeLessThan(0.02);

    // WHY: Waiting on last_command still surfaces an unreturned gripper immediately.
    const shortCompleted = await connection.waitForJobRun("rehome-short-job");
    expect(shortCompleted.phase.state).toBe("completed");
    publish(
      4,
      "server",
      stateMessage([
        {
          controlGroup: "arm",
          sampledAt: 4,
          lastCommandId: shortRehomeRecord.command_id,
          gripperOpening: 0.05,
        },
      ]),
    );
    const shortState = await connection.waitForState((state) => {
      const arm = state.control_groups.find(
        (controlGroup) => controlGroup.control_group === "arm",
      );
      return (
        arm !== undefined &&
        arm.active_command?.command_id !== shortRehomeRecord.command_id &&
        arm.last_command?.command_id === shortRehomeRecord.command_id
      );
    });
    const shortOpening = shortState.control_groups.find(
      (controlGroup) => controlGroup.control_group === "arm",
    )?.gripper_opening;
    expect(shortOpening).toBe(0.05);
    expect(Math.abs((shortOpening ?? 0) - 0.0)).toBeGreaterThanOrEqual(0.02);
  } finally {
    connection.close();
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("commands carry the connection until the server removes the client", async () => {
  const connectionId = "11111111-1111-4111-8111-111111111111";
  const session = (record: boolean): RobotSessionSchemaType => ({
    id: "22222222-2222-4222-8222-222222222222",
    robot_id: null,
    workspace_id: null,
    devices: [],
    started_unix_nano: "1",
    recording: record ? "recording" : null,
    clients: [],
    phase: { state: "active" },
  });
  let connects = 0;
  let liveStream: ServerResponse | undefined;
  let removed = false;
  const commandConnections: (string | string[] | undefined)[] = [];
  const server = createServer(async (request, response) => {
    const path = new URL(request.url ?? "/", "http://localhost").pathname;
    if (request.headers.authorization !== "Bearer token") {
      response.writeHead(401).end();
      return;
    }
    let body = "";
    for await (const chunk of request) body += String(chunk);
    if (path === `/gateway/session/connections/${connectionId}/live`) {
      if (removed) {
        response.writeHead(410).end();
        return;
      }
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      response.write(": connected\n\n");
      liveStream = response;
      return;
    }
    response.setHeader("Content-Type", "application/json");
    switch (path) {
      case "/gateway/session/connect":
        connects += 1;
        response.end(
          JSON.stringify({
            connection_id: connectionId,
            session: session(JSON.parse(body).record),
            started: true,
          }),
        );
        return;
      case "/gateway/recording/status":
        commandConnections.push(request.headers["x-rua-connection"]);
        response.end(JSON.stringify({ state: "idle" }));
        return;
      default:
        response.writeHead(404).end();
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const client = createRuaClient(`http://127.0.0.1:${address.port}/gateway`, {
    bearerToken: "token",
  });
  try {
    await client.recordingStatus();
    const [first, second] = await Promise.all([
      client.connectToRobot(),
      client.connectToRobot(),
    ]);
    expect(second).toEqual(first);
    expect(connects).toBe(1);
    expect(first.recording).toBe("recording");
    await client.recordingStatus();
    await vi.waitFor(() => assert(liveStream));
    removed = true;
    const disconnected = new Promise<void>((resolve) => {
      client.onRobotSession((latest) => {
        if (latest === null) resolve();
      });
    });
    expect(client.isConnectedToRobot()).toBe(true);
    liveStream?.end();
    await disconnected;
    expect(client.isConnectedToRobot()).toBe(false);
    await client.recordingStatus();
    expect(commandConnections).toEqual([undefined, connectionId, undefined]);
    client.close();
    await expect(client.recordingStatus()).rejects.toThrow(/closed/);
  } finally {
    client.close();
    server.closeAllConnections();
    server.close();
  }
});

test("a connection wait survives repeated failures after a healthy stream", async () => {
  const cursors: (string | string[] | undefined)[] = [];
  let firstStream: ServerResponse | undefined;
  let resumeStream: (response: ServerResponse) => void = () => {};
  const recovered = new Promise<ServerResponse>((resolve) => {
    resumeStream = resolve;
  });
  const snapshot = (revision: number) =>
    `id: server:${revision}\nevent: snapshot\ndata: ${JSON.stringify({ server_instance_id: "server", sequence: revision, run_sequence: 0, items: [stateMessage([{ revision }])] })}\n\n`;
  const server = createServer((request, response) => {
    cursors.push(request.headers["last-event-id"]);
    if (cursors.length === 1) {
      firstStream = response;
      response.writeHead(200, eventStreamHeaders("server"));
      response.write(snapshot(1));
    } else if (cursors.length < 4) {
      response.writeHead(503).end();
    } else resumeStream(response);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const client = createRuaClient(`http://127.0.0.1:${address.port}`);
  const changes: boolean[] = [];
  client.onConnectionChange((connected) => changes.push(connected));
  try {
    await Promise.all([client.waitUntilConnected(), client.state()]);
    assert(firstStream);
    firstStream.end();
    const response = await recovered;
    expect(client.getState()).toBeNull();
    const connected = client.waitUntilConnected();
    response.writeHead(200, eventStreamHeaders("server"));
    response.write(snapshot(2));
    await connected;
    expect(client.getState()?.control_groups[0]?.revision).toBe(2);
    expect(changes).toEqual([true, false, true]);
    expect(cursors).toEqual([undefined, "server:1", "server:1", "server:1"]);
  } finally {
    client.close();
    server.closeAllConnections();
    server.close();
  }
});

function parseRunCursor(
  header: string | string[] | undefined,
  instance: string,
  newest: number,
): { kind: "resume"; after: number } | { kind: "restarted" } {
  const value = Array.isArray(header) ? header[0] : header;
  if (value === undefined || value === "latest") {
    return { kind: "resume", after: newest };
  }
  const separator = value.lastIndexOf(":");
  const cursorInstance = separator === -1 ? "" : value.slice(0, separator);
  const sequence = Number(
    separator === -1 ? value : value.slice(separator + 1),
  );
  assert.ok(Number.isInteger(sequence) && sequence >= 0);
  if (cursorInstance === "" || cursorInstance === instance) {
    return { kind: "resume", after: sequence };
  }
  return { kind: "restarted" };
}

function runEventLabel(event: unknown): string {
  if (typeof event !== "object" || event === null || !("label" in event)) {
    return "";
  }
  return String(event["label"]);
}

test.each([
  "after the resync listener returns",
  "inside a run listener",
  "after closing on resync",
  "when a run listener throws",
] as const)(
  "reconnecting %s keeps the resynced run cursor instance",
  async (timing) => {
    const robotId = "00000000-0000-4000-8000-0000000000aa";
    const eventsPath = `/v1/robots/${robotId}/events`;
    const firstInstance = "11111111-1111-4111-8111-111111111111";
    const secondInstance = "22222222-2222-4222-8222-222222222222";
    const firstRuns = [{ seq: 1, label: "before-restart" }];
    const secondRuns: { seq: number; label: string }[] = [];
    let activeInstance = firstInstance;
    let requestCount = 0;
    let firstStream: ServerResponse | undefined;
    let notifySecondStreamClosed: () => void = () => {};
    const secondStreamClosed = new Promise<void>((resolve) => {
      notifySecondStreamClosed = resolve;
    });
    const requestedRunCursors: (string | string[] | undefined)[] = [];
    const requestedEventCursors: (string | string[] | undefined)[] = [];

    const server = createServer((request, response) => {
      if (request.method !== "GET" || request.url !== eventsPath) {
        response.writeHead(404).end();
        return;
      }
      requestCount += 1;
      const instance = activeInstance;
      const records = instance === firstInstance ? firstRuns : secondRuns;
      const newest = records.at(-1)?.seq ?? 0;
      const runCursor = request.headers["x-rua-run-cursor"];
      requestedRunCursors.push(runCursor);
      requestedEventCursors.push(request.headers["last-event-id"]);
      if (requestCount === 1) firstStream = response;
      if (requestCount === 2) response.on("close", notifySecondStreamClosed);

      response.writeHead(200, eventStreamHeaders(instance));
      const snapshot = JSON.stringify({
        server_instance_id: instance,
        sequence: requestCount,
        run_sequence: newest,
        items: [stateMessage([{ revision: requestCount }])],
      });
      response.write(
        `id: ${instance}:${requestCount}\nevent: snapshot\ndata: ${snapshot}\n\n`,
      );
      const replay = parseRunCursor(runCursor, instance, newest);
      if (replay.kind === "restarted") {
        const resync = JSON.stringify({
          kind: "run_resync",
          oldest_retained: 1,
          newest,
        });
        response.write(`event: run\ndata: ${resync}\n\n`);
        if (requestCount === 2) {
          secondRuns.push({ seq: 1, label: "after-restart" });
        }
        return;
      }
      for (const record of records) {
        if (record.seq <= replay.after) continue;
        const runEvent = JSON.stringify({
          kind: "run_event",
          seq: record.seq,
          received_unix_nano: String(requestCount),
          event: { label: record.label },
        });
        response.write(`event: run\ndata: ${runEvent}\n\n`);
      }
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(
      `http://127.0.0.1:${address.port}/v1/robots/${robotId}`,
      { runAfter: 0 },
    );
    const delivered: string[] = [];
    let handledResync = false;
    let notifyResynced: () => void = () => {};
    const resynced = new Promise<void>((resolve) => {
      notifyResynced = resolve;
    });
    connection.onRunRecord((record) => {
      if (record.kind === "run_event") {
        delivered.push(`event:${record.seq}:${runEventLabel(record.event)}`);
        return;
      }
      if (record.kind !== "run_resync") return;
      delivered.push(`resync:${record.newest}`);
      if (handledResync) return;
      handledResync = true;
      if (timing === "when a run listener throws") {
        throw new Error("Run listener failed during resync");
      }
      if (timing === "after the resync listener returns") {
        notifyResynced();
        return;
      }
      connection.close();
      if (timing === "inside a run listener") connection.start();
      else notifyResynced();
    });
    try {
      connection.start();
      await vi.waitFor(() =>
        expect(delivered).toEqual(["event:1:before-restart"]),
      );
      activeInstance = secondInstance;
      assert(firstStream);
      firstStream.end();
      if (timing === "after the resync listener returns") {
        await resynced;
        connection.close();
        await secondStreamClosed;
        connection.start();
      } else if (timing === "after closing on resync") {
        await resynced;
        await secondStreamClosed;
        connection.start();
      } else {
        await secondStreamClosed;
      }
      const state = await connection.waitForState(
        (current) => current.control_groups[0]?.revision === 3,
      );
      expect(state.control_groups[0]?.revision).toBe(3);
      await vi.waitFor(() =>
        expect(delivered).toEqual([
          "event:1:before-restart",
          "resync:0",
          "event:1:after-restart",
        ]),
      );
      expect(requestedRunCursors).toEqual([
        "0",
        `${firstInstance}:1`,
        `${secondInstance}:0`,
      ]);
      expect(requestedEventCursors).toEqual([
        undefined,
        `${firstInstance}:1`,
        timing === "when a run listener throws"
          ? `${secondInstance}:2`
          : undefined,
      ]);
    } finally {
      connection.close();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);
