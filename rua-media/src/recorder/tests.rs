use super::archive::RecordingArchive;
use camera_media::I420Frame;
use hebbian_mcap::messages::CompressedVideo;
use livekit::webrtc::video_frame::VideoRotation;
use livekit_camera_recorder::CameraWriter;
use prost::Message;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Cursor, Seek, SeekFrom, Write},
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    RecorderError, ensure_disk_space_to_start, finalize_recording, flush_periodically,
    stop_on_low_disk_space,
};

struct FailingOutput {
    bytes: Cursor<Vec<u8>>,
    fail_writes: Arc<Mutex<bool>>,
}

impl Write for FailingOutput {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if *self.fail_writes.lock().expect("failure switch lock") {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "synthetic ENOSPC",
            ));
        }
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        if *self.fail_writes.lock().expect("failure switch lock") {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "synthetic ENOSPC",
            ));
        }
        self.bytes.flush()
    }
}

impl Seek for FailingOutput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.bytes.seek(position)
    }
}

fn failed_recording_archive()
-> Result<(RecordingArchive, super::RecorderError), Box<dyn std::error::Error>> {
    let fail_writes = Arc::new(Mutex::new(false));
    let archive = RecordingArchive::create_with_output(
        FailingOutput {
            bytes: Cursor::new(Vec::new()),
            fail_writes: fail_writes.clone(),
        },
        false,
    )?;
    archive.json("/test", &json!({"buffered": true}), 1)?;
    *fail_writes.lock().expect("failure switch lock") = true;
    let flush_error = archive
        .flush()
        .expect_err("periodic flush must fail with ENOSPC");
    Ok((archive, flush_error))
}

#[test]
fn periodic_flush_io_error_wins_over_all_finalization_failures()
-> Result<(), Box<dyn std::error::Error>> {
    for interruption_marker_exists in [false, true] {
        let (archive, flush_error) = failed_recording_archive()?;
        let result = finalize_recording(
            &archive,
            interruption_marker_exists,
            false,
            None,
            Ok(()),
            Ok(()),
            Err(flush_error),
            interruption_marker_exists,
        );

        match result {
            Err(super::RecorderError::Mcap(mcap::McapError::Io(error))) => {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull);
                assert_eq!(error.to_string(), "synthetic ENOSPC");
            }
            other => panic!("expected original flush I/O error, got {other:?}"),
        }
    }
    Ok(())
}

fn probe(path: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn recording_preserves_irregular_timestamps_and_rotates_segments()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let archive = RecordingArchive::create(directory.path(), false)?;
    archive.metadata("synthetic-test")?;
    let mut writer = CameraWriter::new("chest".into(), false, Arc::new(archive.clone()))?;
    let first_at = 1_700_000_000_123_456_000_u64;
    let input_timestamps = [first_at, first_at + 66_667_000, first_at + 175_111_000];
    let frame = I420Frame::new(16, 8, [vec![80; 128], vec![128; 64]].concat())?;
    for timestamp in input_timestamps {
        writer.write(&frame, VideoRotation::VideoRotation0, timestamp)?;
    }
    writer.write(
        &frame,
        VideoRotation::VideoRotation90,
        first_at + 250_000_000,
    )?;
    let resized = I420Frame::new(32, 16, [vec![80; 512], vec![128; 256]].concat())?;
    writer.write(
        &resized,
        VideoRotation::VideoRotation0,
        first_at + 350_000_000,
    )?;
    writer.finish()?;
    let mut wrist = CameraWriter::new("wrist".into(), false, Arc::new(archive.clone()))?;
    wrist.write(&frame, VideoRotation::VideoRotation0, first_at)?;
    wrist.finish()?;
    archive.finish()?;

    check_archive(directory.path(), first_at)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn periodic_flush_persists_messages_and_empty_ticks_leave_the_archive_unchanged()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let archive = RecordingArchive::create(directory.path(), false)?;
    archive.json(
        "/test/payload",
        &json!({"marker": "flushed before finish"}),
        1_700_000_000_000_000_000,
    )?;

    let stopped = CancellationToken::new();
    let (flush_sender, mut completed_flushes) = mpsc::unbounded_channel();
    let flush_task = tokio::spawn(flush_periodically(
        archive.clone(),
        stopped.clone(),
        std::time::Duration::from_secs(1),
        move || {
            flush_sender
                .send(())
                .expect("flush observer remains connected");
        },
    ));

    let path = directory.path().join("recording.mcap");
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), completed_flushes.recv())
        .await?
        .ok_or("periodic flush task ended before the first tick")?;

    let partial = fs::read(&path)?;
    let mut messages = mcap::MessageStream::new(&partial)?;
    let message = messages.next().ok_or("missing flushed message")??;
    assert_eq!(message.channel.topic, "/test/payload");
    assert_eq!(
        serde_json::from_slice::<Value>(&message.data)?["marker"],
        "flushed before finish"
    );
    assert!(matches!(
        messages.next(),
        Some(Err(mcap::McapError::UnexpectedEof))
    ));

    let flushed_size = partial.len();
    for _ in 0..3 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), completed_flushes.recv())
            .await?
            .ok_or("periodic flush task ended before an empty tick")?;
        assert_eq!(fs::metadata(&path)?.len(), flushed_size as u64);
    }

    stopped.cancel();
    flush_task.await??;
    archive.finish()?;

    let finished = fs::read(&path)?;
    let summary = mcap::Summary::read(&finished)?.ok_or("missing MCAP summary")?;
    assert_eq!(summary.chunk_indexes.len(), 1);
    let messages = mcap::MessageStream::new(&finished)?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].channel.topic, "/test/payload");
    Ok(())
}

fn assert_chunks_are_grouped(data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let summary = mcap::Summary::read(data)?.ok_or("missing summary")?;
    let mut video_topics = BTreeSet::new();
    let mut has_telemetry = false;
    for chunk in &summary.chunk_indexes {
        for id in chunk.message_index_offsets.keys() {
            let topic = summary.channels[id].topic.as_str();
            if topic.ends_with("/video") {
                assert_eq!(
                    chunk.message_index_offsets.len(),
                    1,
                    "{topic} shares a chunk"
                );
                video_topics.insert(topic);
            } else {
                has_telemetry = true;
            }
        }
    }
    assert_eq!(
        video_topics,
        BTreeSet::from(["/cameras/chest/video", "/cameras/wrist/video"])
    );
    assert!(has_telemetry);
    Ok(())
}

fn check_archive(directory: &Path, first_at: u64) -> Result<(), Box<dyn std::error::Error>> {
    let data = fs::read(directory.join("recording.mcap"))?;
    assert_chunks_are_grouped(&data)?;
    let mut timestamps = Vec::new();
    let mut encoded_video = Vec::new();
    let mut segments = Vec::new();
    let mut statistics = Vec::new();
    for message in mcap::MessageStream::new(&data)? {
        let message = message?;
        if message.channel.topic == "/cameras/chest/segments" {
            segments.push(serde_json::from_slice::<Value>(&message.data)?);
        }
        if message.channel.topic == "/server/recording_statistics" {
            statistics.push(serde_json::from_slice::<Value>(&message.data)?);
        }
        if message.channel.topic == "/cameras/chest/video" {
            assert_eq!(message.channel.message_encoding, "protobuf");
            let schema = message
                .channel
                .schema
                .as_ref()
                .ok_or("missing video schema")?;
            assert_eq!(schema.name, "foxglove.CompressedVideo");
            assert_eq!(schema.encoding, "protobuf");
            let video = CompressedVideo::decode(message.data.as_ref())?;
            assert_eq!(video.frame_id, "chest");
            assert_eq!(video.format, "h264");
            assert!(video.data.starts_with(&[0, 0, 0, 1]) || video.data.starts_with(&[0, 0, 1]));
            let timestamp = video.timestamp.ok_or("missing video timestamp")?;
            assert_eq!(
                u64::try_from(timestamp.seconds)? * 1_000_000_000 + u64::try_from(timestamp.nanos)?,
                message.log_time
            );
            timestamps.push(message.log_time);
            if timestamps.len() <= 3 {
                encoded_video.extend_from_slice(&video.data);
            }
        }
    }
    let starts: Vec<&Value> = segments
        .iter()
        .filter(|entry| entry.get("started_unix_nano").is_some())
        .collect();
    let ends: Vec<&Value> = segments
        .iter()
        .filter(|entry| entry.get("ended_unix_nano").is_some())
        .collect();
    assert_eq!((starts.len(), ends.len()), (3, 3));
    assert_eq!(starts[0]["segment"], "chest/2023-11-14T22-13-20-123456Z");
    assert_eq!(
        (starts[1]["width"].clone(), starts[1]["height"].clone()),
        (8.into(), 16.into())
    );
    assert_eq!(ends[0]["segment"], starts[0]["segment"]);
    assert_eq!(
        ends[0]["ended_unix_nano"],
        (first_at + 175_111_000).to_string()
    );
    assert_eq!(statistics.len(), 4);
    assert!(
        statistics
            .iter()
            .all(|entry| entry["received"] == entry["encoded"])
    );
    timestamps.sort_unstable();
    assert_eq!(
        timestamps,
        [
            first_at,
            first_at + 66_667_000,
            first_at + 175_111_000,
            first_at + 250_000_000,
            first_at + 350_000_000
        ]
    );
    let annex_b = directory.join("archive.h264");
    fs::write(&annex_b, encoded_video)?;
    assert_eq!(
        probe(&annex_b)?["frames"]
            .as_array()
            .ok_or("missing Annex B frames")?
            .len(),
        3
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn low_disk_space_stops_the_recording_and_failed_checks_do_not()
-> Result<(), Box<dyn std::error::Error>> {
    let readings = Arc::new(Mutex::new(
        vec![
            Err(io::Error::other("statvfs failed")),
            Ok(5_000),
            Ok(1_500),
            Ok(999),
        ]
        .into_iter(),
    ));
    let checks = Arc::new(Mutex::new(0_u32));
    let (low_disk_space, stopped) = (
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        CancellationToken::new(),
    );
    let watcher = tokio::spawn(stop_on_low_disk_space(
        std::path::PathBuf::from("/recordings/take"),
        1_000,
        std::time::Duration::from_secs(5),
        {
            let (readings, checks) = (readings.clone(), checks.clone());
            move |_: &Path| {
                *checks.lock().expect("check counter lock") += 1;
                readings
                    .lock()
                    .expect("disk readings lock")
                    .next()
                    .unwrap_or(Ok(u64::MAX))
            }
        },
        low_disk_space.clone(),
        stopped.clone(),
    ));

    let checks_done = || *checks.lock().expect("check counter lock");
    // WHY: A failed check and readings at or above the minimum must keep recording.
    while checks_done() < 3 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert!(!stopped.is_cancelled());
    assert!(!low_disk_space.load(std::sync::atomic::Ordering::SeqCst));

    tokio::time::timeout(std::time::Duration::from_secs(10), watcher).await??;
    assert!(stopped.is_cancelled());
    assert!(low_disk_space.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(checks_done(), 4);
    Ok(())
}

#[test]
fn low_disk_finalization_keeps_a_readable_archive_and_reports_why()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let archive = RecordingArchive::create(directory.path(), false)?;
    archive.json("/test/payload", &json!({"kept": true}), 1)?;

    let warning = finalize_recording(
        &archive,
        false,
        false,
        Some(1_000),
        Ok(()),
        Ok(()),
        Ok(()),
        true,
    )?;
    assert!(matches!(
        warning,
        Some(hebbian_contracts::RecordingWarning::LowDiskSpace)
    ));

    let finished = fs::read(directory.path().join("recording.mcap"))?;
    mcap::Summary::read(&finished)?.ok_or("low disk finalization must write the summary")?;
    let messages = mcap::MessageStream::new(&finished)?.collect::<Result<Vec<_>, _>>()?;
    let payload = |topic: &str| -> Result<Value, Box<dyn std::error::Error>> {
        let message = messages
            .iter()
            .find(|message| message.channel.topic == topic)
            .ok_or_else(|| format!("missing {topic}"))?;
        Ok(serde_json::from_slice(&message.data)?)
    };
    assert_eq!(payload("/test/payload")?["kept"], true);
    assert_eq!(payload("/server/recording_errors")?["source"], "disk");
    let status = payload("/recording/status")?;
    assert_eq!(status["status"], "incomplete");
    assert!(
        status["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("Free disk space")),
        "{status}"
    );
    Ok(())
}

#[test]
fn a_threshold_above_free_space_refuses_to_start_a_recording()
-> Result<(), Box<dyn std::error::Error>> {
    let parent = tempfile::tempdir()?;
    let directory = parent.path().join("take");
    let refused = ensure_disk_space_to_start(&directory, u64::MAX, super::available_disk_space);
    assert!(matches!(
        refused,
        Err(RecorderError::LowDiskSpaceAtStartup {
            minimum_bytes: u64::MAX
        })
    ));
    // WHY: Refusing must not leave an empty recording behind.
    assert!(!directory.exists());
    // WHY: A relative path has no existing ancestor until it is resolved against the
    // working directory, so it must be refused the same way.
    for relative in ["rua-low-disk-take", "rua-low-disk-parent/take"] {
        let relative = Path::new(relative);
        assert!(!relative.exists());
        assert!(matches!(
            ensure_disk_space_to_start(relative, u64::MAX, super::available_disk_space),
            Err(RecorderError::LowDiskSpaceAtStartup {
                minimum_bytes: u64::MAX
            })
        ));
        assert!(!relative.exists());
    }
    ensure_disk_space_to_start(&directory, 1, super::available_disk_space)?;
    ensure_disk_space_to_start(&directory, 0, |_: &Path| Ok(0))?;
    ensure_disk_space_to_start(&directory, 1_000, |_: &Path| {
        Err(io::Error::other("statvfs failed"))
    })?;
    Ok(())
}

#[test]
fn a_disk_stop_before_the_initial_snapshot_reports_low_disk_space()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let archive = RecordingArchive::create(directory.path(), true)?;
    let startup = archive.check_startup();
    let finalized = finalize_recording(
        &archive,
        false,
        false,
        Some(1_000),
        Ok(()),
        startup,
        Ok(()),
        false,
    );
    assert!(matches!(
        finalized,
        Err(RecorderError::LowDiskSpaceAtStartup {
            minimum_bytes: 1_000
        })
    ));
    Ok(())
}
