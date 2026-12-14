#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    reason = "This integration-test target may abort on failed setup or unexpected outcomes."
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hebbian_rua_schema::openapi_json;
use serde_json::Value;

fn probe(address: SocketAddr, path: &str, token: &str) -> (u16, Option<String>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "PATCH {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, _) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let allow = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("allow")
            .then(|| value.trim().to_owned())
    });
    (status, allow)
}

fn registered_paths(source: &str, prefix: &str) -> BTreeSet<String> {
    source
        .split(".route(")
        .skip(1)
        .filter_map(|call| {
            let literal = call.trim_start().strip_prefix('"')?;
            let path = &literal[..literal.find('"')?];
            Some(format!("{prefix}{path}").replace("{*", "{"))
        })
        .collect()
}

#[tokio::test]
async fn the_openapi_document_matches_the_routers() {
    let token = uuid::Uuid::new_v4().to_string();
    let scratch = tempfile::tempdir().unwrap();
    let config = scratch.path().join("server.json");
    std::fs::write(
        &config,
        serde_json::json!({
            "arms": {"arm": {"profile": "so101-sim-only-no-real-arm", "profile_arm": "arm"}},
            "controllers": {"main": {"arms": ["arm"], "deployment": {"mode": "stand_in"}}},
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_hebbian-rua-server"))
        .env("RUA_MANAGEMENT_TOKEN", &token)
        .arg("serve")
        .arg("--configuration-directory")
        .arg(scratch.path().join("configurations"))
        .arg("--config")
        .arg(config)
        .arg("--profile-directory")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../robots"))
        .arg("--work-directory")
        .arg(scratch.path().join("work"))
        .arg("--recordings-directory")
        .arg(scratch.path().join("recordings"))
        .args([
            "--http-address",
            "127.0.0.1:0",
            "--media-address",
            "127.0.0.1:0",
            "--local-only-no-remote-cameras",
        ])
        .kill_on_drop(true)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = tokio::io::BufReader::new(server.stderr.take().unwrap());
    let address = tokio::time::timeout(Duration::from_secs(10), async {
        use tokio::io::AsyncBufReadExt as _;
        let mut startup = String::new();
        loop {
            let mut line = String::new();
            let read = stderr.read_line(&mut line).await.unwrap();
            assert!(read != 0, "The server exited during startup: {startup}");
            startup.push_str(&line);
            if let Some(address) = line.trim_end().strip_prefix("HTTP on http://") {
                break address.parse::<SocketAddr>().unwrap();
            }
        }
    })
    .await
    .expect("The server starts within ten seconds");

    let capabilities = reqwest::get(format!("http://{address}/capabilities"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        capabilities,
        serde_json::json!({"remote_cameras": false, "recording": false}),
    );

    let document: Value = serde_json::from_str(&openapi_json(env!("CARGO_PKG_VERSION"))).unwrap();
    let mut documented = BTreeMap::new();
    for (path, operations) in document["paths"].as_object().unwrap() {
        documented.insert(
            path.clone(),
            operations
                .as_object()
                .unwrap()
                .keys()
                .map(|method| method.to_uppercase())
                .collect::<BTreeSet<_>>(),
        );
    }
    for (path, methods) in &documented {
        let filled = path
            .replace("{controller_id}", "main")
            .replace(['{', '}'], "");
        let (status, allow) = probe(address, &filled, &token);
        assert_eq!(status, 405, "{path} is documented but not routed");
        let mut routed_methods: BTreeSet<String> = allow
            .unwrap_or_default()
            .split(',')
            .map(|method| method.trim().to_owned())
            .filter(|method| !method.is_empty())
            .collect();
        // CONSTRAINT: Axum answers HEAD wherever it answers GET.
        if routed_methods.contains("GET") {
            routed_methods.remove("HEAD");
        }
        assert_eq!(&routed_methods, methods, "methods of {path}");
    }

    assert_registered_paths_match_documentation(&documented.into_keys().collect());
    server.kill().await.unwrap();
}

fn assert_registered_paths_match_documentation(documented_paths: &BTreeSet<String>) {
    // CONSTRAINT: Axum exposes no path inventory. HTTP probes can check each
    // documented route, while the registration scan also catches undocumented paths.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
    let mut registered = BTreeSet::new();
    registered.extend(registered_paths(
        &read("server-core/src/server_api/http.rs"),
        "",
    ));
    registered.extend(registered_paths(
        &read("server-core/src/server_api/history_http.rs"),
        "",
    ));
    registered.extend(registered_paths(&read("server/src/web.rs"), ""));
    registered.extend(registered_paths(&read("server/src/camera_proxy.rs"), ""));
    registered.extend(registered_paths(&read("server/src/run_telemetry.rs"), ""));
    registered.extend(registered_paths(
        &read("server/src/controller_supervisor.rs"),
        "",
    ));
    registered.extend(registered_paths(&read("server/src/recording.rs"), ""));
    registered.extend(registered_paths(&read("recordings/src/routes.rs"), ""));
    registered.extend(registered_paths(&read("server/src/run/groups.rs"), ""));
    registered.extend(registered_paths(
        &read("server/src/run/trace_archives.rs"),
        "",
    ));
    registered.extend(registered_paths(
        &read("server/src/run/groups/workspaces.rs"),
        "",
    ));
    registered.extend(
        registered_paths(&read("server/src/run/groups/workspaces/tokens.rs"), "")
            .into_iter()
            .filter(|path| path.starts_with("/v1/")),
    );
    registered.extend(registered_paths(
        &read("server/src/run/management.rs"),
        "/v1/controllers/{controller_id}",
    ));
    // CONSTRAINT: The Azure deployment preflight uses this origin-only route.
    registered.remove("/controllers/{group}/deployment-readiness");
    let controller_paths = registered
        .iter()
        .filter(|path| {
            !path.starts_with("/v1/") && path.as_str() != "/controllers/{group}/pairing-code"
        })
        .map(|path| format!("/v1/controllers/{{controller_id}}{path}"))
        .collect::<Vec<_>>();
    registered.extend(controller_paths);
    assert_eq!(
        &registered, documented_paths,
        "routed paths against documented paths"
    );
}
