import assert from "node:assert/strict";
import {
  commandResult,
  compilationOutcomeSchema,
  createRuaClient,
} from "hebbian-rua";

const [serverUrl, control_group, operation] = process.argv.slice(2);
assert.ok(serverUrl && control_group);
assert.ok(
  operation === "command" ||
    operation === "run_job" ||
    operation === "compiled_sequence",
);

let selectedServer = serverUrl;
const connection = createRuaClient(() => selectedServer);
try {
  await connection.waitUntilConnected();
  await connection.connectToRobot({ record: false });
  if (operation !== "command") {
    const gripper = { kind: "gripper" as const, gripper_opening: 1 };
    const source = {
      steps: [{ control_groups: { [control_group]: gripper } }],
    };
    const currentControlGroup = (await connection.state()).control_groups.find(
      (item) => item.control_group === control_group,
    );
    assert.ok(currentControlGroup);
    const revisions = { [control_group]: currentControlGroup.revision };
    let compilationId: string | undefined;
    const submissionPath = "/job-runs";
    if (operation === "compiled_sequence") {
      const response = await fetch(`${serverUrl}/jobs/compile`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(source),
      });
      assert.ok(response.ok);
      const compilation = compilationOutcomeSchema.parse(await response.json());
      assert.ok("artifact" in compilation);
      compilationId = compilation.artifact.compilation_id;
    }
    const fetchFromNetwork = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
      try {
        return await fetchFromNetwork(input, init);
      } catch (error) {
        if (new URL(String(input)).pathname.endsWith(submissionPath)) {
          selectedServer = "http://127.0.0.1:1";
          gripper.gripper_opening = 0;
          revisions[control_group] = currentControlGroup.revision + 1;
        }
        throw error;
      }
    };
    const sequence = await (async () => {
      try {
        const execution = compilationId
          ? await connection.startCompiledJobExecution(
              compilationId,
              "Run the recovery check",
              revisions,
            )
          : await connection.startJobExecution(
              source,
              "Run the recovery check",
            );
        return await execution.wait();
      } finally {
        globalThis.fetch = fetchFromNetwork;
        selectedServer = serverUrl;
      }
    })();
    assert.equal(sequence.phase.state, "completed");
    assert.equal(sequence.steps.length, 1);
    await connection.waitForState((state) =>
      state.control_groups.some(
        (item) =>
          item.control_group === control_group &&
          Math.abs((item.gripper_opening ?? -1) - 1) < 0.02,
      ),
    );
    process.stdout.write(sequence.id);
  } else {
    const answer = await connection.controlGroup(control_group).stop();
    assert.equal(answer.status, "accepted");
    const record = answer.records[0]?.record;
    assert.ok(record);
    assert.equal(commandResult(record)?.outcome, "completed");
    const state = (await connection.state()).control_groups.find(
      (item) => item.control_group === control_group,
    );
    assert.equal(state?.last_command?.command_id, record.command_id);
    process.stdout.write(record.command_id);
  }
} finally {
  await connection.disconnectFromRobot();
  connection.close();
}
