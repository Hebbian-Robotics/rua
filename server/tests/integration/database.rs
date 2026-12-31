use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    ControllerProvisioning, CreateWorkspaceResponse, Robot, RobotEnrollment, SetRobotAliasRequest,
};
use hebbian_rua::{Error, RuaApi};
use reqwest::{Method, Url};
use serde_json::json;
use sqlx_core::connection::Connection as _;
use sqlx_core::raw_sql::raw_sql;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::PgConnection;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;
use uuid::Uuid;

use super::{controller_process, controller_records};

#[tokio::test]
async fn controller_inventory_and_workspace_survive_a_fresh_server() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let sqlite = controller_records::database_url(&directory.path().join("rua.sqlite3"));
    exercise_server(&sqlite).await.context("SQLite")?;
    if let Some(value) = std::env::var_os("RUA_TEST_POSTGRES_URL") {
        let url = Url::parse(value.to_str().context("Invalid test database URL")?)?;
        exercise_postgres(url).await.context("PostgreSQL")?;
    }
    Ok(())
}

async fn exercise_postgres(mut url: Url) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "postgresql" | "postgres")
            && url.host_str() == Some("127.0.0.1")
            && url.query_pairs().all(|(key, _)| key == "sslmode"),
        "Use a loopback PostgreSQL test server. Only the sslmode option is supported."
    );
    let mut connection = PgConnection::connect(url.as_str()).await?;
    // INVARIANT: The test server only sees a newly created database. The SQL
    // identifier contains a fixed prefix and random hexadecimal digits.
    let name = format!("rua_test_{}", Uuid::new_v4().simple());
    raw_sql(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut connection)
        .await?;
    url.set_path(&name);
    let result = exercise_server(url.as_str()).await;
    raw_sql(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .execute(&mut connection)
        .await?;
    result
}

struct Server {
    process: tokio::process::Child,
    api: RuaApi,
    _directory: tempfile::TempDir,
}

impl Server {
    async fn start(command: &mut Command) -> Result<Self> {
        // WHY: Each run gets a new home and working directory. The database
        // and the static TLS/profile fixtures are the only shared resources.
        let directory = tempfile::tempdir()?;
        let token = Uuid::new_v4().to_string();
        let mut process = command
            .current_dir(directory.path())
            .env("HOME", directory.path())
            .env("RUA_MANAGEMENT_TOKEN", &token)
            .spawn()?;
        let mut lines =
            BufReader::new(process.stderr.take().context("Missing server logs")?).lines();
        let origin = controller_process::wait_for_http_address(&mut lines).await?;
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("{line}");
            }
        });
        Ok(Self {
            process,
            api: RuaApi::open(&origin, Some(&token))?,
            _directory: directory,
        })
    }

    async fn robots(&self, expected: usize) -> Result<Vec<Robot>> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let robots = self.api.list_robots().await?;
                ensure!(robots.len() <= expected, "Found unexpected robots");
                if robots.len() == expected {
                    return Ok(robots);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    }

    async fn enroll(&self, workspace_id: &str, request_id: Uuid) -> Result<RobotEnrollment> {
        let request = json!({
            "name": "turntable",
            "workspace_id": workspace_id,
            "request_id": request_id,
        });
        let response = self
            .api
            .send_json(Method::POST, &["v1", "robot-enrollments"], Some(&request))
            .await?
            .context("Missing enrollment response")?;
        Ok(serde_json::from_value(response)?)
    }
}

fn server_command(database_url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"));
    command
        .env_clear()
        .env("RUA_DATABASE_URL", database_url)
        .args(["serve", "--profile-directory"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../robots"))
        .args([
            "--http-address",
            "127.0.0.1:0",
            "--media-address",
            "127.0.0.1:0",
            "--local-only-no-remote-cameras",
        ])
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !database_url.starts_with("sqlite://") {
        command
            .env("RUA_HISTORY_DATABASE_URL", database_url)
            .env("RUA_HISTORY_NAMESPACE", "lab");
    }
    command
}

async fn check_unmanaged_restart(database_url: &str) -> Result<()> {
    let directory = tempfile::tempdir()?;
    // WHY: Omit enrollment settings, which independently require a token.
    // The stored controller configurations alone must prevent startup.
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        server_command(database_url)
            .current_dir(directory.path())
            .env("HOME", directory.path())
            .output(),
    )
    .await
    .context("Server kept running without a management token")??;
    let logs = String::from_utf8_lossy(&output.stderr);
    ensure!(
        !output.status.success()
            && logs.contains("Set RUA_MANAGEMENT_TOKEN to run saved controller configurations"),
        "Unexpected startup result without a management token: {logs}"
    );
    Ok(())
}

async fn exercise_server(database_url: &str) -> Result<()> {
    let settings = tempfile::tempdir()?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut command = server_command(database_url);
    controller_records::configure_enrollment(&mut command, settings.path(), &checkout).await?;
    let mut server = Server::start(&mut command).await?;
    let media_address = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await?
        .local_addr()?;
    let provisioning: ControllerProvisioning = serde_json::from_value(json!({
        "deployment": {"mode": "stand_in"},
        "media_address": media_address,
        "control_groups": {"arm": controller_records::simulated_control_group(None)}
    }))?;
    let api = &server.api;
    ensure!(api.list_controllers().await?.controllers.is_empty());
    let revision = api.apply_controller("main", None, &provisioning).await?;
    ensure!(revision.revision == 1);
    let robot = server.robots(1).await?.pop().context("Missing robot")?;
    let created = api
        .send_json(
            Method::POST,
            &["v1", "workspaces"],
            Some(&json!({"name": "Lab"})),
        )
        .await?
        .context("Missing workspace response")?;
    let CreateWorkspaceResponse { workspace_id } = serde_json::from_value(created)?;
    ensure!(workspace_id != robot.workspace_id);
    api.send_json(
        Method::POST,
        &["v1", "workspaces", &workspace_id, "control-groups"],
        Some(&json!({"control_group_id": "arm"})),
    )
    .await?;
    api.set_robot_alias(
        &robot.id,
        &SetRobotAliasRequest {
            alias: "bench".to_owned(),
        },
    )
    .await?;
    let camera = api
        .create_registered_camera(&serde_json::from_value(json!({"name": "side"}))?)
        .await?;
    let request_id = Uuid::new_v4();
    let enrollment = server.enroll(&workspace_id, request_id).await?;
    ensure!(enrollment.endpoint == "https://bench.example");
    let enrolled = server
        .robots(2)
        .await?
        .into_iter()
        .find(|candidate| candidate.location_name.as_deref() == Some("turntable"))
        .context("Missing enrolled robot")?;
    ensure!(enrolled.workspace_id == workspace_id && enrolled.id != robot.id);
    server.process.kill().await?;
    drop(server);

    check_unmanaged_restart(database_url).await?;
    let sqlite_path = database_url.strip_prefix("sqlite://");
    if let Some(path) = sqlite_path {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    }
    let mut restarted = Server::start(&mut command).await?;
    if let Some(path) = sqlite_path {
        ensure!(fs::metadata(path)?.permissions().mode() & 0o777 == 0o600);
    }
    let retry = restarted.enroll(&workspace_id, request_id).await?;
    ensure!(
        retry.pairing_code == enrollment.pairing_code,
        "Restart replaced the single-use code"
    );
    let robots = restarted.robots(2).await?;
    ensure!(
        robots
            .iter()
            .any(|candidate| candidate.id == enrolled.id && candidate.workspace_id == workspace_id)
    );
    let restored = robots
        .iter()
        .find(|candidate| candidate.id == robot.id)
        .context("Robot ID changed on restart")?;
    ensure!(restored.workspace_id == workspace_id);
    ensure!(restored.alias.as_deref() == Some("bench"));
    ensure!(restarted.api.get_controller("main").await? == revision);
    ensure!(restarted.api.list_registered_cameras().await? == [camera]);
    ensure!(
        matches!(
            restarted
                .api
                .apply_controller("main", None, &provisioning)
                .await,
            Err(Error::Http { status: 412, .. })
        ),
        "Existing controller could be provisioned twice"
    );
    restarted.process.kill().await?;
    Ok(())
}
