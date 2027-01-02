import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test } from "vitest";
import { createRuaClient, RuaTimeoutError } from "../src/index.js";
import { type ControlGroupOptions, stateMessage } from "./server-fakes.js";

const instance = "11111111-1111-4111-8111-111111111111";
const firstScene = "22222222-2222-4222-8222-222222222222";
const secondScene = "33333333-3333-4333-8333-333333333333";

type Groups = Parameters<typeof stateMessage>[0];

async function connectedServer() {
  let stream: ServerResponse | undefined;
  let sequence = 0;
  function publish(groups: Groups) {
    const message = stateMessage(groups);
    const state = { control_groups: message.state.control_groups };
    sequence += 1;
    stream?.write(
      `id: ${instance}:${sequence}\nevent: ${sequence === 1 ? "snapshot" : "server"}\ndata: ${JSON.stringify(
        sequence === 1
          ? {
              server_instance_id: instance,
              sequence,
              run_sequence: 0,
              items: [{ kind: "state", state }],
            }
          : { kind: "state", state },
      )}\n\n`,
    );
  }
  const server = createServer((request, response) => {
    if (request.url !== "/events") {
      response.writeHead(404).end();
      return;
    }
    stream = response;
    response.writeHead(200, {
      "Content-Type": "text/event-stream",
      "X-RUA-Run-Cursor": instance,
    });
    publish([]);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const client = createRuaClient(`http://127.0.0.1:${address.port}`);
  await client.waitUntilConnected();
  return {
    client,
    publish,
    async close() {
      client.close();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    },
  };
}

const scene = (
  controlGroup: string,
  sourceFrameId: string | null,
  revision: number,
): ControlGroupOptions => ({ controlGroup, sourceFrameId, revision });

test("readings that share a source frame combine across adjacent updates", async () => {
  const server = await connectedServer();
  try {
    server.publish([scene("left", firstScene, 1)]);
    const waiting = server.client.waitForSourceFrame(["left", "right"]);
    server.publish([
      scene("left", firstScene, 1),
      scene("right", firstScene, 2),
    ]);
    const readings = await waiting;
    expect(readings.map((group) => group.control_group)).toEqual([
      "left",
      "right",
    ]);
    expect(readings.map((group) => group.source_frame_id)).toEqual([
      firstScene,
      firstScene,
    ]);
    expect(readings.map((group) => group.revision)).toEqual([1, 2]);
  } finally {
    await server.close();
  }
});

test("readings from the previous frame are skipped so the caller sees the next scene", async () => {
  const server = await connectedServer();
  try {
    server.publish([
      scene("left", firstScene, 1),
      scene("right", firstScene, 1),
    ]);
    const waiting = server.client.waitForSourceFrame(
      ["left", "right"],
      firstScene,
    );
    server.publish([
      scene("left", secondScene, 2),
      scene("right", secondScene, 2),
    ]);
    const readings = await waiting;
    expect(readings.map((group) => group.source_frame_id)).toEqual([
      secondScene,
      secondScene,
    ]);
    expect(readings.map((group) => group.revision)).toEqual([2, 2]);
  } finally {
    await server.close();
  }
});

test("readings without a shared source frame never match", async () => {
  const server = await connectedServer();
  try {
    server.publish([scene("left", null, 1), scene("right", null, 1)]);
    await expect(
      server.client.waitForSourceFrame(["left", "right"], undefined, {
        timeoutMilliseconds: 100,
      }),
    ).rejects.toBeInstanceOf(RuaTimeoutError);
  } finally {
    await server.close();
  }
});

test("the requested control groups must be distinct and named", async () => {
  const server = await connectedServer();
  try {
    await expect(server.client.waitForSourceFrame([])).rejects.toBeInstanceOf(
      RangeError,
    );
    await expect(
      server.client.waitForSourceFrame(["left", "left"]),
    ).rejects.toBeInstanceOf(RangeError);
    await expect(
      server.client.waitForSourceFrame(["left", ""]),
    ).rejects.toBeInstanceOf(RangeError);
  } finally {
    await server.close();
  }
});
