#!/usr/bin/env -S pnpm exec tsx --conditions=development

import { realpathSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { Command, CommanderError, Option } from "commander";
import {
  createRuaApi,
  DEFAULT_RUA_URL,
  parseRobotSelection,
} from "hebbian-rua";
import type { LoopConfig } from "./loop.js";
import { cameraNames } from "./observation.js";
import {
  DEFAULT_INFERENCE_MODE,
  DEFAULT_OPENAI_MODEL,
  DEFAULT_REASONING_EFFORT,
  INFERENCE_MODES,
  type InferenceMode,
  PROVIDERS,
  type Provider,
  REASONING_EFFORTS,
  type ReasoningEffort,
  unsupportedInferenceMode,
  unsupportedReasoningEffort,
} from "./providers/types.js";
import { apiKeyFromEnvironment, runAgent } from "./run.js";

function createCommand(): Command {
  return new Command("hebbian-agent")
    .description(
      "Connect to a server with a real arm whenever available. Reserve simulation for testing without hardware.",
    )
    .usage("[options] [--] [<arm>] <task>")
    .allowExcessArguments()
    .option("--arm <name>", "Arm name. Defaults to the server's sole arm.")
    .option(
      "--api-url <url>",
      `RUA API URL. Defaults to RUA_API_URL or ${DEFAULT_RUA_URL}.`,
    )
    .option(
      "--robot <robot>",
      "Robot ID, alias or location. Defaults to RUA_ROBOT, else the API's only robot.",
    )
    .option("--camera <names>", "Comma-separated cameras to show the model.")
    .option(
      "--optional-camera <names>",
      "Comma-separated cameras that may be unavailable.",
    )
    .addOption(
      new Option("--provider <name>", "Model provider.")
        .choices(PROVIDERS)
        .makeOptionMandatory(),
    )
    .option(
      "--model <id>",
      `Model ID. OpenAI defaults to ${DEFAULT_OPENAI_MODEL}.`,
    )
    .addOption(
      new Option(
        "--reasoning-effort <level>",
        "Persistent reasoning requires GPT-6.3 Astra. Most Gemini models refuse xhigh.",
      )
        .choices(REASONING_EFFORTS)
        .default(DEFAULT_REASONING_EFFORT),
    )
    .addOption(
      new Option(
        "--inference-mode <mode>",
        "Faster, pricier serving: fast on every provider (Gemini's Priority tier), ultrafast on OpenAI only.",
      )
        .choices(INFERENCE_MODES)
        .default(DEFAULT_INFERENCE_MODE),
    )
    .option(
      "--no-record",
      "Do not record the robot session that this run starts.",
    );
}

interface CommandOptions {
  arm?: string;
  apiUrl?: string;
  robot?: string;
  camera?: string;
  optionalCamera?: string;
  provider: Provider;
  model?: string;
  reasoningEffort: ReasoningEffort;
  inferenceMode: InferenceMode;
  record: boolean;
}

export interface CommandLine {
  config: LoopConfig;
  apiUrl: string;
  robot: string | undefined;
}

export function parseCommandLine(
  argv: string[],
  environment: NodeJS.ProcessEnv = process.env,
): CommandLine | "help" {
  const command = createCommand()
    .exitOverride()
    .configureOutput({ writeOut: () => {}, writeErr: () => {} });
  try {
    command.parse(argv, { from: "user" });
  } catch (error) {
    if (
      error instanceof CommanderError &&
      error.code === "commander.helpDisplayed"
    )
      return "help";
    throw error;
  }
  const values = command.opts<CommandOptions>();
  const [armOrTask, taskForNamedArm, ...extra] = command.args;
  if (armOrTask === undefined || extra.length > 0)
    throw new Error("Pass <task> or <arm> <task>");
  if (values.arm !== undefined && taskForNamedArm !== undefined)
    throw new Error("Choose the arm either with --arm or before the task");
  const arm =
    values.arm ?? (taskForNamedArm === undefined ? undefined : armOrTask);
  const task = taskForNamedArm ?? armOrTask;
  if (!task.trim()) throw new Error("Pass a nonempty task");
  const required = cameraNames(values.camera);
  const optional = cameraNames(values.optionalCamera);
  if (required.some((name) => optional.includes(name)))
    throw new Error("Camera names must be unique");
  const { provider } = values;
  const model =
    values.model?.trim() ??
    (provider === "openai" ? DEFAULT_OPENAI_MODEL : undefined);
  if (!model) throw new Error("Pass a nonempty model ID with --model");
  const { reasoningEffort, inferenceMode } = values;
  const settingsProblem =
    unsupportedReasoningEffort(provider, model, reasoningEffort) ??
    unsupportedInferenceMode(provider, model, inferenceMode);
  if (settingsProblem !== null) throw new Error(settingsProblem);
  return {
    apiUrl: values.apiUrl ?? environment["RUA_API_URL"] ?? DEFAULT_RUA_URL,
    robot: values.robot ?? environment["RUA_ROBOT"],
    config: {
      ...(arm === undefined ? {} : { arm }),
      task,
      cameras: required,
      optionalCameras: optional,
      provider,
      model,
      reasoningEffort,
      inferenceMode,
      record: values.record,
    },
  };
}

// CONSTRAINT: `pnpm --filter` runs the script in the package directory; INIT_CWD is where pnpm was invoked.
function loadDotEnvironment(): void {
  const invocationDirectory = process.env["INIT_CWD"] ?? process.cwd();
  try {
    // INVARIANT: Does not replace variables that are already exported.
    process.loadEnvFile(join(invocationDirectory, ".env"));
  } catch (error) {
    // WHY: The dotenv file is optional when credentials come from the environment.
    if (error instanceof Error && "code" in error && error.code === "ENOENT")
      return;
    throw error;
  }
}

async function main(): Promise<number> {
  loadDotEnvironment();
  const commandLine = parseCommandLine(process.argv.slice(2));
  if (commandLine === "help") {
    createCommand().outputHelp();
    return 0;
  }
  const { config, apiUrl, robot } = commandLine;
  const apiKey = apiKeyFromEnvironment(config.provider, process.env);
  const bearerToken = process.env["RUA_API_TOKEN"];
  const api = createRuaApi(
    apiUrl,
    bearerToken === undefined ? {} : { bearerToken },
  );
  const selected = await api.findRobot(parseRobotSelection(robot));
  const cancellation = new AbortController();
  for (const signal of ["SIGINT", "SIGTERM"] as const)
    process.once(signal, () => {
      cancellation.abort();
      // INVARIANT: A second signal ends the process without waiting.
      process.once(signal, () => process.exit(1));
    });
  const outcome = await runAgent(
    {
      ...config,
      serverUrl: api.robotUrl(selected.id),
      apiKey,
      ...(bearerToken === undefined ? {} : { bearerToken }),
    },
    {
      signal: cancellation.signal,
      onEvent: (event) => console.log(event.line),
    },
  );
  if (outcome.kind === "failed") {
    console.error(outcome.reason);
    return 1;
  }
  if (outcome.kind === "incomplete") {
    console.error(`Run incomplete: ${outcome.result}`);
    return 1;
  }
  console.log(outcome.result);
  return 0;
}

const invokedPath = process.argv[1];
if (
  invokedPath !== undefined &&
  fileURLToPath(import.meta.url) === realpathSync(invokedPath)
) {
  main().then(
    (code) => process.exit(code),
    (error: unknown) => {
      console.error(error instanceof Error ? error.message : error);
      process.exit(1);
    },
  );
}
