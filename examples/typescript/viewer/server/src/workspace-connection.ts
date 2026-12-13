import { createInterface } from "node:readline/promises";
import {
  createRuaClient,
  RuaHttpError,
  type WorkspaceRobotSchemaType,
} from "hebbian-rua";
import { createBearerTokenProvider } from "./bearer-token-provider.js";

interface Selection {
  arm?: string | undefined;
  workspace?: string | undefined;
  robot?: string | undefined;
}

export async function workspaceViewerConnection(
  apiUrlInput: string,
  selection: Selection,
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
  if (selection.arm && selection.robot)
    throw new Error("Select either --robot or --arm.");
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
  let robots: WorkspaceRobotSchemaType[];
  try {
    robots = await discoverRobots(apiUrl, credential, selection.workspace);
  } catch (cause) {
    if (!credential && cause instanceof RuaHttpError && cause.status === 401) {
      credential = login();
      robots = await discoverRobots(apiUrl, credential, selection.workspace);
    } else throw cause;
  }
  if (!robots.length)
    throw new Error(
      "No assigned robots. Ask the workspace administrator to check your membership and arm assignments.",
    );
  const selected = await chooseRobot(robots, selection);
  if (!/^[A-Za-z0-9_-]+$/.test(selected.controller_id))
    throw new Error("Invalid controller identifier.");
  return {
    serverUrl: selected.shared_runtime
      ? apiUrl
      : `${apiUrl}/v1/controllers/${selected.controller_id}`,
    bearerToken: credential,
  };
}

async function discoverRobots(
  apiUrl: string,
  credential: (() => Promise<string>) | undefined,
  selection: string | undefined,
) {
  const directory = createRuaClient(
    apiUrl,
    credential ? { bearerToken: credential } : {},
  );
  try {
    const { workspaces } = await directory
      .listWorkspaces()
      .catch((cause: unknown) => {
        if (
          !credential &&
          cause instanceof RuaHttpError &&
          cause.status === 401
        )
          throw cause;
        throw new Error(
          `Could not list robots at ${apiUrl}. Check your API token or run rua auth login for this instance.`,
          { cause },
        );
      });
    const selected = workspaces.filter(
      ({ workspace }) =>
        selection === undefined ||
        workspace.id === selection ||
        workspace.name.toLowerCase() === selection.toLowerCase(),
    );
    if (selection !== undefined && selected.length !== 1)
      throw new Error(
        "Choose a unique --workspace name or ID from rua workspaces list.",
      );
    const catalogues = await Promise.all(
      selected.map(({ workspace }) =>
        directory.listWorkspaceRobots(workspace.id),
      ),
    );
    return catalogues.flat();
  } finally {
    directory.close();
  }
}

async function chooseRobot(
  robots: WorkspaceRobotSchemaType[],
  selection: Selection,
) {
  if (selection.arm !== undefined) {
    const matches = robots.filter((robot) =>
      robot.arms.some((arm) => arm.id === selection.arm),
    );
    if (matches.length !== 1 || !matches[0])
      throw new Error("Choose a unique assigned arm ID from rua arms list.");
    return matches[0];
  }
  let requested = selection.robot;
  if (requested === undefined && robots.length === 1 && robots[0])
    return robots[0];
  if (requested === undefined) {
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
  const matches = robots.filter((robot) =>
    [robot.id, robot.alias, robot.location_name].includes(requested),
  );
  if (matches.length !== 1 || !matches[0])
    throw new Error(
      "Choose a unique robot ID, location or alias. Use --workspace to narrow the choices.",
    );
  return matches[0];
}
