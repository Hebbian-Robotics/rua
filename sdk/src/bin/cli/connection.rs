//! This computer's connections to robots.
//!
//! `rua connect` leaves a process running that keeps the connection alive. Every
//! other command on this computer reads the connection that process saved.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hebbian_rua::contracts::{
    ClientName, ConnectRequest, ConnectionId, RobotSession, SessionPhase,
};
use hebbian_rua::{Error, RuaClient};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::ConnectArgs;
use crate::hosted_session;
use crate::output::{Failure, json_value};
use crate::target::Target;

const STARTING_LIMIT: Duration = Duration::from_secs(60);
const STARTING_POLL: Duration = Duration::from_millis(50);

#[derive(Serialize, Deserialize)]
struct SavedConnection {
    connection_id: ConnectionId,
}

/// Where one robot's connection is saved. A name keeps a separate connection.
struct ConnectionFiles {
    saved: PathBuf,
    lock: PathBuf,
}

impl ConnectionFiles {
    fn locate(robot_url: &str, name: Option<&ClientName>) -> Result<Self, Error> {
        let directory = hosted_session::configuration_directory()?.join("connections");
        let mut file_name = file_name_part(robot_url);
        if let Some(name) = name {
            file_name.push('@');
            file_name.push_str(&file_name_part(name.as_str()));
        }
        Ok(Self {
            saved: directory.join(format!("{file_name}.json")),
            lock: directory.join(format!("{file_name}.lock")),
        })
    }

    fn read(&self) -> Option<SavedConnection> {
        serde_json::from_slice(&std::fs::read(&self.saved).ok()?).ok()
    }

    fn save(&self, connection: &SavedConnection) -> std::io::Result<()> {
        // INVARIANT: Other commands read a whole file or none.
        let mut file = tempfile::NamedTempFile::new_in(parent(&self.saved))?;
        serde_json::to_writer(file.as_file_mut(), connection)?;
        file.persist(&self.saved).map_err(|error| error.error)?;
        Ok(())
    }

    fn forget(&self) {
        let _ = std::fs::remove_file(&self.saved);
    }

    /// Become the process that keeps this connection, unless another already does.
    // WHY: The system releases the lock however that process ends.
    fn claim(&self) -> std::io::Result<Option<File>> {
        std::fs::create_dir_all(parent(&self.lock))?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("."))
}

fn file_name_part(text: &str) -> String {
    use std::fmt::Write as _;

    text.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "_{byte:02x}");
        }
        encoded
    })
}

fn io_failure(error: &std::io::Error) -> Failure {
    Failure::Io(format!("RUA connection storage: {error}"))
}

/// Send this command through the connection `rua connect` made on this computer.
pub(super) async fn attach(server: &RuaClient, name: Option<&ClientName>) -> Result<(), Failure> {
    // WHY: Without a saved connection the server explains how to connect.
    if let Ok(files) = ConnectionFiles::locate(&server.robot_url().await?, name)
        && let Some(saved) = files.read()
    {
        server.use_connection(saved.connection_id);
    }
    Ok(())
}

pub(super) async fn connect(
    server: &RuaClient,
    target: &Target,
    arguments: &ConnectArgs,
    name: Option<&ClientName>,
) -> Result<Value, Failure> {
    let files = ConnectionFiles::locate(&server.robot_url().await?, name)?;
    if arguments.foreground {
        return hold(server, &files, arguments, name).await;
    }
    if let Some(session) = existing_session(server, &files).await? {
        return report(&session, arguments, false);
    }
    start_background(target, arguments, name).await
}

/// The session this computer is already connected to.
async fn existing_session(
    server: &RuaClient,
    files: &ConnectionFiles,
) -> Result<Option<RobotSession>, Failure> {
    let deadline = tokio::time::Instant::now() + STARTING_LIMIT;
    // WHY: Another command can be connecting or disconnecting right now. Wait for
    // the process that holds the lock to save its connection or exit.
    while files.claim().map_err(|error| io_failure(&error))?.is_none() {
        if files.read().is_some()
            && let Some(session) = server.get_session().await?
            && session.phase == SessionPhase::Active
        {
            return Ok(Some(session));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Failure::Sdk(Error::Timeout(
                "another rua connect on this computer",
            )));
        }
        tokio::time::sleep(STARTING_POLL).await;
    }
    Ok(None)
}

/// Keep this computer connected until it disconnects or the session ends.
async fn hold(
    server: &RuaClient,
    files: &ConnectionFiles,
    arguments: &ConnectArgs,
    name: Option<&ClientName>,
) -> Result<Value, Failure> {
    let Some(_claim) = files.claim().map_err(|error| io_failure(&error))? else {
        return Err(Failure::Usage(
            "This computer is already connected to the robot. Run rua disconnect first, \
             or pass --connection NAME for a separate connection"
                .into(),
        ));
    };
    let session = server
        .connect_to_robot(&ConnectRequest {
            client: client_name(name)?,
            record: !arguments.no_record,
        })
        .await?;
    let saved = server
        .connection_id()
        .map(|connection_id| files.save(&SavedConnection { connection_id }));
    if let Some(Err(error)) = saved {
        server.disconnect_from_robot().await?;
        return Err(io_failure(&error));
    }
    let started = session.clients.len() == 1;
    // WHY: The process that started this one reads a single line, then exits.
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        report(&session, arguments, started)?
    );
    tokio::select! {
        () = server.wait_until_disconnected() => {}
        () = stop_requested() => {}
    }
    files.forget();
    json_value(&json!({ "disconnected": true, "session": server.disconnect_from_robot().await? }))
}

async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn report(
    session: &RobotSession,
    arguments: &ConnectArgs,
    started: bool,
) -> Result<Value, Failure> {
    let mut report = json!({ "connected": true, "started_session": started, "session": session });
    // WHY: The first client decides about recording, so a later choice has no effect.
    let note = match (&session.recording, arguments.no_record) {
        (Some(_), true) => Some("This session was already being recorded"),
        (None, false) => Some("This session was started without a recording"),
        _ => None,
    };
    if let (Some(note), Some(fields)) = (note, report.as_object_mut()) {
        fields.insert("note".into(), json_value(&note)?);
    }
    Ok(report)
}

fn client_name(name: Option<&ClientName>) -> Result<ClientName, Failure> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "rua".into());
    let host_name = gethostname::gethostname().to_string_lossy().into_owned();
    let computer = host_name.split('.').next().unwrap_or(&host_name);
    let client = match name {
        Some(name) => format!("{name} ({user}@{computer})"),
        None => format!("{user}@{computer}"),
    };
    ClientName::try_from(
        client
            .chars()
            .take(100)
            .collect::<String>()
            .trim()
            .to_owned(),
    )
    .map_err(Failure::Usage)
}

/// Leave a process running that keeps the connection, and wait until it is connected.
async fn start_background(
    target: &Target,
    arguments: &ConnectArgs,
    name: Option<&ClientName>,
) -> Result<Value, Failure> {
    let io_error =
        |error: std::io::Error| Failure::Io(format!("Cannot start rua connect: {error}"));
    let mut command = std::process::Command::new(std::env::current_exe().map_err(io_error)?);
    command
        .args(["connect", "--foreground", "--raw", "--api-url"])
        .arg(&target.api_url);
    if let Some(robot) = &target.robot {
        command.arg("--robot").arg(robot);
    }
    if let Some(name) = name {
        command.arg("--connection").arg(name.as_str());
    }
    if arguments.no_record {
        command.arg("--no-record");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // INVARIANT: Closing the terminal or interrupting this command must not
    // disconnect the robot.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        );
    }
    let mut child = command.spawn().map_err(io_error)?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(Failure::Io("Cannot read from rua connect".into()));
    };
    tokio::task::spawn_blocking(move || {
        let mut first_line = String::new();
        BufReader::new(stdout)
            .read_line(&mut first_line)
            .map_err(io_error)?;
        if let Ok(report) = serde_json::from_str(&first_line) {
            return Ok(report);
        }
        let mut problem = String::new();
        stderr.read_to_string(&mut problem).map_err(io_error)?;
        let status = child.wait().map_err(io_error)?;
        Err(Failure::Background {
            exit_code: status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(1),
            error: problem
                .lines()
                .rev()
                .find_map(|line| serde_json::from_str::<Value>(line).ok())
                .unwrap_or_else(|| json!({ "error": { "kind": "io", "detail": problem.trim() } })),
        })
    })
    .await
    .map_err(|error| Failure::Io(error.to_string()))?
}

pub(super) async fn disconnect(
    server: &RuaClient,
    everyone: bool,
    name: Option<&ClientName>,
) -> Result<Value, Failure> {
    let session = if everyone {
        server.disconnect_everyone().await?
    } else {
        let files = ConnectionFiles::locate(&server.robot_url().await?, name)?;
        match files.read() {
            Some(saved) => {
                server.use_connection(saved.connection_id);
                let session = server.disconnect_from_robot().await?;
                files.forget();
                session
            }
            None => server.get_session().await?,
        }
    };
    json_value(&json!({ "disconnected": true, "session": session }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_and_names_never_share_a_connection_file() {
        let names = [
            ("https://api.example.com/v1/robots/a", None),
            ("https://api.example.com/v1/robots/a", Some("b")),
            ("https://api.example.com/v1/robots/a@b", None),
            ("https://api.example.com/v1/robots/a", Some("B c")),
            ("https://api.example.com/v1/robots/a", Some("B_c")),
        ]
        .map(|(url, name)| (file_name_part(url), name.map(file_name_part)));
        let distinct: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(distinct.len(), names.len());
        assert!(names.iter().all(|(url, _)| !url.contains(['/', '@'])));
    }
}
