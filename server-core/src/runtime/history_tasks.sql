WITH candidates AS (
    SELECT task_id, max(sequence) AS last_sequence
    FROM agent_events
    WHERE (?2 IS NULL OR task_id = ?2)
    GROUP BY task_id
)
SELECT candidates.task_id,
       (SELECT payload ->> '$.event.description' FROM agent_events
        WHERE task_id = candidates.task_id AND payload ->> '$.event.kind' = 'task_started'
        ORDER BY sequence DESC LIMIT 1),
       (SELECT payload ->> '$.event.model' FROM agent_events
        WHERE task_id = candidates.task_id AND payload ->> '$.event.kind' = 'model_turn'
        ORDER BY sequence DESC LIMIT 1),
       agent_events.payload ->> '$.occurred_unix_nano'
FROM candidates JOIN agent_events ON sequence = last_sequence
WHERE (?1 IS NULL OR EXISTS (
          SELECT 1 FROM agent_event_text JOIN agent_events matched ON matched.sequence = agent_event_text.rowid
          WHERE agent_event_text MATCH ?1 AND matched.task_id = candidates.task_id
      ))
  AND (?3 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events matching_model
          WHERE matching_model.task_id = candidates.task_id
            AND json_extract(matching_model.payload, '$.event.kind') = 'model_turn'
            AND json_extract(matching_model.payload, '$.event.model') = ?3
      ))
  AND (NOT ?4 OR EXISTS (
          SELECT 1 FROM agent_events failed
          WHERE failed.task_id = candidates.task_id AND failed.payload ->> '$.event.outcome' = 'failed'
      ))
  AND (?5 IS NULL OR EXISTS (
          SELECT 1 FROM job_events submitted
          WHERE submitted.kind = 'submitted'
            AND json_extract(submitted.payload, '$.trace_context.task_id') = candidates.task_id
            AND submitted.payload ->> '$.operator.holder' = ?5
      ))
  AND (?8 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events on_robot
          WHERE on_robot.task_id = candidates.task_id AND on_robot.robot_id = ?8
      ) OR EXISTS (
          SELECT 1 FROM job_submissions jobs JOIN job_events submitted
              ON submitted.run_id = jobs.run_id AND submitted.kind = 'submitted'
          WHERE jobs.robot_id = ?8
            AND json_extract(submitted.payload, '$.trace_context.task_id') = candidates.task_id
      ))
  AND (?9 IS NULL OR EXISTS (
          SELECT 1 FROM agent_events in_session
          WHERE in_session.task_id = candidates.task_id
            AND in_session.session_id IN (SELECT value FROM json_each(?9))
      ))
  AND ((?10 IS NULL AND ?11 IS NULL) OR EXISTS (
          SELECT 1 FROM agent_events in_range
          WHERE in_range.task_id = candidates.task_id
            AND (?10 IS NULL OR CAST(in_range.received_unix_nano AS INTEGER) >= ?10)
            AND (?11 IS NULL OR CAST(in_range.received_unix_nano AS INTEGER) < ?11)
      ))
ORDER BY last_sequence DESC
LIMIT ?6
