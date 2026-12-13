use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Parser;
use hebbian_rua::contracts::{CameraName, CameraPublishRequest, RoomAccess};
use hebbian_rua::{ConnectOptions, Error, RuaClient};
use reqwest::Url;
use serde::Deserialize;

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
    /// Hosted arm ID from `rua arms list`. Repeat for a shared camera.
    #[arg(long = "arm", conflicts_with = "server")]
    arms: Vec<String>,
    /// Hosted controller ID. Repeat to publish to several controller rooms.
    #[arg(long = "controller", conflicts_with_all = ["arms", "server"])]
    controllers: Vec<String>,
    /// Local server URL. Defaults to <http://127.0.0.1:8792> without a hosted target.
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

#[derive(Clone, Copy)]
enum HostedTarget {
    Arm,
    Controller,
}

impl HostedTarget {
    fn path_segment(self) -> &'static str {
        match self {
            Self::Arm => "arms",
            Self::Controller => "controllers",
        }
    }
}

async fn publish(arguments: Arguments) -> Result<ExitCode, Error> {
    let destinations = if arguments.arms.is_empty() && arguments.controllers.is_empty() {
        let server = arguments
            .server
            .unwrap_or_else(|| "http://127.0.0.1:8792".to_owned());
        let url = Url::parse(&server)
            .map_err(|_| Error::Connection("invalid local server URL".into()))?;
        vec![request_access(url, None, &arguments.name).await?]
    } else {
        let (target, ids) = if arguments.controllers.is_empty() {
            (HostedTarget::Arm, &arguments.arms)
        } else {
            (HostedTarget::Controller, &arguments.controllers)
        };
        validate_target_ids(target, ids)?;
        let (origin, bearer) = hosted_session::resolve_saved_account(None).await?;
        request_hosted_access(&origin, &bearer, target, ids, &arguments.name).await?
    };
    let media = std::env::var_os("HEBBIAN_MEDIA")
        .map_or_else(|| PathBuf::from("hebbian-rua-media"), PathBuf::from);
    launch_publisher(publisher_command(
        &media,
        &destinations,
        &arguments.name,
        arguments.device,
    )?)
}

fn validate_target_ids(target: HostedTarget, ids: &[String]) -> Result<(), Error> {
    let mut unique_ids = HashSet::new();
    for id in ids {
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(Error::Connection(format!(
                "invalid ID for hosted {}",
                target.path_segment()
            )));
        }
        if !unique_ids.insert(id) {
            return Err(Error::Connection(format!(
                "duplicate ID for hosted {}: {id}",
                target.path_segment()
            )));
        }
    }
    Ok(())
}

async fn request_hosted_access(
    origin: &Url,
    bearer: &str,
    target: HostedTarget,
    ids: &[String],
    name: &CameraName,
) -> Result<Vec<RoomAccess>, Error> {
    let controllers = match target {
        HostedTarget::Controller => ids.to_vec(),
        HostedTarget::Arm => {
            let client = RuaClient::open_with_token(
                ConnectOptions {
                    server: origin.to_string(),
                    ..ConnectOptions::default()
                },
                Some(bearer),
            )?;
            let arms = client.list_arms().await?;
            ids.iter()
                .map(|id| {
                    arms.iter()
                        .find(|arm| arm.id == *id)
                        .map(|arm| arm.controller_id.clone())
                        .ok_or_else(|| {
                            Error::Connection(format!("No accessible controller for arm {id}"))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    let mut destinations = Vec::with_capacity(controllers.len());
    let mut seen = HashSet::new();
    for id in controllers {
        if !seen.insert(id.clone()) {
            continue;
        }
        let mut url = origin.clone();
        url.path_segments_mut()
            .map_err(|()| Error::Connection("invalid hosted API URL".into()))?
            .pop_if_empty()
            .extend(["v1", "controllers", &id]);
        destinations.push(request_access(url, Some(bearer), name).await?);
    }
    Ok(destinations)
}

async fn request_access(
    url: Url,
    bearer: Option<&str>,
    name: &CameraName,
) -> Result<RoomAccess, Error> {
    let server = RuaClient::open_with_token(
        ConnectOptions {
            server: url.into(),
            ..ConnectOptions::default()
        },
        bearer,
    )?;
    server
        .camera_publish_token(&CameraPublishRequest { name: name.clone() })
        .await
}

fn publisher_command(
    media: &Path,
    destinations: &[RoomAccess],
    name: &CameraName,
    device: OsString,
) -> Result<Command, Error> {
    let first = destinations
        .first()
        .ok_or_else(|| Error::Connection("no camera destinations".into()))?;
    if destinations
        .iter()
        .any(|access| access.server_url != first.server_url)
    {
        return Err(Error::Connection(
            "shared camera destinations must use the same LiveKit server".into(),
        ));
    }
    let tokens = if destinations.len() == 1 {
        first.token.clone()
    } else {
        let mut rooms = HashSet::new();
        let mut tokens = Vec::new();
        for access in destinations {
            // WHY: LiveKit uses the camera name as the participant identity in each room.
            if rooms.insert(publishing_room(&access.token)?) {
                tokens.push(access.token.as_str());
            }
        }
        tokens.join(",")
    };
    let mut publisher = Command::new(media);
    publisher
        .arg("livekit")
        .args(["--name", name.as_str(), "--device"])
        .arg(device)
        .env("LIVEKIT_URL", &first.server_url)
        .env("LIVEKIT_TOKEN", tokens);
    Ok(publisher)
}

fn publishing_room(token: &str) -> Result<String, Error> {
    #[derive(Deserialize)]
    struct Claims {
        video: VideoGrant,
    }

    #[derive(Deserialize)]
    struct VideoGrant {
        room: String,
    }

    // CONSTRAINT: Read the room for deduplication only. LiveKit validates the signed grant.
    let claims = token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<Claims>(&payload).ok())
        .filter(|claims| !claims.video.room.is_empty())
        .ok_or_else(|| {
            Error::Connection("camera publishing grant is missing a LiveKit room".into())
        })?;
    Ok(claims.video.room)
}

fn launch_publisher(mut publisher: Command) -> Result<ExitCode, Error> {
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use axum::{Json, Router, extract::Path as RoutePath, http::HeaderMap, routing::post};

    use super::*;

    const LIVEKIT_SERVER: &str = "wss://cameras.example.com";

    fn grant(room: &str, tag: &str) -> RoomAccess {
        let payload = serde_json::json!({"video": {"room": room}, "tag": tag});
        let payload = URL_SAFE_NO_PAD.encode(payload.to_string());
        RoomAccess {
            server_url: LIVEKIT_SERVER.into(),
            token: format!("e30.{payload}.signature"),
            shared_cameras: Vec::new(),
        }
    }

    fn publisher_tokens(command: &Command) -> Option<&OsStr> {
        command
            .get_envs()
            .find_map(|(key, value)| (key == "LIVEKIT_TOKEN").then_some(value).flatten())
    }

    #[tokio::test]
    async fn repeated_arms_request_and_forward_each_rooms_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        let arguments = Arguments::try_parse_from([
            "rua", "--arm", "left", "--arm", "right", "--name", "overview", "--device", "camera",
        ])?;
        validate_target_ids(HostedTarget::Arm, &arguments.arms)?;
        let app = Router::new()
            .route(
                "/v1/arms",
                axum::routing::get(|| async {
                    Json(serde_json::json!([
                        {"id":"left","controller_id":"first"},
                        {"id":"right","controller_id":"second"}
                    ]))
                }),
            )
            .route(
                "/v1/controllers/{controller}/media/camera-publish-token",
                post(
                    |RoutePath(arm): RoutePath<String>,
                     headers: HeaderMap,
                     Json(request): Json<CameraPublishRequest>| async move {
                        assert_eq!(request.name.as_str(), "overview");
                        assert_eq!(
                            headers
                                .get("authorization")
                                .and_then(|value| value.to_str().ok()),
                            Some("Bearer account-token")
                        );
                        Json(grant(&arm, "issued"))
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        let gateway = tokio::spawn(async move { axum::serve(listener, app).await });
        let destinations = request_hosted_access(
            &origin,
            "account-token",
            HostedTarget::Arm,
            &arguments.arms,
            &arguments.name,
        )
        .await;
        gateway.abort();
        let command = publisher_command(
            Path::new("hebbian-rua-media"),
            &destinations?,
            &arguments.name,
            arguments.device,
        )?;
        let expected = format!(
            "{},{}",
            grant("first", "issued").token,
            grant("second", "issued").token
        );
        assert_eq!(publisher_tokens(&command), Some(OsStr::new(&expected)));
        Ok(())
    }

    #[test]
    fn duplicate_arm_ids_are_refused() -> Result<(), Box<dyn std::error::Error>> {
        let arguments = Arguments::try_parse_from([
            "rua", "--arm", "left", "--arm", "left", "--name", "overview", "--device", "camera",
        ])?;
        assert!(
            matches!(validate_target_ids(HostedTarget::Arm, &arguments.arms), Err(Error::Connection(message))
            if message.contains("duplicate ID for hosted arms"))
        );
        Ok(())
    }

    #[test]
    fn shared_room_is_published_once() -> Result<(), Box<dyn std::error::Error>> {
        let first = grant("shared", "first-arm");
        let other_room = grant("separate", "third-arm");
        let expected = format!("{},{}", first.token, other_room.token);
        let command = publisher_command(
            Path::new("hebbian-rua-media"),
            &[first, grant("shared", "second-arm"), other_room],
            &CameraName::try_from("overview")?,
            "camera".into(),
        )?;
        assert_eq!(publisher_tokens(&command), Some(OsStr::new(&expected)));
        Ok(())
    }

    #[test]
    fn different_livekit_servers_cannot_share_one_publisher()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut remote = grant("separate", "second-arm");
        remote.server_url = "wss://another.example.com".into();
        assert!(matches!(
            publisher_command(
                Path::new("hebbian-rua-media"),
                &[grant("shared", "first-arm"), remote],
                &CameraName::try_from("overview")?,
                "camera".into(),
            ),
            Err(Error::Connection(message)) if message.contains("same LiveKit server")
        ));
        Ok(())
    }
}
