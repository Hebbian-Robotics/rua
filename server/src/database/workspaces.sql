CREATE TABLE IF NOT EXISTS workspaces (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS arm_assignments (
    arm_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id)
);

CREATE TABLE IF NOT EXISTS robot_enrollments (
    controller_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    name TEXT NOT NULL,
    endpoint TEXT NOT NULL UNIQUE,
    request_id TEXT NOT NULL UNIQUE,
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS robot_enrollments_workspace_name
ON robot_enrollments (workspace_id, lower(name));

CREATE TABLE IF NOT EXISTS workspace_memberships (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('admin', 'member')),
    PRIMARY KEY (workspace_id, issuer, subject)
);

CREATE TABLE IF NOT EXISTS workspace_robots (
    id TEXT PRIMARY KEY NOT NULL,
    controller_id TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS retired_robots (
    id TEXT PRIMARY KEY NOT NULL,
    controller_id TEXT NOT NULL,
    retired_unix_millis BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS robot_aliases (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    robot_id TEXT NOT NULL REFERENCES workspace_robots(id),
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    alias TEXT NOT NULL,
    PRIMARY KEY (workspace_id, robot_id, issuer, subject),
    UNIQUE (workspace_id, issuer, subject, alias)
);

CREATE TABLE IF NOT EXISTS account_api_tokens (
    id TEXT PRIMARY KEY NOT NULL,
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    label TEXT NOT NULL,
    digest BYTEA NOT NULL UNIQUE,
    scope TEXT NOT NULL DEFAULT 'read' CHECK (scope IN ('read', 'control')),
    expires_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS account_api_tokens_owner
ON account_api_tokens (issuer, subject, expires_at);

INSERT INTO workspaces (id, name) VALUES ('faef996c-61c5-41f2-a47c-a07554dd05b0', 'Default')
ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS rua_enrollment_codes (
    controller_id TEXT PRIMARY KEY NOT NULL REFERENCES robot_enrollments(controller_id),
    code TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rua_viewer_grants (
    identity TEXT NOT NULL,
    room TEXT NOT NULL,
    PRIMARY KEY (identity, room)
);
