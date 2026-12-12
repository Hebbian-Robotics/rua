use hebbian_rua_controller::{
    config::ControllerConfig, control_link::Link, motion_authority::MotionAuthority,
};
use hebbian_rua_core::server_api::{HttpListener, HttpScope, HttpServer};
use hebbian_rua_server::run_telemetry::LiveRunStore;
use hebbian_rua_server::web::{self, MediaCapabilities, WebSettings};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use std::{fs, process::Command};

// WHY: Wait for durable recorder output rather than assuming startup or delivery
// completes within a fixed sleep. An active MCAP can end partway through a
// record; final archive checks below still require a completely readable file.
async fn wait_for_recorded_message(
    process: &mut tokio::process::Child,
    recording: &std::path::Path,
    topic: &str,
    message_matches: impl Fn(u64, &serde_json::Value) -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    wait_for_archive_message(recording, topic, message_matches, || {
        Ok(process.try_wait()?.is_none())
    })
    .await
}

async fn wait_for_archive_message(
    recording: &std::path::Path,
    topic: &str,
    message_matches: impl Fn(u64, &serde_json::Value) -> bool,
    mut recording_is_active: impl FnMut() -> std::io::Result<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            assert!(
                recording_is_active()?,
                "recording process exited before {topic}"
            );
            let archive_path = recording.join("recording.mcap");
            match fs::read(&archive_path) {
                Ok(data) => {
                    let messages = mcap::MessageStream::new(&data)?;
                    for message in messages.map_while(Result::ok) {
                        if message.channel.topic == topic
                            && message_matches(
                                message.log_time,
                                &serde_json::from_slice(&message.data)?,
                            )
                        {
                            return Ok::<(), Box<dyn std::error::Error>>(());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| format!("recorder did not write {topic} within 15 seconds"))?
}

#[tokio::test]
async fn recorder_marks_controller_loss_even_if_telemetry_was_not_received()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let recording = directory.path().join("recording");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-media"))
        .args(["record", "--room", "test", "--directory"])
        .arg(&recording)
        .args(["--server-url", "http://127.0.0.1:1"])
        .env("LIVEKIT_URL", "ws://127.0.0.1:1")
        .env("LIVEKIT_API_KEY", "test-key")
        .env("LIVEKIT_API_SECRET", "test-secret")
        .kill_on_drop(true)
        .spawn()?;
    wait_for_recorded_message(
        &mut child,
        &recording,
        "/server/recording_errors",
        |_, _| true,
    )
    .await?;
    fs::write(
        recording.join(hebbian_contracts::CONTROLLER_INTERRUPTION_MARKER),
        "controller unavailable",
    )?;
    let status = Command::new("kill")
        .args(["-TERM", &child.id().ok_or("recorder exited")?.to_string()])
        .status()?;
    assert!(status.success());
    assert!(
        !tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    let data = fs::read(recording.join("recording.mcap"))?;
    let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
    let status = messages
        .iter()
        .find(|message| message.channel.topic == "/recording/status")
        .ok_or("missing recording status")?;
    let status: serde_json::Value = serde_json::from_slice(&status.data)?;
    assert_eq!(status["status"], "incomplete");
    assert!(
        status["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("controller")
    );
    Ok(())
}

fn start_scoped_recording_server(
    directory: &std::path::Path,
    handle: hebbian_rua_controller::control_link::LinkHandle,
    authority: Arc<MotionAuthority>,
) -> Result<(HttpListener, web::Mounted), Box<dyn std::error::Error>> {
    let executable = directory.join("start-recorder");
    symlink(
        env!("CARGO_BIN_EXE_hebbian-rua-media"),
        directory.join("media"),
    )?;
    fs::write(
        &executable,
        r#"#!/bin/sh
export LIVEKIT_URL=ws://127.0.0.1:1 LIVEKIT_API_KEY=test-key LIVEKIT_API_SECRET=test-secret
export PATH="$(dirname "$0"):$PATH"
exec "$(dirname "$0")/media" "$@"
"#,
    )?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let settings = WebSettings {
        recording_archive: None,
        media_executable: executable,
        recordings_directory: directory.join("recordings"),
        local_cameras_only: false,
        camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuerPolicy::AllowLocal,
        enable_recording: true,
        media_address: None,
        disable_camera_forwarding: false,
        room: Some("scoped-test".into()),
        shared_cameras: std::collections::BTreeMap::new(),
        phone_page_url: web::DEFAULT_PHONE_PAGE_URL.into(),
        media_status: hebbian_rua_server::media_status::MediaStatus::default(),
    };
    let capabilities = MediaCapabilities::LiveKit {
        credentials: server_access::Credentials::from_values([
            Some("ws://127.0.0.1:1".into()),
            Some("test-key".into()),
            Some("test-secret".into()),
        ])?,
        recording: true,
    };
    Ok(HttpListener::start("127.0.0.1:0", |runtime, bound| {
        let job_runtime = hebbian_rua_core::runtime::JobRuntime::new(runtime, Arc::default());
        job_runtime.attach_arms(BTreeMap::from([("left".into(), handle)]), authority);
        let scope = HttpScope::new(job_runtime, vec![], Arc::new(LiveRunStore::default()));
        let controller = web::ControllerScope::new(
            "left",
            Arc::new(["left".to_owned(), "right".to_owned()].into()),
        );
        let (web_routes, mounted) = web::mount_with_telemetry(
            runtime,
            web::TelemetrySource::new(bound, Some(controller.clone())),
            settings,
            capabilities,
            None,
            || true,
        );
        Ok((
            controller.nest(axum::Router::new(), scope.routes().merge(web_routes), true),
            mounted,
        ))
    })?)
}

async fn verify_short_capture(
    client: &reqwest::Client,
    recording_url: &str,
    directory: &std::path::Path,
    probe_started: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let short_name: String = client
        .post(format!("{recording_url}/start"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let short_archive = directory
        .join("recordings")
        .join(short_name)
        .join("recording.mcap");
    assert!(short_archive.metadata()?.len() > 0);
    if let Some(marker) = probe_started {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "encoder probe did not start")?;
    }
    client
        .post(format!("{recording_url}/stop"))
        .timeout(Duration::from_secs(5))
        .send()
        .await?
        .error_for_status()?;
    let data = fs::read(short_archive)?;
    assert!(mcap::Summary::read(&data)?.is_some());
    let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
    assert!(
        messages
            .iter()
            .any(|message| message.channel.topic == "/server/controller")
    );
    let verdict = messages
        .iter()
        .find(|message| message.channel.topic == "/recording/status")
        .ok_or("no recording verdict")?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&verdict.data)?["status"],
        "complete"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
async fn verify_stop_during_encoder_probe(
    client: &reqwest::Client,
    recording_url: &str,
    directory: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // WHY: A probe ignoring group signals must not delay the archive until
    // the encoder timeout. Verify the index and verdict on the stop response.
    let probe = directory.join("ffmpeg");
    let marker = directory.join("probe-started");
    fs::write(
        &probe,
        r#"#!/bin/sh
trap '' INT TERM
touch "$(dirname "$0")/probe-started"
exec sleep 30
"#,
    )?;
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
    verify_short_capture(client, recording_url, directory, Some(&marker)).await?;
    fs::remove_file(probe)?;
    Ok(())
}

fn scoped_recording_client(
    server: &HttpListener,
) -> Result<(reqwest::Client, String), Box<dyn std::error::Error>> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-rua-expected-controller-arms",
        r#"["left","right"]"#.parse()?,
    );
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()?;
    let url = format!(
        "http://{}/v1/controllers/left/recording",
        server.local_address()
    );
    Ok((client, url))
}

fn recording_controller_config(
    directory: &std::path::Path,
) -> Result<ControllerConfig, Box<dyn std::error::Error>> {
    let mut config = ControllerConfig::parse(include_str!(
        "../../server-core/tests/support/two_joint_config.json"
    ))?
    .into_input();
    config.trace_directory = directory.join("traces").to_string_lossy().into_owned();
    Ok(ControllerConfig::try_from(config)?)
}

#[test]
fn back_to_back_recordings_preserve_snapshots_and_controller_interruptions()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = recording_controller_config(directory.path())?;
    let authority = Arc::new(MotionAuthority::new());
    let (link, _endpoint) = Link::new(&config, Arc::clone(&authority))?;
    link.publish_log(hebbian_contracts::LoggedEvent::controller_available());
    let (server, mounted) =
        start_scoped_recording_server(directory.path(), link.handle(), authority)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(async {
        let (client, recording_url) = scoped_recording_client(&server)?;
        verify_short_capture(&client, &recording_url, directory.path(), None).await?;
        #[cfg(target_os = "linux")]
        verify_stop_during_encoder_probe(&client, &recording_url, directory.path()).await?;
        let name: String = client
            .post(format!("{recording_url}/start"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let recording = directory.path().join("recordings").join(&name);
        let active = || Ok(mounted.recording.is_active());
        wait_for_archive_message(
            &recording,
            "/server/controller",
            |_, event| event["state"] == "available",
            active,
        )
        .await?;
        link.controller_unavailable("Controller exited".into());
        wait_for_archive_message(
            &recording,
            "/server/controller",
            |_, event| event["state"] == "unavailable",
            active,
        )
        .await?;
        assert!(
            mounted.recording.is_active(),
            "recording continues after controller loss"
        );
        // WHY: Distinguish the new recovery event from the initial available event.
        let recovered_after = hebbian_contracts::unix_nanoseconds();
        link.publish_log(hebbian_contracts::LoggedEvent::controller_available());
        wait_for_archive_message(
            &recording,
            "/server/controller",
            |timestamp, event| event["state"] == "available" && timestamp >= recovered_after,
            active,
        )
        .await?;
        client
            .post(format!("{recording_url}/stop?name={name}"))
            .send()
            .await?
            .error_for_status()?;
        let status: hebbian_contracts::RecordingStatus = client
            .get(format!("{recording_url}/status"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert!(
            matches!(status, hebbian_contracts::RecordingStatus::Finished {
        name: finished_name,
        warning: Some(hebbian_contracts::RecordingWarning::ControllerInterrupted),
    } if finished_name == name)
        );
        let data = fs::read(recording.join("recording.mcap"))?;
        assert!(mcap::Summary::read(&data)?.is_some());
        let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
        let recording_status = messages
            .iter()
            .find(|message| message.channel.topic == "/recording/status")
            .ok_or("recording status missing")?;
        let recording_status: serde_json::Value = serde_json::from_slice(&recording_status.data)?;
        assert_eq!(recording_status["status"], "incomplete");
        assert!(
            recording_status["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("controller")
        );
        Ok(())
    });
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(10), mounted.recording.shutdown()).await;
    });
    server.close();
    link.close();
    outcome
}

#[tokio::test]
async fn unreachable_livekit_and_server_reconnect_preserve_recording()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = recording_controller_config(directory.path())?;
    let authority = Arc::new(MotionAuthority::new());
    let (link, link_endpoint) = Link::new(&config, Arc::clone(&authority))?;
    let mut link_endpoint = Some(link_endpoint);
    let server = start_server("127.0.0.1:0".into()).await?;
    let arm_links = BTreeMap::from([("left".into(), link.handle())]);
    server
        .job_runtime()
        .attach_arms(arm_links.clone(), Arc::clone(&authority));
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let loop_shutdown_requested = Arc::clone(&shutdown_requested);
    let loop_thread = std::thread::spawn(move || {
        let mut plant = hebbian_rua_controller::plant::NoPhysicsStandIn::at(vec![0.0, 0.0], 0.02);
        hebbian_rua_controller::control_loop::run(
            &mut plant,
            &mut link_endpoint,
            &config,
            Some(Duration::from_secs(30)),
            &loop_shutdown_requested,
        );
        link.close();
    });
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-media");
    let recording = directory.path().join("recording");
    let mut child = tokio::process::Command::new(executable)
        .args(["record", "--room", "test", "--directory"])
        .arg(&recording)
        .args([
            "--server-url",
            &format!("http://{}", server.local_address()),
        ])
        .env("LIVEKIT_URL", "ws://127.0.0.1:1")
        .env("LIVEKIT_API_KEY", "test-key")
        .env("LIVEKIT_API_SECRET", "test-secret")
        .kill_on_drop(true)
        .spawn()?;
    wait_for_recorded_message(&mut child, &recording, "/server/state", |_, state| {
        state["arms"][0]["sampled_unix_nano"].is_string()
    })
    .await?;
    send_run_history(server.local_address()).await?;
    wait_for_recorded_message(&mut child, &recording, "/trace/spans", |_, span| {
        span["endTimeUnixNano"] == "1500000000"
    })
    .await?;
    wait_for_recorded_message(
        &mut child,
        &recording,
        "/server/recording_errors",
        |_, error| {
            error["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("cameras unavailable"))
        },
    )
    .await?;
    let address = server.local_address().to_string();
    tokio::task::spawn_blocking(move || server.close()).await?;
    let restarted_at = hebbian_contracts::unix_nanoseconds();
    let server = start_server(address).await?;
    server.job_runtime().attach_arms(arm_links, authority);
    wait_for_recorded_message(&mut child, &recording, "/server/state", |timestamp, _| {
        timestamp > restarted_at
    })
    .await?;
    reqwest::Client::new()
        .post(format!("http://{}/run/events", server.local_address()))
        .json(&serde_json::json!({"type": "notes_update", "notes": ["after restart"]}))
        .send()
        .await?
        .error_for_status()?;
    wait_for_recorded_message(&mut child, &recording, "/model/events", |_, event| {
        event["event"]["notes"][0] == "after restart"
    })
    .await?;
    let status = Command::new("kill")
        .args(["-TERM", &child.id().ok_or("recorder exited")?.to_string()])
        .status()?;
    assert!(status.success());
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    let data = fs::read(directory.path().join("recording/recording.mcap"))?;
    let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
    verify_recording(&messages, restarted_at)?;
    tokio::task::spawn_blocking(move || server.close()).await?;
    shutdown_requested.store(true, Ordering::Relaxed);
    loop_thread.join().map_err(|_| "loop thread panicked")?;
    Ok(())
}

async fn start_server(address: String) -> Result<HttpServer, Box<dyn std::error::Error>> {
    Ok(tokio::task::spawn_blocking(move || {
        HttpServer::start(
            &address,
            vec![],
            Arc::new(LiveRunStore::default()),
            Arc::default(),
            |_, _| Ok(axum::Router::new()),
        )
    })
    .await??)
}

fn verify_recording(
    messages: &[mcap::Message<'_>],
    restarted_at: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let joint_state = messages
        .iter()
        .find(|message| message.channel.topic.ends_with("/joint_states"))
        .ok_or("no JointState recorded")?;
    assert_eq!(joint_state.channel.message_encoding, "cdr");
    assert_eq!(
        joint_state
            .channel
            .schema
            .as_ref()
            .map(|schema| schema.name.as_str()),
        Some("sensor_msgs/msg/JointState")
    );
    // CONSTRAINT: The message ends with the velocity and effort arrays: each a count, padding
    // to eight bytes and one double for each of the two joints.
    let per_joint_array_bytes = 4 + 4 + 2 * 8;
    let payload = &joint_state.data;
    for array_start in [
        payload.len() - 2 * per_joint_array_bytes,
        payload.len() - per_joint_array_bytes,
    ] {
        assert_eq!(payload[array_start..array_start + 4], 2_u32.to_le_bytes());
    }
    assert!(messages.iter().any(
        |message| message.channel.topic == "/server/recording_errors"
            && String::from_utf8_lossy(&message.data).contains("cameras unavailable")
    ));
    assert!(
        messages
            .iter()
            .any(|message| message.channel.topic == "/server/state"
                && message.log_time < restarted_at)
    );
    assert!(
        messages
            .iter()
            .any(|message| message.channel.topic == "/server/state"
                && message.log_time > restarted_at)
    );
    assert!(messages.iter().any(
        |message| message.channel.topic == "/server/recording_errors"
            && String::from_utf8_lossy(&message.data).contains("server")
    ));
    verify_run_history(messages)?;
    Ok(())
}

fn verify_run_history(messages: &[mcap::Message<'_>]) -> Result<(), Box<dyn std::error::Error>> {
    let spans = messages
        .iter()
        .filter(|message| message.channel.topic == "/trace/spans")
        .map(|message| {
            Ok((
                message.log_time,
                serde_json::from_slice::<serde_json::Value>(&message.data)?,
            ))
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].1["endTimeUnixNano"], "0");
    assert_eq!(spans[1].1["endTimeUnixNano"], "1500000000");
    for (timestamp, span) in spans {
        assert_eq!(
            timestamp.to_string(),
            span["received_unix_nano"]
                .as_str()
                .ok_or("missing span receipt timestamp")?
        );
    }
    assert!(messages.iter().any(
        |message| message.channel.topic == "/server/recording_errors"
            && String::from_utf8_lossy(&message.data).contains("Server event history has a gap")
    ));
    let events = messages
        .iter()
        .filter(|message| message.channel.topic == "/model/events")
        .map(|message| {
            Ok((
                message.log_time,
                serde_json::from_slice::<serde_json::Value>(&message.data)?,
            ))
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].1["event"]["notes"][0], "first");
    assert_eq!(events[1].1["event"]["notes"][0], "second");
    assert_eq!(events[2].1["event"]["notes"][0], "after restart");
    assert!(events[0].1["seq"].as_u64() < events[1].1["seq"].as_u64());
    for (timestamp, event) in events {
        assert_eq!(
            timestamp.to_string(),
            event["received_unix_nano"]
                .as_str()
                .ok_or("missing receipt timestamp")?
        );
    }
    Ok(())
}

async fn send_run_history(address: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    for note in ["first", "second"] {
        client
            .post(format!("http://{address}/run/events"))
            .json(&serde_json::json!({"type": "notes_update", "notes": [note]}))
            .send()
            .await?
            .error_for_status()?;
    }
    for end in [0, 1_500_000_000_u64] {
        client.post(format!("http://{address}/run/spans"))
            .json(&serde_json::json!({"spans": [{"trace_id": "11111111111111111111111111111111", "span_id": "2222222222222222", "name": "tool call", "start_time_unix_nano": "1000000000", "end_time_unix_nano": end.to_string()}]}))
            .send().await?.error_for_status()?;
    }
    Ok(())
}

// CONSTRAINT: The server can die without a chance to stop its recorder (a crash, SIGKILL).
// The recorder must notice, finalize a readable file, and say it is incomplete.
#[tokio::test]
async fn recorder_finalizes_as_incomplete_when_its_server_is_killed()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let directory = tempfile::tempdir()?;
    let recording = directory.path().join("recording");
    let executable = env!("CARGO_BIN_EXE_hebbian-rua-media");
    // WHY: The shell gives the recorder a server PID that the test can kill directly.
    let script = format!(
        "\"{executable}\" record --room test --directory \"{}\" \
         --server-url http://127.0.0.1:1 --server-pid $$ & echo $!; wait",
        recording.display()
    );
    let mut server = tokio::process::Command::new("sh")
        .args(["-c", &script])
        .env("LIVEKIT_URL", "ws://127.0.0.1:1")
        .env("LIVEKIT_API_KEY", "test-key")
        .env("LIVEKIT_API_SECRET", "test-secret")
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut line = String::new();
    BufReader::new(server.stdout.take().ok_or("no stdout")?)
        .read_line(&mut line)
        .await?;
    let recorder_pid: i32 = line.trim().parse()?;
    wait_for_recorded_message(
        &mut server,
        &recording,
        "/server/recording_errors",
        |_, error| error["source"] == "server",
    )
    .await?;
    server.kill().await?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Command::new("kill")
        .args(["-0", &recorder_pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()?
        .success()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the recorder outlived its server"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let data = fs::read(recording.join("recording.mcap"))?;
    let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
    let status = messages
        .iter()
        .rev()
        .find(|message| message.channel.topic == "/recording/status")
        .ok_or("no recording status")?;
    let status: serde_json::Value = serde_json::from_slice(&status.data)?;
    assert_eq!(status["status"], "incomplete");
    assert!(
        status["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("server"))
    );
    Ok(())
}

#[tokio::test]
async fn combined_media_service_lists_its_cameras_and_exits_with_its_server()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?.to_string();
    drop(listener);
    let unavailable_room = std::net::TcpListener::bind("127.0.0.1:0")?;
    let mut server = tokio::process::Command::new("sh")
        .args([
            "-c",
            r#""$1" serve --address "$2" --room test --camera wrist=missing-device --server-pid "$$" & echo $!; wait"#,
            "media-server",
            env!("CARGO_BIN_EXE_hebbian-rua-media"),
            &address,
        ])
        .env("LIVEKIT_URL", format!("ws://{}", unavailable_room.local_addr()?))
        .env("LIVEKIT_API_KEY", "test-api-key")
        .env("LIVEKIT_API_SECRET", "test-api-secret")
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(server.stdout.take().ok_or("no stdout")?);
    let mut line = String::new();
    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, output.read_line(&mut line)).await??;
    let media_pid = line.trim().parse::<u32>()?.to_string();
    let result = async {
        tokio::time::timeout(deadline, async {
            let client = reqwest::Client::new();
            let cameras = format!("http://{address}/cameras");
            loop {
                if let Ok(response) = client.get(&cameras).send().await {
                    let listing: serde_json::Value = response.error_for_status()?.json().await?;
                    assert_eq!(
                        listing,
                        serde_json::json!([{"name": "wrist", "available": false}])
                    );
                    return Ok::<(), reqwest::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| "the media service did not return its camera listing")??;
        server.kill().await?;
        // WHY: EOF proves the child closed its inherited pipe even in containers that
        // do not promptly reap orphans.
        let mut remainder = Vec::new();
        tokio::time::timeout(deadline, output.read_to_end(&mut remainder))
            .await
            .map_err(|_| "the media service outlived its server")??;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    if result.is_err() {
        let _ = Command::new("kill").args(["-KILL", &media_pid]).status();
    }
    result
}
