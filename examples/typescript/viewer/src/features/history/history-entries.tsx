import { useQuery } from "@tanstack/react-query";
import {
  type AgentHistoryEventSchemaType,
  executionTraceSchema,
} from "hebbian-rua";
import { useState } from "react";
import { serverJson } from "../../api.js";
import { errorMessage } from "../../errors.js";

export function errorsForHistory(error: unknown) {
  return error == null ? null : <p role="alert">{errorMessage(error)}</p>;
}

function Payload({ label, value }: { label: string; value: unknown }) {
  const [open, setOpen] = useState(false);
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{label}</summary>
      {open && <pre>{JSON.stringify(value, null, 2) ?? "Unavailable"}</pre>}
    </details>
  );
}

export function HistoryEvent({
  entry,
}: {
  entry: AgentHistoryEventSchemaType;
}) {
  const { event } = entry;
  switch (event.kind) {
    case "task_started":
      return <p>Task started · {event.description}</p>;
    case "task_finished":
      return (
        <p>
          Task {event.outcome}
          {event.detail && ` · ${event.detail}`}
        </p>
      );
    case "tool_result":
      return (
        <Payload
          label={`Tool result · ${event.tool_call_id}`}
          value={event.result}
        />
      );
    case "model_turn":
      return (
        <div>
          <p>
            {event.provider} · {event.model}
          </p>
          {event.reasoning_summary && <p>{event.reasoning_summary}</p>}
          <Payload label="Model input" value={event.input} />
          <Payload label="Model output" value={event.output} />
          <Payload label="Model settings" value={event.settings} />
          {event.tool_calls.map((call) => (
            <Payload
              key={call.tool_call_id}
              label={`${call.name} · ${call.tool_call_id}`}
              value={call.arguments}
            />
          ))}
        </div>
      );
  }
}

export function HistoryJob({
  runId,
  open,
  onTask,
}: {
  runId: string;
  open: boolean;
  onTask?: (taskId: string) => void;
}) {
  const job = useQuery({
    queryKey: ["history", "job", runId],
    queryFn: async ({ signal }) =>
      executionTraceSchema.parse(
        await serverJson(`/api/job-runs/${encodeURIComponent(runId)}/trace`, {
          signal,
        }),
      ),
    enabled: open,
  });

  const saved = job.data;
  const taskId = saved?.submission?.trace_context?.task_id;
  return (
    <section aria-label="Job run details">
      {job.isPending && <p role="status">Loading job run…</p>}
      {errorsForHistory(job.error)}
      {saved && (
        <>
          <p>
            {saved.run_id} ·{" "}
            {saved.rejection
              ? "rejected"
              : (saved.run?.phase.state ?? "submitted")}
          </p>
          {saved.rejection && <p>{saved.rejection}</p>}
          {saved.submission?.operator && (
            <p>
              {saved.submission.operator.holder} ·{" "}
              {saved.submission.operator.label}
            </p>
          )}
          {saved.submission?.purpose && (
            <p>Job purpose · {saved.submission.purpose}</p>
          )}
          {saved.submission?.demonstration_label && (
            <p>Demonstration · {saved.submission.demonstration_label}</p>
          )}
          {!taskId && saved.submission?.operator?.holder !== "manual" && (
            <p>No agent task was linked to this job run.</p>
          )}
          {onTask && taskId && (
            <button type="button" onClick={() => onTask(taskId)}>
              Open task timeline
            </button>
          )}
          {[
            ...new Set(saved.recordings.map((recording) => recording.name)),
          ].map((name) => (
            <p key={name}>
              <a href={`recording.html?name=${encodeURIComponent(name)}`}>
                {name}
              </a>
            </p>
          ))}
          {saved.submission && (
            <Payload label="Job submission" value={saved.submission} />
          )}
          {saved.compilation && (
            <Payload label="Compiled job" value={saved.compilation} />
          )}
          {saved.run && <Payload label="Execution trace" value={saved.run} />}
        </>
      )}
    </section>
  );
}

export function TimelineJob({
  runId,
  phase,
  open,
}: {
  runId: string;
  phase: string;
  open: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  return (
    <details onToggle={(event) => setExpanded(event.currentTarget.open)}>
      <summary>
        Job run · {phase} · {runId}
      </summary>
      {expanded && <HistoryJob runId={runId} open={open} />}
    </details>
  );
}
