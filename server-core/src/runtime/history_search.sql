CREATE VIRTUAL TABLE IF NOT EXISTS agent_event_text USING fts5(text, tokenize = 'unicode61');
CREATE VIRTUAL TABLE IF NOT EXISTS job_event_text USING fts5(text, tokenize = 'unicode61');

CREATE VIEW IF NOT EXISTS agent_event_search_documents AS
SELECT sequence,
       coalesce(payload ->> '$.event.description', '') || ' ' ||
       coalesce(payload ->> '$.event.reasoning_summary', '') || ' ' ||
       coalesce(payload ->> '$.event.detail', '') AS text
FROM agent_events;

CREATE VIEW IF NOT EXISTS job_event_search_documents AS
SELECT sequence,
       CASE kind
           WHEN 'rejected' THEN payload ->> '$'
           WHEN 'submitted' THEN coalesce(payload ->> '$.demonstration_label', '') || ' ' ||
                                 coalesce(payload ->> '$.operator.label', '') || ' ' ||
                                 coalesce(payload ->> '$.purpose', '')
           WHEN 'run_state' THEN payload ->> '$.phase.failure.detail'
       END AS text
FROM job_events;

CREATE TRIGGER IF NOT EXISTS index_agent_event AFTER INSERT ON agent_events BEGIN
    INSERT INTO agent_event_text(rowid, text)
    SELECT sequence, text FROM agent_event_search_documents WHERE sequence = NEW.sequence;
END;

CREATE TRIGGER IF NOT EXISTS index_job_event AFTER INSERT ON job_events BEGIN
    INSERT INTO job_event_text(rowid, text)
    SELECT sequence, text FROM job_event_search_documents WHERE sequence = NEW.sequence;
END;

CREATE INDEX IF NOT EXISTS job_events_by_task
ON job_events(json_extract(payload, '$.trace_context.task_id'), sequence)
WHERE kind = 'submitted';

CREATE INDEX IF NOT EXISTS agent_events_by_model
ON agent_events(json_extract(payload, '$.event.model'), task_id)
WHERE json_extract(payload, '$.event.kind') = 'model_turn';
