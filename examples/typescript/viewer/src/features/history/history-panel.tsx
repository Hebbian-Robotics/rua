import {
  useInfiniteQuery,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import {
  agentHistoryPageSchema,
  type HistoryQuerySchemaType,
  historyMatchesSchema,
} from "hebbian-rua";
import { useEffect, useState } from "react";
import { Button } from "@/components/ui/button.js";
import { Checkbox } from "@/components/ui/checkbox.js";
import { Field, FieldLabel } from "@/components/ui/field.js";
import { Input } from "@/components/ui/input.js";
import {
  NativeSelect,
  NativeSelectOption,
} from "@/components/ui/native-select.js";
import { serverJson } from "../../api.js";
import {
  errorsForHistory,
  HistoryEvent,
  HistoryJob,
  TimelineJob,
} from "./history-entries.js";
import {
  HISTORY_SEARCH_TEXT_LIMIT_BYTES,
  isHistorySearchTextTooLong,
} from "./history-search-limit.js";
import "./history.css";

type HistoryQuery = Partial<HistoryQuerySchemaType>;
type Selection = { kind: "task" | "job"; id: string };

async function searchHistory(query: HistoryQuery, signal: AbortSignal) {
  return historyMatchesSchema.parse(
    await serverJson("/api/history/search", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(query),
      signal,
    }),
  );
}

export function HistoryPanel() {
  const [wasOpened, setWasOpened] = useState(false);
  const [open, setOpen] = useState(false);
  const queryClient = useQueryClient();
  useEffect(() => {
    if (!open) return;
    const source = new EventSource("/api/history/changes");
    const historyQueries = { queryKey: ["history"] };
    let refreshTimer: ReturnType<typeof setTimeout> | undefined;
    let pendingRefresh = false;
    let connected = true;
    function scheduleRefresh() {
      pendingRefresh = true;
      if (refreshTimer !== undefined) return;
      refreshTimer = setTimeout(async () => {
        pendingRefresh = false;
        await queryClient.cancelQueries(historyQueries);
        if (connected) await queryClient.invalidateQueries(historyQueries);
        refreshTimer = undefined;
        if (connected && pendingRefresh) scheduleRefresh();
      }, 250);
    }
    source.addEventListener("history-changed", scheduleRefresh);
    return () => {
      connected = false;
      source.close();
      clearTimeout(refreshTimer);
    };
  }, [open, queryClient]);
  return (
    <details
      className="run-diagnostics history-panel"
      onToggle={(event) => {
        setOpen(event.currentTarget.open);
        if (event.currentTarget.open) setWasOpened(true);
      }}
    >
      <summary>History</summary>
      {wasOpened && <HistoryBrowser open={open} />}
    </details>
  );
}

function HistoryBrowser({ open }: { open: boolean }) {
  const [filters, setFilters] = useState<HistoryQuery>({});
  const [selection, setSelection] = useState<Selection | null>(null);
  const [searchTextError, setSearchTextError] = useState<string>();
  const matches = useQuery({
    queryKey: ["history", "search", filters],
    queryFn: ({ signal }) => searchHistory(filters, signal),
    enabled: open,
  });

  const activity = matches.data
    ? [
        ...matches.data.tasks.map((task) => ({
          kind: "task" as const,
          id: task.task_id,
          time: BigInt(task.last_event_unix_nano),
          label: task.description || task.task_id,
          detail: task.model,
        })),
        ...matches.data.jobs.map((job) => ({
          kind: "job" as const,
          id: job.run_id,
          time: BigInt(job.submitted_unix_nano),
          label: job.demonstration_label || job.operator?.label || job.run_id,
          detail: [
            job.operator?.holder,
            job.rejection ? "rejected" : (job.phase?.state ?? "submitted"),
          ]
            .filter(Boolean)
            .join(" · "),
        })),
      ].sort((first, second) => compareTimes(second.time, first.time))
    : [];

  return (
    <>
      <form
        className="my-4 flex flex-wrap items-end gap-3"
        aria-label="Search history"
        onSubmit={(event) => {
          event.preventDefault();
          const fields = new FormData(event.currentTarget);
          const operator = fields.get("operator");
          const text = String(fields.get("text") ?? "").trim() || undefined;
          if (text !== undefined && isHistorySearchTextTooLong(text)) {
            setSearchTextError(
              `History search text is longer than ${HISTORY_SEARCH_TEXT_LIMIT_BYTES} bytes (UTF-8)`,
            );
            return;
          }
          setSearchTextError(undefined);
          setFilters({
            text,
            model: String(fields.get("model") ?? "").trim() || undefined,
            operator:
              operator === "agent" || operator === "manual"
                ? operator
                : undefined,
            failures_only: fields.has("failures"),
          });
          setSelection(null);
        }}
      >
        <Field className="w-auto max-w-full">
          <FieldLabel htmlFor="history-text">Search text</FieldLabel>
          <Input
            id="history-text"
            name="text"
            type="search"
            maxLength={512}
            aria-invalid={Boolean(searchTextError)}
            aria-describedby={
              searchTextError ? "history-search-error" : undefined
            }
          />
        </Field>
        <Field className="w-auto max-w-full">
          <FieldLabel htmlFor="history-model">Model</FieldLabel>
          <Input id="history-model" name="model" />
        </Field>
        <Field className="w-auto">
          <FieldLabel htmlFor="history-operator">Operator</FieldLabel>
          <NativeSelect id="history-operator" name="operator">
            <NativeSelectOption value="">Any</NativeSelectOption>
            <NativeSelectOption value="agent">Agent</NativeSelectOption>
            <NativeSelectOption value="manual">Manual</NativeSelectOption>
          </NativeSelect>
        </Field>
        <Field orientation="horizontal" className="h-8 w-auto">
          <Checkbox id="history-failures" name="failures" />
          <FieldLabel htmlFor="history-failures">Failures only</FieldLabel>
        </Field>
        <Button type="submit">Search</Button>
        {searchTextError && (
          <p
            id="history-search-error"
            role="alert"
            className="m-0 w-full text-sm text-destructive"
          >
            {searchTextError}
          </p>
        )}
      </form>
      {matches.isPending && <p role="status">Loading history…</p>}
      {errorsForHistory(matches.error)}
      {matches.data && (
        <div className="history-results">
          <div>
            <p role="status">
              {matches.data.tasks.length} tasks and {matches.data.jobs.length}{" "}
              job runs
              {matches.data.truncated &&
                ". Narrow the search to see other matches."}
            </p>
            <ol className="history-timeline" aria-label="Recent activity">
              {activity.map(({ kind, id, time, label, detail }) => (
                <li key={`${kind}-${id}`}>
                  <HistoryTime nanoseconds={time} />
                  <button
                    type="button"
                    aria-pressed={
                      selection?.kind === kind && selection.id === id
                    }
                    onClick={() => setSelection({ kind, id })}
                  >
                    {label}
                    {detail && ` · ${detail}`}
                  </button>
                </li>
              ))}
            </ol>
          </div>
          {selection?.kind === "task" && (
            <TaskTimeline
              key={selection.id}
              taskId={selection.id}
              open={open}
            />
          )}
          {selection?.kind === "job" && (
            <HistoryJob
              key={selection.id}
              runId={selection.id}
              open={open}
              onTask={(id) => setSelection({ kind: "task", id })}
            />
          )}
        </div>
      )}
    </>
  );
}

function TaskTimeline({ taskId, open }: { taskId: string; open: boolean }) {
  const events = useInfiniteQuery({
    queryKey: ["history", "task", taskId],
    initialPageParam: "0",
    queryFn: async ({ pageParam, signal }) =>
      agentHistoryPageSchema.parse(
        await serverJson(
          `/api/history/tasks/${encodeURIComponent(taskId)}/events/${pageParam}`,
          { signal },
        ),
      ),
    getNextPageParam: (page) => page.next_after ?? undefined,
    enabled: open,
  });
  const jobs = useQuery({
    queryKey: ["history", "search", { task_id: taskId }],
    queryFn: ({ signal }) => searchHistory({ task_id: taskId }, signal),
    enabled: open,
  });
  const capturedEvents =
    events.data?.pages.flatMap((page) => page.events) ?? [];
  const capturedToolResults = new Set(
    capturedEvents.flatMap(({ event }) =>
      event.kind === "tool_result"
        ? [JSON.stringify([event.turn_id, event.tool_call_id])]
        : [],
    ),
  );
  const missingToolResults = capturedEvents.some(
    ({ event }) =>
      event.kind === "model_turn" &&
      event.tool_calls.some(
        (call) =>
          !capturedToolResults.has(
            JSON.stringify([event.turn_id, call.tool_call_id]),
          ),
      ),
  );
  const timeline = [
    ...capturedEvents.map((event) => ({
      key: `event-${event.event_id}`,
      time: BigInt(event.occurred_unix_nano),
      content: <HistoryEvent entry={event} />,
    })),
    ...(jobs.data?.jobs.map((job) => ({
      key: `job-${job.run_id}`,
      time: BigInt(job.submitted_unix_nano),
      content: (
        <TimelineJob
          runId={job.run_id}
          phase={job.rejection ? "rejected" : (job.phase?.state ?? "submitted")}
          open={open}
        />
      ),
    })) ?? []),
  ].sort((first, second) => compareTimes(first.time, second.time));

  return (
    <section aria-label="Task timeline">
      <h3>Task timeline</h3>
      {errorsForHistory(events.error ?? jobs.error)}
      {(events.isPending || jobs.isPending) && (
        <p role="status">Loading timeline…</p>
      )}
      {events.data && timeline.length === 0 && (
        <p>No saved events or job runs.</p>
      )}
      {events.data &&
        !events.hasNextPage &&
        capturedEvents.length === 0 &&
        timeline.length > 0 && (
          <p>
            Robot activity only. No agent events were captured for this task.
          </p>
        )}
      {!events.hasNextPage &&
        missingToolResults &&
        capturedEvents.some(({ event }) => event.kind === "task_finished") && (
          <p>Some tool results are missing from this task’s history.</p>
        )}
      <ol className="history-timeline">
        {timeline.map((entry) => (
          <li key={entry.key}>
            <HistoryTime nanoseconds={entry.time} />
            {entry.content}
          </li>
        ))}
      </ol>
      {jobs.data?.truncated && <p>More job runs match this task.</p>}
      {events.hasNextPage && (
        <button
          type="button"
          disabled={events.isFetching}
          onClick={() => void events.fetchNextPage()}
        >
          Load more events
        </button>
      )}
    </section>
  );
}

function compareTimes(first: bigint, second: bigint): number {
  return first < second ? -1 : first > second ? 1 : 0;
}

function HistoryTime({ nanoseconds }: { nanoseconds: bigint }) {
  const date = new Date(Number(nanoseconds / 1_000_000n));
  return Number.isFinite(date.getTime()) ? (
    <time dateTime={date.toISOString()}>{date.toLocaleString()}</time>
  ) : null;
}
