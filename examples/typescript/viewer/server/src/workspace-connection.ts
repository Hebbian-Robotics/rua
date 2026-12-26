import { createInterface } from "node:readline/promises";
import {
  createRuaApi,
  parseRobotSelection,
  type RobotSchemaType,
  RuaHttpError,
  selectRobot,
} from "hebbian-rua";
import { createBearerTokenProvider } from "./bearer-token-provider.js";

interface Selection {
  control_group?: string | undefined;
  workspace?: string | undefined;
  robot?: string | undefined;
}

function isLoopback(url: URL): boolean {
  return (
    url.protocol === "http:" &&
    ["127.0.0.1", "[::1]", "localhost"].includes(url.hostname)
  );
}

export async function workspaceViewerConnection(
  apiUrlInput: string,
  selection: Selection,
  environment: NodeJS.ProcessEnv,
  bearerToken?: () => Promise<string>,
) {
  const origin = URL.parse(apiUrlInput);
  const loopback = origin !== null && isLoopback(origin);
  if (
    !origin ||
    (origin.protocol !== "https:" && !loopback) ||
    origin.href !== `${origin.origin}/`
  )
    throw new Error("The RUA API must be an HTTPS or loopback origin.");
  const apiUrl = origin.origin;
  if (selection.control_group && selection.robot)
    throw new Error("Select either --robot or --control-group.");
  let credential = bearerToken;
  const login = () =>
    createBearerTokenProvider(
      JSON.stringify([
        environment["RUA_EXECUTABLE"] ?? "rua",
        "auth",
        "token",
        "--api-url",
        apiUrl,
      ]),
    );
  if (!loopback && !credential) credential = login();
  let robots: RobotSchemaType[];
  try {
    robots = await discoverWhenLocalApiReachable(
      apiUrl,
      loopback,
      credential,
      selection.workspace,
    );
  } catch (cause) {
    if (!credential && cause instanceof RuaHttpError && cause.status === 401) {
      credential = login();
      robots = await discoverRobots(apiUrl, credential, selection.workspace);
    } else throw cause;
  }
  if (!robots.length)
    throw new Error(
      "No robots are available. Ask the workspace administrator to check your membership and control group assignments.",
    );
  const selected = await chooseRobot(robots, selection);
  const api = createRuaApi(apiUrl);
  return {
    serverUrl: api.robotUrl(selected.id),
    bearerToken: credential,
  };
}

async function discoverWhenLocalApiReachable(
  apiUrl: string,
  loopback: boolean,
  credential: (() => Promise<string>) | undefined,
  workspace: string | undefined,
): Promise<RobotSchemaType[]> {
  let announced = false;
  for (;;) {
    try {
      return await discoverRobots(apiUrl, credential, workspace);
    } catch (cause) {
      if (!loopback || !(cause instanceof ApiUnreachableError)) throw cause;
      if (!announced) console.log(`Waiting for the RUA API at ${apiUrl}`);
      announced = true;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  }
}

class ApiUnreachableError extends Error {}

async function discoverRobots(
  apiUrl: string,
  credential: (() => Promise<string>) | undefined,
  workspace: string | undefined,
): Promise<RobotSchemaType[]> {
  const api = createRuaApi(
    apiUrl,
    credential ? { bearerToken: credential } : {},
  );
  const listed = await Promise.all([
    api.listRobots(),
    workspace === undefined ? undefined : api.listWorkspaces(),
  ]).catch((cause: unknown) => {
    if (!credential && cause instanceof RuaHttpError && cause.status === 401)
      throw cause;
    const message = `Could not list robots at ${apiUrl}. Check your API token or run rua auth login for this instance.`;
    // CONSTRAINT: fetch reports a refused or unresolvable connection as a TypeError.
    // Credential, response and schema failures must stop startup instead.
    if (cause instanceof TypeError)
      throw new ApiUnreachableError(message, { cause });
    throw new Error(message, { cause });
  });
  const [robots, memberships] = listed;
  if (workspace === undefined || memberships === undefined) return robots;
  const matching = memberships.workspaces.filter(
    ({ workspace: candidate }) =>
      candidate.id === workspace ||
      candidate.name.toLowerCase() === workspace.toLowerCase(),
  );
  const [chosen] = matching;
  if (!chosen || matching.length !== 1)
    throw new Error(
      "Choose a unique --workspace name or ID from rua workspaces list.",
    );
  return robots.filter((robot) => robot.workspace_id === chosen.workspace.id);
}

async function chooseRobot(robots: RobotSchemaType[], selection: Selection) {
  if (selection.control_group !== undefined) {
    const matches = robots.filter((robot) =>
      robot.control_groups.some(
        (control_group) => control_group.id === selection.control_group,
      ),
    );
    if (matches.length !== 1 || !matches[0])
      throw new Error(
        "Choose a unique assigned control group ID from rua control-groups list.",
      );
    return matches[0];
  }
  let requested = selection.robot;
  if (requested === undefined && robots.length > 1) {
    const choices = robots
      .map((robot) =>
        [robot.id, robot.alias, robot.location_name, robot.readiness]
          .filter(Boolean)
          .join("  "),
      )
      .join("\n");
    if (!process.stdin.isTTY)
      throw new Error(`Use --robot to choose a robot:\n${choices}`);
    const terminal = createInterface({
      input: process.stdin,
      output: process.stdout,
    });
    try {
      requested = (
        await terminal.question(
          `Choose a robot:\n${choices}\nRobot ID, location or alias: `,
        )
      ).trim();
    } finally {
      terminal.close();
    }
  }
  return selectRobot(robots, parseRobotSelection(requested));
}
