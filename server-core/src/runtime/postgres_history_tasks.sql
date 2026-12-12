WITH agent_events AS NOT MATERIALIZED (
    SELECT * FROM rua_history.agent_events WHERE api_group = $1
),
job_events AS NOT MATERIALIZED (
    SELECT * FROM rua_history.job_events WHERE api_group = $1
),
candidates AS (
    SELECT task_id, max(sequence) AS last_sequence
    FROM agent_events
    WHERE ($3 IS NULL OR task_id = $3)
    GROUP BY task_id
)
SELECT candidates.task_id,
       (SELECT ( payload #>> '{event,description}' ) FROM agent_events
        WHERE task_id = candidates.task_id AND ( payload #>> '{event,kind}' ) = 'task_started'
        ORDER BY sequence DESC LIMIT 1) AS description,
       (SELECT ( payload #>> '{event,model}' ) FROM agent_events
        WHERE task_id = candidates.task_id AND ( payload #>> '{event,kind}' ) = 'model_turn'
        ORDER BY sequence DESC LIMIT 1) AS model,
       ( agent_events.payload #>> '{occurred_unix_nano}' ) AS occurred_unix_nano
FROM candidates JOIN agent_events ON sequence = last_sequence
WHERE ($2 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events matched
          WHERE matched.search_document @@ plainto_tsquery('simple', $2) AND matched.task_id = candidates.task_id
      ))
  AND ($4 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events matching_model
          WHERE matching_model.task_id = candidates.task_id
            AND ( matching_model.payload #>> '{event,kind}' ) = 'model_turn'
            AND ( matching_model.payload #>> '{event,model}' ) = $4
      ))
  AND (NOT $5 OR EXISTS (
          SELECT 1 FROM agent_events failed
          WHERE failed.task_id = candidates.task_id AND ( failed.payload #>> '{event,outcome}' ) = 'failed'
      ))
  AND ($6 IS NULL OR EXISTS (
          SELECT 1 FROM job_events submitted
          WHERE submitted.kind = 'submitted'
            AND ( submitted.payload #>> '{trace_context,task_id}' ) = candidates.task_id
            AND ( submitted.payload #>> '{operator,holder}' ) = $6
      ))
ORDER BY last_sequence DESC
LIMIT $7
