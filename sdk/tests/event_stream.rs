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
use hebbian_rua::{Error, LeaseRequest, Station};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn open_event_stream(
    keepalive: bool,
) -> Result<(Station, mpsc::UnboundedReceiver<HeaderMap>), Box<dyn std::error::Error>> {
    let (requests, received) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/events",
        get(move |headers: HeaderMap| {
            let requests = requests.clone();
            async move {
                let resumed = headers.contains_key("last-event-id");
                let _ = requests.send(headers);
                let snapshot = Event::default().id("7").event("snapshot").data(
                    r#"{"station_instance_id":"station","sequence":7,"items":[],"run_sequence":0}"#,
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
    Ok((connect_to_router(app).await?, received))
}

async fn connect_to_router(app: Router) -> Result<Station, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(Station::connect(&url).await?)
}

#[tokio::test]
async fn a_silent_stream_reconnects_with_the_last_event_id() -> TestResult {
    let (station, mut requests) = open_event_stream(false).await?;
    let sequence_updates = station.action_sequence_updates();
    let run_updates = station.run_updates();
    let first = requests.recv().await.ok_or("missing initial request")?;
    assert!(!first.contains_key("last-event-id"));
    tokio::task::yield_now().await;
    tokio::time::pause();

    let resumed = tokio::time::timeout(Duration::from_secs(35), requests.recv())
        .await?
        .ok_or("missing resume request")?;
    assert_eq!(resumed.get("last-event-id"), Some(&"7".parse()?));
    assert!(sequence_updates.has_changed().is_ok());
    assert!(!run_updates.is_closed());
    Ok(())
}

#[tokio::test]
async fn keepalive_comments_keep_an_idle_stream_connected() -> TestResult {
    let (station, mut requests) = open_event_stream(true).await?;
    requests.recv().await.ok_or("missing initial request")?;
    tokio::time::pause();

    tokio::time::sleep(Duration::from_secs(32)).await;
    station.wait_until_connected().await?;
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

#[tokio::test]
async fn closing_the_event_stream_ends_a_pending_sequence_wait() -> TestResult {
    let (station, _requests) = open_event_stream(true).await?;
    let mut sequence = std::pin::pin!(station.next_sequence(0));
    tokio::select! {
        biased;
        _ = sequence.as_mut() => return Err("sequence wait completed before close".into()),
        () = std::future::ready(()) => {}
    }

    station.clone().close_event_stream();

    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), sequence).await?,
        Err(Error::Connection(message)) if message.contains("event stream is closed")
    ));
    Ok(())
}

#[tokio::test]
async fn closing_the_reader_ends_existing_and_future_subscriptions() -> TestResult {
    let (station, _requests) = open_event_stream(true).await?;
    let mut sequence_updates = station.action_sequence_updates();
    let mut run_updates = station.run_updates();
    station.clone().close_event_stream();

    assert!(
        tokio::time::timeout(Duration::from_secs(1), sequence_updates.changed())
            .await?
            .is_err()
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), run_updates.recv()).await?,
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    assert!(station.action_sequence_updates().has_changed().is_err());
    assert!(station.run_updates().is_closed());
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
                    r#"{"station_instance_id":"station","sequence":0,"items":[],"run_sequence":0}"#,
                );
                Sse::new(
                    stream::once(async { Ok::<_, Infallible>(snapshot) }).chain(stream::pending()),
                )
            }),
        )
        .route(
            "/instance",
            get(|| async { Json(json!({"id": "station"})) }),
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
    let station = connect_to_router(app).await?;
    let acquire = station.acquire_lease(LeaseRequest::new(LeaseHolder::Agent, "test"));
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
async fn closing_the_event_stream_stops_renewing_a_held_lease() -> TestResult {
    let (report_renewal, mut renewal_requested) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/events",
            get(|| async {
                let snapshot = Event::default().event("snapshot").data(
                    json!({
                        "station_instance_id": "station",
                        "sequence": 0,
                        "run_sequence": 0,
                        "items": [{
                            "kind": "state",
                            "state": {
                                "robot": "test-station",
                                "joint_names": [],
                                "jaw_closing_axis": "y",
                                "max_joint_speed": 1.0,
                                "arms": []
                            }
                        }]
                    })
                    .to_string(),
                );
                Sse::new(stream::iter([Ok::<_, Infallible>(snapshot)]).chain(stream::pending()))
            }),
        )
        .route(
            "/instance",
            get(|| async { Json(json!({"id": "station"})) }),
        )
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
    let station = connect_to_router(app).await?;
    assert_eq!(
        station.state().await?.robot.as_deref(),
        Some("test-station")
    );
    let lease = station
        .acquire_lease(LeaseRequest::new(LeaseHolder::Agent, "test"))
        .await?;
    for _ in 0..2 {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), renewal_requested.recv()).await?,
            Some(()),
        );
    }

    station.clone().close_event_stream();
    assert!(matches!(
        station.wait_until_connected().await,
        Err(Error::Connection(message)) if message.contains("closed")
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), station.state()).await?,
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
