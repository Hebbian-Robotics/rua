use rua_media::read_rooms;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use crate::error::PublisherError;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use hebbian_contracts::{CameraListing, CameraStatus, MediaState, MediaStatusReport};
use livekit_camera_frames::{
    CameraFrame, CameraFrames, FrameArrival, LatestFrame, TrackIdentity, camera_frame,
};
use livekit_camera_publisher::capture::CapturedI420Frame;
use livekit_camera_publisher::{config::CameraRotation, publisher::livekit_frame};
use serde::Deserialize;
use server_access::{Credentials, WatcherRole};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use tokio_util::sync::CancellationToken;

const MAX_SIMULATOR_HEADER_BYTES: u64 = 16 * 1024;
const MAX_SIMULATOR_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct Snapshots {
    frames: CameraFrames,
    local_status: Arc<Mutex<BTreeMap<hebbian_contracts::CameraName, CameraStatus>>>,
    socket: Option<PathBuf>,
}
#[derive(Deserialize)]
struct SocketReply {
    names: Option<Vec<String>>,
    available: Option<Vec<String>>,
    bytes: Option<usize>,
    error: Option<String>,
}

impl Snapshots {
    pub fn start(names: Vec<hebbian_contracts::CameraName>, socket: Option<PathBuf>) -> Self {
        Self {
            frames: CameraFrames::default(),
            local_status: Arc::new(Mutex::new(
                names
                    .into_iter()
                    .map(|name| (name, CameraStatus::Resolving))
                    .collect(),
            )),
            socket,
        }
    }

    pub(super) async fn follow_rooms(
        self,
        fixed_rooms: BTreeSet<String>,
        subscription_file: Option<PathBuf>,
        stopped: CancellationToken,
    ) {
        follow_room_subscriptions(
            fixed_rooms,
            subscription_file,
            stopped,
            move |room, token| {
                let snapshots = self.clone();
                async move { snapshots.subscribe(&room, token).await }
            },
        )
        .await;
    }

    pub(super) fn set_camera_status(&self, name: &str, status: CameraStatus) {
        let mut statuses = self
            .local_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = statuses.get_mut(name) {
            *previous = status;
        }
    }

    pub(super) fn register_local_frames(&self, name: &str) {
        self.frames.register(TrackIdentity {
            participant: name.to_owned(),
            track_sid: format!("local:{name}"),
        });
    }

    pub(super) fn store_local_frame(&self, name: &str, frame: &Arc<CapturedI420Frame>) {
        let received_at = Instant::now();
        let frame = Arc::clone(frame);
        self.frames
            .insert_deferred(&format!("local:{name}"), received_at, move || {
                let video_frame = livekit_frame(&frame, CameraRotation::Degrees0).ok()?;
                camera_frame(
                    &video_frame.buffer,
                    video_frame.rotation,
                    Some(frame.captured_at_unix_ns),
                    received_at,
                )
                .ok()
            });
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/cameras", get(list))
            .route("/media/status", get(camera_status))
            .route("/cameras/{name}", get(snapshot))
            .route("/media/local-cameras", get(local_cameras))
            .with_state(self)
    }

    fn latest_fresh_frame(&self, name: &str) -> Option<CameraFrame> {
        // WHY: Falling back across tracks after conversion fails can show a model an older pose.
        let (track_sid, arrival) = self
            .frames
            .tracks()
            .into_iter()
            .filter(|track| track.participant == name)
            .filter_map(|track| {
                let arrival = self.frames.latest_arrival(&track.track_sid)?;
                Some((track.track_sid, arrival))
            })
            .max_by_key(|(_, arrival)| arrival.received_at)?;
        if !arrival_is_available(arrival, Instant::now()) {
            return None;
        }
        match self.frames.latest(&track_sid) {
            LatestFrame::Available(frame) if frame_is_fresh(frame.received_at, Instant::now()) => {
                Some(frame)
            }
            LatestFrame::UnknownTrack | LatestFrame::Waiting | LatestFrame::Available(_) => None,
        }
    }

    fn camera_frame_availability(&self, now: Instant) -> BTreeMap<String, bool> {
        let mut arrivals: BTreeMap<String, Option<FrameArrival>> = self
            .local_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .map(|name| (name.to_string(), None))
            .collect();
        for track in self.frames.tracks() {
            if camera_media::validate_camera_name(&track.participant).is_err() {
                continue;
            }
            let newest = arrivals.entry(track.participant).or_default();
            if let Some(arrival) = self.frames.latest_arrival(&track.track_sid)
                && newest.is_none_or(|previous| arrival.received_at > previous.received_at)
            {
                *newest = Some(arrival);
            }
        }
        arrivals
            .into_iter()
            .map(|(name, newest)| {
                (
                    name,
                    newest.is_some_and(|arrival| arrival_is_available(arrival, now)),
                )
            })
            .collect()
    }

    async fn subscribe(&self, room_name: &str, stopped: CancellationToken) {
        let mut backoff = hebbian_contracts::Backoff::new(Duration::from_secs(3));
        while !stopped.is_cancelled() {
            match self.subscribe_once(room_name, stopped.clone()).await {
                Ok(()) => backoff.reset(),
                Err(error) => tracing::warn!(%error, "Camera subscription unavailable"),
            }
            tokio::select! {
                () = stopped.cancelled() => return,
                () = tokio::time::sleep(backoff.next_delay()) => {},
            }
        }
    }
    async fn subscribe_once(
        &self,
        room_name: &str,
        stopped: CancellationToken,
    ) -> Result<(), PublisherError> {
        let access =
            Credentials::from_environment()?.watcher_access(room_name, WatcherRole::Model)?;
        livekit_camera_frames::subscribe(
            &access.server_url,
            &access.token,
            self.frames.clone(),
            stopped,
        )
        .await?;
        Ok(())
    }
}

async fn follow_room_subscriptions<Subscription: Future<Output = ()> + Send + 'static>(
    fixed_rooms: BTreeSet<String>,
    subscription_file: Option<PathBuf>,
    stopped: CancellationToken,
    mut subscribe: impl FnMut(String, CancellationToken) -> Subscription,
) {
    let mut subscriptions = BTreeMap::<String, (CancellationToken, tokio::task::Id)>::new();
    let mut subscribers = tokio::task::JoinSet::new();
    let mut refresh = tokio::time::interval(Duration::from_millis(500));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut file_unavailable = false;
    let mut shared_rooms = BTreeSet::new();
    loop {
        tokio::select! {
            () = stopped.cancelled() => break,
            result = subscribers.join_next_with_id(), if !subscribers.is_empty() => {
                let completed_id = match result {
                    Some(Ok((id, ()))) => id,
                    Some(Err(error)) => {
                        tracing::warn!(%error, "Camera subscription task failed");
                        error.id()
                    }
                    None => continue,
                };
                subscriptions.retain(|_, (_, id)| *id != completed_id);
            }
            _ = refresh.tick() => {
                if let Some(path) = &subscription_file {
                    match read_rooms(path).await {
                        Ok(rooms) => {
                            file_unavailable = false;
                            shared_rooms = rooms;
                        }
                        Err(error) => {
                            shared_rooms.clear();
                            if !file_unavailable {
                                tracing::warn!(%error, "Cannot read camera subscriptions; dropping shared rooms");
                                file_unavailable = true;
                            }
                        }
                    }
                }
                let desired = fixed_rooms.union(&shared_rooms).cloned().collect::<BTreeSet<_>>();
                for (room, (token, _)) in &subscriptions {
                    if !desired.contains(room) {
                        // INVARIANT: A re-added room must wait for the previous task
                        // to finish removing its cached tracks.
                        token.cancel();
                    }
                }
                for room in desired {
                    if subscriptions.contains_key(&room) {
                        continue;
                    }
                    let token = stopped.child_token();
                    let task = subscribers.spawn(subscribe(room.clone(), token.clone()));
                    subscriptions.insert(room, (token, task.id()));
                }
            }
        }
    }
    stopped.cancel();
    while subscribers.join_next().await.is_some() {}
}

async fn ask_socket(path: &PathBuf, request: serde_json::Value) -> Option<(SocketReply, Vec<u8>)> {
    tokio::time::timeout(Duration::from_secs(7), async {
        let mut connection = UnixStream::connect(path).await.ok()?;
        connection
            .write_all(format!("{request}\n").as_bytes())
            .await
            .ok()?;
        let mut reader = BufReader::new(connection);
        let mut header = Vec::new();
        (&mut reader)
            .take(MAX_SIMULATOR_HEADER_BYTES)
            .read_until(b'\n', &mut header)
            .await
            .ok()?;
        if header.last() != Some(&b'\n') {
            return None;
        }
        let reply: SocketReply = serde_json::from_slice(&header).ok()?;
        let frame_bytes = reply.bytes.unwrap_or(0);
        if frame_bytes > MAX_SIMULATOR_FRAME_BYTES {
            return None;
        }
        let mut body = vec![0; frame_bytes];
        reader.read_exact(&mut body).await.ok()?;
        Some((reply, body))
    })
    .await
    .ok()
    .flatten()
}
fn arrival_is_available(arrival: FrameArrival, now: Instant) -> bool {
    !arrival.conversion_failed && frame_is_fresh(arrival.received_at, now)
}

fn frame_is_fresh(received_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(received_at) <= Duration::from_secs(3)
}

async fn camera_status(State(state): State<Snapshots>) -> Json<MediaStatusReport> {
    Json(MediaStatusReport {
        service: MediaState::Running,
        cameras: state
            .local_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    })
}

async fn list(State(state): State<Snapshots>) -> Json<Vec<hebbian_contracts::CameraListing>> {
    let mut names = state.camera_frame_availability(Instant::now());
    if let Some(path) = &state.socket
        && let Some((reply, _)) = ask_socket(path, serde_json::json!({"list":true})).await
    {
        let available = reply.available.unwrap_or_default();
        for name in reply.names.unwrap_or_default() {
            let fresh = available.contains(&name);
            names.insert(format!("sim_{name}"), fresh);
        }
    }
    Json(
        names
            .into_iter()
            .map(|(name, available)| hebbian_contracts::CameraListing { name, available })
            .collect(),
    )
}
async fn snapshot(State(state): State<Snapshots>, Path(name): Path<String>) -> Response {
    if let Some(view) = name.strip_prefix("sim_")
        && let Some(path) = &state.socket
    {
        if let Some((reply, jpeg)) = ask_socket(path, serde_json::json!({"camera":view})).await
            && reply.error.is_none()
            && reply.bytes.is_some()
        {
            return image_response(Bytes::from(jpeg), None);
        }
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::task::spawn_blocking(move || state.latest_fresh_frame(&name)).await {
        Ok(Some(frame)) => image_response(Bytes::from_owner(frame.jpeg), frame.captured_at_unix_ns),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "Camera snapshot task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn local_cameras(State(state): State<Snapshots>) -> Json<Vec<CameraListing>> {
    let now = Instant::now();
    let mut cameras: Vec<_> = state
        .frames
        .tracks()
        .into_iter()
        .filter(|track| track.track_sid.starts_with("local:"))
        .map(|track| CameraListing {
            name: track.participant,
            available: state
                .frames
                .latest_arrival(&track.track_sid)
                .is_some_and(|arrival| arrival_is_available(arrival, now)),
        })
        .collect();
    cameras.sort_by(|first, second| first.name.cmp(&second.name));
    Json(cameras)
}

fn image_response(jpeg: Bytes, captured_at_unix_ns: Option<u128>) -> Response {
    let content_type = [(header::CONTENT_TYPE, "image/jpeg")];
    if let Some(timestamp) = captured_at_unix_ns {
        (
            content_type,
            [("x-captured-at-unix-ns", timestamp.to_string())],
            jpeg,
        )
            .into_response()
    } else {
        (content_type, jpeg).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_rooms_reconcile_without_interrupting_fixed_rooms()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("rooms.json");
        std::fs::write(&file, r#"["shared"]"#)?;
        let stopped = CancellationToken::new();
        let drain = Arc::new(tokio::sync::Semaphore::new(0));
        let subscriber_drain = Arc::clone(&drain);
        let (events, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let follower = tokio::spawn(follow_room_subscriptions(
            BTreeSet::from(["fixed".into()]),
            Some(file.clone()),
            stopped.clone(),
            move |room, token| {
                let events = events.clone();
                let drain = Arc::clone(&subscriber_drain);
                async move {
                    events.send((room.clone(), true)).unwrap();
                    token.cancelled().await;
                    events.send((room.clone(), false)).unwrap();
                    if room == "shared" {
                        drain.acquire().await.unwrap().forget();
                    }
                }
            },
        ));
        let mut started = BTreeSet::new();
        for _ in 0..2 {
            let (room, running) = tokio::time::timeout(Duration::from_secs(3), observed.recv())
                .await?
                .unwrap();
            assert!(running);
            started.insert(room);
        }
        assert_eq!(
            started,
            BTreeSet::from(["fixed".to_owned(), "shared".to_owned()])
        );
        std::fs::write(&file, "{")?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), observed.recv()).await?,
            Some(("shared".to_owned(), false))
        );
        std::fs::write(&file, r#"["shared"]"#)?;
        assert!(
            tokio::time::timeout(Duration::from_millis(750), observed.recv())
                .await
                .is_err()
        );
        drain.add_permits(2);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), observed.recv()).await?,
            Some(("shared".to_owned(), true))
        );
        std::fs::remove_file(&file)?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), observed.recv()).await?,
            Some(("shared".to_owned(), false))
        );
        stopped.cancel();
        tokio::time::timeout(Duration::from_secs(3), follower).await??;
        Ok(())
    }

    #[tokio::test]
    async fn local_previews_list_only_usb_feeds_and_poll_the_latest_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        let snapshots = Snapshots::default();
        snapshots.register_local_frames("wrist");
        snapshots.frames.register(TrackIdentity {
            participant: "overhead".into(),
            track_sid: "remote".into(),
        });
        let frame = |jpeg| CameraFrame {
            jpeg: Arc::from(jpeg),
            width: 1,
            height: 1,
            captured_at_unix_ns: Some(12345),
            received_at: Instant::now(),
        };
        let first_capture = Arc::new(CapturedI420Frame {
            captured_at_unix_ns: 12345,
            i420: camera_media::I420Frame::new(16, 8, [vec![60; 128], vec![128; 64]].concat())?,
        });
        let pending_capture = Arc::downgrade(&first_capture);
        snapshots.store_local_frame("wrist", &first_capture);
        drop(first_capture);
        snapshots.frames.insert("remote", frame(*b"phone"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = snapshots.clone().router();
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let base = format!("http://{address}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let local_list: serde_json::Value = client
            .get(format!("{base}/media/local-cameras"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            local_list,
            serde_json::json!([{"name":"wrist","available":true}])
        );
        assert!(pending_capture.upgrade().is_some());
        snapshots.store_local_frame(
            "wrist",
            &Arc::new(CapturedI420Frame {
                captured_at_unix_ns: 987_654_321,
                i420: camera_media::I420Frame::new(16, 8, [vec![80; 128], vec![128; 64]].concat())?,
            }),
        );
        assert!(pending_capture.upgrade().is_none());
        let still_image = client.get(format!("{base}/cameras/wrist")).send().await?;
        assert_eq!(still_image.headers()["x-captured-at-unix-ns"], "987654321");
        assert!(still_image.bytes().await?.starts_with(&[0xff, 0xd8]));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn camera_listings_skip_encoding_and_snapshot_uses_only_the_newest_track() {
        let snapshots = Snapshots::default();
        let (encoded, received) = std::sync::mpsc::channel();
        let publish = |track_sid: &'static str, received_at| {
            let writer = snapshots.frames.register_writer(TrackIdentity {
                participant: "front".into(),
                track_sid: track_sid.into(),
            });
            let encoded = encoded.clone();
            let _ = writer.publish_deferred(received_at, move || {
                encoded.send(track_sid).unwrap();
                Some(CameraFrame {
                    jpeg: Arc::from([1_u8, 2, 3]),
                    width: 1,
                    height: 1,
                    captured_at_unix_ns: None,
                    received_at,
                })
            });
            writer
        };
        let now = Instant::now();
        let _local = publish(
            "local:front",
            now.checked_sub(Duration::from_secs(1)).unwrap(),
        );
        let _remote = publish("remote", now);
        assert!(list(State(snapshots.clone())).await.0[0].available);
        assert!(local_cameras(State(snapshots.clone())).await.0[0].available);
        assert!(received.try_recv().is_err());

        let response = snapshot(State(snapshots), Path("front".into())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["remote"]);
    }

    #[tokio::test]
    async fn failed_newest_track_stays_unavailable_until_a_newer_frame_arrives() {
        let snapshots = Snapshots::default();
        snapshots.register_local_frames("front");
        let remote = snapshots.frames.register_writer(TrackIdentity {
            participant: "front".into(),
            track_sid: "remote".into(),
        });
        let frame = |received_at, timestamp| CameraFrame {
            jpeg: Arc::from([1_u8, 2, 3]),
            width: 1,
            height: 1,
            captured_at_unix_ns: Some(timestamp),
            received_at,
        };
        let now = Instant::now();
        let previous = now.checked_sub(Duration::from_secs(2)).unwrap();
        let failed = now.checked_sub(Duration::from_secs(1)).unwrap();
        assert!(snapshots.frames.insert("local:front", frame(previous, 1)));
        let _ = remote.publish_deferred(failed, || None);
        for _ in 0..2 {
            let response = snapshot(State(snapshots.clone()), Path("front".into())).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!list(State(snapshots.clone())).await.0[0].available);
        }
        assert!(snapshots.frames.insert("local:front", frame(now, 3)));
        assert!(list(State(snapshots.clone())).await.0[0].available);
        let response = snapshot(State(snapshots), Path("front".into())).await;
        assert_eq!(response.headers()["x-captured-at-unix-ns"], "3");
    }

    #[tokio::test]
    async fn snapshot_routes_preserve_image_timestamp_and_reject_stale_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        let snapshots = Snapshots::start(
            vec![hebbian_contracts::CameraName::try_from("unpublished").unwrap()],
            None,
        );
        for track_sid in ["stale", "fresh"] {
            snapshots.frames.register(TrackIdentity {
                participant: "front".into(),
                track_sid: track_sid.into(),
            });
        }
        let jpeg: Arc<[u8]> = Arc::from([1_u8, 2, 3]);
        let stale_instant = Instant::now()
            .checked_sub(Duration::from_secs(4))
            .ok_or("clock cannot represent stale frame")?;
        let frame = CameraFrame {
            jpeg: jpeg.clone(),
            width: 1,
            height: 1,
            captured_at_unix_ns: Some(12345),
            received_at: Instant::now(),
        };
        snapshots.frames.insert(
            "stale",
            CameraFrame {
                received_at: stale_instant,
                ..frame.clone()
            },
        );
        snapshots.frames.insert("fresh", frame.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = snapshots.clone().router();
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{address}/cameras/front"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/jpeg");
        assert_eq!(response.headers()["x-captured-at-unix-ns"], "12345");
        assert_eq!(response.bytes().await?.as_ref(), jpeg.as_ref());
        snapshots.frames.insert(
            "fresh",
            CameraFrame {
                captured_at_unix_ns: None,
                ..frame.clone()
            },
        );
        let response = client
            .get(format!("http://{address}/cameras/front"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("x-captured-at-unix-ns"));
        assert_eq!(response.bytes().await?.as_ref(), jpeg.as_ref());
        let listing: serde_json::Value = client
            .get(format!("http://{address}/cameras"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            listing,
            serde_json::json!([
                {"name":"front","available":true},
                {"name":"unpublished","available":false}
            ])
        );
        snapshots.frames.insert(
            "fresh",
            CameraFrame {
                received_at: stale_instant,
                ..frame
            },
        );
        let listing: serde_json::Value = client
            .get(format!("http://{address}/cameras"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            listing,
            serde_json::json!([
                {"name":"front","available":false},
                {"name":"unpublished","available":false}
            ])
        );
        assert_eq!(
            client
                .get(format!("http://{address}/cameras/front"))
                .send()
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        server.abort();
        Ok(())
    }
}
