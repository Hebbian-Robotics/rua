CREATE SCHEMA IF NOT EXISTS rua_history;

CREATE TABLE IF NOT EXISTS rua_history.job_submissions (
    api_group TEXT NOT NULL CHECK (api_group <> ''),
    run_id TEXT NOT NULL,
    server_instance_id UUID NOT NULL,
    submitted_unix_nano BIGINT NOT NULL CHECK (submitted_unix_nano >= 0),
    robot_id TEXT,
    session_id UUID,
    PRIMARY KEY (api_group, run_id)
);
CREATE INDEX IF NOT EXISTS job_submissions_by_capture
ON rua_history.job_submissions (api_group, submitted_unix_nano);
CREATE INDEX IF NOT EXISTS job_submissions_by_robot
ON rua_history.job_submissions (api_group, robot_id) WHERE robot_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS job_submissions_by_session
ON rua_history.job_submissions (api_group, session_id) WHERE session_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS rua_history.job_events (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    api_group TEXT NOT NULL,
    run_id TEXT NOT NULL,
    received_unix_nano BIGINT NOT NULL CHECK (received_unix_nano >= 0),
    kind TEXT NOT NULL,
    payload JSONB NOT NULL,
    search_document TSVECTOR GENERATED ALWAYS AS (
        to_tsvector(
            'simple'::regconfig,
            CASE kind
                WHEN 'rejected' THEN coalesce(payload #>> '{}', '')
                WHEN 'submitted' THEN coalesce(payload #>> '{demonstration_label}', '') || ' ' ||
                                      coalesce(payload #>> '{operator,label}', '') || ' ' ||
                                      coalesce(payload #>> '{purpose}', '')
                WHEN 'run_state' THEN coalesce(payload #>> '{phase,failure,detail}', '')
                ELSE ''
            END
        )
    ) STORED,
    FOREIGN KEY (api_group, run_id) REFERENCES rua_history.job_submissions (api_group, run_id)
);
CREATE INDEX IF NOT EXISTS job_events_by_run
ON rua_history.job_events (api_group, run_id, kind, sequence DESC);
CREATE INDEX IF NOT EXISTS job_events_by_task
ON rua_history.job_events (api_group, (payload #>> '{trace_context,task_id}'), sequence)
WHERE kind = 'submitted';
CREATE INDEX IF NOT EXISTS job_events_search
ON rua_history.job_events USING gin (search_document);

CREATE TABLE IF NOT EXISTS rua_history.agent_events (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    api_group TEXT NOT NULL CHECK (api_group <> ''),
    event_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    received_unix_nano BIGINT NOT NULL CHECK (received_unix_nano >= 0),
    payload JSONB NOT NULL,
    search_document TSVECTOR GENERATED ALWAYS AS (
        to_tsvector(
            'simple'::regconfig,
            coalesce(payload #>> '{event,description}', '') || ' ' ||
            coalesce(payload #>> '{event,reasoning_summary}', '') || ' ' ||
            coalesce(payload #>> '{event,detail}', '')
        )
    ) STORED,
    robot_id TEXT,
    session_id UUID,
    UNIQUE (api_group, event_id)
);
CREATE INDEX IF NOT EXISTS agent_events_by_task
ON rua_history.agent_events (api_group, task_id, sequence);
CREATE INDEX IF NOT EXISTS agent_events_by_model
ON rua_history.agent_events (api_group, (payload #>> '{event,model}'), task_id)
WHERE payload #>> '{event,kind}' = 'model_turn';
CREATE INDEX IF NOT EXISTS agent_events_latest_task_start
ON rua_history.agent_events (api_group, task_id, sequence DESC)
WHERE payload #>> '{event,kind}' = 'task_started';
CREATE INDEX IF NOT EXISTS agent_events_latest_model_turn
ON rua_history.agent_events (api_group, task_id, sequence DESC)
WHERE payload #>> '{event,kind}' = 'model_turn';
CREATE INDEX IF NOT EXISTS agent_events_by_robot
ON rua_history.agent_events (api_group, robot_id, task_id) WHERE robot_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS agent_events_by_session
ON rua_history.agent_events (api_group, session_id, task_id) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS agent_events_search
ON rua_history.agent_events USING gin (search_document);

CREATE TABLE IF NOT EXISTS rua_history.sessions (
    api_group TEXT NOT NULL CHECK (api_group <> ''),
    session_id UUID NOT NULL,
    robot_id TEXT,
    workspace_id TEXT,
    devices JSONB NOT NULL CHECK (jsonb_typeof(devices) = 'array'),
    recording TEXT,
    started_unix_nano BIGINT NOT NULL CHECK (started_unix_nano >= 0),
    confirmed_unix_nano BIGINT NOT NULL CHECK (confirmed_unix_nano >= started_unix_nano),
    ended_unix_nano BIGINT CHECK (ended_unix_nano >= started_unix_nano),
    end_reason TEXT,
    PRIMARY KEY (api_group, session_id),
    CHECK ((ended_unix_nano IS NULL) = (end_reason IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS one_open_session_per_group
ON rua_history.sessions (api_group) WHERE ended_unix_nano IS NULL;
CREATE INDEX IF NOT EXISTS sessions_by_start
ON rua_history.sessions (api_group, started_unix_nano DESC);
CREATE INDEX IF NOT EXISTS sessions_by_workspace
ON rua_history.sessions (workspace_id, started_unix_nano) WHERE workspace_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS rua_history.session_clients (
    api_group TEXT NOT NULL,
    session_id UUID NOT NULL,
    connection_id UUID NOT NULL,
    client TEXT NOT NULL CHECK (client <> ''),
    account_issuer TEXT,
    account_subject TEXT,
    connected_unix_nano BIGINT NOT NULL CHECK (connected_unix_nano >= 0),
    disconnected_unix_nano BIGINT CHECK (disconnected_unix_nano >= connected_unix_nano),
    PRIMARY KEY (api_group, connection_id),
    FOREIGN KEY (api_group, session_id) REFERENCES rua_history.sessions (api_group, session_id) ON DELETE CASCADE,
    CHECK ((account_issuer IS NULL) = (account_subject IS NULL))
);
CREATE INDEX IF NOT EXISTS session_clients_by_session
ON rua_history.session_clients (api_group, session_id);
