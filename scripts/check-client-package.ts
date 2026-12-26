import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  copyFileSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const repositoryDirectory = resolve(import.meta.dirname, "..");
const packageDirectory = join(repositoryDirectory, "typescript-client");
const consumerDirectory = mkdtempSync(join(tmpdir(), "rua-client-package-"));
const consumerTarball = join(consumerDirectory, "client.tgz");
const releaseTarball = process.argv[2];

try {
  if (releaseTarball) {
    copyFileSync(releaseTarball, consumerTarball);
  } else {
    execFileSync("pnpm", ["pack", "--out", consumerTarball], {
      cwd: packageDirectory,
      stdio: "inherit",
    });
  }
  writeFileSync(
    join(consumerDirectory, "package.json"),
    JSON.stringify({
      private: true,
      type: "module",
      dependencies: { "hebbian-rua": "file:./client.tgz" },
    }),
  );
  execFileSync("pnpm", ["install", "--prefer-offline", "--ignore-scripts"], {
    cwd: consumerDirectory,
    stdio: "inherit",
  });
  const installedPackageDirectory = join(
    consumerDirectory,
    "node_modules/hebbian-rua",
  );
  const installedPackage = JSON.parse(
    readFileSync(join(installedPackageDirectory, "package.json"), "utf8"),
  );
  assert.equal(installedPackage.exports["."].import, "./dist/index.js");
  assert.equal(installedPackage.exports["."].development, undefined);
  writeFileSync(
    join(consumerDirectory, "consumer.mjs"),
    `import assert from "node:assert/strict";
import { connectRobot, robotStateSchema } from "hebbian-rua";
assert.ok(import.meta.resolve("hebbian-rua").endsWith("/dist/index.js"));
assert.equal(typeof connectRobot, "function");
assert.ok(robotStateSchema);
const apiUrl = process.env.RUA_PACKAGE_CHECK_SERVER;
if (apiUrl) {
  const connection = await connectRobot(apiUrl);
  try {
    const state = await connection.state();
    assert.equal(state.control_groups.length, 1);
    assert.equal(state.control_groups[0].mode, "holding");
    const observation = await connection.captureObservation({
      required_cameras: ["sim_overview"],
      wait: { control_group: state.control_groups[0].control_group, timeout_milliseconds: 5000 },
    });
    assert.equal(observation.status, "observation_captured");
    assert.equal(observation.state.control_groups[0].mode, "holding");
    assert.deepEqual(observation.state.control_groups[0].interlocks, []);
    const jpeg = Buffer.from(observation.cameras.sim_overview.jpeg_base64, "base64");
    assert.equal(jpeg.readUInt16BE(0), 0xffd8);
    assert.equal(await connection.recordingEnabled(), false);
    assert.equal((await connection.recordingStatus()).state, "idle");
  } finally {
    connection.close();
  }
}
`,
  );
  execFileSync(process.execPath, ["consumer.mjs"], {
    cwd: consumerDirectory,
    stdio: "inherit",
    env: { ...process.env, NODE_OPTIONS: "" },
  });
  writeFileSync(
    join(consumerDirectory, "consumer.mts"),
    `import { connectRobot, type RobotState } from "hebbian-rua";
const connection = await connectRobot("http://127.0.0.1:8792", { robot: "bench" });
const state: Promise<RobotState> = connection.state();
void state;
`,
  );
  execFileSync(
    process.execPath,
    [
      join(repositoryDirectory, "node_modules/typescript/lib/tsc.js"),
      "--noEmit",
      "--strict",
      "--skipLibCheck",
      "--target",
      "ES2023",
      "--module",
      "NodeNext",
      "--moduleResolution",
      "NodeNext",
      "consumer.mts",
    ],
    { cwd: consumerDirectory, stdio: "inherit" },
  );
  console.log("Packed SDK imports and typechecks outside the workspace.");
} finally {
  rmSync(consumerDirectory, { recursive: true, force: true });
}
