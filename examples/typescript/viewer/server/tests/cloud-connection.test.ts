import { chmod, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import { cloudViewerConnection } from "../src/cloud-connection.js";

const apiOrigin = "https://rua.example";
const firstController = { id: "solo", arm_ids: ["one"] };
const secondController = { id: "pair", arm_ids: ["two", "three"] };
let directory: string;
let executable: string;

beforeAll(async () => {
  directory = await mkdtemp(join(tmpdir(), "rua-viewer-cli-"));
  executable = join(directory, "rua");
  // WHY: Use the CLI's JSON boundary without a cloud account or live controller.
  await writeFile(
    executable,
    `#!${process.execPath}
if (process.env.RUA_TEST_CONTROLLERS === undefined) process.exit(1);
console.log(process.env.RUA_TEST_CONTROLLERS);
`,
  );
  await chmod(executable, 0o700);
});

afterAll(async () => {
  await rm(directory, { recursive: true, force: true });
});

function connect(controllers?: unknown[], arm?: string) {
  return cloudViewerConnection(apiOrigin, arm, {
    RUA_EXECUTABLE: executable,
    RUA_TEST_CONTROLLERS: controllers && JSON.stringify(controllers),
  });
}

describe("cloud viewer startup", () => {
  test("connects to the sole assigned arm and reuses its origin for credentials", async () => {
    const connection = await connect([firstController]);
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/controllers/solo`);
    expect(JSON.parse(connection.credentialCommand)).toEqual([
      executable,
      "auth",
      "token",
      "--api-url",
      apiOrigin,
    ]);
  });

  test("connects to the controller for an explicitly selected arm", async () => {
    await expect(
      connect([firstController, secondController], "three"),
    ).resolves.toMatchObject({
      serverUrl: `${apiOrigin}/v1/controllers/pair`,
    });
  });

  test("lists the choices when startup cannot prompt for an arm", async () => {
    await expect(connect([firstController, secondController])).rejects.toThrow(
      "Use --arm to choose an assigned arm:\none\ntwo\nthree",
    );
  });

  test("rejects an arm outside the account's assignments", async () => {
    await expect(connect([firstController], "two")).rejects.toThrow(
      "That arm is not assigned",
    );
  });

  test("explains an empty assignment list", async () => {
    await expect(connect([])).rejects.toThrow("no assigned arms");
  });

  test("provides a sign-in recovery path after CLI discovery fails", async () => {
    await expect(connect()).rejects.toThrow("rua auth login");
  });
});
