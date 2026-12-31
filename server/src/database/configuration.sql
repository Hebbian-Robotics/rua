CREATE TABLE IF NOT EXISTS rua_controllers (
    controller_id TEXT PRIMARY KEY NOT NULL,
    record TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rua_group_configurations (
    controller_id TEXT PRIMARY KEY NOT NULL,
    revision_record TEXT NOT NULL,
    baseline TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rua_camera_revisions (
    camera_id TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision > 0),
    record TEXT NOT NULL,
    PRIMARY KEY (camera_id, revision)
);
CREATE TABLE IF NOT EXISTS rua_cameras (
    camera_id TEXT PRIMARY KEY NOT NULL,
    revision BIGINT NOT NULL,
    name TEXT NOT NULL UNIQUE,
    FOREIGN KEY (camera_id, revision) REFERENCES rua_camera_revisions(camera_id, revision)
);
CREATE TABLE IF NOT EXISTS rua_robot_records (
    id TEXT PRIMARY KEY NOT NULL,
    controller_id TEXT NOT NULL,
    record TEXT NOT NULL,
    retired_unix_millis BIGINT
);
CREATE UNIQUE INDEX IF NOT EXISTS rua_current_robot ON rua_robot_records(controller_id)
WHERE retired_unix_millis IS NULL;
CREATE TABLE IF NOT EXISTS rua_robot_corrections (
    position BIGINT PRIMARY KEY NOT NULL,
    record TEXT NOT NULL
);
