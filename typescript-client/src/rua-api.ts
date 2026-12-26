import type { RobotSchemaType } from "./generated/api-schemas.js";
import { createAccountEffectApi } from "./generated/http-routes.js";
import {
  createRuaClient,
  type RuaClient,
  type RuaClientOptions,
} from "./rua-client.js";
import { RuaHttpError } from "./server-errors.js";
import { type BearerToken, createServerTransport } from "./server-request.js";

/** Which robot a client operates. */
export type RobotSelection =
  /** The API's only robot. */
  | { kind: "only" }
  | { kind: "id"; id: string }
  /** Your personal alias for a robot, or its location name. */
  | { kind: "alias"; alias: string };

const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** Read a robot ID, alias or location; nothing means the API's only robot. */
export function parseRobotSelection(selection?: string): RobotSelection {
  const trimmed = selection?.trim();
  if (!trimmed) return { kind: "only" };
  return UUID_PATTERN.test(trimmed)
    ? { kind: "id", id: trimmed.toLowerCase() }
    : { kind: "alias", alias: trimmed };
}

/** No robot, or more than one, matches a selection. */
export class RobotSelectionError extends Error {
  override name = "RobotSelectionError";
}

function describeSelection(selection: RobotSelection): string {
  switch (selection.kind) {
    case "only":
      return "the only robot";
    case "id":
      return `robot ${selection.id}`;
    case "alias":
      return `robot "${selection.alias}"`;
  }
}

function matchesSelection(
  robot: RobotSchemaType,
  selection: RobotSelection,
): boolean {
  switch (selection.kind) {
    case "only":
      return true;
    case "id":
      return robot.id === selection.id;
    case "alias":
      return (
        robot.alias === selection.alias ||
        robot.location_name === selection.alias
      );
  }
}

/** Pick the selected robot from the robots the caller can use. */
export function selectRobot(
  robots: readonly RobotSchemaType[],
  selection: RobotSelection,
): RobotSchemaType {
  const matching = robots.filter((robot) => matchesSelection(robot, selection));
  const [robot] = matching;
  if (robot && matching.length === 1) return robot;
  const choices = robots
    .map((entry) => (entry.alias ? `${entry.alias} (${entry.id})` : entry.id))
    .join(", ");
  if (robots.length === 0)
    throw new RobotSelectionError("No robot is available to this account");
  throw new RobotSelectionError(
    matching.length === 0
      ? `No ${describeSelection(selection)}. Robots: ${choices}`
      : `Several robots match ${describeSelection(selection)}. Choose one by ID: ${choices}`,
  );
}

export interface RuaApiOptions {
  bearerToken?: BearerToken;
  telemetry?: boolean;
}

/** The account and robot directory of one RUA API. */
export function createRuaApi(apiUrl: string, options: RuaApiOptions = {}) {
  const api = createAccountEffectApi(apiUrl);
  const { run } = createServerTransport(
    apiUrl,
    options.bearerToken,
    options.telemetry,
  );
  const robotUrl = (robotId: string) =>
    `${apiUrl.replace(/\/+$/, "")}/v1/robots/${encodeURIComponent(robotId)}`;

  async function findRobot(
    selection: RobotSelection,
  ): Promise<RobotSchemaType> {
    if (selection.kind !== "id")
      return selectRobot(await run(api.listRobots()), selection);
    try {
      return await run(api.getRobot(selection.id));
    } catch (error) {
      if (error instanceof RuaHttpError && error.status === 404)
        throw new RobotSelectionError(`No ${describeSelection(selection)}`);
      throw error;
    }
  }

  return {
    url: apiUrl,
    robotUrl,
    listRobots: () => run(api.listRobots()),
    getRobot: (robotId: string) => run(api.getRobot(robotId)),
    setRobotAlias: (robotId: string, alias: string) =>
      run(api.setRobotAlias(robotId, { alias })),
    listWorkspaces: () => run(api.listWorkspaces()),
    listWorkspaceAssignments: () => run(api.listWorkspaceAssignments()),
    listWorkspaceControlGroups: (workspaceId: string) =>
      run(api.listWorkspaceControlGroups(workspaceId)),
    getServerVersion: () => run(api.getServerVersion()),
    // WHY: Operator routes need the server's management token, or an operator
    // sign-in that hosted RUA exchanges for it.
    listControllers: () => run(api.listControllers()),
    getController: (controllerId: string) =>
      run(api.getController(controllerId)),
    listRegisteredCameras: () => run(api.listRegisteredCameras()),
    getRegisteredCamera: (cameraId: string) =>
      run(api.getRegisteredCamera(cameraId)),
    getRegisteredCameraRevision: (cameraId: string, revision: number) =>
      run(api.getRegisteredCameraRevision(cameraId, String(revision))),
    createRegisteredCamera: (
      record: Parameters<typeof api.createRegisteredCamera>[0],
    ) => run(api.createRegisteredCamera(record)),
    listRelatedRobots: (robotId: string, options: { raw?: boolean } = {}) =>
      run(api.listRelatedRobots(robotId, options.raw ? "true" : undefined)),
    listRobotCorrections: () => run(api.listRobotCorrections()),
    recordRobotCorrection: (
      request: Parameters<typeof api.recordRobotCorrection>[0],
    ) => run(api.recordRobotCorrection(request)),
    findRobot,
    /** Open a client for one robot, sharing this API's credentials. */
    openRobot: (
      robotId: string,
      clientOptions: Omit<RuaClientOptions, "bearerToken"> = {},
    ): RuaClient =>
      createRuaClient(robotUrl(robotId), {
        telemetry: options.telemetry,
        ...clientOptions,
        ...(options.bearerToken === undefined
          ? {}
          : { bearerToken: options.bearerToken }),
      }),
  };
}

export type RuaApi = ReturnType<typeof createRuaApi>;

/** Resolve a robot by ID, alias or location, or the API's only robot, and open it. */
export async function connectRobot(
  apiUrl: string,
  options: RuaClientOptions & { robot?: string } = {},
): Promise<RuaClient> {
  const { robot, ...clientOptions } = options;
  const api = createRuaApi(apiUrl, clientOptions);
  const selected = await api.findRobot(parseRobotSelection(robot));
  return api.openRobot(selected.id, clientOptions);
}
