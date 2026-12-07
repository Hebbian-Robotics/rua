import { execFile, spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createInterface } from "node:readline/promises";
import { promisify } from "node:util";
import { z } from "zod";

const httpsOrigin = z.url().transform((address, context) => {
  const url = new URL(address);
  const local = ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
  if (
    (url.protocol !== "https:" && !(local && url.protocol === "http:")) ||
    url.username ||
    url.password ||
    url.pathname !== "/" ||
    url.search ||
    url.hash
  ) {
    context.addIssue({
      code: "custom",
      message: "Expected an HTTPS origin or loopback HTTP origin",
    });
    return z.NEVER;
  }
  return url.origin;
});

const cloudConfig = z.strictObject({
  apiUrl: httpsOrigin,
  authUrl: httpsOrigin,
  clientId: z.uuid(),
});
const assignedArms = z.array(
  z.object({ id: z.string().regex(/^[A-Za-z0-9_-]+$/), name: z.string() }),
);
const accessToken = z.object({
  access_token: z.string().regex(/^[A-Za-z0-9._~+/-]+=*$/),
  expires_at: z.int().positive(),
});
const runRua = promisify(execFile);

export async function connectToCloud(
  configFile: string,
  armId?: string,
  signIn = false,
) {
  const config = cloudConfig.parse(
    JSON.parse(await readFile(configFile, "utf8")),
  );
  const executable = process.env["RUA_EXECUTABLE"] ?? "rua";
  const env = { ...process.env };
  delete env["HEBBIAN_RUA_BEARER_TOKEN"];
  if (signIn) {
    await new Promise<void>((resolve, reject) => {
      const cli = spawn(
        executable,
        [
          "auth",
          "login",
          "--api-url",
          config.apiUrl,
          "--auth-url",
          config.authUrl,
          "--client-id",
          config.clientId,
        ],
        { stdio: "inherit", env },
      );
      cli.once("error", reject);
      cli.once("exit", (status) =>
        status === 0
          ? resolve()
          : reject(new Error("RUA Cloud sign-in failed")),
      );
    });
  }
  async function invoke(args: string[]): Promise<unknown> {
    const { stdout } = await runRua(
      executable,
      [...args, "--api-url", config.apiUrl],
      {
        env,
        timeout: 20_000,
      },
    ).catch(() => {
      throw new Error(
        "Could not access RUA Cloud. Check your connection and run with --sign-in if you need to sign in.",
      );
    });
    return JSON.parse(stdout);
  }
  const arms = assignedArms.parse(await invoke(["arms", "list"]));
  if (arms.length === 0)
    throw new Error(
      "This account has no assigned arms. Ask your workspace administrator to assign one.",
    );
  let selectedArm = armId ?? (arms.length === 1 ? arms[0]?.id : undefined);
  if (selectedArm === undefined) {
    const options = arms.map(({ id, name }) => `${id} — ${name}`).join("\n");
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
  if (!arms.some(({ id }) => id === selectedArm))
    throw new Error("That arm is not assigned to the signed-in account.");
  // WHY: The CLI starts refreshing when 60 seconds remain. Reuse the valid
  // token during that refresh so a slow OAuth exchange cannot lapse a lease.
  const refreshWindowMilliseconds = 65_000;
  const checkIntervalMilliseconds = 5_000;
  let pendingToken: Promise<string> | undefined;
  let cachedToken: z.infer<typeof accessToken> | undefined;
  let nextCheck = 0;
  function bearerToken(): Promise<string> {
    const now = Date.now();
    const remaining = (cachedToken?.expires_at ?? 0) * 1000 - now;
    if (cachedToken && remaining > 0 && now < nextCheck)
      return Promise.resolve(cachedToken.access_token);
    if (!pendingToken) {
      pendingToken = invoke(["auth", "token"])
        .then((response) => {
          cachedToken = accessToken.parse(response);
          return cachedToken.access_token;
        })
        .finally(() => {
          nextCheck = Date.now() + checkIntervalMilliseconds;
          pendingToken = undefined;
        });
    }
    if (
      cachedToken &&
      remaining > 0 &&
      remaining <= refreshWindowMilliseconds
    ) {
      void pendingToken.catch(() => undefined);
      return Promise.resolve(cachedToken.access_token);
    }
    return pendingToken.catch((error: unknown) => {
      cachedToken = undefined;
      throw error;
    });
  }
  return { serverUrl: `${config.apiUrl}/v1/arms/${selectedArm}`, bearerToken };
}
