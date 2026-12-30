use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Parser;
use hebbian_rua::contracts::{CameraName, CameraPublishRequest, RoomAccess};
use hebbian_rua::{Error, RuaApi, RuaClient};
use serde::Deserialize;

use crate::target::{self, Target};

#[derive(Parser)]
#[command(bin_name = "rua camera publish")]
struct Arguments {
    /// Camera track name, such as wrist or overview.
    #[arg(long, value_parser = |name: &str| CameraName::try_from(name))]
    name: CameraName,
    /// Local capture device identifier from `rua camera devices`.
    #[arg(long)]
    device: OsString,
    /// Publish a standalone registered camera without selecting a robot.
    #[arg(long, conflicts_with="robots", value_parser = |id: &str| hebbian_rua::contracts::CameraId::try_from(id.to_owned()))]
    camera_id: Option<hebbian_rua::contracts::CameraId>,
    /// The robot's ID, alias or location. Repeat to share the camera with several
    /// robots. Defaults to the robot `rua select` saved, else the API's only robot.
    #[arg(long = "robot", value_delimiter = ',')]
    robots: Vec<String>,
    /// The RUA API URL. Defaults to the API `rua select` saved, else the local server.
    #[arg(long, env = "RUA_API_URL")]
    api_url: Option<String>,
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
    let target = Target::resolve(arguments.api_url.as_deref(), None).await?;
    let selections: Vec<Option<String>> = if arguments.robots.is_empty() {
        if arguments.camera_id.is_none()
            && let Ok(robots) = std::env::var("RUA_ROBOT")
        {
            robots
                .split(',')
                .map(|robot| Some(robot.to_owned()))
                .collect()
        } else {
            vec![target.robot.clone()]
        }
    } else {
        arguments.robots.iter().cloned().map(Some).collect()
    };
    // WHY: Resolve the publisher before requesting short-lived camera grants.
    #[cfg(unix)]
    let media = crate::runtime::camera().map_err(Error::Connection)?;
    let destinations = target::with_api(&target.api_url, async |api| {
        if let Some(id) = &arguments.camera_id {
            let request = CameraPublishRequest {
                name: arguments.name.clone(),
            };
            return Ok(vec![
                api.registered_camera_publish_token(id.as_str(), &request)
                    .await?,
            ]);
        }
        request_access(api, &selections, &arguments.name).await
    })
    .await?;
    #[cfg(not(unix))]
    let media = std::env::var_os("HEBBIAN_MEDIA")
        .map_or_else(|| PathBuf::from("hebbian-rua-media"), PathBuf::from);
    launch_publisher(publisher_command(
        &media,
        &destinations,
        &arguments.name,
        arguments.device,
    )?)
}

/// One publishing grant per distinct robot.
async fn request_access(
    api: &RuaApi,
    selections: &[Option<String>],
    name: &CameraName,
) -> Result<Vec<RoomAccess>, Error> {
    let mut destinations = Vec::with_capacity(selections.len());
    let mut seen = HashSet::new();
    for selection in selections {
        let robot = target::find_robot(api, selection.as_deref()).await?;
        if !seen.insert(robot.id.clone()) {
            continue;
        }
        let client = RuaClient::open_robot(api, &robot.id, None)?;
        destinations.push(
            client
                .camera_publish_token(&CameraPublishRequest { name: name.clone() })
                .await?,
        );
    }
    Ok(destinations)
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
        .env_remove("RUA_API_TOKEN")
        .env_remove("RUA_MANAGEMENT_TOKEN")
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
    async fn repeated_robots_request_and_forward_each_rooms_grant()
    -> Result<(), Box<dyn std::error::Error>> {
        let arguments = Arguments::try_parse_from([
            "rua", "--robot", "left", "--robot", "right", "--robot", "left", "--name", "overview",
            "--device", "camera",
        ])?;
        let robot = |id: &str, alias: &str| {
            serde_json::json!({
                "id": id, "workspace_id": "lab", "alias": alias, "location_name": null,
                "control_groups": [], "cameras": null, "readiness": "ready",
                "reservation": "available", "can_control": true
            })
        };
        let robots = serde_json::json!([
            robot("00000000-0000-4000-8000-000000000001", "left"),
            robot("00000000-0000-4000-8000-000000000002", "right"),
        ]);
        let token_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let counted_calls = std::sync::Arc::clone(&token_calls);
        let app = Router::new()
            .route(
                "/v1/robots",
                axum::routing::get(move || async move { Json(robots) }),
            )
            .route(
                "/v1/robots/{robot}/media/camera-publish-token",
                post(
                    move |RoutePath(robot): RoutePath<String>,
                          headers: HeaderMap,
                          Json(request): Json<CameraPublishRequest>| {
                        let counted_calls = std::sync::Arc::clone(&counted_calls);
                        async move {
                            assert_eq!(request.name.as_str(), "overview");
                            assert_eq!(
                                headers
                                    .get("authorization")
                                    .and_then(|value| value.to_str().ok()),
                                Some("Bearer account-token")
                            );
                            counted_calls
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push(robot.clone());
                            Json(grant(&robot, "issued"))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let api_url = format!("http://{}", listener.local_addr()?);
        let gateway = tokio::spawn(async move { axum::serve(listener, app).await });
        let selections: Vec<_> = arguments.robots.iter().cloned().map(Some).collect();
        let api = RuaApi::open(&api_url, Some("account-token"))?;
        let destinations = request_access(&api, &selections, &arguments.name).await;
        gateway.abort();
        assert_eq!(
            *token_calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [
                "00000000-0000-4000-8000-000000000001".to_owned(),
                "00000000-0000-4000-8000-000000000002".to_owned(),
            ],
            "each distinct robot is asked for exactly one grant"
        );
        let command = publisher_command(
            Path::new("hebbian-rua-media"),
            &destinations?,
            &arguments.name,
            arguments.device,
        )?;
        let expected = format!(
            "{},{}",
            grant("00000000-0000-4000-8000-000000000001", "issued").token,
            grant("00000000-0000-4000-8000-000000000002", "issued").token
        );
        assert_eq!(publisher_tokens(&command), Some(OsStr::new(&expected)));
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
