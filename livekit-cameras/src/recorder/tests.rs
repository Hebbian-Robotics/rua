use super::archive::RecordingArchive;
use camera_media::I420Frame;
use hebbian_mcap::messages::CompressedVideo;
use livekit::webrtc::video_frame::VideoRotation;
use livekit_camera_recorder::CameraWriter;
use prost::Message;
use serde_json::{Value, json};
use std::sync::Arc;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Cursor, Seek, SeekFrom, Write},
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{RecordingFinalizer, finalize_recording, flush_periodically};

struct FailingOutput {
    bytes: Cursor<Vec<u8>>,
    fail_writes: Arc<AtomicBool>,
}

impl Write for FailingOutput {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "synthetic ENOSPC",
            ));
        }
        self.bytes.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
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

struct FailedGroupedWriter {
    writer: std::sync::Mutex<hebbian_mcap::GroupedWriter<FailingOutput>>,
    marker_attempts: AtomicUsize,
    status_attempts: AtomicUsize,
    finish_attempts: AtomicUsize,
    marker_failed_after_flush: AtomicBool,
    status_failed_after_flush: AtomicBool,
    finish_failed_after_flush: AtomicBool,
}

impl RecordingFinalizer for FailedGroupedWriter {
    fn write_interruption_marker(&self) -> Result<(), super::RecorderError> {
        self.marker_attempts.fetch_add(1, Ordering::SeqCst);
        let mut writer = self.writer.lock().expect("test writer lock");
        let result = writer.write_message(test_message_header(), b"marker");
        self.marker_failed_after_flush.store(
            matches!(&result, Err(mcap::McapError::AttemptedWriteAfterFailure)),
            Ordering::SeqCst,
        );
        result.map_err(Into::into)
    }

    fn write_status(&self, _status: &Value) -> Result<(), super::RecorderError> {
        self.status_attempts.fetch_add(1, Ordering::SeqCst);
        let mut writer = self.writer.lock().expect("test writer lock");
        let result = writer.write_message(test_message_header(), b"status");
        self.status_failed_after_flush.store(
            matches!(&result, Err(mcap::McapError::AttemptedWriteAfterFailure)),
            Ordering::SeqCst,
        );
        result.map_err(Into::into)
    }

    fn finish(&self) -> Result<(), super::RecorderError> {
        self.finish_attempts.fetch_add(1, Ordering::SeqCst);
        let result = self.writer.lock().expect("test writer lock").finish();
        self.finish_failed_after_flush.store(
            matches!(&result, Err(mcap::McapError::AttemptedWriteAfterFailure)),
            Ordering::SeqCst,
        );
        result.map_err(Into::into)
    }
}

fn test_message_header() -> mcap::records::MessageHeader {
    mcap::records::MessageHeader {
        channel_id: 1,
        sequence: 0,
        log_time: 1,
        publish_time: 1,
    }
}

fn failed_grouped_writer()
-> Result<(FailedGroupedWriter, super::RecorderError), Box<dyn std::error::Error>> {
    let fail_writes = Arc::new(AtomicBool::new(false));
    let mut writer = hebbian_mcap::GroupedWriter::new(
        FailingOutput {
            bytes: Cursor::new(Vec::new()),
            fail_writes: fail_writes.clone(),
        },
        hebbian_mcap::WriterOptions::default(),
    )?;
    let schema_id = writer.add_schema("test", "json", b"{}")?;
    writer.add_channel(schema_id, "/test", "json", &BTreeMap::default(), "test")?;
    writer.write_message(test_message_header(), b"buffered")?;

    fail_writes.store(true, Ordering::SeqCst);
    let flush_error = writer
        .flush()
        .expect_err("periodic flush must fail with ENOSPC");
    let original_error = super::RecorderError::Mcap(flush_error);
    Ok((
        FailedGroupedWriter {
            writer: std::sync::Mutex::new(writer),
            marker_attempts: AtomicUsize::new(0),
            status_attempts: AtomicUsize::new(0),
            finish_attempts: AtomicUsize::new(0),
            marker_failed_after_flush: AtomicBool::new(false),
            status_failed_after_flush: AtomicBool::new(false),
            finish_failed_after_flush: AtomicBool::new(false),
        },
        original_error,
    ))
}

#[test]
fn periodic_flush_io_error_wins_over_all_finalization_failures()
-> Result<(), Box<dyn std::error::Error>> {
    for interruption_marker_exists in [false, true] {
        let (archive, flush_error) = failed_grouped_writer()?;
        let result = finalize_recording(
            &archive,
            interruption_marker_exists,
            false,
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
        assert_eq!(
            archive.marker_attempts.load(Ordering::SeqCst),
            usize::from(interruption_marker_exists)
        );
        assert_eq!(archive.status_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(archive.finish_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            archive.marker_failed_after_flush.load(Ordering::SeqCst),
            interruption_marker_exists
        );
        assert!(archive.status_failed_after_flush.load(Ordering::SeqCst));
        assert!(archive.finish_failed_after_flush.load(Ordering::SeqCst));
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
    // WHY: Video and telemetry never share a chunk, so a reader fetches only what it wants.
    let summary = mcap::Summary::read(data)?.ok_or("missing summary")?;
    let (mut video_chunks, mut telemetry_chunks) = (0, 0);
    for chunk in &summary.chunk_indexes {
        let video = chunk
            .message_index_offsets
            .keys()
            .map(|id| summary.channels[id].topic.ends_with("/video"))
            .collect::<Vec<_>>();
        assert!(
            video.iter().all(|is_video| *is_video) || video.iter().all(|is_video| !is_video),
            "a chunk mixes video and telemetry"
        );
        if video.first() == Some(&true) {
            video_chunks += 1;
        } else {
            telemetry_chunks += 1;
        }
    }
    assert!(video_chunks > 0 && telemetry_chunks > 0);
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
    assert_eq!(statistics.len(), 3);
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
