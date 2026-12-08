use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, NamedGroup, RootCertStore};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use super::server_command;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::test]
async fn remote_controller_negotiates_hybrid_tls_and_accepts_classical_peers() -> anyhow::Result<()>
{
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let fixtures = root.join("server/tests/fixtures");
    let certificate = fixtures.join("controller-loopback-test-cert.pem");
    // WHY: This public test key is only used for a localhost certificate.
    let key = fixtures.join("controller-loopback-test-key.pem");
    let temporary = tempfile::tempdir()?;
    let directory = temporary.path();
    let configuration = directory.join("server.json");
    let listening_address = {
        let reservation = TcpListener::bind(("127.0.0.1", 0)).await?;
        reservation.local_addr()?
    };
    let credential = Uuid::new_v4().to_string();
    std::fs::write(
        &configuration,
        serde_json::to_vec(&serde_json::json!({
            "arms": {"arm": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm"}},
            "controllers": {"main": {"arms": ["arm"], "deployment": {
                "mode": "remote",
                "address": listening_address,
                "credential_env": "RUA_CONTROLLER_CREDENTIAL",
                "tls_certificate": certificate,
                "tls_key": key
            }}}
        }))?,
    )?;
    let mut server = server_command(&root, directory, &configuration)
        .env("RUA_CONTROLLER_CREDENTIAL", &credential)
        .spawn()?;
    let mut server_output = BufReader::new(server.stderr.take().unwrap()).lines();
    let http_address = tokio::time::timeout(STARTUP_TIMEOUT, async {
        while let Some(line) = server_output.next_line().await? {
            if let Some(address) = line.strip_prefix("HTTP on ") {
                return Ok(address.to_owned());
            }
            eprintln!("{line}");
        }
        anyhow::bail!("remote server exited before publishing its HTTP address")
    })
    .await??;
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
    let relay = tokio::spawn(relay_controller_tls(proxy, listening_address, send_group));
    let mut controller = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .current_dir(&root)
        .args(["controller", "--server-endpoint", &endpoint])
        .env("RUA_CONTROLLER_CREDENTIAL", &credential)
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
        // WHY: The server reports the group online after the authenticated controller connects.
        let http = reqwest::Client::new();
        loop {
            let statuses: serde_json::Value = http
                .get(format!("{http_address}/controllers"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if statuses["main"]["phase"] == "online" {
                break;
            }
            assert!(controller.try_wait()?.is_none(), "remote controller exited");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    relay.abort();
    result??;
    Ok(())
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
    let mut connections = tokio::task::JoinSet::new();
    connections
        .spawn(async move { tokio::io::copy_bidirectional(&mut controller, &mut server).await });
    loop {
        tokio::select! {
            connection = proxy.accept() => {
                let (mut controller, _) = connection?;
                connections.spawn(async move {
                    let mut server = TcpStream::connect(address).await?;
                    tokio::io::copy_bidirectional(&mut controller, &mut server).await
                });
            }
            Some(result) = connections.join_next() => {
                result??;
            }
        }
    }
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
