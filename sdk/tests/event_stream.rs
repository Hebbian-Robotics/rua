//! Exercise the event stream lifecycle against a loopback HTTP server.

use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use futures_util::{StreamExt, stream};
use hebbian_rua::{ConnectOptions, Error, RobotSelector, RuaApi, RuaClient};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn open_event_stream(
    keepalive: bool,
    bearer_token: Option<&str>,
) -> Result<(RuaClient, mpsc::UnboundedReceiver<HeaderMap>), Box<dyn std::error::Error>> {
    let (requests, received) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/events",
        get(move |headers: HeaderMap| {
            let requests = requests.clone();
            async move {
                let resumed = headers.contains_key("last-event-id");
                let _ = requests.send(headers);
                let snapshot = Event::default().id("7").event("snapshot").data(
                    r#"{"server_instance_id":"server","sequence":7,"items":[],"run_sequence":0}"#,
                );
                let events = stream::iter((!resumed).then_some(Ok::<_, Infallible>(snapshot)))
                    .chain(stream::pending());
                let response = Sse::new(events);
                let response = if keepalive {
                    response
                        .keep_alive(KeepAlive::new().interval(Duration::from_secs(5)))
                        .into_response()
                } else {
                    response.into_response()
                };
                ([("x-rua-run-cursor", "server")], response)
            }
        }),
    );
    let server = start_router(app).await?;
    let (client, _) = RuaClient::connect_with_token(
        ConnectOptions {
            server,
            ..ConnectOptions::default()
        },
        bearer_token,
    )
    .await?;
    Ok((client, received))
}

/// The only robot the loopback API serves.
const ROBOT_ID: &str = "00000000-0000-4000-8000-0000000000aa";

/// Serve `robot` as the API's only robot and return the API URL.
async fn start_router(robot: Router) -> Result<String, Box<dyn std::error::Error>> {
    let listed = json!([{
        "id": ROBOT_ID, "workspace_id": "lab", "alias": null, "location_name": null,
        "control_groups": [], "cameras": null, "readiness": "ready", "reservation": "available",
        "can_control": true
    }]);
    let app = Router::new()
        .route("/v1/robots", get(move || async move { axum::Json(listed) }))
        .nest(&format!("/v1/robots/{ROBOT_ID}"), robot);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(url)
}

async fn connect_to_router(app: Router) -> Result<RuaClient, Box<dyn std::error::Error>> {
    Ok(RuaClient::connect(&start_router(app).await?).await?)
}

#[tokio::test]
async fn an_authenticated_stream_reconnects_with_its_token_and_last_event_id() -> TestResult {
    let (server, mut requests) = open_event_stream(false, Some("test-team-token")).await?;
    let sequence_updates = server.job_run_updates();
    let run_updates = server.run_updates();
    let first = requests.recv().await.ok_or("missing initial request")?;
    assert!(!first.contains_key("last-event-id"));
    assert_eq!(
        first.get("authorization"),
        Some(&"Bearer test-team-token".parse()?)
    );
    tokio::task::yield_now().await;
    tokio::time::pause();

    let resumed = tokio::time::timeout(Duration::from_secs(35), requests.recv())
        .await?
        .ok_or("missing resume request")?;
    assert_eq!(resumed.get("last-event-id"), Some(&"7".parse()?));
    assert_eq!(resumed.get("authorization"), first.get("authorization"));
    assert!(sequence_updates.has_changed().is_ok());
    assert!(!run_updates.is_closed());
    Ok(())
}

#[tokio::test]
async fn bearer_authentication_stays_on_the_configured_origin() -> TestResult {
    let gateway = start_router(
        Router::new()
            .route(
                "/cameras/wrist",
                get(|headers: HeaderMap| async move {
                    if headers
                        .get("authorization")
                        .is_some_and(|header| header == "Bearer test-team-token")
                    {
                        [1, 2, 3].into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                }),
            )
            .route(
                "/cameras/redirect",
                get(|| async { axum::response::Redirect::temporary("/cameras/wrist") }),
            ),
    )
    .await?;
    let api = RuaApi::open(&gateway, Some("test-team-token"))?;
    let client = RuaClient::open_robot(&api, ROBOT_ID, None)?;
    assert_eq!(client.camera_jpeg("wrist").await?.jpeg, [1, 2, 3]);
    assert!(client.camera_jpeg("redirect").await.is_err());
    Ok(())
}

#[tokio::test]
async fn keepalive_comments_keep_an_idle_stream_connected() -> TestResult {
    let (server, mut requests) = open_event_stream(true, None).await?;
    requests.recv().await.ok_or("missing initial request")?;
    tokio::time::pause();

    tokio::time::sleep(Duration::from_secs(32)).await;
    server.wait_until_connected().await?;
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

#[tokio::test]
async fn closing_the_event_stream_ends_a_pending_sequence_wait() -> TestResult {
    let (server, _requests) = open_event_stream(true, None).await?;
    let mut sequence = std::pin::pin!(server.next_job_run(0));
    tokio::select! {
        biased;
        _ = sequence.as_mut() => return Err("sequence wait completed before close".into()),
        () = std::future::ready(()) => {}
    }

    server.clone().close_event_stream();

    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), sequence).await?,
        Err(Error::Connection(message)) if message.contains("event stream is closed")
    ));
    Ok(())
}

#[tokio::test]
async fn closing_the_reader_ends_existing_and_future_subscriptions() -> TestResult {
    let (server, _requests) = open_event_stream(true, None).await?;
    let mut sequence_updates = server.job_run_updates();
    let mut run_updates = server.run_updates();
    server.clone().close_event_stream();

    assert!(
        tokio::time::timeout(Duration::from_secs(1), sequence_updates.changed())
            .await?
            .is_err()
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), run_updates.recv()).await?,
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    assert!(server.job_run_updates().has_changed().is_err());
    assert!(server.run_updates().is_closed());
    Ok(())
}

fn rotation_test_snapshot() -> Event {
    Event::default().id("server:1").event("snapshot").data(
        json!({
            "server_instance_id": "server",
            "sequence": 0,
            "run_sequence": 0,
            "items": [{
                "kind": "state",
                "state": { "control_groups": [] }
            }]
        })
        .to_string(),
    )
}

#[tokio::test]
async fn a_selected_robot_is_found_when_first_used_not_when_opened() -> TestResult {
    let unreachable = RuaApi::open("http://127.0.0.1:9", None)?;
    let offline = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &unreachable,
        RobotSelector::Only,
        None,
        |_| {},
    )?;
    assert!(matches!(
        offline.recording_status().await,
        Err(Error::Connection(_))
    ));

    let app = Router::new()
        .route(
            "/recording/status",
            get(|| async { axum::Json(json!({"state":"idle"})) }),
        )
        .route(
            "/events",
            get(|| async {
                (
                    [("x-rua-run-cursor", "server")],
                    Sse::new(
                        stream::iter([Ok::<_, Infallible>(rotation_test_snapshot())])
                            .chain(stream::pending()),
                    ),
                )
            }),
        );
    let api = RuaApi::open(&start_router(app).await?, None)?;
    let only = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &api,
        RobotSelector::Only,
        None,
        |_| {},
    )?;
    only.recording_status().await?;
    only.wait_until_connected().await?;
    let missing = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &api,
        RobotSelector::Alias("bench".into()),
        None,
        |_| {},
    )?;
    assert!(matches!(
        missing.recording_status().await,
        Err(Error::RobotSelection(_))
    ));
    assert!(matches!(
        missing.state().await,
        Err(Error::RobotSelection(_))
    ));
    assert!(matches!(
        missing.wait_until_connected().await,
        Err(Error::RobotSelection(_))
    ));
    Ok(())
}

#[tokio::test]
async fn event_waits_fail_immediately_when_selected_robot_is_missing() -> TestResult {
    let app = Router::new().route(
        "/events",
        get(|| async {
            (
                [("x-rua-run-cursor", "server")],
                Sse::new(
                    stream::iter([Ok::<_, Infallible>(rotation_test_snapshot())])
                        .chain(stream::pending()),
                ),
            )
        }),
    );
    let api = RuaApi::open(&start_router(app).await?, None)?;

    // Passing control: a matching selected robot resolves and satisfies wait_for_state.
    let only = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &api,
        RobotSelector::Only,
        None,
        |_| {},
    )?;
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        only.wait_for_state(|state| state.control_groups.is_empty()),
    )
    .await??;
    assert_eq!(state.control_groups.len(), 0);

    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let reported = std::sync::Arc::clone(&diagnostics);
    let missing = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &api,
        RobotSelector::Alias("bench".into()),
        None,
        move |message| {
            reported
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        },
    )?;

    let wait_state =
        tokio::time::timeout(Duration::from_secs(1), missing.wait_for_state(|_| true)).await?;
    assert!(
        matches!(wait_state, Err(Error::RobotSelection(ref message)) if message.contains("No robot matches alias bench")),
        "expected RobotSelection from wait_for_state, got {wait_state:?}"
    );

    let next_job = tokio::time::timeout(Duration::from_secs(1), missing.next_job_run(0)).await?;
    assert!(
        matches!(next_job, Err(Error::RobotSelection(ref message)) if message.contains("No robot matches alias bench")),
        "expected RobotSelection from next_job_run, got {next_job:?}"
    );

    let outcome =
        tokio::time::timeout(Duration::from_secs(1), missing.wait_for_outcome("cmd-1")).await?;
    assert!(
        matches!(outcome, Err(Error::RobotSelection(ref message)) if message.contains("No robot matches alias bench")),
        "expected RobotSelection from wait_for_outcome, got {outcome:?}"
    );

    let recorded = diagnostics
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        *recorded,
        Vec::<String>::new(),
        "selection failure must not start background reconnect diagnostics"
    );
    Ok(())
}

#[tokio::test]
async fn event_waits_on_a_closed_unselected_client_do_not_query_robots() -> TestResult {
    let robot_queries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&robot_queries);
    let app = Router::new().route(
        "/v1/robots",
        get(move || {
            let counted = std::sync::Arc::clone(&counted);
            async move {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::Json(json!([]))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    let api = RuaApi::open(&url, None)?;

    let closed = RuaClient::open_selected_robot_with_diagnostic_reporter(
        &api,
        RobotSelector::Alias("bench".into()),
        None,
        |_| {},
    )?;
    closed.close_event_stream();

    let wait_state =
        tokio::time::timeout(Duration::from_secs(1), closed.wait_for_state(|_| true)).await?;
    assert!(
        matches!(wait_state, Err(Error::Connection(ref message)) if message == "the server event stream is closed"),
        "expected closed stream error from wait_for_state, got {wait_state:?}"
    );

    let next_job = tokio::time::timeout(Duration::from_secs(1), closed.next_job_run(0)).await?;
    assert!(
        matches!(next_job, Err(Error::Connection(ref message)) if message == "the server event stream is closed"),
        "expected closed stream error from next_job_run, got {next_job:?}"
    );

    let outcome =
        tokio::time::timeout(Duration::from_secs(1), closed.wait_for_outcome("cmd-1")).await?;
    assert!(
        matches!(outcome, Err(Error::Connection(ref message)) if message == "the server event stream is closed"),
        "expected closed stream error from wait_for_outcome, got {outcome:?}"
    );

    assert_eq!(robot_queries.load(std::sync::atomic::Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn closing_during_robot_lookup_ends_event_waits_immediately() -> TestResult {
    #[derive(Clone, Copy)]
    enum WaitKind {
        State,
        NextJobRun,
        Outcome,
    }
    impl WaitKind {
        const fn label(self) -> &'static str {
            match self {
                Self::State => "wait_for_state",
                Self::NextJobRun => "next_job_run",
                Self::Outcome => "wait_for_outcome",
            }
        }
    }

    let (lookup_started, mut lookups) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/robots",
        get(move || {
            let lookup_started = lookup_started.clone();
            async move {
                let _ = lookup_started.send(());
                std::future::pending::<axum::Json<serde_json::Value>>().await
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    let api = RuaApi::open(&url, None)?;

    for wait_kind in [WaitKind::State, WaitKind::NextJobRun, WaitKind::Outcome] {
        let client = RuaClient::open_selected_robot_with_diagnostic_reporter(
            &api,
            RobotSelector::Alias("bench".into()),
            None,
            |_| {},
        )?;
        let waiter = client.clone();
        let label = wait_kind.label();
        let handle = tokio::spawn(async move {
            match wait_kind {
                WaitKind::State => waiter.wait_for_state(|_| true).await.map(|_| ()),
                WaitKind::NextJobRun => waiter.next_job_run(0).await.map(|_| ()),
                WaitKind::Outcome => waiter.wait_for_outcome("cmd-1").await.map(|_| ()),
            }
        });

        tokio::time::timeout(Duration::from_secs(2), lookups.recv())
            .await?
            .ok_or("expected /v1/robots lookup to start")?;
        client.close_event_stream();

        let result = tokio::time::timeout(Duration::from_secs(1), handle).await??;
        assert!(
            matches!(result, Err(Error::Connection(ref message)) if message == "the server event stream is closed"),
            "expected closed stream error from {label}, got {result:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn recording_requests_are_independent_of_the_shared_reader() -> TestResult {
    let (requests, mut received) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/recording/status",
            get(|| async { axum::Json(json!({"state":"idle"})) }),
        )
        .route(
            "/events",
            get(move || {
                let requests = requests.clone();
                async move {
                    let _ = requests.send(());
                    (
                        [("x-rua-run-cursor", "server")],
                        Sse::new(
                            stream::iter([Ok::<_, Infallible>(rotation_test_snapshot())])
                                .chain(stream::pending()),
                        ),
                    )
                }
            }),
        );
    let api = RuaApi::open(&start_router(app).await?, None)?;
    let client = RuaClient::open_robot(&api, ROBOT_ID, None)?;
    let other = client.clone();
    client.recording_status().await?;
    assert!(received.is_empty());
    tokio::try_join!(client.state(), other.wait_until_connected())?;
    received.try_recv()?;
    assert!(received.is_empty());
    other.close_event_stream();
    assert!(client.state().await.is_err());
    client.recording_status().await?;
    assert!(received.is_empty());
    Ok(())
}

#[tokio::test]
async fn planned_rotation_resumes_the_cursor_until_the_reader_is_closed() -> TestResult {
    let (report_resume, mut resume_requested) = mpsc::unbounded_channel();
    let rotate = std::sync::Arc::new(tokio::sync::Notify::new());
    let request_rotation = rotate.clone();
    let app = Router::new().route(
        "/events",
        get(move |headers: HeaderMap| {
            let rotate = rotate.clone();
            let report_resume = report_resume.clone();
            async move {
                let snapshot = rotation_test_snapshot();
                let next = stream::once(async move {
                    if let Some(cursor) = headers.get("last-event-id") {
                        let _ = report_resume.send(cursor.clone());
                        std::future::pending().await
                    } else {
                        rotate.notified().await;
                        Ok::<_, Infallible>(Event::default().event("rua_stream_rotate").data("{}"))
                    }
                });
                (
                    [("x-rua-run-cursor", "server")],
                    Sse::new(stream::iter([Ok::<_, Infallible>(snapshot)]).chain(next)),
                )
            }
        }),
    );
    let server = connect_to_router(app).await?;
    server.state().await?;
    request_rotation.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), resume_requested.recv()).await?,
        Some("server:1".parse()?),
    );
    server.clone().close_event_stream();
    assert!(matches!(
        server.wait_until_connected().await,
        Err(Error::Connection(message)) if message.contains("closed")
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), server.state()).await?,
        Err(Error::Connection(message)) if message.contains("closed")
    ));
    Ok(())
}

#[tokio::test]
async fn directory_request_reports_timing_on_the_same_trace() -> TestResult {
    fn rehex(parent: &str, field: usize) -> String {
        let mut parts: Vec<String> = parent.split('-').map(str::to_owned).collect();
        let digit = parts[field].remove(0);
        parts[field].insert(0, if digit == '0' { '1' } else { '0' });
        parts.join("-")
    }

    async fn serve(
        mirror: impl Fn(&str) -> String + Send + Sync + Clone + 'static,
    ) -> Result<
        (
            RuaApi,
            mpsc::UnboundedReceiver<(HeaderMap, serde_json::Value)>,
        ),
        Box<dyn std::error::Error>,
    > {
        let (reports, received) = mpsc::unbounded_channel();
        let router = Router::new()
            .route(
                "/lab/v1/workspaces",
                get(move |headers: HeaderMap| {
                    let mirror = mirror.clone();
                    async move {
                        let parent = headers["traceparent"].to_str().expect("a traceparent");
                        let parent = mirror(parent);
                        (
                            [("x-rua-timing-parent", parent)],
                            axum::Json(json!({"workspaces":[]})),
                        )
                    }
                }),
            )
            .route(
                "/lab/v1/client-timings",
                axum::routing::post(
                    move |headers: HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| {
                        let reports = reports.clone();
                        async move {
                            let _ = reports.send((headers, body));
                            StatusCode::NO_CONTENT
                        }
                    },
                ),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let api = RuaApi::open(
            &format!("http://{}/lab", listener.local_addr()?),
            Some("test"),
        )?;
        tokio::spawn(async move { axum::serve(listener, router).await });
        Ok((api, received))
    }

    let server_span = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let chosen = std::sync::Arc::clone(&server_span);
    let (api, mut received) = serve(move |parent| {
        let span = rehex(parent, 2);
        *chosen.lock().expect("the mirror choice") = span.clone();
        span
    })
    .await?;
    assert!(api.list_workspaces().await?.workspaces.is_empty());
    let (headers, body) = tokio::time::timeout(Duration::from_secs(2), received.recv())
        .await?
        .ok_or("no timing received")?;
    assert_eq!(headers["authorization"], "Bearer test");
    let mirrored = server_span.lock().expect("the mirror choice").clone();
    assert_ne!(mirrored, "");
    assert_eq!(
        headers["traceparent"].to_str()?,
        mirrored,
        "the report uses the server-chosen parent verbatim"
    );
    assert!(body["elapsed_ms"].is_u64());
    assert_eq!(body.as_object().map(serde_json::Map::len), Some(1));

    let (foreign, mut silenced) = serve(|parent| rehex(parent, 1)).await?;
    assert!(foreign.list_workspaces().await?.workspaces.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(500), silenced.recv())
            .await
            .is_err(),
        "a parent from another trace must not be reported to"
    );
    Ok(())
}
