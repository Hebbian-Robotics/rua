import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { expect, test, vi } from "vitest";
import { createRobotTools, createRuaClient } from "../src/index.js";
import { stateMessage } from "./server-fakes.js";

test.each(["holding", "faulted"] as const)(
  "waiting for control group recovery ends when the control group is %s",
  async (terminalMode) => {
    const instance = "11111111-1111-4111-8111-111111111111";
    let stream: ServerResponse | undefined;
    let sequence = 0;
    const publish = (
      mode: string,
      interlocks: { kind: string; motors: string[] }[] = [],
    ) => {
      const message = stateMessage([{ mode, revision: ++sequence }]);
      const state = {
        control_groups: message.state.control_groups.map((group) => ({
          ...group,
          interlocks,
        })),
      };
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
    };
    const server = createServer((request, response) => {
      if (request.url === "/events") {
        stream = response;
        response.writeHead(200, {
          "Content-Type": "text/event-stream",
          "X-RUA-Run-Cursor": instance,
        });
        publish("disconnected", [
          { kind: "control_group_disconnected", motors: [] },
        ]);
      } else response.writeHead(404).end();
    });
    await new Promise<void>((resolve) =>
      server.listen(0, "127.0.0.1", resolve),
    );
    const address = server.address() as AddressInfo;
    const connection = createRuaClient(`http://127.0.0.1:${address.port}`);
    const robot = createRobotTools({ connection, controlGroup: "follower" });
    const wait = vi.spyOn(connection, "waitForState");
    try {
      await connection.waitUntilConnected();
      let settled = false;
      const recovered = robot.waitForControlGroupRecovery().then((result) => {
        settled = true;
        return result;
      });
      await vi.waitFor(() =>
        expect(
          wait.mock.calls.filter(([, options]) => options?.fresh),
        ).toHaveLength(1),
      );
      expect(settled).toBe(false);
      publish("holding", [{ kind: "recovery_approval_required", motors: [] }]);
      await vi.waitFor(() =>
        expect(
          wait.mock.calls.filter(([, options]) => options?.fresh),
        ).toHaveLength(2),
      );
      expect(connection.getState()?.control_groups[0]?.revision).toBe(2);
      expect(settled).toBe(false);
      publish(terminalMode);
      expect(await recovered).toBe(terminalMode === "holding");
    } finally {
      wait.mockRestore();
      robot.close();
      connection.close();
      server.closeAllConnections();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  },
);
