use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use clap::Parser;
use hebbian_rua::contracts::{CameraName, CameraPublishRequest, RoomAccess};
use hebbian_rua::{ConnectOptions, Error, RuaClient};
use reqwest::Url;

use crate::hosted_session;

#[derive(Parser)]
#[command(bin_name = "rua camera publish")]
struct Arguments {
    /// Camera track name, such as wrist or overview.
    #[arg(long, value_parser = |name: &str| CameraName::try_from(name))]
    name: CameraName,
    /// Local capture device identifier from `rua camera devices`.
    #[arg(long)]
    device: OsString,
    /// Hosted arm ID from `rua arms list`. Uses the saved cloud session.
    #[arg(long, conflicts_with = "server")]
    arm: Option<String>,
    /// Local server URL. Defaults to <http://127.0.0.1:8792> when no arm is specified.
    #[arg(long)]
    server: Option<String>,
}

pub(super) async fn run(arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let arguments = Arguments::parse_from(std::iter::once(OsString::from("rua")).chain(arguments));
    match publish(arguments).await {
        Ok(status) => status,
        Err(error) => {
            eprintln!("rua camera publish: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn publish(arguments: Arguments) -> Result<ExitCode, Error> {
    let (url, bearer) = if let Some(arm) = arguments.arm {
        if arm.is_empty()
            || !arm
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(Error::Connection("invalid hosted arm ID".into()));
        }
        let (mut origin, bearer) = hosted_session::resolve_saved_account(None).await?;
        origin
            .path_segments_mut()
            .map_err(|()| Error::Connection("invalid hosted API URL".into()))?
            .pop_if_empty()
            .extend(["v1", "arms", &arm]);
        (origin, Some(bearer))
    } else {
        let server = arguments
            .server
            .unwrap_or_else(|| "http://127.0.0.1:8792".to_owned());
        let url = Url::parse(&server)
            .map_err(|_| Error::Connection("invalid local server URL".into()))?;
        (url, None)
    };
    let (server, _) = RuaClient::open_with_token(
        ConnectOptions {
            server: url.into(),
            ..ConnectOptions::default()
        },
        bearer.as_deref(),
    )?;
    let access = server
        .camera_publish_token(&CameraPublishRequest {
            name: arguments.name.clone(),
        })
        .await?;
    launch_publisher(access, &arguments.name, arguments.device)
}

fn launch_publisher(
    access: RoomAccess,
    name: &CameraName,
    device: OsString,
) -> Result<ExitCode, Error> {
    let media = std::env::var_os("HEBBIAN_MEDIA")
        .map_or_else(|| PathBuf::from("hebbian-rua-media"), PathBuf::from);
    let mut publisher = Command::new(media);
    publisher
        .arg("livekit")
        .args(["--name", name.as_str(), "--device"])
        .arg(device)
        .env("LIVEKIT_URL", access.server_url)
        .env("LIVEKIT_TOKEN", access.token);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        Err(Error::Connection(format!(
            "cannot start the media companion: {}",
            publisher.exec()
        )))
    }
    #[cfg(not(unix))]
    {
        let status = publisher.status().map_err(|error| {
            Error::Connection(format!("cannot start the media companion: {error}"))
        })?;
        Ok(if status.success() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}
