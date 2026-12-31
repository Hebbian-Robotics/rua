use std::io;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hebbian_contracts::{ControlGroupMode, RobotState, UnixNanos};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, NamedGroup, RootCertStore};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use super::server_command;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::test]
async fn pair_only_preserves_the_code_until_it_can_save_a_new_connection() -> anyhow::Result<()> {
    use std::io::Seek as _;
    use std::os::unix::fs::PermissionsExt as _;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fixtures = root.join("server/tests/fixtures");
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let database_path = directory.join("rua.sqlite3");
    let address = TcpListener::bind(("127.0.0.1", 0)).await?.local_addr()?;
    let settings = write_remote_record(directory, &fixtures, &database_path, address)?;
    let mut server = server_command(&root, directory, &database_path)
        .arg("--config")
        .arg(settings)
        .env(
            "RUA_CONTROLLER_ROOT_KEY",
            hex::encode((0u8..32).collect::<Vec<_>>()),
        )
        .spawn()?;
    let mut server_output = BufReader::new(server.stderr.take().unwrap()).lines();
    wait_for_http_address(&mut server_output).await?;
    let code = hebbian_rua_server::controller_pairing::issue_code(&directory.join("pairing-code"))?;
    let mut input = tempfile::tempfile()?;
    writeln!(input, "{code}")?;
    input.rewind()?;
    let endpoint = format!("https://localhost:{}", address.port());
    let pair = |path: Option<&Path>| -> anyhow::Result<_> {
        let mut command =
            tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-controller"));
        command
            .args(["controller", "--pair-only", "--server-endpoint", &endpoint])
            .current_dir(directory)
            .env("HOME", directory)
            .env("XDG_CONFIG_HOME", "relative")
            .env(
                "SSL_CERT_FILE",
                fixtures.join("controller-loopback-test-cert.pem"),
            )
            .env_remove("SSL_CERT_DIR")
            .stdin(input.try_clone()?)
            .kill_on_drop(true);
        if let Some(path) = path {
            command.arg("--connection-file").arg(path);
        }
        Ok(command)
    };
    // INVARIANT: With a relative XDG_CONFIG_HOME the CLI saves under HOME.
    let connection = directory.join(".config/rua/controller.json");
    std::fs::create_dir_all(directory.join(".config/rua"))?;
    let lock = std::fs::File::create(connection.with_added_extension("lock"))?;
    lock.try_lock()?;
    let busy = pair(None)?.output().await?;
    assert!(!busy.status.success());
    assert_eq!(
        serde_json::from_slice::<String>(&busy.stdout)?,
        "connection_in_use"
    );
    drop(lock);
    let existing = directory.join("existing.json");
    std::fs::write(&existing, b"keep")?;
    let occupied = pair(Some(&existing))?.output().await?;
    assert!(!occupied.status.success());
    assert_eq!(
        serde_json::from_slice::<String>(&occupied.stdout)?,
        "connection_exists"
    );
    assert_eq!(std::fs::read(existing)?, b"keep");
    let dangling = directory.join("dangling.json");
    std::os::unix::fs::symlink(&connection, &dangling)?;
    assert!(!pair(Some(&dangling))?.output().await?.status.success());
    assert_eq!(input.try_clone()?.stream_position()?, 0);
    let output = tokio::time::timeout(STARTUP_TIMEOUT, pair(None)?.output()).await??;
    assert!(output.status.success());
    let metadata = connection.symlink_metadata()?;
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(connection)?)?;
    assert_eq!(saved["endpoint"], endpoint);
    let credential = super::remote_credential("main")?;
    assert_eq!(saved["credential"], credential);
    for log in [
        busy.stdout,
        busy.stderr,
        occupied.stdout,
        occupied.stderr,
        output.stdout,
        output.stderr,
    ] {
        let log = String::from_utf8_lossy(&log);
        assert!(!log.contains(&code.to_string()) && !log.contains(&credential));
    }
    Ok(())
}

#[tokio::test]
async fn managed_controller_reconnects_over_tls_without_restarting() -> anyhow::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fixtures = root.join("server/tests/fixtures");
    let certificate = fixtures.join("controller-loopback-test-cert.pem");
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let database_path = directory.join("rua.sqlite3");
    let listening_address = {
        let reservation = TcpListener::bind(("127.0.0.1", 0)).await?;
        reservation.local_addr()?
    };
    let credential = super::remote_credential("main")?;
    let settings = write_remote_record(directory, &fixtures, &database_path, listening_address)?;
    let mut server = server_command(&root, directory, &database_path)
        .arg("--config")
        .arg(&settings)
        .env(
            "RUA_CONTROLLER_ROOT_KEY",
            hex::encode((0u8..32).collect::<Vec<_>>()),
        )
        .spawn()?;
    let mut server_output = BufReader::new(server.stderr.take().unwrap()).lines();
    let api = wait_for_http_address(&mut server_output).await?;
    let robots: Vec<hebbian_contracts::Robot> = reqwest::get(format!("{api}/v1/robots"))
        .await?
        .error_for_status()?
        .json()
        .await?;
    let http_address = format!("{api}/v1/robots/{}", robots[0].id);
    let _drain_output = tokio::spawn(async move {
        while server_output
            .next_line()
            .await
            .is_ok_and(|line| line.is_some())
        {}
    });

    tokio::task::spawn_blocking(move || check_classical_handshake(listening_address)).await??;

    let proxy = TcpListener::bind(("127.0.0.1", 0)).await?;
    let endpoint = format!("https://localhost:{}", proxy.local_addr()?.port());
    let (send_group, receive_group) = tokio::sync::oneshot::channel();
    let (drop_connection, disconnect_requested) = tokio::sync::oneshot::channel();
    let (replacement_connected, wait_for_replacement) = tokio::sync::oneshot::channel();
    let relay = tokio::spawn(relay_controller_tls(
        proxy,
        listening_address,
        send_group,
        disconnect_requested,
        replacement_connected,
    ));
    let mut connection_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("connection.json"))?;
    connection_file.write_all(&serde_json::to_vec(&serde_json::json!({
        "endpoint": endpoint,
        "credential": credential
    }))?)?;
    drop(connection_file);
    let mut controller = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .current_dir(&root)
        .args(["controller", "--managed-child", "--connection-file"])
        .arg(directory.join("connection.json"))
        .env("SSL_CERT_FILE", &certificate)
        .env_remove("SSL_CERT_DIR")
        .kill_on_drop(true)
        .spawn()?;
    let result = tokio::time::timeout(STARTUP_TIMEOUT, async {
        assert_eq!(
            receive_group.await?,
            Some(NamedGroup::X25519MLKEM768),
            "controller and server should select the hybrid TLS group"
        );
        let http = reqwest::Client::new();
        start_holding(&http, &http_address, &mut controller).await?;
        drop_connection.send(()).unwrap();
        wait_for_replacement.await?;
        let reconnected_at = UnixNanos::now();
        wait_for_feedback(
            &http,
            &http_address,
            &mut controller,
            ControlGroupMode::Holding,
            reconnected_at,
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    relay.abort();
    result??;
    Ok(())
}

pub(crate) async fn wait_for_http_address(
    server_output: &mut tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
) -> anyhow::Result<String> {
    tokio::time::timeout(STARTUP_TIMEOUT, async {
        while let Some(line) = server_output.next_line().await? {
            if let Some(address) = line.strip_prefix("HTTP on ") {
                return Ok(address.to_owned());
            }
            eprintln!("{line}");
        }
        anyhow::bail!("remote server exited before publishing its HTTP address")
    })
    .await?
}

async fn start_holding(
    http: &reqwest::Client,
    http_address: &str,
    controller: &mut tokio::process::Child,
) -> anyhow::Result<()> {
    wait_for_feedback(
        http,
        http_address,
        controller,
        ControlGroupMode::Disabled,
        UnixNanos::default(),
    )
    .await?;
    enable_simulated_control_group(http, http_address).await?;
    wait_for_feedback(
        http,
        http_address,
        controller,
        ControlGroupMode::Holding,
        UnixNanos::default(),
    )
    .await?;
    Ok(())
}

async fn enable_simulated_control_group(
    http: &reqwest::Client,
    http_address: &str,
) -> anyhow::Result<()> {
    let instance: serde_json::Value = http
        .get(format!("{http_address}/instance"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let connected: serde_json::Value = http
        .post(format!("{http_address}/session/connect"))
        .json(&serde_json::json!({"client": "test", "record": false}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let connection = connected["connection_id"].as_str().unwrap_or_default();
    let answer: serde_json::Value = http
        .post(format!("{http_address}/commands"))
        .header("x-rua-connection", connection)
        .json(&serde_json::json!({
            "operation_id": Uuid::new_v4(),
            "server_instance_id": instance["id"],
            "control_group": "arm",
            "command": {"kind": "enable"}
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(answer["status"], "accepted", "{answer}");
    Ok(())
}

async fn wait_for_feedback(
    http: &reqwest::Client,
    http_address: &str,
    controller: &mut tokio::process::Child,
    expected_mode: ControlGroupMode,
    after: UnixNanos,
) -> anyhow::Result<()> {
    loop {
        assert!(
            controller.try_wait()?.is_none(),
            "managed controller exited"
        );
        let response: RobotState = http
            .get(format!("{http_address}/state"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if response
            .control_groups
            .first()
            .filter(|control_group| {
                control_group.mode == expected_mode && control_group.fault.is_none()
            })
            .and_then(|control_group| control_group.sampled_unix_nano)
            .is_some_and(|sample| sample > after)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn check_classical_handshake(address: SocketAddr) -> anyhow::Result<()> {
    let certificate = CertificateDer::from_pem_slice(include_bytes!(
        "../fixtures/controller-loopback-test-cert.pem"
    ))?;
    let mut trusted_roots = RootCertStore::empty();
    trusted_roots.add(certificate)?;
    let mut classical_provider = rustls::crypto::aws_lc_rs::default_provider();
    classical_provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    let configuration = ClientConfig::builder_with_provider(Arc::new(classical_provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(trusted_roots)
        .with_no_client_auth();
    let mut connection =
        ClientConnection::new(Arc::new(configuration), ServerName::try_from("localhost")?)?;
    let mut socket = std::net::TcpStream::connect_timeout(&address, STARTUP_TIMEOUT)?;
    socket.set_read_timeout(Some(STARTUP_TIMEOUT))?;
    socket.set_write_timeout(Some(STARTUP_TIMEOUT))?;
    connection.complete_io(&mut socket)?;
    assert_eq!(
        connection
            .negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name),
        Some(NamedGroup::X25519)
    );
    Ok(())
}

async fn relay_controller_tls(
    proxy: TcpListener,
    address: SocketAddr,
    send_group: tokio::sync::oneshot::Sender<Option<NamedGroup>>,
    disconnect_requested: tokio::sync::oneshot::Receiver<()>,
    replacement_connected: tokio::sync::oneshot::Sender<()>,
) -> io::Result<()> {
    let (mut controller, _) = proxy.accept().await?;
    let mut server = TcpStream::connect(address).await?;
    server
        .write_all(&read_tls_record(&mut controller).await?)
        .await?;
    let server_hello = read_tls_record(&mut server).await?;
    assert_eq!(server_hello[0], 22, "expected a TLS handshake record");
    send_group
        .send(server_hello_group(&server_hello[5..]))
        .unwrap();
    controller.write_all(&server_hello).await?;
    let mut active_connections = tokio::task::JoinSet::new();
    active_connections
        .spawn(async move { tokio::io::copy_bidirectional(&mut controller, &mut server).await });
    let mut disconnect_requested = disconnect_requested;
    loop {
        tokio::select! {
            _ = &mut disconnect_requested => break,
            accepted = proxy.accept() => {
                let (mut controller, _) = accepted?;
                active_connections.spawn(async move {
                    let mut server = TcpStream::connect(address).await?;
                    tokio::io::copy_bidirectional(&mut controller, &mut server).await
                });
            }
        }
    }
    active_connections.shutdown().await;
    let (mut controller, _) = proxy.accept().await?;
    let mut server = TcpStream::connect(address).await?;
    let _ = replacement_connected.send(());
    tokio::io::copy_bidirectional(&mut controller, &mut server).await?;
    Ok(())
}

async fn read_tls_record(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut header = [0; 5];
    stream.read_exact(&mut header).await?;
    let payload_length = u16::from_be_bytes([header[3], header[4]]);
    let mut record = header.to_vec();
    record.resize(header.len() + usize::from(payload_length), 0);
    stream.read_exact(&mut record[header.len()..]).await?;
    Ok(record)
}

fn server_hello_group(hello: &[u8]) -> Option<NamedGroup> {
    if *hello.first()? != 2 {
        return None;
    }
    // CONSTRAINT: TLS 1.3 ServerHello has a 38-byte prefix, a length-prefixed session ID,
    // a two-byte cipher suite, a compression byte and a two-byte extensions length.
    let session_id_length = usize::from(*hello.get(38)?);
    let mut extensions = hello.get(44 + session_id_length..)?;
    while let Some(header) = extensions.first_chunk::<4>() {
        let extension_type = u16::from_be_bytes([header[0], header[1]]);
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let data = extensions.get(4..4 + length)?;
        if extension_type == 51 {
            return Some(NamedGroup::from(u16::from_be_bytes(
                *data.first_chunk::<2>()?,
            )));
        }
        extensions = extensions.get(4 + length..)?;
    }
    None
}

fn write_remote_record(
    directory: &Path,
    fixtures: &Path,
    database_path: &Path,
    listening_address: SocketAddr,
) -> anyhow::Result<std::path::PathBuf> {
    for file in [
        "controller-loopback-test-cert.pem",
        "controller-loopback-test-key.pem",
    ] {
        std::fs::copy(fixtures.join(file), directory.join(file))?;
    }
    let settings = directory.join("server.json");
    std::fs::write(
        &settings,
        serde_json::to_vec(&serde_json::json!({"files_directory": directory}))?,
    )?;
    crate::controller_records::write(
        database_path,
        &serde_json::json!({"main": {
            "control_groups": {"arm": crate::controller_records::simulated_control_group(None)},
            "deployment": {
                "mode": "remote",
                "address": listening_address,
                "pairing_code_file": "pairing-code",
                "tls_certificate": "controller-loopback-test-cert.pem",
                "tls_key": "controller-loopback-test-key.pem"
            }
        }}),
    )?;
    Ok(settings)
}
