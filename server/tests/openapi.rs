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
use std::sync::Arc;
use std::time::Duration;

use hebbian_rua_core::server_api::HttpServer;
use hebbian_rua_schema::openapi_json;
use hebbian_rua_server::web::{self, CameraForwarding, WebSettings};
use serde_json::Value;

fn probe(address: SocketAddr, path: &str) -> (u16, Option<String>) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "PATCH {path} HTTP/1.1\r\nHost: server.local\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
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

#[test]
fn the_openapi_document_matches_the_routers() {
    let scratch = tempfile::tempdir().unwrap();
    let settings = WebSettings {
        local_cameras_only: true,
        recordings_directory: scratch.path().join("recordings"),
        enable_recording: false,
        media_address: None,
        camera_forwarding: CameraForwarding::Enabled,
        media_executable: scratch.path().join("hebbian-rua-media"),
        room: None,
        phone_page_url: web::DEFAULT_PHONE_PAGE_URL.into(),
        media_status: hebbian_rua_server::media_status::MediaStatus::default(),
    };
    let live_run = Arc::new(hebbian_rua_server::run_telemetry::LiveRunStore::default());
    let server = HttpServer::start(
        "127.0.0.1:0",
        Vec::new(),
        live_run.clone(),
        Arc::default(),
        |runtime, bound| {
            let (routes, _manager) = web::mount(
                runtime,
                bound,
                settings,
                web::MediaCapabilities::LocalOnly,
                || true,
            );
            Ok(routes
                .merge(hebbian_rua_server::run_telemetry::routes(live_run))
                .merge(hebbian_rua_server::controller_supervisor::group_router(
                    std::collections::BTreeMap::from([(
                        "main".to_owned(),
                        hebbian_rua_server::controller_supervisor::ControllerSupervisor::unmanaged(
                        ),
                    )]),
                )))
        },
    )
    .unwrap();

    let document: Value = serde_json::from_str(&openapi_json(env!("CARGO_PKG_VERSION"))).unwrap();
    let mut documented = BTreeMap::new();
    let mut media_paths = BTreeSet::new();
    for (path, operations) in document["paths"].as_object().unwrap() {
        let operations = operations.as_object().unwrap();
        if operations
            .values()
            .any(|operation| operation["x-direct-media"].as_bool() == Some(true))
        {
            media_paths.insert(path.clone());
        }
        documented.insert(
            path.clone(),
            operations
                .keys()
                .map(|method| method.to_uppercase())
                .collect::<BTreeSet<_>>(),
        );
    }
    for (path, methods) in &documented {
        let filled = path.replace(['{', '}'], "");
        let (status, allow) = probe(server.local_address(), &filled);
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

    assert_registered_paths_match_documentation(&documented.into_keys().collect(), &media_paths);
}

fn assert_registered_paths_match_documentation(
    documented_paths: &BTreeSet<String>,
    media_paths: &BTreeSet<String>,
) {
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
    assert_eq!(
        &registered_paths(&read("livekit-cameras/src/snapshots.rs"), ""),
        media_paths,
        "direct media routes against documented overrides"
    );
    assert_eq!(
        &registered, documented_paths,
        "routed paths against documented paths"
    );
}
