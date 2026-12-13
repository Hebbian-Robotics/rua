import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { z } from "zod";

const command = z.tuple([z.string().min(1)]).rest(z.string());
const bearerTokenValue = z.string().regex(/^[A-Za-z0-9._~+/-]+=*$/);
const accessToken = z.object({
  access_token: bearerTokenValue,
  expires_at: z.int().positive(),
});
const run = promisify(execFile);

export function staticBearerTokenProvider(
  token: string,
): () => Promise<string> {
  const parsed = bearerTokenValue.safeParse(token);
  if (!parsed.success)
    throw new Error("RUA_API_TOKEN must contain a valid bearer token.");
  return () => Promise.resolve(parsed.data);
}

export function createBearerTokenProvider(
  commandJson: string,
): () => Promise<string> {
  const [executable, ...args] = command.parse(JSON.parse(commandJson));
  async function readCredential(): Promise<unknown> {
    try {
      const { stdout } = await run(executable, args, {
        timeout: 20_000,
        maxBuffer: 16_384,
      });
      return JSON.parse(stdout);
    } catch {
      throw new Error("The viewer credential command did not return a token.");
    }
  }
  // WHY: Reuse a still-valid token during early refresh so a slow credential
  // provider can continue sending requests.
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
      pendingToken = readCredential()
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
  return bearerToken;
}
