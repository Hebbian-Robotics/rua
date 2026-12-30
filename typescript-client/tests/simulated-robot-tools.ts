import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  commandRecordSchema,
  connectRobot,
  createHistoryTool,
  createRobotTools,
  executionTraceSchema,
  historyMatchesSchema,
  runAgentTask,
} from "hebbian-rua";

const examples = JSON.parse(
  readFileSync(
    new URL("../../tests/fixtures/model-tool-simulation.json", import.meta.url),
    "utf8",
  ),
) as {
  limited_position_millimeters: number[];
  partial_gripper_opening: number;
  requested_speed_degrees_per_second: number;
};
const apiUrl = process.argv[2];
assert.ok(apiUrl);
const connection = await connectRobot(apiUrl);
await connection.waitUntilConnected();
const session = await connection.connectToRobot({ record: false });
const robot = createRobotTools({
  tools: ["run_job", "preview_pose", "rehome", "stop", "observe_robot"],
  connection,
  controlGroup: "arm",
});
try {
  const cancellation = new AbortController();
  const abortReason = new Error("Cancel the running agent task");
  let stopWatching = () => {};
  const running = new Promise<string>((resolve) => {
    stopWatching = connection.onJobRun((run) => {
      if (run?.phase.state === "running") resolve(run.id);
    });
  });
  try {
    const drive = assert.rejects(
      runAgentTask(
        connection,
        {
          id: "cancel-running-agent",
          description: "Verify agent task cancellation",
          signal: cancellation.signal,
          reportError: assert.fail,
        },
        async (task) => {
          const tools = task.robotTools({ controlGroup: "arm" });
          await tools.execute([
            {
              id: "slow-move",
              name: "run_job",
              arguments: {
                purpose: "Verify agent task cancellation",
                steps: [
                  {
                    goal: {
                      joints_degrees: [57, -29, 29, 0, 0],
                    },
                    max_joint_speed_degrees_per_second: 3,
                  },
                ],
              },
            },
          ]);
          return { result: undefined, outcome: "succeeded" };
        },
      ),
      abortReason,
    );
    const id = await running;
    cancellation.abort(abortReason);
    await drive;
    const stopped = await connection.waitForJobRun(id);
    assert.equal(stopped.phase.state, "canceled");
    const history = await connection.readTaskHistoryEvents(
      "cancel-running-agent",
    );
    assert.equal(history.events[0]?.event.kind, "task_started");
    assert.equal(history.events[1]?.event.kind, "task_finished");
    assert.equal(history.events[1].event.outcome, "abandoned");
  } finally {
    stopWatching();
  }
  const context = (await robot.context()).control_groups.find(
    (group) => group.name === "arm",
  );
  assert.ok(context);
  assert.ok(context.jointNames.length > 0);
  assert.ok(context.description);
  const state = await connection.state();
  const enabled = state.control_groups.find(
    (controlGroup) => controlGroup.control_group === "arm",
  );
  assert.ok(enabled);
  const [stale] = await robot.execute(
    [
      {
        id: "stale-revision",
        name: "rehome",
        arguments: {},
      },
    ],
    { arm: enabled.revision + 1 },
  );
  assert.equal(stale?.interrupted, true);
  assert.equal(stale.jobOutcome?.kind, "refused");
  assert.equal(stale.jobOutcome.reason, "stale_revision");

  const savedOpening = enabled.gripper_opening;
  assert.ok(savedOpening !== null);
  const position = enabled.tool?.position;
  assert.ok(position);
  const httpPreviews = await connection.previewPoses({
    control_group: "arm",
    poses: [{ id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", pose: { position } }],
  });
  assert.equal(
    httpPreviews.results[0]?.id,
    "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
  );
  // WHY: Reorder real server answers to exercise the adapter's ID-based correlation.
  const serverPreviewPoses = connection.previewPoses.bind(connection);
  connection.previewPoses = async (request) => {
    assert.equal(
      new Set(request.poses.map((candidate) => candidate.id)).size,
      request.poses.length,
    );
    const response = await serverPreviewPoses(request);
    return { ...response, results: response.results.toReversed() };
  };
  const [preview] = await robot.execute([
    {
      id: "preview",
      name: "preview_pose",
      arguments: {
        poses: [
          {
            pose: {
              position_mm: position.map((coordinate) => coordinate * 1000),
            },
          },
          {
            pose: { position_mm: [50000, 50000, 50000] },
          },
        ],
      },
    },
  ]);
  assert.ok(preview);
  assert.equal(preview.isError, false);
  const previewResults = (preview.data as { results: { answer: unknown }[] })
    .results;
  assert.equal(previewResults.length, 2);
  assert.ok(
    previewResults.every(
      (candidate) => Object.keys(candidate).join() === "answer",
    ),
  );
  const orderedPreview = preview.modelData as {
    results: {
      answer: {
        projection: {
          outcome: {
            kind: string;
            within_tolerance: boolean;
            pose: { position_mm: number[] };
          };
        };
      };
    }[];
  };
  assert.equal(
    orderedPreview.results[1]?.answer.projection.outcome.kind,
    "projected",
  );
  assert.equal(
    orderedPreview.results[0]?.answer.projection.outcome.within_tolerance,
    true,
  );
  assert.equal(
    orderedPreview.results[1]?.answer.projection.outcome.within_tolerance,
    false,
  );
  const projectedPosition =
    orderedPreview.results[0]?.answer.projection.outcome.pose.position_mm;
  assert.ok(projectedPosition);
  position.forEach((coordinate, index) => {
    assert.ok(
      Math.abs((projectedPosition[index] ?? Infinity) - coordinate * 1000) < 1,
    );
  });
  connection.previewPoses = serverPreviewPoses;
  const [gripper] = await robot.execute([
    {
      id: "gripper",
      name: "run_job",
      arguments: {
        purpose: "Verify jaw motion",
        steps: [
          {
            gripper_opening: examples.partial_gripper_opening,
            max_joint_speed_degrees_per_second:
              examples.requested_speed_degrees_per_second,
          },
        ],
      },
    },
  ]);
  assert.equal(gripper?.isError, false);
  const gripperRecord = commandRecordSchema.parse(
    gripper?.jobOutcome?.records[0]?.record,
  );
  assert.equal(gripperRecord.command.kind, "gripper");
  assert.equal(gripperRecord.phase.kind, "finished");
  const gripperModel = gripper.modelData as {
    steps: { record: { joint_speed_degrees_per_second: number } }[][];
  };
  assert.equal(
    gripperModel.steps[0]?.[0]?.record.joint_speed_degrees_per_second,
    Math.round(context.maxJointSpeedDegreesPerSecond * 10) / 10,
  );
  const homeJoints = (await connection.state()).control_groups.find(
    (controlGroup) => controlGroup.control_group === "arm",
  )?.rest_pose;
  assert.ok(homeJoints);
  const displacedJoints = [...homeJoints];
  displacedJoints[0] = (displacedJoints[0] ?? 0) + 0.15;
  const [goal] = await robot.execute([
    {
      id: "move",
      name: "run_job",
      arguments: {
        purpose: "Check the commanded motion",
        steps: [
          {
            goal: {
              joints_degrees: displacedJoints.map(
                (joint) => (joint * 180) / Math.PI,
              ),
            },
          },
        ],
      },
    },
  ]);
  assert.equal(goal?.isError, false);
  const history = createHistoryTool(connection);
  const queryHistory = (argumentsValue: unknown) =>
    history.execute({
      id: "lookup",
      name: history.spec.name,
      arguments: argumentsValue,
    });
  assert.equal(Object.hasOwn(history.spec.parameters, "$schema"), false);
  assert.doesNotMatch(JSON.stringify(history.spec.parameters), /"type":\[/);
  const search = await queryHistory({
    search: { text: "commanded motion", session_ids: [session.id] },
  });
  assert.equal(search.isError, false, search.text);
  const [matchingJob] = historyMatchesSchema.parse(
    JSON.parse(search.text),
  ).jobs;
  assert.ok(matchingJob);
  const trace = await queryHistory({ run_id: matchingJob.run_id });
  assert.equal(trace.isError, false, trace.text);
  const saved = executionTraceSchema.parse(JSON.parse(trace.text));
  assert.equal(saved.submission.purpose, "Check the commanded motion");
  assert.equal(saved.run?.phase.state, "completed");
  for (const argumentsValue of [
    {},
    { search: {}, run_id: matchingJob.run_id },
    { run_id: "" },
  ]) {
    const invalid = await queryHistory(argumentsValue);
    assert.equal(invalid.isError, true);
    assert.match(invalid.text, /run_id/);
  }
  const missing = await queryHistory({ run_id: "missing-run" });
  assert.equal(missing.isError, true);
  assert.match(missing.text, /404/);
  const beforeRehome = (await connection.state()).control_groups.find(
    (controlGroup) => controlGroup.control_group === "arm",
  );
  assert.ok(beforeRehome);
  const openingBeforeRehome = beforeRehome.gripper_opening;
  assert.ok(openingBeforeRehome !== null);
  assert.ok(Math.abs(openingBeforeRehome - savedOpening) > 0.02);
  displacedJoints.forEach((joint, index) => {
    assert.ok(
      Math.abs((beforeRehome.measured_joints[index] ?? Infinity) - joint) <
        0.02,
    );
  });
  const rehome = await connection.startJobExecution(
    { steps: [{ control_groups: { arm: { kind: "rehome" } } }] },
    "Return the control group to its saved home pose.",
  );
  const rehomed = await rehome.wait();
  assert.equal(rehomed.phase.state, "completed");
  const homeRecord = rehomed.steps[0]?.[0]?.record;
  assert.equal(homeRecord?.label, "rehome");
  assert.ok(homeRecord?.phase.kind === "finished");
  assert.equal(homeRecord.phase.completion.outcome, "completed");
  assert.ok(
    homeRecord.phase.achieved?.joints.every(
      (joint, index) => Math.abs(joint - (homeJoints[index] ?? 0)) < 0.02,
    ),
  );
  // WHY: Job completion returns over HTTP independently of the 100 ms state stream.
  const rehomedState = await connection.waitForState((state) => {
    const arm = state.control_groups.find(
      (controlGroup) => controlGroup.control_group === "arm",
    );
    return (
      arm !== undefined &&
      arm.active_command?.command_id !== homeRecord.command_id &&
      arm.last_command?.command_id === homeRecord.command_id
    );
  });
  const rehomedOpening = rehomedState.control_groups.find(
    (controlGroup) => controlGroup.control_group === "arm",
  )?.gripper_opening;
  assert.ok(rehomedOpening != null);
  assert.ok(Math.abs(rehomedOpening - savedOpening) < 0.02);
} finally {
  robot.close();
  const ended = await connection.disconnectFromRobot();
  assert.equal(ended?.id, session.id);
  assert.notEqual(ended.phase.state, "active");
  connection.close();
}
