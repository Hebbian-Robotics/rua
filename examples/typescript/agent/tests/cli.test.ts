import { expect, test } from "vitest";
import { type CommandLine, parseCommandLine } from "../src/cli.js";

function parseRun(
  argv: string[],
  environment: NodeJS.ProcessEnv = {},
): CommandLine {
  const parsed = parseCommandLine(argv, environment);
  if (parsed === "help") throw new Error("expected a command line");
  return parsed;
}

test("parses the server, camera and model flags with a hyphenated task after --", () => {
  const { config, server } = parseRun(
    [
      "--server",
      "http://server:8792",
      "--camera",
      "chest,wrist_l",
      "--optional-camera",
      "phone_a",
      "--provider",
      "openai",
      "--model",
      "gpt-x",
      "--reasoning-effort",
      "low",
      "--inference-mode",
      "fast",
      "--",
      "follower",
      "--pick up the cube",
    ],
    {},
  );
  expect(server).toBe("http://server:8792");
  expect(config).toMatchObject({
    arm: "follower",
    task: "--pick up the cube",
    cameras: ["chest", "wrist_l"],
    optionalCameras: ["phone_a"],
    provider: "openai",
    model: "gpt-x",
    reasoningEffort: "low",
    inferenceMode: "fast",
  });
});

test("the CLI defaults to standard inference", () => {
  expect(
    parseRun(["--provider", "openai", "--model", "gpt-example", "a", "t"])
      .config.inferenceMode,
  ).toBe("standard");
});

test("xhigh reasoning effort is opt-in and refused where the model lacks it", () => {
  expect(
    parseRun(["--provider", "openai", "--model", "gpt-example", "a", "t"])
      .config,
  ).toMatchObject({
    reasoningEffort: "high",
  });
  for (const [provider, model] of [
    ["openai", "gpt-6-astra"],
    ["anthropic", "claude-fable-5-2"],
  ] as const)
    expect(
      parseRun([
        "--provider",
        provider,
        "--model",
        model,
        "--reasoning-effort",
        "xhigh",
        "a",
        "t",
      ]).config.reasoningEffort,
    ).toBe("xhigh");
  expect(
    parseRun([
      "--provider",
      "gemini",
      "--model",
      "gemini-4-neon",
      "--reasoning-effort",
      "xhigh",
      "a",
      "t",
    ]).config.reasoningEffort,
  ).toBe("xhigh");
  expect(() =>
    parseCommandLine(
      [
        "--provider",
        "gemini",
        "--model",
        "gemini-4-carbon",
        "--reasoning-effort",
        "xhigh",
        "a",
        "t",
      ],
      {},
    ),
  ).toThrow("xhigh is not supported by gemini-4-carbon");
});

test("OpenAI defaults to Astra, and other providers require a model", () => {
  const environment = {
    OPENAI_API_KEY: "test-key",
    OPENAI_MODEL: "gpt-example",
  };
  expect(() =>
    parseRun(["--model", "gpt-example", "Wave"], environment),
  ).toThrow("--provider");
  expect(
    parseRun(["--provider", "openai", "Wave"], environment).config,
  ).toMatchObject({ model: "gpt-6.3-astra", reasoningEffort: "persistent" });
  expect(
    parseRun(
      ["--provider", "openai", "--reasoning-effort", "high", "Wave"],
      environment,
    ).config.reasoningEffort,
  ).toBe("high");
  expect(() => parseRun(["--provider", "gemini", "Wave"], environment)).toThrow(
    "--model",
  );
  expect(() =>
    parseRun(["--provider", "openai", "--model", " ", "Wave"], environment),
  ).toThrow("nonempty model ID");
});

test("bad input is refused with a message", () => {
  for (const task of ["", "   "]) {
    expect(() =>
      parseCommandLine(
        ["--provider", "openai", "--model", "gpt-example", task],
        {},
      ),
    ).toThrow("Pass a nonempty task");
  }
  expect(() =>
    parseCommandLine(
      [
        "--provider",
        "openai",
        "--model",
        "gpt-example",
        "--take-over",
        "follower",
        "Wave",
      ],
      {},
    ),
  ).toThrow(/unknown option.*--take-over/i);
  expect(() =>
    parseCommandLine(["--provider", "openai", "--model", "gpt-example"], {}),
  ).toThrow("Pass <task> or <arm> <task>");
  expect(() =>
    parseCommandLine(
      [
        "--provider",
        "openai",
        "--model",
        "gpt-example",
        "--arm",
        "left",
        "right",
        "Wave",
      ],
      {},
    ),
  ).toThrow("Choose the arm either with --arm or before the task");
  expect(() =>
    parseCommandLine(["--provider", "mistral", "a", "t"], {}),
  ).toThrow(/--provider.*mistral/);
  expect(() =>
    parseCommandLine(
      ["--provider", "openai", "--reasoning-effort", "max", "a", "t"],
      {},
    ),
  ).toThrow("--reasoning-effort");
  expect(() =>
    parseCommandLine(
      [
        "--provider",
        "openai",
        "--model",
        "gpt-example",
        "--camera",
        "a,a",
        "x",
        "t",
      ],
      {},
    ),
  ).toThrow("repeat");
});

test("-h and --help ask for the usage instead of requiring arguments", () => {
  expect(parseCommandLine(["--help"], {})).toBe("help");
  expect(parseCommandLine(["-h"], {})).toBe("help");
});

test("persistent reasoning is available for GPT-6.3 Astra", () => {
  const args = ["--provider", "openai", "--reasoning-effort", "persistent"];
  expect(parseRun([...args, "Wave"]).config.reasoningEffort).toBe("persistent");
  expect(() => parseRun([...args, "--model", "gpt-6.2-astra", "Wave"])).toThrow(
    "Persistent reasoning requires",
  );
});
