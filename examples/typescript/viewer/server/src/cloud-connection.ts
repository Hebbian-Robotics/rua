import { execFile } from "node:child_process";
import { createInterface } from "node:readline/promises";
import { promisify } from "node:util";

const run = promisify(execFile);
export const DEFAULT_RUA_CLOUD_API_URL = "https://api.hebbianrobotics.com";

function object(input: unknown): Record<string, unknown> {
  if (typeof input !== "object" || input === null || Array.isArray(input))
    throw new Error("Expected a controller object.");
  return input as Record<string, unknown>;
}

export async function cloudViewerConnection(
  apiUrlInput: string,
  requestedArm: string | undefined,
  environment: NodeJS.ProcessEnv,
  bearerToken?: () => Promise<string>,
) {
  const origin = URL.parse(apiUrlInput);
  const loopback =
    origin?.protocol === "http:" &&
    ["127.0.0.1", "[::1]", "localhost"].includes(origin.hostname);
  if (
    !origin ||
    (origin.protocol !== "https:" && !loopback) ||
    origin.href !== `${origin.origin}/`
  )
    throw new Error(
      "Controller discovery requires an HTTPS or loopback API origin.",
    );
  const apiUrl = origin.origin;
  const executable = environment["RUA_EXECUTABLE"] ?? "rua";
  const response: unknown = bearerToken
    ? await discoverWithApiToken(apiUrl, bearerToken)
    : await discoverWithCli(apiUrl, executable, environment);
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
    credentialCommand: bearerToken
      ? undefined
      : JSON.stringify([executable, "auth", "token", "--api-url", apiUrl]),
  };
}

async function discoverWithCli(
  apiUrl: string,
  executable: string,
  environment: NodeJS.ProcessEnv,
): Promise<unknown> {
  const cliEnvironment = { ...environment };
  delete cliEnvironment["RUA_API_TOKEN"];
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
  return JSON.parse(stdout);
}

async function discoverWithApiToken(
  apiUrl: string,
  bearerToken: () => Promise<string>,
): Promise<unknown> {
  const response = await fetch(`${apiUrl}/v1/controllers`, {
    headers: { Authorization: `Bearer ${await bearerToken()}` },
    redirect: "error",
    signal: AbortSignal.timeout(20_000),
  }).catch(() => {
    throw new Error(
      `Could not reach the Rua controller directory at ${apiUrl}.`,
    );
  });
  if (!response.ok)
    throw new Error(
      `Could not list assigned controllers at ${apiUrl}. Check that your API token has access to this instance.`,
    );
  return response.json();
}
