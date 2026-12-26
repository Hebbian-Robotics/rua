#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

use std::sync::Arc;

use hebbian_rua_core::server_api::DiscardTelemetry;
use hebbian_rua_core::server_api::{HttpListener, HttpScope, HttpServer};

fn get(address: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8_lossy(&response[..header_end]).to_string();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut body = response[header_end + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body);
    }
    (status, body)
}

fn dechunk(mut chunked: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let line_end = chunked.windows(2).position(|pair| pair == b"\r\n").unwrap();
        let size =
            usize::from_str_radix(std::str::from_utf8(&chunked[..line_end]).unwrap(), 16).unwrap();
        if size == 0 {
            return body;
        }
        let start = line_end + 2;
        body.extend_from_slice(&chunked[start..start + size]);
        chunked = &chunked[start + size + 2..];
    }
}

#[test]
fn server_without_control_groups_reports_unavailable() {
    let server = HttpServer::start(
        "127.0.0.1:0",
        Vec::new(),
        Arc::new(DiscardTelemetry),
        Arc::default(),
        |_, _| Ok(axum::Router::new()),
    )
    .unwrap();
    server.job_runtime().attach_control_groups(
        std::collections::BTreeMap::new(),
        Arc::new(hebbian_rua_controller::motion_authority::MotionAuthority::new()),
    );
    assert_eq!(get(server.local_address(), "/state").0, 503);
    assert_eq!(get(server.local_address(), "/events").0, 503);
    let (status, body) = get(server.local_address(), "/version");
    assert_eq!(status, 200);
    let version: hebbian_contracts::ServerVersion = serde_json::from_slice(&body).unwrap();
    assert_eq!(version.version, env!("CARGO_PKG_VERSION"));
    let deployment_revision = std::env::var("RUA_DEPLOYMENT_REVISION").unwrap_or_default();
    let expected_commit = if deployment_revision.is_empty() {
        option_env!("RUA_BUILD_COMMIT")
    } else {
        Some(deployment_revision.as_str())
    };
    assert_eq!(version.commit.as_deref(), expected_commit);
    assert_eq!(
        version.binary_commit.as_deref(),
        option_env!("RUA_BUILD_COMMIT")
    );
    server.close();
}

#[test]
fn same_named_traces_have_distinct_download_ids_across_restarts() {
    let directory = tempfile::tempdir().unwrap();
    let left = directory.path().join("left");
    let right = directory.path().join("right");
    let name = "controller-trace.jsonl";
    let left_contents = "{\"cycle\":1}\n".repeat(1000);
    let right_contents = "{\"cycle\":2}\n".repeat(1100);
    for (control_group, contents) in [(&left, &left_contents), (&right, &right_contents)] {
        std::fs::create_dir(control_group).unwrap();
        std::fs::write(control_group.join(name), contents).unwrap();
    }
    std::fs::write(directory.path().join("secret.txt"), "not a trace").unwrap();
    let start_server = |directories| {
        HttpServer::start(
            "127.0.0.1:0",
            directories,
            Arc::new(DiscardTelemetry),
            Arc::default(),
            |_, _| Ok(axum::Router::new()),
        )
        .unwrap()
    };
    let list_traces = |address| {
        let (status, body) = get(address, "/traces");
        assert_eq!(status, 200);
        let traces: Vec<hebbian_contracts::TraceFile> = serde_json::from_slice(&body).unwrap();
        assert_eq!(traces.len(), 2);
        assert!(traces.iter().all(|trace| trace.name == name));
        traces
    };
    let server = start_server(vec![left.clone(), right.clone()]);
    let address = server.local_address();
    let (status, body) = get(address, "/health");
    assert_eq!(status, 200);
    assert_eq!(body, br#"{"status":"ok"}"#);
    let traces = list_traces(address);
    assert_ne!(traces[0].id, traces[1].id);
    server.close();

    let restarted = start_server(vec![right, left]);
    let address = restarted.local_address();
    let relisted = list_traces(address);
    for contents in [left_contents, right_contents] {
        let first = traces
            .iter()
            .find(|trace| trace.size_bytes == contents.len() as u64)
            .unwrap();
        let second = relisted
            .iter()
            .find(|trace| trace.size_bytes == contents.len() as u64)
            .unwrap();
        assert_eq!(first.id, second.id);
        let (status, compressed) = get(address, &format!("/traces/{}", first.id));
        assert_eq!(status, 200);
        let mut decompressed = String::new();
        flate2::read::GzDecoder::new(compressed.as_slice())
            .read_to_string(&mut decompressed)
            .unwrap();
        assert_eq!(decompressed, contents);
    }

    for unknown in [
        "/traces/controller-trace.jsonl",
        "/traces/..%2Fsecret.txt",
        "/traces/%2E%2E%2Fsecret.txt",
        "/traces/secret.txt",
        "/traces/..",
    ] {
        assert_eq!(get(address, unknown).0, 404, "{unknown}");
    }
    restarted.close();
}

#[test]
fn scopes_on_the_same_listener_have_independent_instances_and_traces() {
    let directory = tempfile::tempdir().unwrap();
    let left_directory = directory.path().join("left");
    let right_directory = directory.path().join("right");
    for directory in [&left_directory, &right_directory] {
        std::fs::create_dir(directory).unwrap();
        std::fs::write(directory.join("controller-trace.jsonl"), "{\"cycle\":1}\n").unwrap();
    }
    let (listener, ()) = HttpListener::start("127.0.0.1:0", |runtime, _| {
        let scope = |trace_directory| {
            HttpScope::new(
                hebbian_rua_core::runtime::JobRuntime::new(runtime, Arc::default()),
                vec![trace_directory],
                Arc::new(DiscardTelemetry),
            )
            .routes()
        };
        Ok((
            axum::Router::new()
                .nest("/left", scope(left_directory))
                .nest("/right", scope(right_directory)),
            (),
        ))
    })
    .unwrap();
    let address = listener.local_address();
    let (left_status, left_instance) = get(address, "/left/instance");
    let (right_status, right_instance) = get(address, "/right/instance");
    assert_eq!((left_status, right_status), (200, 200));
    assert_ne!(left_instance, right_instance);
    assert_eq!(get(address, "/instance").0, 404);

    let (status, body) = get(address, "/left/traces");
    assert_eq!(status, 200);
    let left_traces: Vec<hebbian_contracts::TraceFile> = serde_json::from_slice(&body).unwrap();
    let [left_trace] = left_traces.as_slice() else {
        panic!("expected exactly one trace for the left scope");
    };
    assert_eq!(
        get(address, &format!("/left/traces/{}", left_trace.id)).0,
        200
    );
    assert_eq!(
        get(address, &format!("/right/traces/{}", left_trace.id)).0,
        404
    );
    listener.close();
}

#[test]
fn an_address_in_use_is_refused_with_the_address_and_the_reason() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let Err(error) = HttpServer::start(
        &address,
        Vec::new(),
        Arc::new(DiscardTelemetry),
        Arc::default(),
        |_, _| Ok(axum::Router::new()),
    ) else {
        panic!("a second server bound {address}");
    };
    let message = format!("{error:#}");
    assert!(message.contains(&address), "{message}");
    assert!(message.contains("in use"), "{message}");
}
