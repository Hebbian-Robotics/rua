use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use clap::Args;
use hebbian_rua::Error;
use hebbian_rua::contracts::{
    AdapterSerial, ControllerPairingFailure, Identifier, RobotEnrollment, RobotEnrollmentRequest,
    So101Enrollment,
};
use hebbian_rua::hosted::parse_origin;
use reqwest::{Client, RequestBuilder, Url, redirect::Policy};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::output::Failure;
use crate::paths::configuration_directory;
use crate::{hosted, hosted_session, runtime};

#[derive(Args)]
pub(super) struct AddRobot {
    /// A unique robot name (1–64 letters, digits, underscores or hyphens).
    #[arg(value_parser = |name: &str| Identifier::try_from(name.to_owned()))]
    name: Identifier,
    /// Workspace name or UUID. Required if you administer multiple workspaces.
    #[arg(long)]
    workspace: Option<String>,
    /// Enroll a physical SO-101 using its verified local setup and calibration.
    #[arg(long, value_name = "SERIAL", value_parser = |serial: &str| AdapterSerial::try_from(serial.to_owned()))]
    so101: Option<AdapterSerial>,
    /// Save the new controller credentials here. Defaults to the RUA configuration directory.
    #[arg(long)]
    connection_file: Option<PathBuf>,
}

impl AddRobot {
    pub(super) async fn enroll(self, api_url: &str) -> Result<Value, Failure> {
        let connection = match &self.connection_file {
            Some(path) => path.clone(),
            None => configuration_directory()?.join("controller.json"),
        };
        match connection.symlink_metadata() {
            Ok(_) => {
                return Err(Failure::Usage(format!(
                    "{} already exists. Use rua controller start or choose a new --connection-file.",
                    connection.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage_error(&error)),
        }
        let origin = parse_origin(api_url)?;
        let (origin, bearer) = if crate::read_bearer_token()?.is_none()
            && hosted_session::signed_in_api_origin(api_url)
                .await?
                .is_none()
        {
            (origin, None)
        } else {
            let (origin, bearer) = hosted_session::resolve_account(Some(api_url)).await?;
            (origin, Some(bearer))
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(Policy::none())
            .build()
            .map_err(Error::from)?;
        let workspace_id = match self.workspace {
            None => None,
            Some(selection) => Some(if let Ok(id) = Uuid::parse_str(&selection) {
                id
            } else {
                let request = client.get(format!("{origin}v1/workspaces"));
                let memberships = send(&client, request, bearer.as_deref(), true).await?;
                hosted::select_workspace(&memberships, &selection)?
            }),
        };
        let companion = runtime::controller().map_err(Error::Connection)?;
        let so101 = self
            .so101
            .as_ref()
            .map(|serial| read_so101_enrollment(&companion, serial))
            .transpose()?;
        let pending = PendingEnrollment::open(
            &configuration_directory()?.join("enrollments"),
            &origin,
            workspace_id,
            &self.name,
            self.so101.as_ref(),
        )
        .map_err(|error| storage_error(&error))?;
        let request =
            client
                .post(format!("{origin}v1/robot-enrollments"))
                .json(&RobotEnrollmentRequest {
                    name: self.name,
                    workspace_id,
                    request_id: pending.id,
                    so101,
                });
        let enrollment: RobotEnrollment =
            send(&client, request, bearer.as_deref(), self.so101.is_none()).await?;
        pair_controller(&enrollment, &companion, &connection, self.so101.as_ref())?;
        if let Err(error) = fs::remove_file(&pending.path) {
            eprintln!(
                "Paired successfully but could not remove the pending enrollment file: {error}"
            );
        }
        let next = match self.connection_file {
            Some(path) => format!(
                "rua controller start --connection-file '{}'",
                path.to_string_lossy().replace('\'', "'\\''")
            ),
            None => "rua controller start".to_owned(),
        };
        Ok(
            json!({"name": enrollment.name, "connection_file": connection.to_string_lossy(), "next": next}),
        )
    }
}

async fn send<T: DeserializeOwned>(
    client: &Client,
    request: RequestBuilder,
    bearer: Option<&str>,
    allow_server_detail: bool,
) -> Result<T, Error> {
    let request = match bearer {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    let response = hebbian_rua::telemetry::execute(client, request.build()?).await?;
    let status = response.status();
    if !status.is_success() {
        if status == reqwest::StatusCode::UNAUTHORIZED && bearer.is_none() {
            return Err(Error::Connection(
                "Run rua auth login to use this RUA API".into(),
            ));
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::Http {
                status: status.as_u16(),
                body: "This server does not offer self-service robot enrollment. Check the API URL or ask the server operator.".into(),
            });
        }
        // WHY: A validation error can echo the uploaded setup or calibration.
        if !allow_server_detail {
            let message = match status {
                reqwest::StatusCode::UNAUTHORIZED => "Sign in with rua auth login and retry.",
                reqwest::StatusCode::FORBIDDEN => "Check your workspace enrollment permissions.",
                reqwest::StatusCode::BAD_REQUEST => {
                    "Check the robot name, workspace and SO-101 calibration."
                }
                reqwest::StatusCode::CONFLICT => {
                    "Check the robot name and available SO-101 enrollment slots with the server operator."
                }
                reqwest::StatusCode::UNPROCESSABLE_ENTITY => {
                    "Check the calibration and confirm the server supports SO-101 enrollment."
                }
                _ => {
                    "SO-101 enrollment failed. Retry the same command or contact the server operator."
                }
            };
            return Err(Error::Http {
                status: status.as_u16(),
                body: message.into(),
            });
        }
        let detail = response.json::<Value>().await.ok().and_then(|body| {
            body.get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        return Err(Error::Http {
            status: status.as_u16(),
            body: detail.unwrap_or_else(|| "Robot enrollment failed".to_owned()),
        });
    }
    response
        .json()
        .await
        .map_err(|_| Error::Connection("Invalid robot enrollment response".to_owned()))
}

fn read_so101_enrollment(
    companion: &Path,
    serial: &AdapterSerial,
) -> Result<So101Enrollment, Failure> {
    let output = Command::new(companion)
        .args(["enrollment-so101", serial.as_str()])
        .env_remove("RUA_API_TOKEN")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| Failure::Io(format!("Cannot start the controller: {error}")))?;
    if !output.status.success() {
        return Err(Failure::Usage(
            "Cannot verify the SO-101 setup. Check the adapter serial and local calibration before retrying.".into(),
        ));
    }
    let enrollment: So101Enrollment = serde_json::from_slice(&output.stdout)
        .map_err(|_| Failure::Io("Invalid SO-101 setup from the controller companion".into()))?;
    if &enrollment.serial != serial {
        return Err(Failure::Usage(
            "The verified SO-101 setup belongs to a different adapter.".into(),
        ));
    }
    Ok(enrollment)
}

fn pair_controller(
    enrollment: &RobotEnrollment,
    companion: &Path,
    connection: &Path,
    so101: Option<&AdapterSerial>,
) -> Result<(), Failure> {
    if parse_origin(&enrollment.endpoint)?.scheme() != "https" {
        return Err(Error::Connection("Controller pairing requires HTTPS".into()).into());
    }
    let mut command = Command::new(companion);
    command
        .args([
            "controller",
            "--pair-only",
            "--server-endpoint",
            &enrollment.endpoint,
            "--connection-file",
        ])
        .arg(connection);
    if let Some(serial) = so101 {
        command.args(["--so101", serial.as_str()]);
    }
    let mut child = command
        .env_remove("RUA_API_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| Failure::Io(format!("Cannot start the controller: {error}")))?;
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut stdin| writeln!(stdin, "{}", enrollment.pairing_code).is_ok());
    let output = child
        .wait_with_output()
        .map_err(|error| Failure::Io(error.to_string()))?;
    if !sent || !output.status.success() {
        // WHY: Raw companion logs may contain server-controlled text or credentials.
        let detail = serde_json::from_slice::<ControllerPairingFailure>(&output.stdout)
            .map_or_else(
                |_| {
                    "The controller companion failed without a recognized pairing result."
                        .to_owned()
                },
                |failure| failure.to_string(),
            );
        return Err(Error::Connection(format!("Controller pairing failed. {detail}")).into());
    }
    Ok(())
}

fn storage_error(error: &io::Error) -> Failure {
    Failure::Io(format!("Robot enrollment storage: {error}"))
}

struct PendingEnrollment {
    path: PathBuf,
    id: Uuid,
    _lock: File,
}

impl PendingEnrollment {
    fn open(
        directory: &Path,
        origin: &Url,
        workspace: Option<Uuid>,
        name: &Identifier,
        so101: Option<&AdapterSerial>,
    ) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        let mut key = format!(
            "{origin}/{}/{name}",
            workspace.map_or_default(|id| id.to_string())
        );
        if let Some(serial) = so101 {
            key.push_str("/so101/");
            key.push_str(serial.as_str());
        }
        let path = directory.join(hex::encode(Sha256::digest(key.as_bytes())));
        // WHY: A lost response may follow a successful registration. Keep only the
        // random request ID until the controller saves the credentials.
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        let id = Uuid::new_v4();
        temporary.write_all(id.as_bytes())?;
        temporary.as_file().sync_all()?;
        let file = match temporary.persist_noclobber(&path) {
            Ok(file) => file,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = path.symlink_metadata()?;
                if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::other(
                        "Pending enrollment must be a private file",
                    ));
                }
                File::open(&path)?
            }
            Err(error) => return Err(error.error),
        };
        file.try_lock()
            .map_err(|_| io::Error::other("Robot enrollment is already running"))?;
        let mut request_id = [0; 16];
        file.read_exact_at(&mut request_id, 0)?;
        Ok(Self {
            path,
            id: Uuid::from_bytes(request_id),
            _lock: file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_an_adapter_or_switching_to_a_stand_in_starts_a_new_enrollment() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let api = Url::parse("https://api.example.com").unwrap();
        let name = Identifier::try_from("bench".to_owned()).unwrap();
        let first = AdapterSerial::try_from("USB01".to_owned()).unwrap();
        let second = AdapterSerial::try_from("USB02".to_owned()).unwrap();
        let open = |serial| PendingEnrollment::open(directory.path(), &api, None, &name, serial);
        let request_id = open(Some(&first))?.id;
        assert_eq!(open(Some(&first))?.id, request_id);
        assert_ne!(open(Some(&second))?.id, request_id);
        assert_ne!(open(None)?.id, request_id);
        Ok(())
    }

    #[test]
    fn retries_share_a_private_id_only_for_the_same_pending_robot() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let api = Url::parse("https://api.example.com").unwrap();
        let workspace = Uuid::new_v4();
        let open = |origin: &Url, workspace, name: &str| {
            PendingEnrollment::open(
                directory.path(),
                origin,
                workspace,
                &Identifier::try_from(name.to_owned()).unwrap(),
                None,
            )
        };
        let pending = open(&api, Some(workspace), "bench")?;
        let id = pending.id;
        assert_eq!(pending.path.metadata()?.permissions().mode() & 0o077, 0);
        assert!(open(&api, Some(workspace), "bench").is_err());
        drop(pending);
        let retry = open(&api, Some(workspace), "bench")?;
        assert_eq!(retry.id, id);
        assert_ne!(open(&api, None, "bench")?.id, id);
        assert_ne!(open(&api, Some(workspace), "arm")?.id, id);
        let other_api = Url::parse("https://other.example.com").unwrap();
        assert_ne!(open(&other_api, Some(workspace), "bench")?.id, id);
        fs::remove_file(&retry.path)?;
        assert_ne!(open(&api, Some(workspace), "bench")?.id, id);
        Ok(())
    }
}
