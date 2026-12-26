use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    ControlGroupState, Robot, RobotSelectionFailure, RobotState, RobotWanted, RoomAccess,
    SnapshotName, select_robot,
};
use reqwest::{Client, StatusCode, Url, header};
use tokio::{io::AsyncWriteExt, process::Command, time::Instant};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const FEEDBACK_WINDOW: Duration = Duration::from_secs(2);
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(200);
const ROOM_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

enum LiveKitStatus {
    Off(String),
    WaitingForVideo,
    VideoPublished,
}

impl LiveKitStatus {
    fn report(self, require_video: bool) -> Result<String> {
        let detail = match self {
            Self::VideoPublished => return Ok("connected, video published".to_owned()),
            Self::WaitingForVideo => "connected, waiting for cameras".to_owned(),
            Self::Off(reason) => format!("off. {reason}"),
        };
        ensure!(!require_video, "Video publication required: {detail}");
        Ok(detail)
    }
}

pub(crate) async fn check(
    api_url: &str,
    robot: Option<&str>,
    camera: Option<&str>,
    require_livekit_video: bool,
) -> Result<()> {
    let camera = camera
        .map(|name| SnapshotName::try_from(name.to_owned()))
        .transpose()?;
    let client = Client::builder()
        .default_headers(header::HeaderMap::from_iter([(
            header::HeaderName::from_static("x-rua-client-version"),
            header::HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
        )]))
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let api_url = Url::parse(api_url).context("Expected an HTTP API URL")?;
    let robot_url = find_robot(&client, &api_url, robot).await?;
    let server = &robot_url;
    let state_url = endpoint(server, &["state"])?;
    let initial_state = read_state(&client, &state_url)
        .await
        .context("Server did not return control group state")?;
    println!("Server: responding");

    let (control_groups, snapshot, livekit) = tokio::join!(
        check_control_group_feedback(&client, &state_url, &initial_state),
        async {
            let camera = camera?;
            let result = check_camera(&client, server, &camera).await;
            Some((camera, result))
        },
        check_livekit(&client, server),
    );
    let control_groups_ready = report("Control group feedback", control_groups);
    let camera_ready = snapshot
        .is_none_or(|(camera, result)| report(&format!("Camera {}", camera.as_str()), result));
    let livekit_ready = report(
        "LiveKit",
        livekit.and_then(|status| status.report(require_livekit_video)),
    );
    ensure!(
        control_groups_ready && camera_ready && livekit_ready,
        "Server checks failed"
    );
    Ok(())
}

async fn find_robot(client: &Client, api_url: &Url, robot: Option<&str>) -> Result<Url> {
    let robots: Vec<Robot> = client
        .get(endpoint(api_url, &["v1", "robots"])?)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("Server did not list its robots")?
        .json()
        .await?;
    let id;
    let wanted = match robot.map(str::trim).filter(|robot| !robot.is_empty()) {
        None => RobotWanted::Only,
        Some(robot) => match uuid::Uuid::parse_str(robot) {
            Ok(uuid) => {
                id = uuid.to_string();
                RobotWanted::Id(&id)
            }
            Err(_) => RobotWanted::Alias(robot),
        },
    };
    let found = select_robot(&robots, wanted).map_err(|failure| {
        let listed = robots
            .iter()
            .map(|robot| robot.alias.clone().unwrap_or_else(|| robot.id.clone()))
            .collect::<Vec<_>>()
            .join(", ");
        match failure {
            RobotSelectionFailure::NoneAvailable => anyhow::anyhow!("The server lists no robot"),
            RobotSelectionFailure::NoMatch => {
                anyhow::anyhow!("No robot matches. Available: {listed}")
            }
            RobotSelectionFailure::SeveralMatch => {
                anyhow::anyhow!("Choose a robot with --robot or RUA_ROBOT. Available: {listed}")
            }
        }
    })?;
    endpoint(api_url, &["v1", "robots", &found.id])
}

fn endpoint(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("Expected an HTTP server URL"))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

async fn read_state(client: &Client, state_url: &Url) -> Result<RobotState> {
    Ok(client
        .get(state_url.clone())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn check_control_group_feedback(
    client: &Client,
    state_url: &Url,
    initial: &RobotState,
) -> Result<String> {
    if initial.control_groups.is_empty() {
        anyhow::bail!("No control groups reported");
    }
    let deadline = Instant::now() + FEEDBACK_WINDOW;
    loop {
        tokio::time::sleep_until((Instant::now() + FEEDBACK_INTERVAL).min(deadline)).await;
        let current = read_state(client, state_url).await?;
        let mut modes = Vec::with_capacity(initial.control_groups.len());
        let mut unavailable = Vec::new();
        for initial_sample in &initial.control_groups {
            let sample = current
                .control_groups
                .iter()
                .find(|sample| sample.control_group == initial_sample.control_group);
            if let Some(sample) = sample {
                ensure!(
                    !sample.mode.refuses_everything(),
                    "{} is {:?} ({})",
                    sample.control_group,
                    sample.mode,
                    sample
                        .fault
                        .as_deref()
                        .or(sample.active_trip.as_deref())
                        .unwrap_or("No diagnostic detail")
                );
                if feedback_advanced(initial_sample, sample) {
                    modes.push(format!("{} ({:?})", sample.control_group, sample.mode));
                    continue;
                }
            }
            unavailable.push(initial_sample.control_group.as_str());
        }
        if unavailable.is_empty() {
            return Ok(format!("fresh for {}", modes.join(", ")));
        }
        if Instant::now() >= deadline {
            anyhow::bail!("No fresh feedback from {}", unavailable.join(", "));
        }
    }
}

fn feedback_advanced(initial: &ControlGroupState, current: &ControlGroupState) -> bool {
    !current.measured_joints.is_empty()
        && current.sampled_unix_nano.is_some_and(|timestamp| {
            initial
                .sampled_unix_nano
                .is_none_or(|previous| timestamp > previous)
        })
}

async fn check_camera(client: &Client, server: &Url, name: &SnapshotName) -> Result<String> {
    let url = endpoint(server, &["cameras", name.as_str()])?;
    let response = client.get(url).send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        if let Some(detail) = camera_problem(client, server, name).await {
            anyhow::bail!("No fresh snapshot. {detail}");
        }
        anyhow::bail!("No fresh snapshot");
    }
    let response = response.error_for_status()?;
    ensure!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|kind| kind == "image/jpeg")
            && response.bytes().await?.starts_with(&[0xff, 0xd8]),
        "Snapshot response was not a JPEG"
    );
    Ok("fresh snapshot available".to_owned())
}

async fn camera_problem(client: &Client, server: &Url, name: &SnapshotName) -> Option<String> {
    use hebbian_contracts::MediaStatusReport;

    let url = endpoint(server, &["media", "status"]).ok()?;
    let status: MediaStatusReport = client
        .get(url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    status.cameras.get(name.as_str())?.snapshot_problem()
}

async fn check_livekit(client: &Client, server: &Url) -> Result<LiveKitStatus> {
    let response = client
        .get(endpoint(server, &["media", "access-token"])?)
        .send()
        .await?;
    if response.status() == StatusCode::CONFLICT {
        let refusal: hebbian_rua_server::web_types::RefusalBody =
            response.json().await.context("Could not get room access")?;
        return Ok(LiveKitStatus::Off(refusal.detail));
    }
    let access: RoomAccess = response.error_for_status()?.json().await?;
    let has_video = tokio::time::timeout(ROOM_PROBE_TIMEOUT, probe_room(&access))
        .await
        .context("Room join timed out")??;
    Ok(if has_video {
        LiveKitStatus::VideoPublished
    } else {
        LiveKitStatus::WaitingForVideo
    })
}

async fn probe_room(access: &RoomAccess) -> Result<bool> {
    let executable = crate::media::find_media(None);
    let mut probe = Command::new(&executable)
        .arg("probe-livekit")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Cannot run media companion {}", executable.display()))?;
    let mut stdin = probe
        .stdin
        .take()
        .context("Cannot open media companion input")?;
    stdin.write_all(&serde_json::to_vec(access)?).await?;
    drop(stdin);
    let output = probe.wait_with_output().await?;
    ensure!(
        output.status.success(),
        "Could not join the room. Check the server's LiveKit URL, project credentials and network"
    );
    serde_json::from_slice(&output.stdout).context("Invalid LiveKit probe response")
}

fn report(label: &str, result: Result<String>) -> bool {
    match result {
        Ok(message) => {
            println!("{label}: {message}");
            true
        }
        Err(error) => {
            println!("{label}: {error:#}");
            false
        }
    }
}
