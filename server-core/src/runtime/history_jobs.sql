WITH candidates AS (
    SELECT jobs.run_id, jobs.submitted_unix_nano, jobs.server_instance_id, jobs.robot_id, jobs.session_id,
           submission.payload ->> '$.trace_context.task_id' AS task_id,
           submission.payload ->> '$.operator' AS operator,
           submission.payload ->> '$.demonstration_label' AS demonstration_label,
           (SELECT payload ->> '$.phase' FROM job_events
            WHERE run_id = jobs.run_id AND kind = 'run_state'
            ORDER BY sequence DESC LIMIT 1) AS phase,
           (SELECT payload ->> '$' FROM job_events
            WHERE run_id = jobs.run_id AND kind = 'rejected'
            ORDER BY sequence DESC LIMIT 1) AS rejection
    FROM job_submissions jobs
    LEFT JOIN job_events submission
        ON submission.run_id = jobs.run_id AND submission.kind = 'submitted'
    WHERE (?2 IS NULL OR json_extract(submission.payload, '$.trace_context.task_id') = ?2)
      AND (?5 IS NULL OR submission.payload ->> '$.operator.holder' = ?5)
      AND (?8 IS NULL OR jobs.robot_id = ?8)
      AND (?9 IS NULL OR jobs.session_id IN (SELECT value FROM json_each(?9)))
      AND (?10 IS NULL OR CAST(jobs.submitted_unix_nano AS INTEGER) >= ?10)
      AND (?11 IS NULL OR CAST(jobs.submitted_unix_nano AS INTEGER) < ?11)
)
SELECT run_id, task_id, operator, demonstration_label, phase, rejection, submitted_unix_nano,
       server_instance_id, robot_id, session_id
FROM candidates
WHERE (?1 IS NULL OR EXISTS (
          SELECT 1 FROM job_event_text JOIN job_events matched ON matched.sequence = job_event_text.rowid
          WHERE job_event_text MATCH ?1 AND matched.run_id = candidates.run_id
      ) OR EXISTS (
          SELECT 1 FROM agent_event_text JOIN agent_events matched ON matched.sequence = agent_event_text.rowid
          WHERE agent_event_text MATCH ?1 AND matched.task_id = candidates.task_id
      ))
  AND (?3 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events matching_model
          WHERE matching_model.task_id = candidates.task_id
            AND json_extract(matching_model.payload, '$.event.kind') = 'model_turn'
            AND json_extract(matching_model.payload, '$.event.model') = ?3
      ))
  AND (NOT ?4 OR rejection IS NOT NULL OR phase ->> '$.state' = 'stopped'
       OR (server_instance_id <> ?7 AND (phase IS NULL OR phase ->> '$.state' IN ('preparing', 'dispatch_intent', 'running', 'canceling'))))
ORDER BY length(submitted_unix_nano) DESC, submitted_unix_nano DESC, run_id DESC
LIMIT ?6
