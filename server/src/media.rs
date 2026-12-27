// CONSTRAINT: Media supervision must never block control, event delivery or the viewer; a
// missing/crashed media child makes cameras unavailable while control continues.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hebbian_contracts::Backoff;
use hebbian_contracts::MediaState;
use hebbian_rua_server::child_process_group::{ChildProcessGroup, ProcessExit};
use hebbian_rua_server::media_status::MediaStatus;
use hebbian_rua_server::web::TelemetrySource;
use nix::sys::signal::Signal;
use tokio::{process::Command, runtime::Handle, sync::oneshot, task::JoinHandle};
const RESTART_DELAY_CAP: Duration = Duration::from_secs(3);
const STABLE_MEDIA_RUN: Duration = Duration::from_secs(3);

const STOP_GRACE: Duration = Duration::from_secs(10);

pub(crate) const SIMULATOR_CAMERA_SOCKET: &str = "scene.camera.sock";

pub(crate) const PROGRAM: &str = "hebbian-rua-media";

pub(crate) fn find_media(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit.or_else(|| std::env::var_os("HEBBIAN_MEDIA").map(PathBuf::from)) {
        return path;
    }
    let beside = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|executable| executable.parent().map(|directory| directory.join(PROGRAM)))
        .filter(|path| path.is_file());
    beside
        .or_else(|| which::which(PROGRAM).ok())
        .or_else(|| {
            std::env::current_dir()
                .ok()?
                .ancestors()
                .map(|directory| directory.join("target").join("debug").join(PROGRAM))
                .find(|path| path.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(PROGRAM))
}

pub(crate) fn list_camera_devices(explicit: Option<PathBuf>) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};

    let executable = find_media(explicit);
    let status = std::process::Command::new(&executable)
        .arg("camera-devices")
        .status()
        .with_context(|| format!("Cannot run media companion {}", executable.display()))?;
    ensure!(status.success(), "Camera discovery failed: {status}");
    Ok(())
}

#[derive(Clone)]
pub(crate) struct MediaPlan {
    pub executable: PathBuf,
    pub address: SocketAddr,
    pub room: String,
    pub shared_cameras:
        BTreeMap<hebbian_contracts::CameraName, hebbian_rua_server::web::SharedCameraRoom>,
    pub cameras: BTreeMap<String, String>,
    pub usb_cameras: BTreeMap<String, String>,
    pub simulator_camera_socket: Option<PathBuf>,
}

impl MediaPlan {
    pub(crate) fn same_service(&self, other: &Self, remote_cameras: bool) -> bool {
        self.executable == other.executable
            && self.serve_arguments(remote_cameras) == other.serve_arguments(remote_cameras)
    }

    fn serve_arguments(&self, livekit: bool) -> Vec<String> {
        let mut arguments = vec![
            "serve".to_owned(),
            "--server-pid".to_owned(),
            std::process::id().to_string(),
            "--address".to_owned(),
            self.address.to_string(),
        ];
        if let Some(socket) = &self.simulator_camera_socket {
            arguments.extend(["--camera-socket".to_owned(), socket.display().to_string()]);
        }
        if livekit {
            arguments.extend(["--room".to_owned(), self.room.clone()]);
            for (name, camera) in &self.shared_cameras {
                if camera.role.publishes() {
                    arguments.extend([
                        "--publish-room".to_owned(),
                        format!("{}={}", name.as_str(), camera.room),
                    ]);
                }
            }
        }
        for (name, device) in &self.cameras {
            arguments.extend(["--camera".to_owned(), format!("{name}={device}")]);
        }
        for (name, identity) in &self.usb_cameras {
            arguments.extend(["--usb-camera".to_owned(), format!("{name}={identity}")]);
        }
        arguments
    }
}

pub(crate) struct MediaSupervisor {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
    subscriptions: Option<Arc<Mutex<SubscriptionFile>>>,
}

impl MediaSupervisor {
    pub(crate) fn start(
        runtime: &Handle,
        plan: &MediaPlan,
        telemetry: &TelemetrySource,
        status: &MediaStatus,
        remote_cameras: bool,
    ) -> Self {
        tracing::info!(address = %plan.address, "Media HTTP endpoint");
        let mut arguments = plan.serve_arguments(remote_cameras);
        let subscriptions = remote_cameras.then(|| {
            arguments.extend(telemetry.arguments());
            Arc::new(Mutex::new(SubscriptionFile {
                directory: None,
                plan: plan.clone(),
            }))
        });
        Self::spawn(
            runtime,
            plan.executable.clone(),
            arguments,
            telemetry.environment(),
            status.clone(),
            subscriptions,
        )
    }

    pub(crate) fn update_subscriptions(&self, plan: &MediaPlan) -> anyhow::Result<()> {
        if let Some(subscriptions) = &self.subscriptions {
            let mut subscriptions = subscriptions.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(directory) = &subscriptions.directory {
                write_subscriptions(directory.path(), plan)?;
            }
            subscriptions.plan = plan.clone();
        }
        Ok(())
    }

    fn spawn(
        runtime: &Handle,
        executable: PathBuf,
        arguments: Vec<String>,
        environment: Option<(&'static str, String)>,
        status: MediaStatus,
        subscriptions: Option<Arc<Mutex<SubscriptionFile>>>,
    ) -> Self {
        let (stop, shutdown) = oneshot::channel();
        let task_subscriptions = subscriptions.clone();
        let task = runtime.spawn(async move {
            supervise(
                &executable,
                &arguments,
                environment,
                shutdown,
                &status,
                task_subscriptions.as_deref(),
            )
            .await;
        });
        Self {
            stop,
            task,
            subscriptions,
        }
    }

    pub(crate) async fn shutdown(self) {
        let _ = self.stop.send(());
        if let Err(error) = self.task.await {
            tracing::error!(%error, "Media supervisor task failed");
        }
    }
}

struct SubscriptionFile {
    directory: Option<tempfile::TempDir>,
    plan: MediaPlan,
}

impl SubscriptionFile {
    fn path(&mut self) -> anyhow::Result<PathBuf> {
        if let Some(directory) = &self.directory {
            return Ok(directory.path().join("rooms.json"));
        }
        let directory = tempfile::tempdir()?;
        write_subscriptions(directory.path(), &self.plan)?;
        let path = directory.path().join("rooms.json");
        self.directory = Some(directory);
        Ok(path)
    }
}

fn write_subscriptions(directory: &Path, plan: &MediaPlan) -> anyhow::Result<()> {
    let rooms: std::collections::BTreeSet<_> = plan
        .shared_cameras
        .values()
        .filter(|camera| camera.role.watches())
        .map(|camera| camera.room.as_str())
        .collect();
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, &rooms)?;
    file.persist(directory.join("rooms.json"))?;
    Ok(())
}

async fn supervise(
    executable: &Path,
    arguments: &[String],
    environment: Option<(&'static str, String)>,
    mut shutdown: oneshot::Receiver<()>,
    status: &MediaStatus,
    subscriptions: Option<&Mutex<SubscriptionFile>>,
) {
    let report = |state: MediaState| {
        status.set(state);
    };
    let mut reported_missing = false;
    let mut backoff = Backoff::new(RESTART_DELAY_CAP);
    while matches!(
        shutdown.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ) {
        let mut command = Command::new(executable);
        if let Some((key, value)) = &environment {
            command.env(key, value);
        }
        command.args(arguments);
        let child = (|| -> anyhow::Result<_> {
            if let Some(subscriptions) = subscriptions {
                let path = subscriptions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .path()
                    .map_err(|error| error.context("Could not configure media subscriptions"))?;
                command.arg("--subscription-file").arg(path);
            }
            Ok(ChildProcessGroup::spawn(&mut command))
        })();
        match child {
            Err(error) => {
                let reason = format!("{error:#}");
                tracing::warn!(%reason, "Cameras unavailable");
                report(MediaState::Unavailable { reason });
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                if !reported_missing {
                    tracing::warn!(
                        executable = %executable.display(),
                        "Media executable not found; build it with `CC=clang-21 \
                         CXX=clang++-21 cargo build -p rua-media` or set HEBBIAN_MEDIA"
                    );
                    reported_missing = true;
                }
                report(MediaState::Unavailable {
                    reason: format!("{} not found", executable.display()),
                });
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "Cameras unavailable; cannot start media");
                report(MediaState::Unavailable {
                    reason: error.to_string(),
                });
            }
            Ok(Ok(child)) => {
                let running_since = Instant::now();
                report(MediaState::Running);
                let exit = child
                    .wait_or_stop(
                        async {
                            let _ = (&mut shutdown).await;
                        },
                        &[(Signal::SIGTERM, STOP_GRACE)],
                        |line| {
                            let _ = writeln!(std::io::stderr().lock(), "{line}");
                        },
                    )
                    .await;
                let exit = match exit {
                    Ok(ProcessExit::Requested(_)) => break,
                    Ok(ProcessExit::Unexpected(exit)) => exit,
                    Err(error) => {
                        tracing::error!(%error, "Cannot finish the media process");
                        report(MediaState::Unavailable {
                            reason: format!("Media process cleanup failed: {error}"),
                        });
                        return;
                    }
                };
                let last_exit = exit.to_string();
                tracing::warn!(%last_exit, "Media process exited");
                let (next_backoff, state) =
                    restart_after_media_exit(running_since.elapsed(), last_exit, backoff);
                backoff = next_backoff;
                report(state);
            }
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            () = tokio::time::sleep(backoff.next_delay()) => {}
        }
    }
    report(MediaState::Unavailable {
        reason: "Media supervisor stopped".to_owned(),
    });
}

#[deny(clippy::disallowed_methods)]
fn restart_after_media_exit(
    run_duration: Duration,
    last_exit: String,
    mut backoff: Backoff,
) -> (Backoff, MediaState) {
    if run_duration >= STABLE_MEDIA_RUN {
        backoff.reset();
    }
    (backoff, MediaState::Restarting { last_exit })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn shared_subscribers_can_change_without_replacing_the_media_service() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut plan = MediaPlan {
            executable: "hebbian-rua-media".into(),
            address: "127.0.0.1:8781".parse()?,
            room: "controller-room".into(),
            shared_cameras: BTreeMap::new(),
            cameras: BTreeMap::new(),
            usb_cameras: BTreeMap::new(),
            simulator_camera_socket: None,
        };
        let previous = plan.clone();
        let name = hebbian_contracts::CameraName::try_from("overview")?;
        let camera = hebbian_rua_server::web::SharedCameraRoom {
            room: "shared-overview".into(),
            role: hebbian_rua_server::web::SharedCameraRole::Watch,
            recording_notice: hebbian_rua_server::recording::SharedRecordingNotice::default(),
        };
        plan.shared_cameras.insert(name.clone(), camera);
        assert!(previous.same_service(&plan, true));
        write_subscriptions(directory.path(), &plan)?;
        let room_file = directory.path().join("rooms.json");
        assert_eq!(
            std::fs::read_to_string(&room_file)?,
            r#"["shared-overview"]"#
        );

        plan.shared_cameras
            .get_mut(&name)
            .expect("existing overview")
            .role = hebbian_rua_server::web::SharedCameraRole::PublishAndWatch;
        assert!(!previous.same_service(&plan, true));
        plan.shared_cameras.remove(&name);
        write_subscriptions(directory.path(), &plan)?;
        assert_eq!(std::fs::read_to_string(&room_file)?, "[]");
        Ok(())
    }

    #[tokio::test]
    async fn a_program_that_exits_is_restarted_and_reported() {
        let directory = tempfile::tempdir().unwrap();
        let launches = directory.path().join("launches");
        let program = directory.path().join("hebbian-rua-media");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho x >> {launches}\n[ $(wc -l < {launches}) -ge 2 ] && exec sleep 30\nexit 3\n",
                launches = launches.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let status = MediaStatus::default();
        let supervisor = MediaSupervisor::spawn(
            &Handle::current(),
            program,
            Vec::new(),
            None,
            status.clone(),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&launches)
            .unwrap_or_default()
            .lines()
            .count()
            < 2
        {
            assert!(Instant::now() < deadline, "media did not restart");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(status.report().service, MediaState::Running);
        supervisor.shutdown().await;
        assert!(matches!(
            status.report().service,
            MediaState::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn a_missing_program_is_unavailable() {
        let status = MediaStatus::default();
        let supervisor = MediaSupervisor::spawn(
            &Handle::current(),
            PathBuf::from("/no/such/hebbian-rua-media"),
            Vec::new(),
            None,
            status.clone(),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(status.report().service, MediaState::Unavailable { reason } if reason.contains("not found"))
        {
            assert!(
                Instant::now() < deadline,
                "missing media executable was not reported"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        supervisor.shutdown().await;
    }
}
