WITH agent_events AS NOT MATERIALIZED (
    SELECT * FROM rua_history.agent_events WHERE api_group = $1
),
job_events AS NOT MATERIALIZED (
    SELECT * FROM rua_history.job_events WHERE api_group = $1
),
job_submissions AS NOT MATERIALIZED (
    SELECT * FROM rua_history.job_submissions WHERE api_group = $1
),
candidates AS (
    SELECT jobs.run_id, jobs.submitted_unix_nano, jobs.server_instance_id, jobs.robot_id, jobs.session_id,
           ( submission.payload #>> '{trace_context,task_id}' ) AS task_id,
           ( submission.payload #>> '{operator}' ) AS operator,
           ( submission.payload #>> '{demonstration_label}' ) AS demonstration_label,
           (SELECT ( payload #>> '{phase}' ) FROM job_events
            WHERE run_id = jobs.run_id AND kind = 'run_state'
            ORDER BY sequence DESC LIMIT 1) AS phase,
           (SELECT payload #>> '{}' FROM job_events
            WHERE run_id = jobs.run_id AND kind = 'rejected'
            ORDER BY sequence DESC LIMIT 1) AS rejection
    FROM job_submissions jobs
    LEFT JOIN job_events submission
        ON submission.run_id = jobs.run_id AND submission.kind = 'submitted'
    WHERE ($3 IS NULL OR ( submission.payload #>> '{trace_context,task_id}' ) = $3)
      AND ($6 IS NULL OR ( submission.payload #>> '{operator,holder}' ) = $6)
      AND ($9::text IS NULL OR jobs.robot_id = $9)
      AND ($10::uuid[] IS NULL OR jobs.session_id = ANY ($10))
      AND ($11::bigint IS NULL OR jobs.submitted_unix_nano >= $11)
      AND ($12::bigint IS NULL OR jobs.submitted_unix_nano < $12)
)
SELECT run_id, task_id, operator, demonstration_label, phase, rejection, submitted_unix_nano,
       server_instance_id, robot_id, session_id
FROM candidates
WHERE ($2 IS NULL OR EXISTS (
          SELECT 1 FROM job_events matched
          WHERE matched.search_document @@ plainto_tsquery('simple', $2) AND matched.run_id = candidates.run_id
      ) OR EXISTS (
          SELECT 1 FROM agent_events matched
          WHERE matched.search_document @@ plainto_tsquery('simple', $2) AND matched.task_id = candidates.task_id
      ))
  AND ($4 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events matching_model
          WHERE matching_model.task_id = candidates.task_id
            AND ( matching_model.payload #>> '{event,kind}' ) = 'model_turn'
            AND ( matching_model.payload #>> '{event,model}' ) = $4
      ))
  AND (NOT $5 OR rejection IS NOT NULL OR (phase::jsonb ->> 'state') = 'stopped'
       OR (server_instance_id <> $8 AND (phase IS NULL OR (phase::jsonb ->> 'state') IN ('preparing', 'dispatch_intent', 'running', 'canceling'))))
ORDER BY submitted_unix_nano DESC, run_id DESC
LIMIT $7
