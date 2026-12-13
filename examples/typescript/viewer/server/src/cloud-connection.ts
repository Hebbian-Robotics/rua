import { execFile } from "node:child_process";
import { createInterface } from "node:readline/promises";
import { promisify } from "node:util";

const run = promisify(execFile);

function object(input: unknown): Record<string, unknown> {
  if (typeof input !== "object" || input === null || Array.isArray(input))
    throw new Error("Expected a controller object.");
  return input as Record<string, unknown>;
}

export async function cloudViewerConnection(
  apiUrlInput: string,
  requestedArm: string | undefined,
  environment: NodeJS.ProcessEnv,
) {
  const origin = URL.parse(apiUrlInput);
  if (origin?.protocol !== "https:" || origin.href !== `${origin.origin}/`)
    throw new Error("--api-url requires the HTTPS RUA Cloud API origin.");
  const apiUrl = origin.origin;
  const executable = environment["RUA_EXECUTABLE"] ?? "rua";
  const cliEnvironment = { ...environment };
  delete cliEnvironment["HEBBIAN_RUA_BEARER_TOKEN"];
  const { stdout } = await run(
    executable,
    ["arms", "controllers", "--api-url", apiUrl],
    { env: cliEnvironment, timeout: 20_000 },
  ).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT")
      throw new Error(
        "Install the RUA CLI and put 'rua' on PATH before opening an assigned arm.",
      );
    throw new Error(
      `Could not list assigned controllers at ${apiUrl}. Sign in with 'rua auth login' for this instance and retry.`,
    );
  });
  const response: unknown = JSON.parse(stdout);
  if (!Array.isArray(response)) throw new Error("Invalid controller list.");
  const arms = response.flatMap((controller: unknown) => {
    const { id: controllerId, arm_ids: armIds } = object(controller);
    if (
      typeof controllerId !== "string" ||
      !/^[A-Za-z0-9_-]+$/.test(controllerId) ||
      !Array.isArray(armIds)
    )
      throw new Error("Invalid assigned controller.");
    return armIds.map((id) => {
      if (typeof id !== "string" || !/^[A-Za-z0-9_-]+$/.test(id))
        throw new Error("Invalid assigned arm.");
      return { id, controllerId };
    });
  });
  if (arms.length === 0)
    throw new Error(
      "This account has no assigned arms. Ask your workspace administrator to assign one.",
    );
  let selectedArm =
    requestedArm ?? (arms.length === 1 ? arms[0]?.id : undefined);
  if (selectedArm === undefined) {
    const options = arms.map(({ id }) => id).join("\n");
    if (!process.stdin.isTTY)
      throw new Error(`Use --arm to choose an assigned arm:\n${options}`);
    const terminal = createInterface({
      input: process.stdin,
      output: process.stdout,
    });
    try {
      selectedArm = (
        await terminal.question(`Choose an assigned arm:\n${options}\nArm ID: `)
      ).trim();
    } finally {
      terminal.close();
    }
  }
  const arm = arms.find(({ id }) => id === selectedArm);
  if (!arm)
    throw new Error("That arm is not assigned to the signed-in account.");

  return {
    serverUrl: `${apiUrl}/v1/controllers/${arm.controllerId}`,
    credentialCommand: JSON.stringify([
      executable,
      "auth",
      "token",
      "--api-url",
      apiUrl,
    ]),
  };
}
