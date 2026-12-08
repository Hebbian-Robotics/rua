import { z } from "zod";
import { historyQuerySchema } from "./generated/api-schemas.js";
import type { RobotToolCall, RobotToolResult } from "./robot-tool-types.js";
import type { RuaClient } from "./rua-client.js";

const historyArguments = z.strictObject({
  search: historyQuerySchema.nullish(),
  run_id: z.string().min(1).nullish(),
});

function normalizeNullableTypes(schema: unknown): void {
  if (typeof schema !== "object" || schema === null) return;
  if (
    "type" in schema &&
    Array.isArray(schema.type) &&
    schema.type.includes("null")
  ) {
    Object.assign(schema, { anyOf: schema.type.map((type) => ({ type })) });
    delete schema.type;
  }
  for (const child of Object.values(schema)) normalizeNullableTypes(child);
}

/** Experimental read-only model tool for custom loops. No robot lease required. */
export function createHistoryTool(server: RuaClient) {
  const { $schema: _dialect, ...parameters } = z.toJSONSchema(
    historyArguments,
    {
      io: "input",
    },
  );
  normalizeNullableTypes(parameters);
  const spec = {
    name: "query_history",
    description:
      "Search previous tasks and robot jobs, or inspect one saved job trace. " +
      "Pass exactly one of search or run_id. To find earlier runs for the same " +
      "prompt, search for distinctive words from it, compare the returned task " +
      "descriptions, then search by task_id to find linked jobs. Pass a job's " +
      "run_id to see the submission, execution steps, and recorded outcome.",
    parameters,
  };

  return {
    spec,
    async execute(call: RobotToolCall): Promise<RobotToolResult> {
      const flags = { call, halt: false, interrupted: false };
      try {
        if (call.name !== spec.name) {
          throw new Error(`Unknown history tool: ${call.name}`);
        }
        const { search, run_id: runId } = historyArguments.parse(
          call.arguments,
        );
        let data: Awaited<
          ReturnType<RuaClient["searchHistory" | "inspectExecutionTrace"]>
        >;
        if (search != null && runId == null) {
          data = await server.searchHistory(search);
        } else if (runId != null && search == null) {
          data = await server.inspectExecutionTrace(runId);
        } else {
          throw new Error("Pass exactly one of search or run_id.");
        }
        return {
          ...flags,
          data,
          modelData: data,
          text: JSON.stringify(data),
          isError: false,
        };
      } catch (error) {
        const detail = error instanceof Error ? error.message : String(error);
        return {
          ...flags,
          data: detail,
          modelData: detail,
          text: detail,
          isError: true,
        };
      }
    },
  };
}
