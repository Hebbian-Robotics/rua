import { randomUUID } from "node:crypto";
import { resolve } from "node:path";
import { parseArgs } from "node:util";
import { serve } from "@hono/node-server";
import { serveStatic } from "@hono/node-server/serve-static";
import { clientVersion } from "hebbian-rua";
import { type Context, Hono } from "hono";
import { proxy } from "hono/proxy";
import { loadOptionalDotEnvFilePreservingEnvironmentBestEffort } from "../../../agent/src/dotenv.js";
import { API_KEY_VARIABLES } from "../../../agent/src/providers/types.js";
import { configuredProviders } from "../../../agent/src/run.js";
import {
  createBearerTokenProvider,
  staticBearerTokenProvider,
} from "./bearer-token-provider.js";
import { defaultApiUrlForToken } from "./cloud-connection.js";
import { manualSessions } from "./manual-sessions.js";
import { allowedViewerOrigins } from "./origins.js";
import { RunManager } from "./run-manager.js";
import { createApp } from "./server.js";
import { workspaceViewerConnection } from "./workspace-connection.js";

loadOptionalDotEnvFilePreservingEnvironmentBestEffort();

const { values } = parseArgs({
  options: {
    help: { type: "boolean", short: "h" },
    "api-url": { type: "string" },
    "control-group": { type: "string" },
    robot: { type: "string" },
    workspace: { type: "string" },
  },
});
if (values.help) {
  console.log(`Usage: pnpm start:viewer [--api-url ORIGIN] [--workspace NAME_OR_ID] [--robot ROBOT | --control-group ID]

--api-url (or RUA_API_URL) defaults to the local server at http://127.0.0.1:8792, which needs no sign-in.
Select a robot by alias, location or UUID (or RUA_ROBOT), or by one of its control group IDs. With one robot, it is used.
A rua_cloud_account_ token in RUA_API_TOKEN selects Hebbian RUA Cloud. For JWTs and other tokens, set --api-url or RUA_API_URL.

Add a model key in viewer Settings or set one of ${Object.values(API_KEY_VARIABLES).join(", ")} for agent runs.
Connect to a server with a real robot whenever available. Reserve simulation for testing without hardware.
Configure LiveKit on the server for live camera previews.`);
  process.exit(0);
}
const environment = process.env;
const staticToken = environment["RUA_API_TOKEN"];
const apiToken =
  staticToken === undefined
    ? undefined
    : staticBearerTokenProvider(staticToken);
const credentialCommand = environment["HEBBIAN_RUA_BEARER_COMMAND"];
const apiUrl =
  values["api-url"] ??
  environment["RUA_API_URL"] ??
  (staticToken === undefined
    ? "http://127.0.0.1:8792"
    : defaultApiUrlForToken(staticToken));
const workspaceConnection = await workspaceViewerConnection(
  apiUrl,
  {
    controlGroup: values["control-group"],
    workspace: values.workspace,
    robot: values.robot ?? environment["RUA_ROBOT"],
  },
  environment,
  apiToken ??
    (credentialCommand === undefined
      ? undefined
      : createBearerTokenProvider(credentialCommand)),
);

const port = Number(environment["AGENT_PORT"] ?? 8793);
const host = environment["AGENT_HOST"] ?? "127.0.0.1";
const serverUrl = workspaceConnection.serverUrl;
const bearerToken = workspaceConnection.bearerToken;
if (bearerToken) {
  if (host !== "127.0.0.1")
    throw new Error("The authenticated viewer must listen on 127.0.0.1");
  const upstream = new URL(serverUrl);
  if (
    upstream.protocol !== "https:" &&
    !(
      upstream.protocol === "http:" &&
      ["127.0.0.1", "[::1]", "localhost"].includes(upstream.hostname)
    )
  )
    throw new Error(
      "Viewer authentication requires HTTPS or a loopback HTTP server.",
    );
}
const auth = bearerToken ? { bearerToken } : {};
const allowedOrigins = allowedViewerOrigins(
  `http://${host}:${port}`,
  environment["AGENT_ALLOWED_ORIGINS"],
);

const manager = new RunManager({
  serverUrl,
  ...auth,
  environment,
  now: Date.now,
  newId: randomUUID,
});

const app = createApp({
  manager,
  allowedOrigins,
  configuredProviders: configuredProviders(environment),
});
app.route("/api/manual", manualSessions(serverUrl, bearerToken));
app.get("/", (context) => context.redirect("/viewer/"));
app.get("/viewer", (context) => context.redirect("/viewer/"));
app.get("/api/controller", forwardServerApi);
app.post("/api/controller/reconnect", forwardServerApi);
app.get("/api/media/status", forwardServerApi);
app.get("/api/media/local-cameras", forwardServerApi);
app.get("/api/cameras/:name", forwardServerApi);
app.get("/api/media/access-token", forwardServerApi);
app.get("/api/media/shared-cameras", forwardServerApi);
app.post("/api/media/camera-invites", forwardServerApi);
app.get("/api/session", forwardServerApi);
app.post("/api/session/search", forwardServerApi);
app.get("/api/capabilities", forwardServerApi);
app.get("/api/recording/status", forwardServerApi);
app.get("/api/recordings", forwardServerApi);
app.post("/api/history/search", forwardServerApi);
app.get("/api/history/changes", forwardServerApi);
app.get("/api/history/tasks/:id/events/:after", forwardServerApi);
app.get("/api/job-runs/:id/trace", forwardServerApi);
app.on(["GET", "HEAD", "DELETE"], "/api/recordings/*", forwardServerApi);
app.use(
  "/viewer/*",
  serveStatic({
    root: resolve(import.meta.dirname, "../../../../../dist/viewer"),
    rewriteRequestPath: (path) => path.slice("/viewer".length),
  }),
);
app.get("/model/*", (context) =>
  forwardServerRequest(context, new URL(context.req.url).pathname),
);

function forwardServerApi(context: Context): Promise<Response> {
  const path = new URL(context.req.url).pathname.slice("/api".length);
  return forwardServerRequest(context, path);
}

async function forwardServerRequest(
  context: Context,
  path: string,
): Promise<Response> {
  const incoming = new URL(context.req.url);
  const target = new URL(serverUrl);
  target.pathname = `${target.pathname.replace(/\/+$/, "")}${path}`;
  target.search = incoming.search;
  const headers = new Headers({ "X-Rua-Client-Version": clientVersion });
  for (const name of [
    "accept",
    "content-type",
    "range",
    "if-range",
    "if-none-match",
    "if-modified-since",
  ]) {
    const value = context.req.header(name);
    if (value !== undefined) headers.set(name, value);
  }
  if (bearerToken)
    headers.set("Authorization", `Bearer ${await bearerToken()}`);
  return proxy(target, {
    raw: context.req.raw,
    headers,
    redirect: bearerToken ? "error" : "manual",
  });
}

let viewerAuthority = "";
const localApp = new Hono();
if (bearerToken) {
  localApp.use("*", async (context, next) => {
    const authority = context.req.header("host");
    const origin = context.req.header("origin");
    if (
      authority !== viewerAuthority ||
      (origin !== undefined && origin !== `http://${authority}`) ||
      context.req.header("sec-fetch-site") === "cross-site"
    ) {
      return context.json(
        { detail: "Open the viewer on its local address." },
        403,
      );
    }
    await next();
    context.header("Cache-Control", "no-store");
    return context.res;
  });
}
localApp.route("/", app);
const server = serve(
  { fetch: localApp.fetch, hostname: host, port },
  (address) => {
    viewerAuthority = bearerToken
      ? new URL(`http://${host}:${address.port}`).host
      : `${host}:${address.port}`;
    console.log(`Viewer on http://${viewerAuthority}, server ${serverUrl}`);
  },
);

let shuttingDown = false;
for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => {
    if (shuttingDown) return;
    shuttingDown = true;
    server.close();
    void manager.shutdown().finally(() => process.exit(0));
  });
}
