import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { setTimeout } from "node:timers/promises";
import { executionTraceSchema, jobRunSchema } from "hebbian-rua";
import { serverConnection } from "../src/viewer-connection.js";

const [viewerUrl, robotUrl] = process.argv.slice(2);
assert.ok(viewerUrl && robotUrl);

// WHY: Supply the browser's URL resolution while using the real HTTP and SSE clients.
const fetchFromNode = globalThis.fetch;
globalThis.fetch = (input, init) =>
  fetchFromNode(
    typeof input === "string" ? new URL(input, viewerUrl) : input,
    init,
  );

const openStreams = new Set<EventSource>();
globalThis.EventSource = class extends EventSource {
  constructor(url: string | URL, init?: EventSourceInit) {
    super(new URL(url, viewerUrl), init);
    openStreams.add(this);
  }
};

async function waitFor<T>(read: () => T | undefined | Promise<T | undefined>) {
  const deadline = AbortSignal.timeout(5_000);
  while (true) {
    const value = await read();
    if (value !== undefined) return value;
    await setTimeout(20, undefined, { signal: deadline });
  }
}

const operationId = randomUUID();
const jobRunUrl = `${robotUrl}/job-runs/${operationId}`;
async function jobRun() {
  const response = await fetchFromNode(jobRunUrl);
  if (response.status === 404) return undefined;
  if (!response.ok) throw new Error(await response.text());
  return jobRunSchema.parse(await response.json());
}

try {
  serverConnection.start();
  const control_group = await waitFor(() =>
    serverConnection.isConnected()
      ? serverConnection.getState()?.control_groups[0]
      : undefined,
  );
  assert.ok(control_group.measured_joints);
  const [firstJoint, ...otherJoints] = control_group.measured_joints;
  assert.ok(firstJoint !== undefined);
  await serverConnection.connectToRobot(false);
  const cancellation = new AbortController();
  const motion = serverConnection.sendCommand(
    control_group.control_group,
    {
      kind: "move_to_joints",
      joints: [firstJoint + 0.2, ...otherJoints],
      max_joint_speed: 0.05,
    },
    {
      signal: cancellation.signal,
      operationId,
      demonstrationLabel: "cancelled demonstration",
    },
  );
  const aborted = assert.rejects(motion, { name: "AbortError" });
  await waitFor(async () => {
    const run = await jobRun();
    const measured = serverConnection
      .getState()
      ?.control_groups.find(
        (entry) => entry.control_group === control_group.control_group,
      )?.measured_joints?.[0];
    return run?.phase.state === "running" &&
      measured !== undefined &&
      Math.abs(measured - firstJoint) > 0.005
      ? run
      : undefined;
  });
  cancellation.abort();
  await aborted;
  const trace = await waitFor(async () => {
    const response = await fetchFromNode(
      `${robotUrl}/job-runs/${operationId}/trace`,
    );
    if (!response.ok) throw new Error(await response.text());
    const saved = executionTraceSchema.parse(await response.json());
    return saved.run?.phase.state === "canceled" ? saved : undefined;
  });
  const phase = trace.run?.steps[0]?.[0]?.record.phase;
  assert.ok(phase?.kind === "finished");
  assert.equal(phase.completion.outcome, "stopped");
  assert.equal(trace.submission.demonstration_label, "cancelled demonstration");
} finally {
  for (const stream of openStreams) stream.close();
}
