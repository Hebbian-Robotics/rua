//! Exercise the connection and lease lifecycles against a loopback HTTP server.

use std::convert::Infallible;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{StreamExt, stream};
use hebbian_rua::contracts::LeaseHolder;
use hebbian_rua::{ConnectOptions, Error, LeaseRequest, RuaClient};
use serde_json::{Value, json};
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
                if keepalive {
                    response
                        .keep_alive(KeepAlive::new().interval(Duration::from_secs(5)))
                        .into_response()
                } else {
                    response.into_response()
                }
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

async fn start_router(app: Router) -> Result<String, Box<dyn std::error::Error>> {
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
    let options = ConnectOptions {
        server: gateway,
        ..ConnectOptions::default()
    };
    let token = Some("test-team-token");
    let (client, _) = RuaClient::open_with_token(options, token)?;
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

#[derive(Clone, Copy)]
enum GrantFailure {
    RenewalRefused,
    AcquisitionCancelled,
    InvalidDuration,
}

async fn assert_uninstalled_grant_is_released(failure: GrantFailure) -> TestResult {
    let (report_renewal, mut renewal_requested) = mpsc::unbounded_channel();
    let (report_release, mut release_requested) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/events",
            get(|| async {
                let snapshot = Event::default().event("snapshot").data(
                    r#"{"server_instance_id":"server","sequence":0,"items":[],"run_sequence":0}"#,
                );
                Sse::new(
                    stream::once(async { Ok::<_, Infallible>(snapshot) }).chain(stream::pending()),
                )
            }),
        )
        .route(
            "/instance",
            get(|| async { Json(json!({"id": "server"})) }),
        )
        .route(
            "/leases",
            post(move || async move {
                Json(json!({
                    "lease_token": "uninstalled-token",
                    "lease_seconds": if matches!(failure, GrantFailure::InvalidDuration) { 1e300 } else { 15.0 },
                    "status": {
                        "holder": "agent",
                        "label": "test",
                        "required_cameras": [],
                        "on_interruption": "wait_for_approval",
                        "expires_in_seconds": 15.0,
                    }
                }))
            }),
        )
        .route(
            "/leases/renew",
            post(move || {
                let report_renewal = report_renewal.clone();
                async move {
                    let _ = report_renewal.send(());
                    if matches!(failure, GrantFailure::AcquisitionCancelled) {
                        std::future::pending().await
                    } else {
                        (StatusCode::SERVICE_UNAVAILABLE, "renewal failed")
                    }
                }
            }),
        )
        .route(
            "/leases/release",
            post(move |Json(body): Json<Value>| async move {
                let _ = report_release.send(body);
                StatusCode::NO_CONTENT
            }),
        );
    let server = connect_to_router(app).await?;
    let acquire = server.acquire_lease(LeaseRequest::new(LeaseHolder::Agent, "test"));
    if matches!(failure, GrantFailure::AcquisitionCancelled) {
        tokio::select! {
            biased;
            _ = acquire => return Err("acquisition finished before interruption".into()),
            started = renewal_requested.recv() => assert_eq!(started, Some(())),
        }
    } else if matches!(failure, GrantFailure::InvalidDuration) {
        assert!(
            matches!(acquire.await, Err(Error::Connection(message)) if message.contains("lease duration"))
        );
    } else {
        assert!(matches!(
            acquire.await,
            Err(Error::Http { status: 503, body }) if body == "renewal failed"
        ));
    }
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), release_requested.recv()).await?,
        Some(json!({"lease_token": "uninstalled-token"})),
    );
    Ok(())
}

#[tokio::test]
async fn a_grant_is_released_when_its_initial_renewal_fails() -> TestResult {
    assert_uninstalled_grant_is_released(GrantFailure::RenewalRefused).await
}

#[tokio::test]
async fn a_grant_is_released_when_acquisition_is_cancelled_during_renewal() -> TestResult {
    assert_uninstalled_grant_is_released(GrantFailure::AcquisitionCancelled).await
}

#[tokio::test]
async fn a_grant_with_an_unusable_duration_is_released() -> TestResult {
    assert_uninstalled_grant_is_released(GrantFailure::InvalidDuration).await
}

#[tokio::test]
async fn planned_rotation_preserves_renewal_until_the_reader_is_closed() -> TestResult {
    let (report_renewal, mut renewal_requested) = mpsc::unbounded_channel();
    let (report_resume, mut resume_requested) = mpsc::unbounded_channel();
    let rotate = std::sync::Arc::new(tokio::sync::Notify::new());
    let request_rotation = rotate.clone();
    let app = Router::new()
        .route(
            "/events",
            get(move |headers: HeaderMap| {
                let rotate = rotate.clone();
                let report_resume = report_resume.clone();
                async move {
                    let snapshot = Event::default().id("server:1").event("snapshot").data(
                        json!({
                            "server_instance_id": "server",
                            "sequence": 0,
                            "run_sequence": 0,
                            "items": [{
                                "kind": "state",
                                "state": {
                                    "robot": "test-server",
                                    "joint_names": [],
                                    "jaw_closing_axis": "y",
                                    "max_joint_speed": 1.0,
                                    "arms": []
                                }
                            }]
                        })
                        .to_string(),
                    );
                    let next = stream::once(async move {
                        if let Some(cursor) = headers.get("last-event-id") {
                            let _ = report_resume.send(cursor.clone());
                            std::future::pending().await
                        } else {
                            rotate.notified().await;
                            Ok::<_, Infallible>(
                                Event::default().event("rua_stream_rotate").data("{}"),
                            )
                        }
                    });
                    Sse::new(stream::iter([Ok::<_, Infallible>(snapshot)]).chain(next))
                }
            }),
        )
        .route("/instance", get(|| async { Json(json!({"id": "server"})) }))
        .route(
            "/leases",
            post(|| async {
                Json(json!({
                    "lease_token": "held-token",
                    "lease_seconds": 0.45,
                    "status": {
                        "holder": "agent",
                        "label": "test",
                        "required_cameras": [],
                        "on_interruption": "wait_for_approval",
                        "expires_in_seconds": 0.45
                    }
                }))
            }),
        )
        .route(
            "/leases/renew",
            post(move || {
                let report_renewal = report_renewal.clone();
                async move {
                    let _ = report_renewal.send(());
                    StatusCode::NO_CONTENT
                }
            }),
        );
    let server = connect_to_router(app).await?;
    assert_eq!(server.state().await?.robot.as_deref(), Some("test-server"));
    let lease = server
        .acquire_lease(LeaseRequest::new(LeaseHolder::Agent, "test"))
        .await?;
    for _ in 0..2 {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), renewal_requested.recv()).await?,
            Some(()),
        );
    }

    request_rotation.notify_one();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), resume_requested.recv()).await?,
        Some("server:1".parse()?),
    );
    tokio::time::timeout(Duration::from_secs(2), renewal_requested.recv()).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), lease.lost())
            .await
            .is_err(),
        "the planned rotation ended the lease",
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
    tokio::time::timeout(Duration::from_secs(1), lease.lost()).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(450), renewal_requested.recv())
            .await
            .is_err(),
        "renewal continued after closing the reader",
    );
    Ok(())
}
