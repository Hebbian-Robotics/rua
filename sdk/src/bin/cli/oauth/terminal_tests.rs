use std::env;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::process::Stdio;
use std::time::Duration;

use nix::poll::{PollFd, PollFlags, poll};
use nix::pty::openpty;
use nix::sys::termios::{LocalFlags, tcgetattr};
use oauth2::CsrfToken;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

use super::{CALLBACK_PATH, CALLBACK_URL, Error, token_http_client, wait_for_callback};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const SCENARIO: &str = "RUA_TEST_CALLBACK_SCENARIO";
const TEST_NAME: &str = "oauth::terminal_tests::interactive_callback_keeps_input_private";

async fn receive_sign_in(scenario: &str) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    eprintln!("http://{}{CALLBACK_PATH}", listener.local_addr()?);
    let result = wait_for_callback(listener, CsrfToken::new("active".into()), None).await;
    if scenario == "cancel" {
        assert!(matches!(result, Err(Error::Connection(error)) if error.contains("canceled")));
    } else {
        assert_eq!(result?.secret(), "private-code");
    }
    eprintln!("finished");
    Ok(())
}

fn read_until(terminal: &mut File, display: &mut String, marker: &str) -> TestResult {
    while !display.contains(marker) {
        let mut descriptors = [PollFd::new(terminal.as_fd(), PollFlags::POLLIN)];
        assert_eq!(
            poll(&mut descriptors, 10_000u16)?,
            1,
            "waiting for {marker}"
        );
        let mut buffer = [0; 512];
        let count = terminal.read(&mut buffer)?;
        assert_ne!(count, 0);
        display.push_str(&String::from_utf8_lossy(&buffer[..count]));
    }
    Ok(())
}

#[tokio::test]
async fn interactive_callback_keeps_input_private() -> TestResult {
    // WHY: Give the real callback listener an isolated terminal without opening a browser
    // or occupying the registered port on a developer's machine.
    if let Ok(scenario) = env::var(SCENARIO) {
        return receive_sign_in(&scenario).await;
    }
    for scenario in ["paste", "cancel", "browser"] {
        let terminal = openpty(None, None)?;
        let original = tcgetattr(&terminal.slave)?;
        let mut input = File::from(terminal.master);
        let mut child = Command::new(env::current_exe()?)
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(SCENARIO, scenario)
            .stdin(terminal.slave.try_clone()?)
            .stderr(terminal.slave.try_clone()?)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut display = String::new();
        read_until(&mut input, &mut display, "Input is hidden.")?;
        assert!(
            !tcgetattr(&terminal.slave)?
                .local_flags
                .contains(LocalFlags::ECHO)
        );
        let query = "state=active&code=private-code";
        match scenario {
            "paste" => {
                write!(input, "{CALLBACK_URL}?state=wrong&code=private-code\r")?;
                read_until(&mut input, &mut display, "again.")?;
                write!(input, "{CALLBACK_URL}?{query}\r")?;
            }
            "cancel" => input.write_all(b"private-code\x03")?,
            _ => {
                input.write_all(b"private-code")?;
                let url = display.lines().next().ok_or("missing callback address")?;
                token_http_client()?
                    .get(format!("{url}?{query}"))
                    .send()
                    .await?
                    .error_for_status()?;
            }
        }
        assert!(
            timeout(Duration::from_secs(10), child.wait())
                .await??
                .success()
        );
        read_until(&mut input, &mut display, "finished")?;
        assert!(!display.contains("private-code"));
        assert_eq!(tcgetattr(&terminal.slave)?, original);
    }
    Ok(())
}
