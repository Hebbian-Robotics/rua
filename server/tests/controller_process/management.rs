use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use hebbian_contracts::{
    ConfigurationStatus, ConnectionId, ControlGroupMode, ControllerStatus, RobotSession,
    RobotState, SessionConnection, SessionEndReason, SessionPhase,
};
use hebbian_rua::configuration::{ConfigurationClient, Confirmations};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Child;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::{server_command, server_command_with_media, tls::wait_for_http_address};

const CONFIRMED: Confirmations = Confirmations { cameras: true };
const STARTUP: Duration = Duration::from_secs(15);

struct Server {
    _child: Child,
    root: String,
    // WHY: Any change to the setup is a new robot, so the path follows the
    // controller's current robot each time it is ready.
    robot: std::sync::Mutex<String>,
    connection: std::sync::Mutex<Option<ConnectionId>>,
    token: String,
    http: Client,
    group: ConfigurationClient,
}

// WHY: The robot's control groups identify it: `pair` has `left` and `right`, `bench` has `spare`.
async fn robot_paths(root: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let http = Client::new();
    timeout(STARTUP, async {
        loop {
            let robots: Vec<hebbian_contracts::Robot> = http
                .get(format!("{root}/v1/robots"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let controller = |robot: &hebbian_contracts::Robot| {
                if robot
                    .control_groups
                    .iter()
                    .any(|control_group| control_group.name == "spare")
                {
                    "bench"
                } else {
                    "pair"
                }
            };
            if robots.len() == 2 {
                return Ok::<_, anyhow::Error>(
                    robots
                        .iter()
                        .map(|robot| {
                            (
                                controller(robot).to_owned(),
                                format!("{root}/v1/robots/{}", robot.id),
                            )
                        })
                        .collect(),
                );
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("Waiting for the robot catalog")?
}

fn stand_in(offset: f64) -> Value {
    json!({"source": "profile", "profile": "so101-sim-only-no-real-arm", "profile_control_group": "arm",
        "base_pose": {"position_meters":[0.0,offset,0.0], "yaw_radians":0.0}})
}

// WHY: A saved port means bench publishes a USB camera instead of an external stream.
fn register_shared_camera(database_path: &Path) -> Result<()> {
    use rusqlite::OptionalExtension;
    let mut database = crate::controller_records::database(database_path)?;
    let transaction = database.transaction()?;
    let port: Option<String> = transaction
        .query_row(
            "SELECT revision_record ->> '$.configuration.cameras.overview.port'
             FROM rua_group_configurations WHERE controller_id = 'bench'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let publisher = match port {
        Some(port) => json!({"kind": "usb", "controller": "bench", "port": port}),
        None => json!({"kind": "external", "controller": "bench"}),
    };
    let id = "f5c48248-c300-5b3b-bcdf-dffe6565de99";
    let revision = json!({
        "id": id,
        "revision": 1,
        "camera": {"name": "overview", "publisher": publisher, "robots": ["bench", "pair"]}
    });
    transaction.execute(
        "INSERT INTO rua_camera_revisions (camera_id, revision, record) VALUES (?1, 1, ?2)",
        rusqlite::params![id, revision.to_string()],
    )?;
    transaction.execute(
        "INSERT INTO rua_cameras (camera_id, revision, name) VALUES (?1, 1, 'overview')",
        [id],
    )?;
    transaction.commit()?;
    Ok(())
}

impl Server {
    async fn start(directory: &Path, remote: Option<std::net::SocketAddr>) -> Result<Self> {
        Self::configured(directory, &directory.join("rua.sqlite3"), remote, false).await
    }

    async fn configured(
        directory: &Path,
        database_path: &Path,
        remote: Option<std::net::SocketAddr>,
        require_membership: bool,
    ) -> Result<Self> {
        Self::configured_with_camera_catalog(
            directory,
            database_path,
            remote,
            require_membership,
            false,
            None,
        )
        .await
    }

    async fn configured_with_camera_catalog(
        directory: &Path,
        database_path: &Path,
        remote: Option<std::net::SocketAddr>,
        require_membership: bool,
        shared_camera: bool,
        reserved_media_address: Option<std::net::SocketAddr>,
    ) -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let media = TcpListener::bind("127.0.0.1:0").await?;
        let other_media = TcpListener::bind("127.0.0.1:0").await?;
        let media_address = reserved_media_address.unwrap_or(media.local_addr()?);
        let mut controllers = json!({
            "pair": {"control_groups":{"left":stand_in(0.2), "right":stand_in(-0.2)},
                "deployment":{"mode":"stand_in"},
                "media_address":media_address, "cameras":{"offline_camera":"/dev/video99"}},
            "bench": {"control_groups":{"spare":stand_in(0.0)}, "deployment":{"mode":"stand_in"},
                "media_address":other_media.local_addr()?},
        });
        let settings = directory.join("server.json");
        std::fs::write(&settings, b"{}")?;
        let mut command = if shared_camera {
            register_shared_camera(database_path)?;
            let mut command = server_command_with_media(&root, directory, database_path);
            command
                .arg("--no-recording")
                .env("LIVEKIT_URL", "http://127.0.0.1:1")
                .env("LIVEKIT_API_KEY", "fixture-key")
                .env("LIVEKIT_API_SECRET", "fixture-secret");
            command
        } else {
            server_command(&root, directory, database_path)
        };
        if let Some(address) = remote {
            let fixtures = root.join("server/tests/fixtures");
            std::fs::write(
                &settings,
                serde_json::to_vec(&json!({"files_directory": fixtures}))?,
            )?;
            controllers["pair"]["deployment"] = json!({
                "mode":"remote", "address":address,
                "tls_certificate":"controller-loopback-test-cert.pem",
                "tls_key":"controller-loopback-test-key.pem"
            });
            command.env(
                "RUA_CONTROLLER_ROOT_KEY",
                hex::encode((0u8..32).collect::<Vec<_>>()),
            );
        }
        crate::controller_records::write(database_path, &controllers)?;
        command.arg("--config").arg(&settings);
        let token = Uuid::new_v4().to_string();
        let mut child = command
            .env("RUA_MANAGEMENT_TOKEN", &token)
            .env(
                "RUA_REQUIRE_CONTROLLER_MEMBERSHIP",
                require_membership.to_string(),
            )
            .env("HEBBIAN_MEDIA", directory.join("no-media"))
            .spawn()?;
        let mut stderr =
            BufReader::new(child.stderr.take().context("Missing server stderr")?).lines();
        let root = wait_for_http_address(&mut stderr).await?;
        if remote.is_none() {
            super::run_controller_service(directory, "pair");
        }
        super::run_controller_service(directory, "bench");
        super::run_controller_service(directory, "extra");
        tokio::spawn(async move {
            while let Ok(Some(line)) = stderr.next_line().await {
                if !line.contains("media companion") {
                    eprintln!("{line}");
                }
            }
        });
        let pair_robot = robot_paths(&root)
            .await?
            .remove("pair")
            .context("Missing the pair robot")?;
        Ok(Self {
            _child: child,
            robot: std::sync::Mutex::new(pair_robot),
            token: token.clone(),
            group: ConfigurationClient::new(&root, "pair", &token)?,
            connection: std::sync::Mutex::default(),
            root,
            http: Client::builder().timeout(STARTUP).build()?,
        })
    }

    async fn connect(&self) -> Result<SessionConnection> {
        self.connect_to(&self.robot()).await
    }

    async fn connect_to(&self, robot: &str) -> Result<SessionConnection> {
        let connected: SessionConnection = self
            .http
            .post(format!("{robot}/session/connect"))
            .json(&json!({"client":"test", "record":false}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let live = format!(
            "{robot}/session/connections/{}/live",
            connected.connection_id
        );
        let http = self.http.clone();
        tokio::spawn(async move {
            while let Ok(mut stream) = http.get(&live).send().await
                && stream.status().is_success()
            {
                while let Ok(Some(_)) = stream.chunk().await {}
            }
        });
        *self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(connected.connection_id.clone());
        Ok(connected)
    }

    async fn assert_active_session(&self, original: &RobotSession) -> Result<()> {
        let current: RobotSession = self
            .http
            .get(self.url("session"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(current.id, original.id);
        assert_eq!(current.phase, SessionPhase::Active);
        Ok(())
    }

    async fn end_session(&self) -> Result<RobotSession> {
        let robot = self.robot();
        let session: RobotSession = self
            .http
            .get(format!("{robot}/session"))
            .send()
            .await?
            .json()
            .await?;
        self.http
            .post(format!("{robot}/session/end"))
            .json(&json!({"session_id":session.id}))
            .send()
            .await?
            .error_for_status()?;
        self.closed_session().await
    }

    async fn closed_session(&self) -> Result<RobotSession> {
        timeout(STARTUP, async {
            loop {
                let session: RobotSession = self
                    .http
                    .get(self.url("session"))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                if matches!(session.phase, SessionPhase::Ended { .. }) {
                    return Ok(session);
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    fn post_work(&self, url: String) -> reqwest::RequestBuilder {
        let request = self.http.post(url);
        match &*self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Some(id) => request.header("x-rua-connection", id.as_str()),
            None => request,
        }
    }

    fn robot(&self) -> String {
        self.robot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn follow_robot(&self) -> Result<()> {
        if let Some(robot) = robot_paths(&self.root).await?.remove("pair") {
            *self
                .robot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = robot;
        }
        Ok(())
    }

    fn url(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.robot())
    }

    fn operator_url(&self, suffix: &str) -> String {
        format!("{}/v1/controllers/pair/{suffix}", self.root)
    }

    // WHY: A changed setup is a new robot. A client that gets 410 lists the
    // robots again and continues with the controller's current one.
    async fn get(&self, suffix: &str) -> Result<Value> {
        let mut response = self.http.get(self.url(suffix)).send().await?;
        if response.status() == StatusCode::GONE {
            self.follow_robot().await?;
            response = self.http.get(self.url(suffix)).send().await?;
        }
        Ok(response.error_for_status()?.json().await?)
    }

    async fn stream(&self, suffix: &str) -> Result<Response> {
        timeout(STARTUP, async {
            loop {
                let mut stream = self.http.get(self.url(suffix)).send().await?;
                if stream.status() != StatusCode::SERVICE_UNAVAILABLE {
                    stream = stream.error_for_status()?;
                    assert!(stream.chunk().await?.is_some());
                    return Ok(stream);
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await?
    }

    async fn ready(&self, expected: &[&str]) -> Result<ConfigurationStatus> {
        timeout(STARTUP, async {
            loop {
                let status = self.group.status().await?;
                if matches!(status.controller, ControllerStatus::Online)
                    && status.active_control_groups == expected
                    && status.configuration_id.is_some()
                    && expected.iter().all(|control_group| {
                        status.control_group_modes.get(*control_group)
                            == Some(&ControlGroupMode::Disabled)
                            && status
                                .feedback_age_ms
                                .get(*control_group)
                                .is_some_and(|age| {
                                    Duration::from_millis(*age)
                                        <= hebbian_contracts::MAX_LIVE_FEEDBACK_AGE
                                })
                    })
                {
                    self.follow_robot().await?;
                    return Ok(status);
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .context("Waiting for the assigned controller")?
    }

    async fn control(&self, command: &str, instance: &Value) -> Result<Response> {
        self.control_with_id(command, instance, Uuid::new_v4())
            .await
    }

    async fn control_with_id(
        &self,
        command: &str,
        instance: &Value,
        operation_id: Uuid,
    ) -> Result<Response> {
        Ok(self
            .post_work(self.url("commands"))
            .json(&json!({
                "operation_id":operation_id, "server_instance_id":instance["id"],
                "control_group":"left", "command":command_body(command),
            }))
            .send()
            .await?)
    }

    fn rehome(&self, instance: &Value, cameras: &[&str]) -> reqwest::RequestBuilder {
        self.post_work(self.url("job-runs")).json(&json!({
            "request_id":Uuid::new_v4(),
            "server_instance_id":instance["id"],
            "purpose":"Rehome the simulated left arm",
            "required_cameras":cameras,
            "program":{"kind":"source","job":{"steps":[{"control_groups":{"left":{"kind":"rehome"}}}]}},
        }))
    }

    async fn wait_mode(&self, mode: ControlGroupMode) -> Result<()> {
        timeout(STARTUP, async {
            loop {
                let state: RobotState = self
                    .http
                    .get(self.url("state"))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                if state
                    .control_groups
                    .iter()
                    .any(|sample| sample.control_group == "left" && sample.mode == mode)
                {
                    return Ok(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }
}

async fn assert_single_control_group_discovery(server: &Server) -> Result<()> {
    let state = server
        .http
        .get(server.url("state"))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(state.headers()["x-rua-controller-revision"], "2");
    let state: RobotState = state.json().await?;
    assert_eq!(
        state
            .control_groups
            .iter()
            .map(|sample| sample.control_group.as_str())
            .collect::<Vec<_>>(),
        ["left"]
    );
    let outdated_revision = server
        .http
        .get(server.url("state"))
        .header("x-rua-expected-controller-revision", "1")
        .send()
        .await?;
    assert_eq!(outdated_revision.status(), StatusCode::CONFLICT);
    let stale_membership = server
        .http
        .get(server.operator_url("configuration"))
        .bearer_auth(&server.token)
        .header("x-rua-expected-control-groups", r#"["left"]"#)
        .send()
        .await?;
    assert_eq!(stale_membership.status(), StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test]
async fn switch_retires_only_the_selected_group_and_keeps_history() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let first = server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    let bench = robot_paths(&server.root)
        .await?
        .remove("bench")
        .context("Missing the bench robot")?;
    let bench_instance: Value = server
        .http
        .get(format!("{bench}/instance"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    server
        .http
        .post(server.url("history/events"))
        .json(&json!({
            "event_id":"start", "task_id":"before", "occurred_unix_nano":"1",
            "event":{"kind":"task_started","description":"before switch"}
        }))
        .send()
        .await?
        .error_for_status()?;
    let streams = [
        server.stream("events").await?,
        server.stream("history/changes").await?,
    ];
    let pair = first.desired.configuration;
    let mut single = pair.clone();
    single.control_groups.remove("right");
    let plan = server.group.plan(single).await?;
    let changed = server.group.apply(&plan, CONFIRMED, None).await?;
    assert_eq!(changed.revision, 2);
    timeout(Duration::from_secs(3), async {
        for mut stream in streams {
            while stream.chunk().await?.is_some() {}
        }
        Ok::<_, reqwest::Error>(())
    })
    .await??;
    let active = server.ready(&["left"]).await?;
    assert_ne!(active.configuration_id, first.configuration_id);
    assert_eq!(active.provisioned_control_groups, ["left", "right"]);
    assert_eq!(server.group.apply(&plan, CONFIRMED, None).await?, changed);
    assert_eq!(
        server.control("enable", &instance).await?.status(),
        StatusCode::CONFLICT
    );
    assert_single_control_group_discovery(&server).await?;
    let verified = server.group.verify(2, None).await?;
    assert_eq!(verified.verified_revision, Some(2));
    let history: Value = server
        .http
        .post(server.url("history/search"))
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(history["tasks"][0]["task_id"], "before");
    let return_plan = server.group.plan(pair).await?;
    server.group.apply(&return_plan, CONFIRMED, None).await?;
    let restored = server.ready(&["left", "right"]).await?;
    assert_eq!(restored.configuration_id, first.configuration_id);
    assert_ne!(server.get("instance").await?, instance);
    assert_eq!(
        server
            .http
            .get(format!("{bench}/instance"))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?,
        bench_instance
    );
    Ok(())
}

#[tokio::test]
async fn camera_edits_keep_an_enabled_controller_attached() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let initial = server.ready(&["left", "right"]).await?;
    server.connect().await?;
    set_pair_mode(&server, "enable", ControlGroupMode::Holding).await?;
    server.end_session().await?;

    let mut target = initial.desired.configuration.clone();
    assert!(target.cameras.remove("offline_camera").is_some());
    let plan = server.group.plan(target).await?;
    let applied = server.group.apply(&plan, CONFIRMED, None).await?;
    let resumed = wait_pair(&server, ControlGroupMode::Holding).await?;
    assert_eq!(resumed.configuration_id, initial.configuration_id);
    assert_eq!(resumed.applied_revision, Some(applied.revision));

    let plan = server.group.plan(initial.desired.configuration).await?;
    server.group.apply(&plan, CONFIRMED, None).await?;
    let restored = wait_pair(&server, ControlGroupMode::Holding).await?;
    assert_eq!(restored.configuration_id, initial.configuration_id);
    set_pair_mode(&server, "disable_immediately", ControlGroupMode::Disabled).await?;
    Ok(())
}

#[tokio::test]
async fn shared_camera_with_a_persisted_port_mounts_on_startup() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database_path = directory.path().join("rua.sqlite3");
    let revision = json!({
        "revision": 1,
        "verified_revision": null,
        "verified_configuration": null,
        "configuration": {
            "host": "camera-host",
            "control_groups": {"spare": {}},
            "cameras": {"overview": {"port": "usb-overview"}}
        }
    });
    // WHY: The camera binding was added by the operator after provisioning the arm.
    let baseline = json!({"control_groups": {"spare": {}}});
    crate::controller_records::database(&database_path)?.execute(
        "INSERT INTO rua_group_configurations (controller_id, revision_record, baseline)
         VALUES ('bench', ?1, ?2)",
        rusqlite::params![revision.to_string(), baseline.to_string()],
    )?;
    let server = Server::configured_with_camera_catalog(
        directory.path(),
        &database_path,
        None,
        false,
        true,
        None,
    )
    .await?;
    let publisher = ConfigurationClient::new(&server.root, "bench", &server.token)?;
    assert_eq!(
        publisher.read().await?.configuration.cameras["overview"]
            .port
            .as_deref(),
        Some("usb-overview"),
    );
    assert_eq!(
        server.get("media/shared-cameras").await?,
        json!(["overview"])
    );
    Ok(())
}

#[tokio::test]
async fn camera_links_and_publisher_moves_apply_live_without_restarting_the_controller()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let server = Server::configured_with_camera_catalog(
        directory.path(),
        &directory.path().join("rua.sqlite3"),
        None,
        false,
        true,
        None,
    )
    .await?;
    let ready = server.ready(&["left", "right"]).await?;
    server.connect().await?;
    set_pair_mode(&server, "enable", ControlGroupMode::Holding).await?;
    server.end_session().await?;

    let cameras = format!("{}/v1/cameras", server.root);
    let listed: Vec<Value> = server
        .http
        .get(&cameras)
        .bearer_auth(&server.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let [imported] = listed.as_slice() else {
        anyhow::bail!("Expected the shared camera to be imported: {listed:?}");
    };
    assert_eq!(imported["camera"]["publisher"]["controller"], "bench");
    let camera_url = format!(
        "{cameras}/{}",
        imported["id"].as_str().context("Missing ID")?
    );
    let publish = || async {
        Ok::<_, anyhow::Error>(
            server
                .http
                .post(server.url("media/camera-publish-token"))
                .json(&json!({"name": "overview"}))
                .send()
                .await?
                .status(),
        )
    };
    assert_eq!(publish().await?, reqwest::StatusCode::FORBIDDEN);

    let mut unlinked = imported["camera"].clone();
    unlinked["robots"] = json!([]);
    let mut moved = imported["camera"].clone();
    moved["publisher"] = json!({"kind": "external", "controller": "pair"});
    for (revision, camera, names, pair_publishes) in [
        (1, unlinked, json!([]), None),
        (2, moved, json!(["overview"]), Some(true)),
    ] {
        server
            .http
            .put(&camera_url)
            .bearer_auth(&server.token)
            .header("If-Match", format!("\"{revision}\""))
            .json(&camera)
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(server.get("media/shared-cameras").await?, names);
        // WHY: Without a grant, a name falls back to the controller's own room, so
        // only a granted camera says who may publish into the shared room.
        if let Some(allowed) = pair_publishes {
            assert_eq!(publish().await? != reqwest::StatusCode::FORBIDDEN, allowed);
        }
        let current = wait_pair(&server, ControlGroupMode::Holding).await?;
        assert_eq!(current.configuration_id, ready.configuration_id);
    }
    set_pair_mode(&server, "disable_immediately", ControlGroupMode::Disabled).await?;
    Ok(())
}

#[tokio::test]
async fn maintenance_is_authorized_conditional_and_excludes_new_work() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let first = server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    let mut target = first.desired.configuration;
    target.control_groups.remove("right");
    let put = || {
        server
            .http
            .put(server.operator_url("configuration"))
            .json(&target)
    };
    assert_eq!(put().send().await?.status(), StatusCode::UNAUTHORIZED);
    for (etag, expected) in [
        (None, StatusCode::PRECONDITION_REQUIRED),
        (Some("W/\"1\""), StatusCode::BAD_REQUEST),
        (Some("*"), StatusCode::BAD_REQUEST),
        (Some("\"9\""), StatusCode::PRECONDITION_FAILED),
    ] {
        let mut edit = put().bearer_auth(&server.token);
        if let Some(etag) = etag {
            edit = edit.header("If-Match", etag);
        }
        let response = edit.send().await?;
        assert_eq!(response.status(), expected);
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
    }
    server.connect().await?;
    server
        .control("enable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Holding).await?;
    assert_eq!(
        server.group.status().await?.control_group_modes["left"],
        ControlGroupMode::Holding
    );
    assert!(server.group.reserve(1).await.is_err());
    let plan = server.group.plan(target).await?;
    assert!(server.group.apply(&plan, CONFIRMED, None).await.is_err());
    assert_eq!(server.group.read().await?.revision, 1);
    server
        .control("disable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Disabled).await?;
    server.end_session().await?;
    let held = server.group.reserve(1).await?;
    assert!(
        server
            .group
            .status_in_maintenance(&held)
            .await?
            .maintenance_remaining_seconds
            .is_some()
    );
    for command in ["enable", "approve_recovery"] {
        assert_eq!(
            server.control(command, &instance).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let blocked = server.rehome(&instance, &[]).send().await?;
    assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(blocked.text().await?.contains("reserved for maintenance"));
    server
        .control("disable", &instance)
        .await?
        .error_for_status()?;
    assert!(server.group.reserve(1).await.is_err());
    assert!(server.group.apply(&plan, CONFIRMED, None).await.is_err());
    let applied = server.group.apply(&plan, CONFIRMED, Some(&held)).await?;
    server.ready(&["left"]).await?;
    server.group.verify(applied.revision, Some(&held)).await?;
    server.group.release(applied.revision, &held).await?;
    assert!(matches!(
        server.group.status_in_maintenance(&held).await,
        Err(hebbian_rua::Error::Http { status: 409, .. })
    ));
    assert!(
        server
            .group
            .status()
            .await?
            .maintenance_remaining_seconds
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn the_last_client_to_leave_ends_the_session() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let ready = server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    let refused = server.control("enable", &instance).await?;
    assert!(!refused.text().await?.contains("accepted"));

    let first = server.connect().await?;
    let second = server.connect().await?;
    assert!(first.started);
    assert!(!second.started);
    assert_eq!(first.session.id, second.session.id);
    assert_eq!(first.session.devices.len(), 3);
    server
        .control("enable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Holding).await?;

    let mut target = ready.desired.configuration;
    target.control_groups.remove("right");
    let refused = server.group.plan(target.clone()).await;
    let refused = match refused {
        Ok(plan) => server.group.apply(&plan, CONFIRMED, None).await.err(),
        Err(error) => Some(error),
    }
    .context("A configuration change was accepted during a session")?;
    assert!(
        refused.to_string().contains("rua disconnect --all"),
        "{refused}"
    );

    let disconnect = |connection: ConnectionId| {
        server
            .http
            .post(server.url("session/disconnect"))
            .json(&json!({"connection_id":connection}))
            .send()
    };
    let remaining: RobotSession = disconnect(second.connection_id).await?.json().await?;
    assert_eq!(remaining.phase, SessionPhase::Active);
    disconnect(first.connection_id).await?.error_for_status()?;
    let ended = server.closed_session().await?;
    assert!(matches!(
        ended.phase,
        SessionPhase::Ended {
            reason: SessionEndReason::LastClientLeft,
            ..
        }
    ));

    // INVARIANT: Ending a session keeps the control group's torque, and disabling needs no session.
    server.wait_mode(ControlGroupMode::Holding).await?;
    let rehome = server.rehome(&instance, &[]).send().await?;
    assert_eq!(rehome.status(), StatusCode::CONFLICT);
    server
        .control("disable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Disabled).await?;

    let stored: Value = server
        .http
        .post(server.url("session/search"))
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(stored["sessions"], json!([ended]));
    let returned_home: Value = server
        .http
        .post(server.url("history/search"))
        .json(&json!({"session_ids":[ended.id]}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(returned_home["jobs"], json!([]));
    Ok(())
}

fn save_recording(directory: &Path, history: &rusqlite::Connection, session: &Value) -> Result<()> {
    history.execute(
        "INSERT INTO sessions
         (session_id, started_unix_nano, confirmed_unix_nano, ended_unix_nano, session, accounts)
         SELECT ?1, started_unix_nano - 1, confirmed_unix_nano, ended_unix_nano, ?2, accounts
         FROM sessions LIMIT 1",
        rusqlite::params![session["id"].as_str(), session.to_string()],
    )?;
    let name = session["recording"].as_str().context("Missing recording")?;
    let recording = directory.join(name);
    std::fs::create_dir_all(&recording)?;
    std::fs::write(recording.join("recording.mcap"), name)?;
    Ok(())
}

#[tokio::test]
async fn only_the_workspace_that_ran_a_session_can_download_its_recording() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    server.ready(&["left", "right"]).await?;
    server.connect().await?;
    let unrecorded = server.end_session().await?;
    let folder = recordings_folder(temporary.path());
    let history = rusqlite::Connection::open(folder.join("history.sqlite3"))?;
    let saved = |id: &str, recording: &str, workspace: Option<&str>, phase: Value| {
        let mut session = serde_json::to_value(&unrecorded)?;
        session["id"] = json!(id);
        session["recording"] = json!(recording);
        session["phase"] = phase;
        if let Some(workspace) = workspace {
            session["workspace_id"] = json!(workspace);
        }
        save_recording(&folder, &history, &session)
    };
    let ended = serde_json::to_value(&unrecorded.phase)?;
    let own = "10000000-0000-4000-8000-000000000001";
    let earlier_workspace = "10000000-0000-4000-8000-000000000002";
    let active = "10000000-0000-4000-8000-000000000003";
    saved(own, "own", None, ended.clone())?;
    saved(earlier_workspace, "elsewhere", Some("another-lab"), ended)?;
    saved(active, "unfinished", None, json!({"state":"active"}))?;

    let listed = server.get("session-recordings").await?;
    let listed = listed["recordings"].as_array().context("No recordings")?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["session_id"], own);
    assert_eq!(listed[0]["size_bytes"], 3);

    let link = |session: &str| {
        server
            .http
            .get(server.url(&format!("session-recordings/{session}/download-link")))
            .send()
    };
    for refused in [earlier_workspace, active, unrecorded.id.as_str()] {
        assert_eq!(link(refused).await?.status(), StatusCode::NOT_FOUND);
    }
    let link: Value = link(own).await?.error_for_status()?.json().await?;
    let path = link["path"].as_str().context("Missing link")?;
    let download = |path: &str| server.http.get(format!("{}{path}", server.root));

    let named = format!("{path}?filename=left-arm-2026-12-17-1420.mcap");
    let response = download(&named).send().await?.error_for_status()?;
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"left-arm-2026-12-17-1420.mcap\""
    );
    assert_eq!(response.text().await?, "own");
    let resumed = download(path).header("range", "bytes=1-").send().await?;
    assert_eq!(resumed.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resumed.text().await?, "wn");

    for unsafe_name in ["a%22b.mcap", "..%2Fa.mcap", "page.html"] {
        let refused = download(&format!("{path}?filename={unsafe_name}"));
        assert_eq!(refused.send().await?.status(), StatusCode::BAD_REQUEST);
    }
    let invented = format!("/v1/recording-downloads/{}", Uuid::new_v4().simple());
    for invalid in [invented.as_str(), "/v1/recording-downloads/own"] {
        assert_eq!(
            download(invalid).send().await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}

#[tokio::test]
async fn ending_a_session_lets_its_job_finish() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    let robot = server.robot();
    let job = start_slow_move(&server, &robot, &instance, "left").await?;
    let session: RobotSession = serde_json::from_value(server.get("session").await?)?;
    server
        .http
        .post(server.url("session/end"))
        .json(&json!({"session_id":session.id}))
        .send()
        .await?
        .error_for_status()?;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(
        job_phase(&server, &robot, &job).await?,
        (StatusCode::OK, json!("running"))
    );
    let ending: RobotSession = serde_json::from_value(server.get("session").await?)?;
    assert!(matches!(ending.phase, SessionPhase::Ending { .. }));
    assert_eq!(
        server.rehome(&instance, &[]).send().await?.status(),
        StatusCode::CONFLICT
    );
    server
        .control("stop", &instance)
        .await?
        .error_for_status()?;
    server.closed_session().await?;
    Ok(())
}

#[tokio::test]
async fn retained_control_ids_replay_or_conflict_before_new_work_checks() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    server.connect().await?;
    let id = Uuid::new_v4();
    let enable = || server.control_with_id("enable", &instance, id);
    let accepted = enable().await?.error_for_status()?.json::<Value>().await?;
    assert_eq!(accepted["status"], "accepted");
    server.wait_mode(ControlGroupMode::Holding).await?;
    server
        .control("disable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Disabled).await?;
    server.end_session().await?;
    let reservation = server.group.reserve(1).await?;
    assert_eq!(
        enable().await?.error_for_status()?.json::<Value>().await?,
        accepted
    );
    assert_eq!(
        server
            .control_with_id("approve_recovery", &instance, id)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        server.control("enable", &instance).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        server
            .group
            .status_in_maintenance(&reservation)
            .await?
            .control_group_modes["left"],
        ControlGroupMode::Disabled
    );
    Ok(())
}

#[tokio::test]
async fn a_stop_invalidates_a_job_waiting_on_camera_preflight() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let media = TcpListener::bind("127.0.0.1:0").await?;
    let server = Server::configured_with_camera_catalog(
        temporary.path(),
        &temporary.path().join("rua.sqlite3"),
        None,
        false,
        false,
        Some(media.local_addr()?),
    )
    .await?;
    // WHY: ready() also queries /cameras. Serve those requests immediately so a queued
    // health check cannot signal that the job has reached preflight.
    let (pause, paused) = tokio::sync::watch::channel(false);
    let pending = std::sync::Arc::new(tokio::sync::Notify::new());
    let resume = std::sync::Arc::new(tokio::sync::Notify::new());
    let inventory = {
        let pending = pending.clone();
        let resume = resume.clone();
        axum::Router::new().route(
            "/cameras",
            axum::routing::get(move || {
                let pending = pending.clone();
                let resume = resume.clone();
                let wait = *paused.borrow();
                async move {
                    if wait {
                        pending.notify_one();
                        resume.notified().await;
                    }
                    axum::Json(json!([{"name":"wrist","available":true}]))
                }
            }),
        )
    };
    let media = tokio::spawn(async move { axum::serve(media, inventory).await });
    server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    server.connect().await?;
    server
        .control("enable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Holding).await?;

    pause.send_replace(true);
    let job = tokio::spawn(server.rehome(&instance, &["wrist"]).send());
    timeout(STARTUP, pending.notified()).await?;
    server
        .control("stop", &instance)
        .await?
        .error_for_status()?;
    resume.notify_one();
    let result = job.await??;
    assert_eq!(result.status(), StatusCode::CONFLICT);
    assert!(result.text().await?.contains("superseded by a stop"));
    media.abort();
    server.wait_mode(ControlGroupMode::Holding).await?;
    Ok(())
}

#[tokio::test]
async fn losing_the_database_does_not_create_an_empty_fleet() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let initial = server.ready(&["left", "right"]).await?;
    let database = temporary.path().join("rua.sqlite3");
    let unavailable = temporary.path().join("unavailable");
    std::fs::rename(&database, &unavailable)?;
    assert!(server.group.read().await.is_err());
    assert_eq!(
        server
            .http
            .get(format!("{}/v1/robots", server.root))
            .send()
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(!database.exists());
    std::fs::rename(unavailable, database)?;
    assert_eq!(server.group.status().await?.desired, initial.desired);
    Ok(())
}

#[tokio::test]
async fn failing_configuration_reads_do_not_block_stop_and_disable() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    server.ready(&["left", "right"]).await?;
    let instance = server.get("instance").await?;
    server.connect().await?;
    server
        .control("enable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Holding).await?;
    // WHY: Keep workspace authorization available while only configuration reads fail.
    let database = rusqlite::Connection::open(temporary.path().join("rua.sqlite3"))?;
    database.execute(
        "ALTER TABLE rua_group_configurations RENAME TO unavailable",
        [],
    )?;
    assert!(server.group.read().await.is_err());
    assert_eq!(
        server.rehome(&instance, &[]).send().await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // WHY: Without its configuration the server cannot confirm that it may move the control group.
    for command in ["stop", "disable_immediately"] {
        server
            .control(command, &instance)
            .await?
            .error_for_status()?;
    }
    server.wait_mode(ControlGroupMode::Disabled).await?;
    assert_eq!(
        server.control("enable", &instance).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    database.execute(
        "ALTER TABLE unavailable RENAME TO rua_group_configurations",
        [],
    )?;
    drop(database);
    server.connect().await?;
    server
        .control("enable", &instance)
        .await?
        .error_for_status()?;
    server.wait_mode(ControlGroupMode::Holding).await?;
    Ok(())
}

#[tokio::test]
async fn a_gateway_requires_the_full_provisioned_membership_and_a_separate_operator() -> Result<()>
{
    let temporary = tempfile::tempdir()?;
    let server = Server::configured(
        temporary.path(),
        &temporary.path().join("rua.sqlite3"),
        None,
        true,
    )
    .await?;
    let management = || server.http.get(server.operator_url("configuration"));
    let canonical = || management().bearer_auth(&server.token);
    let header = "x-rua-expected-control-groups";
    let provisioned = r#"["left","right"]"#;
    for unauthorized in [
        management().header(header, provisioned),
        management()
            .header(header, provisioned)
            .bearer_auth(Uuid::new_v4()),
    ] {
        assert_eq!(
            unauthorized.send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for rejected in [
        canonical(),
        canonical().header(header, r#"["left"]"#),
        canonical().header(header, r#"["left","right","right"]"#),
        canonical()
            .header(header, provisioned)
            .header(header, provisioned),
    ] {
        assert_eq!(rejected.send().await?.status(), StatusCode::CONFLICT);
    }
    let response = canonical()
        .header(header, provisioned)
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.headers()["etag"], "\"1\"");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let desired = response.json::<Value>().await?;
    assert_eq!(desired["revision"], 1);
    assert!(desired.get("verified_revision").is_none());
    server
        .http
        .get(format!("{}/health", server.root))
        .send()
        .await?
        .error_for_status()?;
    for hidden in [
        "instance",
        "state",
        "groups/pair/configuration",
        "groups/pair/state",
        "groups/pair/instance",
        "v1/arms",
        "v1/controllers",
    ] {
        assert_eq!(
            server
                .http
                .get(format!("{}/{hidden}", server.root))
                .bearer_auth(&server.token)
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND,
            "{hidden}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_interrupted_assignment_cannot_keep_the_session_when_the_original_layout_returns()
-> Result<()> {
    let temporary = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let database_path = temporary.path().join("rua.sqlite3");
    let original = Server::configured(temporary.path(), &database_path, None, false).await?;
    let pair = original
        .ready(&["left", "right"])
        .await?
        .desired
        .configuration;
    let old_instance = original.get("instance").await?;
    let writer = Server::configured(other.path(), &database_path, None, false).await?;
    writer.ready(&["left", "right"]).await?;
    let mut single = pair.clone();
    single.control_groups.remove("right");
    let change = writer.group.plan(single).await?;
    writer.group.apply(&change, CONFIRMED, None).await?;
    // INVARIANT: A participant cannot depend on an operator reading status
    // first to revoke the previous assignment.
    assert_eq!(
        original.control("enable", &old_instance).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    for request in [
        original.rehome(&old_instance, &[]),
        original.http.get(original.url("media/access-token")),
    ] {
        assert_eq!(
            request.send().await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    writer.ready(&["left"]).await?;
    let stale = original.group.status().await?;
    assert_eq!(stale.desired.revision, 2);
    assert_eq!(stale.applied_revision, Some(1));
    assert!(original.group.verify(2, None).await.is_err());
    let restore = writer.group.plan(pair.clone()).await?;
    writer.group.apply(&restore, CONFIRMED, None).await?;
    let refresh = original.group.plan(pair).await?;
    let reconciled = original.group.apply(&refresh, CONFIRMED, None).await?;
    assert_eq!(reconciled.revision, 3);
    let active = original.ready(&["left", "right"]).await?;
    assert_eq!(active.applied_revision, Some(3));
    assert_ne!(original.get("instance").await?, old_instance);
    assert_eq!(
        original.control("enable", &old_instance).await?.status(),
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn an_idle_peer_retires_streams_after_a_shared_assignment_changes() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let database_path = temporary.path().join("rua.sqlite3");
    let original = Server::configured(temporary.path(), &database_path, None, false).await?;
    let mut single = original
        .ready(&["left", "right"])
        .await?
        .desired
        .configuration;
    let writer = Server::configured(other.path(), &database_path, None, false).await?;
    writer.ready(&["left", "right"]).await?;
    let mut stream = original.stream("events").await?;
    single.control_groups.remove("right");
    let change = writer.group.plan(single).await?;
    writer.group.apply(&change, CONFIRMED, None).await?;
    timeout(Duration::from_secs(10), async {
        while stream.chunk().await?.is_some() {}
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    original.get("recordings").await?;
    Ok(())
}

#[tokio::test]
async fn a_camera_change_can_be_verified_without_live_frames() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let mut desired = server
        .ready(&["left", "right"])
        .await?
        .desired
        .configuration;
    let instance = server.get("instance").await?;
    desired.cameras.insert(
        "wrist".try_into()?,
        hebbian_contracts::CameraBinding {
            port: None,
            placement: None,
        },
    );
    let plan = server.group.plan(desired).await?;
    let committed = server.group.apply(&plan, CONFIRMED, None).await?;
    server.group.verify(committed.revision, None).await?;
    assert_eq!(
        server.group.status().await?.desired.verified_revision,
        Some(committed.revision)
    );
    server.follow_robot().await?;
    assert_eq!(server.get("instance").await?, instance);
    Ok(())
}

fn controller_endpoint(address: std::net::SocketAddr) -> Result<tonic::transport::Endpoint> {
    use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};

    let certificate = Certificate::from_pem(include_bytes!(
        "../fixtures/controller-loopback-test-cert.pem"
    ));
    Ok(
        Endpoint::from_shared(format!("https://localhost:{}", address.port()))?
            .tls_config(ClientTlsConfig::new().ca_certificate(certificate))?,
    )
}

fn recordings_folder(directory: &Path) -> std::path::PathBuf {
    directory.join("recordings/api-groups/recordings/pair")
}

fn lock_history(directory: &Path) -> Result<rusqlite::Connection> {
    let folder = recordings_folder(directory);
    std::fs::create_dir_all(&folder)?;
    let history = rusqlite::Connection::open(folder.join("history.sqlite3"))?;
    // WHY: WAL permits concurrent readers. Hold the initial schema read until
    // the TLS request is waiting, then let the server switch back to WAL.
    history.execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE")?;
    Ok(history)
}

async fn early_manifest(
    address: std::net::SocketAddr,
    credential: &str,
    history: rusqlite::Connection,
) -> Result<Vec<String>> {
    use hebbian_rua_controller_cloud::{
        authenticated_request,
        wire::{ConfigurationRequest, controller_link_client::ControllerLinkClient},
    };

    let endpoint = controller_endpoint(address)?;
    let channel = timeout(STARTUP, async {
        loop {
            if let Ok(channel) = endpoint.connect().await {
                break channel;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    // INVARIANT: Establish one TLS connection and send one RPC before the
    // server can finish mounting history. No request retry hides a refusal.
    let mut controller = ControllerLinkClient::new(channel);
    let request = authenticated_request(ConfigurationRequest {}, credential)?;
    let mut first = Box::pin(controller.get_configuration(request));
    if let Ok(response) = timeout(Duration::from_millis(150), &mut first).await {
        anyhow::bail!(
            "Manifest request completed before history was ready: {:?}",
            response.map(|_| ())
        );
    }
    drop(history);
    let manifest = timeout(STARTUP, first).await??.into_inner();
    Ok(manifest
        .control_groups
        .into_iter()
        .map(|control_group| control_group.name)
        .collect())
}

#[tokio::test]
async fn an_enrolled_controller_waits_for_the_first_installation() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let (server, control_groups) = tokio::try_join!(
        Server::start(directory, Some(address)),
        early_manifest(address, &credential, lock_history(directory)?),
    )?;
    assert_eq!(control_groups, ["left", "right"]);
    assert_eq!(server.group.status().await?.applied_revision, Some(1));
    Ok(())
}

#[tokio::test]
async fn an_aborted_installation_never_gives_a_waiting_controller_its_manifest() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let history = lock_history(directory)?;
    // WHY: A schema that cannot be mounted aborts startup after binding TLS.
    history
        .execute_batch("CREATE TABLE agent_events (unexpected INTEGER); COMMIT; BEGIN EXCLUSIVE")?;
    let (server, manifest) = tokio::join!(
        Server::start(directory, Some(address)),
        early_manifest(address, &credential, history),
    );
    assert!(server.is_err());
    assert!(manifest.unwrap_err().is::<tonic::Status>());
    Ok(())
}

#[tokio::test]
async fn a_controller_cannot_attach_to_a_superseded_peer_with_a_previous_manifest() -> Result<()> {
    use hebbian_rua_controller::controller_transport::ControllerInstanceId;
    use hebbian_rua_controller_cloud::{
        CONFIGURATION_LIMIT, connect_controller, fetch_controller_manifest,
    };

    let temporary = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let database_path = temporary.path().join("rua.sqlite3");
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let _original =
        Server::configured(temporary.path(), &database_path, Some(address), false).await?;
    let endpoint = controller_endpoint(address)?;
    let manifest = fetch_controller_manifest(
        hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
        &credential,
        CONFIGURATION_LIMIT,
    )
    .await?;
    let writer = Server::configured(other.path(), &database_path, None, false).await?;
    let mut single = writer
        .ready(&["left", "right"])
        .await?
        .desired
        .configuration;
    single.control_groups.remove("right");
    let change = writer.group.plan(single).await?;
    writer.group.apply(&change, CONFIRMED, None).await?;
    let rejected = connect_controller(
        endpoint.clone(),
        &credential,
        ControllerInstanceId([3; 16]),
        manifest
            .control_groups
            .into_iter()
            .map(|control_group| control_group.name)
            .collect(),
        Uuid::from_slice(&manifest.configuration_id)?,
    )
    .await
    .err()
    .context("An old assignment accepted a controller")?;
    assert_eq!(
        rejected.downcast::<tonic::Status>()?.code(),
        tonic::Code::Unavailable
    );
    let rejected = fetch_controller_manifest(
        hebbian_rua_controller_cloud::controller_channel(endpoint),
        &credential,
        CONFIGURATION_LIMIT,
    )
    .await
    .unwrap_err();
    assert_eq!(
        rejected.downcast::<tonic::Status>()?.code(),
        tonic::Code::Unavailable
    );
    Ok(())
}

#[tokio::test]
async fn a_controller_waiting_for_feedback_can_be_reconfigured() -> Result<()> {
    use hebbian_rua_controller::controller_transport::ControllerInstanceId;
    use hebbian_rua_controller_cloud::{
        CONFIGURATION_LIMIT, connect_controller, fetch_controller_manifest,
    };

    let temporary = tempfile::tempdir()?;
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let server = Server::start(temporary.path(), Some(address)).await?;
    let endpoint = controller_endpoint(address)?;
    let manifest = fetch_controller_manifest(
        hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
        &credential,
        CONFIGURATION_LIMIT,
    )
    .await?;
    let _connection = connect_controller(
        endpoint,
        &credential,
        ControllerInstanceId([4; 16]),
        manifest
            .control_groups
            .into_iter()
            .map(|control_group| control_group.name)
            .collect(),
        Uuid::from_slice(&manifest.configuration_id)?,
    )
    .await?;
    let mut configuration = server.group.status().await?.desired.configuration;
    configuration.control_groups.remove("right");
    let plan = server.group.plan(configuration).await?;
    let applied = server.group.apply(&plan, CONFIRMED, None).await?;
    assert_eq!(applied.revision, 2);
    assert_eq!(server.group.status().await?.applied_revision, Some(2));
    Ok(())
}

#[tokio::test]
async fn enrolled_controller_fetches_the_new_assignment_over_the_same_tls_endpoint() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let server = Server::start(directory, Some(address)).await?;
    server.group.verify(1, None).await?;
    let maintenance = server.group.reserve(1).await?;
    let connection_file = directory.join("connection.json");
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&connection_file)
        .await?;
    file.write_all(&serde_json::to_vec(&json!({
        "endpoint":format!("https://localhost:{}",address.port()), "credential":credential
    }))?)
    .await?;
    file.flush().await?;
    drop(file);
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
    command
        .current_dir(directory)
        .args(["controller", "--connection-file"])
        .arg(connection_file)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env(
            "SSL_CERT_FILE",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/controller-loopback-test-cert.pem"),
        )
        .env_remove("SSL_CERT_DIR")
        .kill_on_drop(true);
    let mut controller = command.spawn()?;
    let first = server.ready(&["left", "right"]).await?;
    server.group.release(1, &maintenance).await?;
    assert!(first.motor_runtime_id.is_none());
    assert!(
        server
            .group
            .reserve_controller_update(1, Uuid::new_v4())
            .await
            .is_err()
    );
    let mut changed = first.desired.configuration;
    changed.control_groups.remove("right");
    let plan = server.group.plan(changed).await?;
    server.group.apply(&plan, CONFIRMED, None).await?;
    assert_eq!(
        timeout(STARTUP, controller.wait()).await??.code(),
        Some(hebbian_rua_server::controller_process::ENROLLED_CONTROLLER_RETRY)
    );
    let mut controller = command.spawn()?;
    let second = server.ready(&["left"]).await?;
    assert_ne!(first.configuration_id, second.configuration_id);
    assert_eq!(second.applied_revision, Some(2));
    server.group.verify(2, None).await?;
    let pid = controller.id().context("Enrolled supervisor exited")?;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(pid)?),
        nix::sys::signal::Signal::SIGTERM,
    )?;
    assert!(timeout(STARTUP, controller.wait()).await??.success());
    timeout(STARTUP, async {
        loop {
            let status = server.group.status().await?;
            if matches!(status.controller, ControllerStatus::Unavailable { .. })
                && status.feedback_age_ms.is_empty()
            {
                assert!(status.configuration_id.is_none());
                assert_eq!(
                    status.control_group_modes.get("left"),
                    Some(&ControlGroupMode::Disabled)
                );
                assert_eq!(status.control_group_modes.len(), 1);
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    server.group.reserve(2).await?;
    Ok(())
}

#[tokio::test]
async fn interrupted_activation_retries_the_committed_revision_without_incrementing() -> Result<()>
{
    let temporary = tempfile::tempdir()?;
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let server = Server::start(temporary.path(), Some(address)).await?;
    let mut desired = server.group.read().await?.configuration;
    let folder = recordings_folder(temporary.path());
    let saved = temporary.path().join("saved-history");
    std::fs::rename(&folder, &saved)?;
    std::fs::write(&folder, b"unavailable")?;
    desired.control_groups.remove("right");
    let restore = server.group.plan(desired).await?;
    assert!(server.group.apply(&restore, CONFIRMED, None).await.is_err());
    let blocked = server.group.status().await?;
    assert_eq!(blocked.desired.revision, 2);
    assert!(blocked.applied_revision.is_none());
    assert_eq!(
        server
            .post_work(server.url("commands"))
            .json(&json!({}))
            .send()
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::remove_file(&folder)?;
    std::fs::rename(saved, &folder)?;
    let (retry, control_groups) = tokio::join!(
        server.group.apply(&restore, CONFIRMED, None),
        early_manifest(address, &credential, lock_history(temporary.path())?),
    );
    assert_eq!(retry?.revision, 2);
    assert_eq!(control_groups?, ["left"]);
    assert_eq!(server.group.status().await?.applied_revision, Some(2));
    Ok(())
}

fn request_stop(service: &Child) -> Result<()> {
    let pid = service.id().context("Service has already exited")?;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(pid)?),
        nix::sys::signal::Signal::SIGTERM,
    )?;
    Ok(())
}

async fn stop_service(service: &mut Child) -> Result<()> {
    request_stop(service)?;
    assert!(timeout(STARTUP, service.wait()).await??.success());
    Ok(())
}

fn command_body(command: &str) -> Value {
    match command {
        "disable_immediately" => json!({"kind":"disable", "immediately":true}),
        kind => json!({"kind":kind}),
    }
}

async fn set_pair_mode(server: &Server, command: &str, mode: ControlGroupMode) -> Result<()> {
    let instance = server.get("instance").await?;
    for control_group in ["left", "right"] {
        server
            .post_work(server.url("commands"))
            .json(&json!({
                "operation_id":Uuid::new_v4(), "server_instance_id":instance["id"],
                "control_group":control_group, "command":command_body(command),
            }))
            .send()
            .await?
            .error_for_status()?;
    }
    wait_pair(server, mode).await?;
    Ok(())
}

async fn wait_pair(server: &Server, mode: ControlGroupMode) -> Result<ConfigurationStatus> {
    timeout(STARTUP, async {
        loop {
            let status = server.group.status().await?;
            if matches!(status.controller, ControllerStatus::Online)
                && ["left", "right"].iter().all(|control_group| {
                    status.control_group_modes.get(*control_group) == Some(&mode)
                        && status
                            .feedback_age_ms
                            .get(*control_group)
                            .is_some_and(|age| {
                                Duration::from_millis(*age)
                                    <= hebbian_contracts::MAX_LIVE_FEEDBACK_AGE
                            })
                })
            {
                server.follow_robot().await?;
                return Ok(status);
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .with_context(|| format!("Waiting for both control groups to report {mode:?}"))?
}

async fn wait_for_readiness(
    http: &Client,
    address: std::net::SocketAddr,
    expected: StatusCode,
) -> Result<()> {
    timeout(STARTUP, async {
        loop {
            if http
                .get(format!("http://{address}/readyz"))
                .send()
                .await?
                .status()
                == expected
            {
                http.get(format!("http://{address}/livez"))
                    .send()
                    .await?
                    .error_for_status()?;
                return Ok(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?
}

struct SupervisedMotor(Child);

impl Drop for SupervisedMotor {
    fn drop(&mut self) {
        // WHY: Killing the supervisor would orphan the loop in its own process group.
        if self.0.id().is_some() && request_stop(&self.0).is_ok() {
            let deadline = std::time::Instant::now() + STARTUP;
            while matches!(self.0.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

struct SupervisedPair {
    motor_health: std::net::SocketAddr,
    worker_health: std::net::SocketAddr,
    server: Server,
    motor: SupervisedMotor,
    controller: tokio::process::Command,
    endpoint: tonic::transport::Endpoint,
    credential: String,
}

async fn supervised_pair(directory: &Path) -> Result<SupervisedPair> {
    pair_with_gateway(directory, None).await
}

async fn pair_with_gateway(directory: &Path, gateway: Option<u16>) -> Result<SupervisedPair> {
    use std::os::unix::fs::PermissionsExt;
    let private = directory.join("motor");
    std::fs::create_dir(&private)?;
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))?;
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let server = Server::start(directory, Some(address)).await?;
    assert!(
        server
            .group
            .reserve_controller_update(1, Uuid::new_v4())
            .await
            .is_err()
    );
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-server");
    let motor_listener = TcpListener::bind("127.0.0.1:0").await?;
    let worker_listener = TcpListener::bind("127.0.0.1:0").await?;
    let motor_health = motor_listener.local_addr()?;
    let worker_health = worker_listener.local_addr()?;
    drop((motor_listener, worker_listener));
    let motor = SupervisedMotor(
        tokio::process::Command::new(executable)
            .current_dir(directory)
            .args(["motor-runtime", "--health-address"])
            .arg(motor_health.to_string())
            .arg("--directory")
            .arg(&private)
            .spawn()?,
    );
    let mut controller = tokio::process::Command::new(executable);
    controller
        .current_dir(directory)
        .arg("controller")
        .arg("--motor-runtime")
        .arg(&private)
        .arg("--server-endpoint")
        .arg(format!(
            "https://localhost:{}",
            gateway.unwrap_or(address.port())
        ))
        .env("RUA_CONTROLLER_CREDENTIAL", &credential)
        .env(
            "SSL_CERT_FILE",
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/controller-loopback-test-cert.pem"),
        )
        .env_remove("SSL_CERT_DIR")
        .kill_on_drop(true);
    Ok(SupervisedPair {
        motor_health,
        worker_health,
        server,
        motor,
        controller,
        endpoint: controller_endpoint(address)?,
        credential,
    })
}

#[tokio::test]
async fn worker_survives_a_gateway_outage_and_reactivates_the_same_motor() -> Result<()> {
    exercise_gateway_outage(Duration::from_secs(2)).await
}

#[tokio::test]
#[ignore = "wall-clock outage rehearsal"]
async fn worker_recovers_after_five_minutes_offline() -> Result<()> {
    exercise_gateway_outage(Duration::from_mins(5)).await
}

#[tokio::test]
#[ignore = "wall-clock outage rehearsal"]
async fn worker_recovers_after_thirty_seconds_offline() -> Result<()> {
    exercise_gateway_outage(Duration::from_secs(30)).await
}

async fn exercise_gateway_outage(outage: Duration) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let gateway = TcpListener::bind("127.0.0.1:0").await?;
    let port = gateway.local_addr()?.port();
    let SupervisedPair {
        server,
        endpoint,
        mut controller,
        mut motor,
        worker_health,
        ..
    } = pair_with_gateway(directory.path(), Some(port)).await?;
    let origin = endpoint.uri().port_u16().context("Missing origin port")?;
    let forward = |gateway: TcpListener| {
        tokio::spawn(async move {
            let mut streams = tokio::task::JoinSet::new();
            while let Ok((mut downstream, _)) = gateway.accept().await {
                streams.spawn(async move {
                    let mut upstream =
                        tokio::net::TcpStream::connect(("127.0.0.1", origin)).await?;
                    tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await
                });
            }
        })
    };
    let proxy = forward(gateway);
    let mut worker = controller
        .arg("--health-address")
        .arg(worker_health.to_string())
        .spawn()?;
    let initial = server.ready(&["left", "right"]).await?;
    server.connect().await?;
    set_pair_mode(&server, "enable", ControlGroupMode::Holding).await?;
    server.end_session().await?;
    proxy.abort();
    let _ = proxy.await;
    wait_for_readiness(&server.http, worker_health, StatusCode::SERVICE_UNAVAILABLE).await?;
    sleep(outage).await;
    let replacement = forward(TcpListener::bind(("127.0.0.1", port)).await?);
    wait_for_readiness(&server.http, worker_health, StatusCode::OK).await?;
    let resumed = wait_pair(&server, ControlGroupMode::Holding).await?;
    let metrics = server
        .http
        .get(format!("http://{worker_health}/metrics"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(metrics.lines().any(|line| line == "rua_controller_ready 1"));
    assert!(
        metrics
            .lines()
            .any(|line| line == "rua_controller_disconnects_total 1")
    );
    assert!(initial.motor_runtime_id.is_some());
    assert_eq!(initial.motor_runtime_id, resumed.motor_runtime_id);
    server.connect().await?;
    set_pair_mode(&server, "disable_immediately", ControlGroupMode::Disabled).await?;
    stop_service(&mut worker).await?;
    stop_service(&mut motor.0).await?;
    replacement.abort();
    Ok(())
}

#[tokio::test]
async fn healthy_motor_loops_hold_through_a_controller_outage() -> Result<()> {
    use hebbian_rua_controller::controller_transport::ControllerInstanceId;
    use hebbian_rua_controller_cloud::{
        CONFIGURATION_LIMIT, fetch_controller_manifest,
        motor::{attach_motor, motor_enrollment},
        wire::controller_frame,
    };
    let temporary = tempfile::Builder::new().prefix("rua motor ").tempdir()?;
    let SupervisedPair {
        server,
        mut motor,
        mut controller,
        endpoint,
        credential,
        ..
    } = supervised_pair(temporary.path()).await?;
    let mut connection = controller.spawn()?;
    server.ready(&["left", "right"]).await?;
    let original = server.connect().await?.session;
    set_pair_mode(&server, "enable", ControlGroupMode::Holding).await?;
    let socket = temporary.path().join("motor/motor.sock");
    let configuration = fetch_controller_manifest(
        hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
        &credential,
        CONFIGURATION_LIMIT,
    )
    .await?;
    let enrollment = motor_enrollment(&endpoint, &credential);
    let competing = attach_motor(
        &socket,
        ControllerInstanceId(*Uuid::new_v4().as_bytes()),
        configuration.clone(),
        enrollment,
    )
    .await
    .err()
    .context("A second worker displaced the active one")?;
    assert_eq!(
        competing
            .downcast_ref::<tonic::Status>()
            .map(tonic::Status::code),
        Some(tonic::Code::AlreadyExists)
    );
    connection.kill().await?;
    for malformed in [true, false] {
        // WHY: Process exit and stream closure can precede release of the runtime's attachment.
        let instance = ControllerInstanceId(*Uuid::new_v4().as_bytes());
        let mut candidate = timeout(Duration::from_secs(2), async {
            loop {
                match attach_motor(&socket, instance, configuration.clone(), enrollment).await {
                    Err(error)
                        if error
                            .downcast_ref::<tonic::Status>()
                            .is_some_and(|status| status.code() == tonic::Code::AlreadyExists) =>
                    {
                        sleep(Duration::from_millis(20)).await;
                    }
                    result => return result,
                }
            }
        })
        .await
        .context("Motor runtime did not release the previous worker")??;
        let ready = timeout(Duration::from_secs(2), candidate.feedback.message())
            .await??
            .context("No motor readiness")?;
        assert!(matches!(
            ready.message,
            Some(controller_frame::Message::Ready(_))
        ));
        if malformed {
            use hebbian_rua_controller_cloud::wire::{
                MotorInput, ServerFrame, motor_input::Message,
            };
            candidate
                .requests
                .send(MotorInput {
                    message: Some(Message::Server(ServerFrame::default())),
                })
                .await?;
        }
        // WHY: Keep the stream open until the runtime rejects invalid input or
        // expires a silent worker without requiring a client-side disconnect.
        timeout(Duration::from_secs(8), async {
            while let Ok(Some(_)) = candidate.feedback.message().await {}
        })
        .await?;
    }
    assert!(motor.0.try_wait()?.is_none());
    let mut replacement = controller.spawn()?;
    wait_pair(&server, ControlGroupMode::Holding).await?;
    server.assert_active_session(&original).await?;
    stop_service(&mut motor.0).await?;
    stop_service(&mut replacement).await?;
    Ok(())
}

// WHY: The server marks the controller online before the motor receives Activated
// and replaces the previous attachment in its host receipt.
async fn wait_for_motor_receipt(
    path: &Path,
    runtime: Uuid,
    previous: Option<Uuid>,
) -> Result<Uuid> {
    timeout(STARTUP, async {
        loop {
            let contents = std::fs::read_to_string(path)?;
            if let Some((owner, attachment)) = contents.trim().split_once(' ') {
                assert_eq!(Uuid::parse_str(owner)?, runtime);
                let attachment = Uuid::parse_str(attachment)?;
                if Some(attachment) != previous {
                    return Ok(attachment);
                }
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("Waiting for the motor to publish a new attachment")?
}

async fn reject_incompatible_worker(socket: &std::path::Path) -> Result<()> {
    use hebbian_rua_controller_cloud::wire::{
        MotorHello, MotorInput, motor_input::Message, motor_runtime_client::MotorRuntimeClient,
    };
    let mut invalid = MotorRuntimeClient::connect(format!("unix://{}", socket.display())).await?;
    let incompatible = MotorInput {
        message: Some(Message::Hello(MotorHello {
            protocol: u32::MAX,
            ..MotorHello::default()
        })),
    };
    let rejection = invalid
        .attach(tokio_stream::iter([incompatible]))
        .await
        .unwrap_err();
    assert_eq!(rejection.code(), tonic::Code::FailedPrecondition);
    Ok(())
}

#[tokio::test]
async fn controller_update_preserves_the_supervised_pair_and_rejects_configuration_writes()
-> Result<()> {
    let temporary = tempfile::tempdir()?;
    let SupervisedPair {
        server,
        motor_health,
        worker_health,
        mut motor,
        mut controller,
        ..
    } = supervised_pair(temporary.path()).await?;
    controller
        .arg("--health-address")
        .arg(worker_health.to_string());
    let mut first = controller.spawn()?;
    let initial = server.ready(&["left", "right"]).await?;
    for address in [motor_health, worker_health] {
        wait_for_readiness(&server.http, address, StatusCode::OK).await?;
    }
    let original = server.connect().await?.session;
    set_pair_mode(&server, "enable", ControlGroupMode::Holding).await?;
    assert!(server.group.reserve(1).await.is_err());
    let receipt_path = temporary.path().join("motor/motor.lock");
    let public_id = Uuid::parse_str(initial.motor_runtime_id.as_deref().context("runtime")?)?;
    let previous = wait_for_motor_receipt(&receipt_path, public_id, None).await?;
    assert!(
        server
            .group
            .reserve_controller_update(1, public_id)
            .await
            .is_err()
    );
    let reservation = server.group.reserve_controller_update(1, previous).await?;
    let instance = server.get("instance").await?;
    assert_eq!(
        server.rehome(&instance, &[]).send().await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    stop_service(&mut first).await?;
    sleep(Duration::from_secs(17)).await;
    assert!(motor.0.try_wait()?.is_none());
    wait_for_readiness(&server.http, motor_health, StatusCode::SERVICE_UNAVAILABLE).await?;
    server.assert_active_session(&original).await?;
    let offline = server.group.status_in_maintenance(&reservation).await?;
    assert!(!matches!(offline.controller, ControllerStatus::Online));
    // INVARIANT: An invalid candidate must leave the original handoff window open for rollback.
    reject_incompatible_worker(&temporary.path().join("motor/motor.sock")).await?;
    let mut second = controller.spawn()?;
    let resumed = wait_pair(&server, ControlGroupMode::Holding).await?;
    for address in [motor_health, worker_health] {
        wait_for_readiness(&server.http, address, StatusCode::OK).await?;
    }
    server.assert_active_session(&original).await?;
    assert_eq!(initial.configuration_id, resumed.configuration_id);
    assert!(initial.motor_runtime_id.is_some());
    assert_eq!(initial.motor_runtime_id, resumed.motor_runtime_id);
    assert!(
        server
            .group
            .status_for_motor_attachment(&reservation, previous)
            .await
            .is_err()
    );
    let replacement = wait_for_motor_receipt(&receipt_path, public_id, Some(previous)).await?;
    server
        .group
        .status_for_motor_attachment(&reservation, replacement)
        .await?;
    assert!(motor.0.try_wait()?.is_none());
    set_pair_mode(&server, "disable_immediately", ControlGroupMode::Disabled).await?;
    let mut target = resumed.desired.configuration;
    target.control_groups.remove("right");
    let plan = server.group.plan(target).await?;
    assert!(
        server
            .group
            .apply(&plan, CONFIRMED, Some(&reservation))
            .await
            .is_err()
    );
    assert!(server.group.verify(1, Some(&reservation)).await.is_err());
    server.group.release(1, &reservation).await?;
    server.end_session().await?;
    server.group.verify(1, None).await?;
    stop_service(&mut motor.0).await?;
    wait_for_readiness(&server.http, worker_health, StatusCode::SERVICE_UNAVAILABLE).await?;
    stop_service(&mut second).await?;
    Ok(())
}

#[tokio::test]
async fn a_camera_keeps_its_id_and_history_when_its_publisher_moves() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let database_path = temporary.path().join("rua.sqlite3");
    let server = Server::configured(temporary.path(), &database_path, None, false).await?;
    let cameras = format!("{}/v1/cameras", server.root);
    let operator = |request: reqwest::RequestBuilder| request.bearer_auth(&server.token);

    let anonymous = server.http.get(&cameras).send().await?;
    assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);

    let camera = json!({
        "name": "overview",
        "publisher": {"kind": "external", "controller": "bench"},
        "robots": ["pair", "bench"]
    });
    let created: Value = operator(server.http.post(&cameras))
        .json(&camera)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let id = created["id"].as_str().context("Missing camera ID")?;
    let camera_url = format!("{cameras}/{id}");

    let mut moved = camera.clone();
    moved["publisher"] = json!({"kind": "external", "controller": "pair"});
    let saved: Value = operator(server.http.put(&camera_url))
        .header("If-Match", "\"1\"")
        .json(&moved)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(saved["id"], created["id"]);
    assert_eq!(saved["revision"], 2);
    assert_eq!(saved["camera"]["publisher"]["controller"], "pair");

    let stale = operator(server.http.put(&camera_url))
        .header("If-Match", "\"1\"")
        .json(&camera)
        .send()
        .await?;
    assert_eq!(stale.status(), reqwest::StatusCode::PRECONDITION_FAILED);

    let unknown = operator(server.http.post(&cameras))
        .json(&json!({"name": "ghost", "robots": ["missing"]}))
        .send()
        .await?;
    assert_eq!(unknown.status(), reqwest::StatusCode::CONFLICT);

    let chosen = format!("{cameras}/7d6c3a52-2f0e-4b8c-9a51-0c7e2b9f4e11");
    for expected_status in [
        reqwest::StatusCode::OK,
        reqwest::StatusCode::PRECONDITION_FAILED,
    ] {
        let created = operator(server.http.put(&chosen))
            .header("If-None-Match", "*")
            .json(&json!({"name": "side", "robots": ["pair"]}))
            .send()
            .await?;
        assert_eq!(created.status(), expected_status);
    }

    let first: Value = operator(server.http.get(format!("{camera_url}/revisions/1")))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(first["camera"]["publisher"]["controller"], "bench");
    let listed: Vec<Value> = operator(server.http.get(&cameras))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&saved));
    Ok(())
}

#[tokio::test]
async fn a_camera_edit_waits_for_a_controller_in_maintenance() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let server = Server::configured_with_camera_catalog(
        directory.path(),
        &directory.path().join("rua.sqlite3"),
        None,
        false,
        true,
        None,
    )
    .await?;
    let ready = server.ready(&["left", "right"]).await?;
    let _held = server.group.reserve(ready.desired.revision).await?;
    let cameras = format!("{}/v1/cameras", server.root);
    let listed: Vec<Value> = server
        .http
        .get(&cameras)
        .bearer_auth(&server.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let imported = listed.first().context("Missing the imported camera")?;
    let mut unlinked = imported["camera"].clone();
    unlinked["robots"] = json!([]);
    let saved = server
        .http
        .put(format!(
            "{cameras}/{}",
            imported["id"].as_str().context("Missing ID")?
        ))
        .bearer_auth(&server.token)
        .header("If-Match", "\"1\"")
        .json(&unlinked)
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(saved.headers()["x-rua-deferred-controllers"], "pair");
    assert_eq!(
        server.get("media/shared-cameras").await?,
        json!(["overview"])
    );
    Ok(())
}

#[tokio::test]
async fn a_changed_setup_is_a_new_robot_and_the_old_one_answers_gone() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    let initial = server.ready(&["left", "right"]).await?;
    let first = server.robot();
    let current_pair = || async {
        timeout(STARTUP, async {
            loop {
                let robot = robot_paths(&server.root).await?.remove("pair");
                if let Some(robot) = robot.filter(|robot| *robot != first) {
                    return Ok::<_, anyhow::Error>(robot);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    };

    let mut moved = initial.desired.configuration.clone();
    moved
        .control_groups
        .get_mut("left")
        .context("Missing left arm")?
        .base_pose = Some(hebbian_contracts::BasePose {
        position_meters: [0.0, 0.35, 0.0],
        yaw_radians: 0.0,
    });
    let plan = server.group.plan(moved.clone()).await?;
    server.group.apply(&plan, CONFIRMED, None).await?;
    let second = current_pair().await?;

    let gone = server.http.get(&first).send().await?;
    assert_eq!(gone.status(), StatusCode::GONE);
    let record: Value = gone.json().await?;
    assert_eq!(record["controller"], "pair");
    assert!(record.get("successor").is_none());
    assert_eq!(
        server
            .http
            .get(format!("{first}/state"))
            .send()
            .await?
            .status(),
        StatusCode::GONE
    );

    let plan = server.group.plan(initial.desired.configuration).await?;
    server.group.apply(&plan, CONFIRMED, None).await?;
    let third = timeout(STARTUP, async {
        loop {
            let robot = robot_paths(&server.root).await?.remove("pair");
            if let Some(robot) = robot.filter(|robot| *robot != second) {
                return Ok::<_, anyhow::Error>(robot);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    assert_ne!(third, first, "Undoing a change still makes a new robot");

    corrections_relate_robots_that_share_no_part(&server, &first, &second, &third).await
}

#[tokio::test]
async fn a_remote_controller_names_the_board_its_robot_already_ran_on() -> Result<()> {
    use hebbian_rua_controller::controller_transport::ControllerInstanceId;
    use hebbian_rua_controller_cloud::{
        CONFIGURATION_LIMIT, attach_controller, fetch_controller_manifest,
    };

    let temporary = tempfile::tempdir()?;
    let address = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let credential = super::remote_credential("pair")?;
    let server = Server::start(temporary.path(), Some(address)).await?;
    let before = server.robot();
    let endpoint = controller_endpoint(address)?;
    let manifest = fetch_controller_manifest(
        hebbian_rua_controller_cloud::controller_channel(endpoint.clone()),
        &credential,
        CONFIGURATION_LIMIT,
    )
    .await?;
    let _connection = attach_controller(
        hebbian_rua_controller_cloud::controller_channel(endpoint),
        &credential,
        ControllerInstanceId([5; 16]),
        manifest
            .control_groups
            .into_iter()
            .map(|control_group| control_group.name)
            .collect(),
        Uuid::from_slice(&manifest.configuration_id)?,
        Some("100000003E2A9F1C".to_owned()),
    )
    .await?;
    let robot_id = before.rsplit('/').next().context("Missing the robot ID")?;
    let operator = hebbian_rua::RuaApi::open(&server.root, Some(&server.token))?;
    timeout(STARTUP, async {
        loop {
            let record = operator.list_related_robots(robot_id, None).await?.robot;
            if let Some(hebbian_contracts::HostIdentity::Board { serial }) =
                record.composition.map(|composition| composition.host)
                && serial.as_str() == "100000003e2a9f1c"
            {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    server.follow_robot().await?;
    assert_eq!(server.robot(), before, "Learning the board keeps the robot");
    Ok(())
}

async fn corrections_relate_robots_that_share_no_part(
    server: &Server,
    first: &str,
    second: &str,
    third: &str,
) -> Result<()> {
    // WHY: Simulated control groups report no USB controller, so these robots share no
    // part; only a correction relates them, and a later one undoes it.
    let id = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    let operator = hebbian_rua::RuaApi::open(&server.root, Some(&server.token))?;
    let related = operator.list_related_robots(&id(first), None).await?;
    assert_eq!(related.related, Vec::new());
    let robots = [
        id(first).try_into().map_err(anyhow::Error::msg)?,
        id(second).try_into().map_err(anyhow::Error::msg)?,
    ];
    let correction = |correction| hebbian_contracts::RobotCorrectionRequest {
        correction,
        author: "operator".into(),
        reason: "same control groups, remounted".into(),
    };
    operator
        .record_robot_correction(&correction(hebbian_contracts::RobotCorrection::SameSetup {
            robots: robots.clone(),
        }))
        .await?;
    let corrected = operator.list_related_robots(&id(first), None).await?;
    assert_eq!(corrected.related.len(), 1);
    assert_eq!(corrected.related[0].record.id.as_str(), id(second));
    assert!(corrected.related[0].corrected);
    assert_eq!(
        corrected.related[0]
            .controller_robot
            .as_ref()
            .map(|robot| robot.as_str().to_owned()),
        Some(id(third)),
        "The related robot names the robot its controller runs now"
    );
    let raw = operator
        .list_related_robots(&id(first), Some("true"))
        .await?;
    assert_eq!(raw.related, Vec::new(), "Raw relations ignore corrections");
    operator
        .record_robot_correction(&correction(
            hebbian_contracts::RobotCorrection::DifferentSetup { robots },
        ))
        .await?;
    let undone = operator.list_related_robots(&id(first), None).await?;
    assert_eq!(undone.related, Vec::new(), "The later correction applies");
    assert_eq!(operator.list_robot_corrections().await?.len(), 2);
    Ok(())
}

async fn robot_with_control_group(server: &Server, control_group: &str) -> Result<Option<String>> {
    let robots: Vec<hebbian_contracts::Robot> = server
        .http
        .get(format!("{}/v1/robots", server.root))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(robots
        .into_iter()
        .find(|robot| {
            robot
                .control_groups
                .iter()
                .any(|entry| entry.name == control_group)
        })
        .map(|robot| format!("{}/v1/robots/{}", server.root, robot.id)))
}

// WHY: A slow move keeps a job running long enough to change the fleet around it.
async fn start_slow_move(
    server: &Server,
    robot: &str,
    instance: &Value,
    control_group: &str,
) -> Result<String> {
    timeout(STARTUP, async {
        // WHY: A controller that has just started is not ready for a session yet.
        while server.connect_to(robot).await.is_err() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let enabled = timeout(STARTUP, async {
        loop {
            let response = server
                .post_work(format!("{robot}/commands"))
                .json(&json!({
                    "operation_id":Uuid::new_v4(), "server_instance_id":instance["id"],
                    "control_group":control_group, "command":{"kind":"enable"},
                }))
                .send()
                .await?;
            if response.status().is_success() {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    });
    enabled.await??;
    timeout(STARTUP, async {
        loop {
            let state: RobotState = server
                .http
                .get(format!("{robot}/state"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if state.control_groups.iter().any(|entry| {
                entry.control_group == control_group && entry.mode == ControlGroupMode::Holding
            }) {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(server
        .post_work(format!("{robot}/job-runs"))
        .json(&json!({
            "request_id":Uuid::new_v4(),
            "server_instance_id":instance["id"],
            "purpose":"Move slowly while the fleet changes",
            "program":{"kind":"source","job":{"steps":[{"control_groups":{(control_group):{
                "kind":"move", "goal":{"kind":"joints","joints":[1.0,-0.5,0.5,0.0,0.0]},
                "max_joint_speed":0.02
            }}}]}},
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn job_phase(server: &Server, robot: &str, job: &str) -> Result<(StatusCode, Value)> {
    let response = server
        .http
        .get(format!("{robot}/job-runs/{job}"))
        .send()
        .await?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or_default();
    Ok((status, body["phase"]["state"].clone()))
}

async fn end_session_and_stop(
    server: &Server,
    robot: &str,
    instance: &Value,
    control_group: &str,
) -> Result<()> {
    let session: RobotSession = server
        .http
        .get(format!("{robot}/session"))
        .send()
        .await?
        .json()
        .await?;
    for (path, body) in [
        ("session/end", json!({"session_id":session.id})),
        (
            "commands",
            json!({
                "operation_id":Uuid::new_v4(), "server_instance_id":instance["id"],
                "control_group":control_group, "command":{"kind":"stop"},
            }),
        ),
    ] {
        server
            .http
            .post(format!("{robot}/{path}"))
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
    }
    Ok(())
}

#[tokio::test]
async fn controllers_join_and_retire_while_another_keeps_its_robot_and_job() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let server = Server::start(temporary.path(), None).await?;
    server.ready(&["left", "right"]).await?;
    let pair_robot = server.robot();
    let pair_instance = server.get("instance").await?;
    let pair_job = start_slow_move(&server, &pair_robot, &pair_instance, "left").await?;

    let (extra_record, extra_robot) = add_extra_controller(&server).await?;
    // INVARIANT: Retiring a controller waits for its session to end, so its job and
    // routes stay until then.
    let extra_instance: Value = server
        .http
        .get(format!("{extra_robot}/instance"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let extra_job = start_slow_move(&server, &extra_robot, &extra_instance, "extra").await?;
    timeout(STARTUP, async {
        loop {
            let (status, phase) = job_phase(&server, &extra_robot, &extra_job).await?;
            assert_eq!(status, StatusCode::OK);
            if phase == "running" {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;
    let retired: hebbian_contracts::ControllerProvisioningRevision = server
        .http
        .delete(&extra_record)
        .bearer_auth(&server.token)
        .header("If-Match", "\"1\"")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(retired.retired_unix_millis.is_some());
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        job_phase(&server, &extra_robot, &extra_job).await?,
        (StatusCode::OK, json!("running"))
    );
    end_session_and_stop(&server, &extra_robot, &extra_instance, "extra").await?;
    timeout(STARTUP, async {
        loop {
            let (status, _) = job_phase(&server, &extra_robot, &extra_job).await?;
            if status == StatusCode::NOT_FOUND {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;
    // WHY: The terminal phase and route removal can fall between two HTTP polls.
    // Check the last durable outcome as soon as the route disappears.
    let history = rusqlite::Connection::open_with_flags(
        temporary
            .path()
            .join("recordings/api-groups/recordings/extra/history.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let final_phase: String = history.query_row(
        "SELECT payload ->> '$.phase.state' FROM job_events
         WHERE run_id = ?1 AND kind = 'run_state' ORDER BY sequence DESC LIMIT 1",
        [&extra_job],
        |row| row.get(0),
    )?;
    assert!(
        matches!(final_phase.as_str(), "stopped" | "canceled"),
        "Unexpected phase after retirement: {final_phase}"
    );
    let operator = server
        .http
        .get(format!(
            "{}/v1/controllers/extra/configuration",
            server.root
        ))
        .bearer_auth(&server.token)
        .send()
        .await?;
    assert_eq!(operator.status(), StatusCode::NOT_FOUND);
    assert_eq!(robot_with_control_group(&server, "extra").await?, None);

    // INVARIANT: The other controller kept its robot, its runtime and its job throughout.
    assert_eq!(
        robot_with_control_group(&server, "left").await?,
        Some(pair_robot.clone())
    );
    assert_eq!(server.get("instance").await?, pair_instance);
    assert_eq!(
        job_phase(&server, &pair_robot, &pair_job).await?,
        (StatusCode::OK, json!("running"))
    );
    Ok(())
}

async fn add_extra_controller(server: &Server) -> Result<(String, String)> {
    // INVARIANT: A controller committed to the store starts with no restart.
    let extra_media = TcpListener::bind("127.0.0.1:0").await?.local_addr()?;
    let extra_record = format!("{}/v1/fleet/controllers/extra", server.root);
    let created = server
        .http
        .put(&extra_record)
        .bearer_auth(&server.token)
        .header("If-None-Match", "*")
        .json(&json!({
            "deployment": {"mode": "stand_in"},
            "control_groups": {"extra": stand_in(0.4)},
            "media_address": extra_media,
        }))
        .send()
        .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()["etag"], "\"1\"");
    let extra_robot = timeout(STARTUP, async {
        loop {
            if let Some(robot) = robot_with_control_group(server, "extra").await? {
                return Ok::<_, anyhow::Error>(robot);
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let fleet: hebbian_contracts::ControllerFleetStatus = server
        .http
        .get(format!("{}/v1/fleet/controllers", server.root))
        .bearer_auth(&server.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(fleet.controllers.iter().any(|status| {
        status.record.controller.as_str() == "extra"
            && status.run == hebbian_contracts::ControllerRunState::Running
    }));

    Ok((extra_record, extra_robot))
}
