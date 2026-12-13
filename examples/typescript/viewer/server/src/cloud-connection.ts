import { createInterface } from "node:readline/promises";
import { createRuaClient } from "hebbian-rua";
import { createBearerTokenProvider } from "./bearer-token-provider.js";

const RUA_CLOUD_API_URL = "https://api.hebbianrobotics.com";
const RUA_CLOUD_ISSUER = "https://mybtjxwounfbatvdperz.supabase.co/auth/v1";

export function defaultApiUrlForToken(token: string): string {
  if (/^rua_cloud_account_[0-9A-Fa-f]{64}$/.test(token))
    return RUA_CLOUD_API_URL;
  const segments = token.split(".");
  // CONSTRAINT: This claim only routes the credential. Rua Cloud verifies its signature.
  if (segments.length === 3 && segments[1]) {
    try {
      const claims: unknown = JSON.parse(
        Buffer.from(segments[1], "base64url").toString("utf8"),
      );
      if (object(claims)["iss"] === RUA_CLOUD_ISSUER) return RUA_CLOUD_API_URL;
    } catch {
      // WHY: Opaque or malformed tokens require an explicit destination.
    }
  }
  throw new Error(
    "Set --api-url or RUA_API_URL for this token. Only production Rua Cloud account tokens select Rua Cloud automatically.",
  );
}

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
  const credential =
    bearerToken ??
    createBearerTokenProvider(
      JSON.stringify([executable, "auth", "token", "--api-url", apiUrl]),
    );
  const directory = createRuaClient(apiUrl, { bearerToken: credential });
  const arms = await discoverArms(directory, apiUrl, bearerToken !== undefined);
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
  const matches = arms.filter(({ id }) => id === selectedArm);
  if (matches.length > 1)
    throw new Error(
      "That arm ID is ambiguous. Choose a unique assigned arm ID.",
    );
  const [arm] = matches;
  if (!arm)
    throw new Error("That arm is not assigned to the signed-in account.");

  return {
    serverUrl: `${apiUrl}/v1/controllers/${arm.controllerId}`,
    bearerToken: credential,
  };
}

async function discoverArms(
  directory: ReturnType<typeof createRuaClient>,
  apiUrl: string,
  staticToken: boolean,
) {
  try {
    // WHY: Arm IDs are stable across moves. Controller arm_ids are local roles
    // and a partial assignment can grant feedback without controller access.
    const [arms, controllers] = await Promise.all([
      directory.listArms(),
      directory.listControllers(),
    ]);
    const available = new Set(controllers.map(({ id }) => id));
    return arms
      .filter(({ controller_id }) => available.has(controller_id))
      .map(({ id, controller_id }) => {
        if (
          ![id, controller_id].every((value) => /^[A-Za-z0-9_-]+$/.test(value))
        )
          throw new Error("Invalid arm or controller identifier.");
        return { id, controllerId: controller_id };
      });
  } catch (cause) {
    const next = staticToken
      ? "Check that your API token has access to this instance."
      : "Install the RUA CLI and sign in with 'rua auth login' for this instance.";
    throw new Error(`Could not list assigned arms at ${apiUrl}. ${next}`, {
      cause,
    });
  } finally {
    directory.close();
  }
}
