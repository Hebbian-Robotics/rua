// CONSTRAINT: The motor loop drops records when the writer queue is full so disk I/O cannot stall it.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use portable_atomic::AtomicU64;

use anyhow::Context;
use serde::Serialize;

const QUEUE_LENGTH: usize = 1024;
const FLUSH_EVERY: u64 = 25;
const RECORDS_PER_SEGMENT: u64 = 6_000;

#[derive(Debug, Default, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
pub(crate) struct CycleTimings {
    pub requests_seconds: f64,
    pub timer_wait_seconds: f64,
    // CONSTRAINT: Hardware deadline analysis needs the uncapped interval.
    // Plant-paced simulation uses its nominal timestep.
    pub actual_cycle_seconds: f64,
    pub start_next_seconds: f64,
    pub gripper_seconds: f64,
    pub gripper_write_seconds: f64,
    pub feedback_read_seconds: f64,
    pub tool_pose_seconds: f64,
    pub command_compute_seconds: f64,
    pub policy_inference_seconds: f64,
    pub command_write_seconds: f64,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceRecord {
    pub cycle: u64,
    pub captured_unix_nano: hebbian_contracts::UnixNanos,
    pub timings: CycleTimings,
    pub seconds: f64,
    #[serde(rename = "cycleSeconds")]
    pub integration_step_seconds: f64,
    pub command: Vec<f64>,
    pub positions: Vec<f64>,
    pub velocities: Vec<f64>,
    pub efforts: Vec<f64>,
    pub temperatures_celsius: Vec<f64>,
    pub voltages_volts: Vec<f64>,
    pub feedback_fault: Option<String>,
    pub environment_confirmations: Vec<crate::plant::EnvironmentConfirmation>,
    pub read_time: f64,
    pub command_start_time: f64,
    pub write_time: f64,
}

#[derive(Debug, Clone)]
pub struct TraceSummary {
    pub path: PathBuf,
    pub segments: Vec<PathBuf>,
    pub written: u64,
    pub dropped: u64,
    pub error: Option<String>,
}

struct TraceSegment {
    pending_path: PathBuf,
    completed_path: PathBuf,
    output: mcap::Writer<BufWriter<File>>,
    channel: u16,
    sequence: u32,
    payload: Vec<u8>,
}

impl TraceSegment {
    fn open(
        directory: &Path,
        topic: &str,
        metadata: &BTreeMap<String, String>,
    ) -> anyhow::Result<Self> {
        let mut nanoseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("The system clock is before 1970")?
            .as_nanos();
        // CONSTRAINT: The clock ticks in microseconds on some platforms, so controllers starting in the same
        // tick would otherwise collide on the name; take the next free one.
        loop {
            let name = format!("controller-{nanoseconds}-trace.mcap");
            let completed_path = directory.join(&name);
            let pending_path = directory.join(format!(".{name}.partial"));
            match File::create_new(&pending_path) {
                Ok(file) => {
                    // INVARIANT: Check the finished name after reserving the pending name.
                    if !completed_path.try_exists()? {
                        let mut output = trace_writer_options().create(BufWriter::new(file))?;
                        let channel = output.add_channel(0, topic, "json", metadata)?;
                        output.flush()?;
                        return Ok(Self {
                            pending_path,
                            completed_path,
                            output,
                            channel,
                            sequence: 0,
                            payload: Vec::new(),
                        });
                    }
                    drop(file);
                    std::fs::remove_file(&pending_path)?;
                    nanoseconds += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    nanoseconds += 1;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("Cannot create the trace file {}", pending_path.display())
                    });
                }
            }
        }
    }

    fn append(&mut self, record: &TraceRecord) -> anyhow::Result<()> {
        self.payload.clear();
        serde_json::to_writer(&mut self.payload, record)?;
        let timestamp = record.captured_unix_nano.0;
        self.output.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: self.channel,
                sequence: self.sequence,
                log_time: timestamp,
                publish_time: timestamp,
            },
            &self.payload,
        )?;
        self.sequence = self.sequence.wrapping_add(1);
        Ok(())
    }

    fn publish(mut self) -> (PathBuf, Option<String>) {
        let result = self.output.finish().map_err(std::io::Error::other);
        let output = self.output.into_inner();
        match result
            .and_then(|_| {
                output
                    .into_inner()
                    .map_err(std::io::Error::from)?
                    .sync_all()
            })
            .and_then(|()| std::fs::rename(&self.pending_path, &self.completed_path))
        {
            Ok(()) => (self.completed_path, None),
            Err(error) => (self.pending_path, Some(error.to_string())),
        }
    }
}

fn trace_writer_options() -> mcap::WriteOptions {
    let options = mcap::WriteOptions::new();
    // WHY: Keep compression on the existing writer thread without competing for every Pi core.
    #[cfg(feature = "host")]
    let options = options
        .compression(Some(mcap::Compression::Zstd))
        .compression_level(1)
        .compression_threads(0);
    #[cfg(not(feature = "host"))]
    let options = options.compression(None);
    options
}

type TraceOutput = (Vec<PathBuf>, u64, Option<String>);

pub(crate) struct TraceWriter {
    sender: Option<SyncSender<TraceRecord>>,
    // WHY: Recycle trace record buffers to avoid allocations in the control loop.
    recycled: Receiver<TraceRecord>,
    dropped: Arc<AtomicU64>,
    writer: Option<JoinHandle<TraceOutput>>,
}

impl TraceWriter {
    // INVARIANT: Do not start a run if its trace file cannot be created.
    pub fn open(
        directory: &Path,
        group: &str,
        config: &crate::config::ControllerConfig,
        measured_unit: Option<hebbian_contracts::EffortUnit>,
    ) -> anyhow::Result<Self> {
        let mut metadata = BTreeMap::from([
            (
                "joint_names".into(),
                serde_json::to_string(config.server_joint_names())?,
            ),
            ("control_group".into(), group.to_owned()),
            ("schema".into(), "rua.motor_cycle.v1".into()),
        ]);
        if let Some(unit) = measured_unit.or_else(|| config.effort_unit()) {
            metadata.insert(
                "effort_unit".into(),
                serde_json::from_value(serde_json::to_value(unit)?)?,
            );
        }
        Self::open_with_segment_size(
            directory,
            RECORDS_PER_SEGMENT,
            format!("/{group}/motor_cycles"),
            metadata,
        )
    }

    fn open_with_segment_size(
        directory: &Path,
        records_per_segment: u64,
        topic: String,
        mut metadata: BTreeMap<String, String>,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(directory).with_context(|| {
            format!("Cannot create the trace directory {}", directory.display())
        })?;
        metadata.insert(
            "trace_started_unix_nano".into(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_nanos()
                .to_string(),
        );
        let first_segment = TraceSegment::open(directory, &topic, &metadata)?;
        let directory = directory.to_owned();
        let (sender, queue) = sync_channel::<TraceRecord>(QUEUE_LENGTH);
        let (recycle, recycled) = sync_channel::<TraceRecord>(QUEUE_LENGTH);
        let writer = std::thread::spawn(move || {
            let mut segment = Some(first_segment);
            let mut segments = Vec::new();
            let mut written = 0_u64;
            for record in queue {
                let mut current = match segment.take() {
                    Some(segment) => segment,
                    None => match TraceSegment::open(&directory, &topic, &metadata) {
                        Ok(next) => next,
                        Err(error) => return (segments, written, Some(error.to_string())),
                    },
                };
                let result = current.append(&record);
                if let Err(error) = result {
                    segments.push(current.pending_path);
                    return (segments, written, Some(error.to_string()));
                }
                written += 1;
                if written.is_multiple_of(records_per_segment) {
                    let (path, error) = current.publish();
                    segments.push(path);
                    if error.is_some() {
                        return (segments, written, error);
                    }
                } else {
                    if written.is_multiple_of(FLUSH_EVERY)
                        && let Err(error) = current.output.flush()
                    {
                        segments.push(current.pending_path);
                        return (segments, written, Some(error.to_string()));
                    }
                    segment = Some(current);
                }
                // CONSTRAINT: A full return queue only costs the loop an allocation.
                let _ = recycle.try_send(record);
            }
            let error = segment.and_then(|segment| {
                let (path, error) = segment.publish();
                segments.push(path);
                error
            });
            (segments, written, error)
        });
        Ok(Self {
            sender: Some(sender),
            recycled,
            dropped: Arc::new(AtomicU64::new(0)),
            writer: Some(writer),
        })
    }

    pub fn checkout(&self) -> TraceRecord {
        self.recycled.try_recv().unwrap_or_default()
    }

    pub fn record(&self, record: TraceRecord) {
        let Some(sender) = &self.sender else { return };
        match sender.try_send(record) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[must_use]
    pub(crate) fn finish(mut self) -> TraceSummary {
        drop(self.sender.take());
        let (segments, written, error) =
            self.writer.take().map_or((Vec::new(), 0, None), |writer| {
                writer.join().unwrap_or_else(|_| {
                    (Vec::new(), 0, Some("The trace writer panicked".to_owned()))
                })
            });
        TraceSummary {
            path: segments.last().cloned().unwrap_or_default(),
            segments,
            written,
            dropped: self.dropped.load(Ordering::Relaxed),
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_writer(directory: &Path) -> anyhow::Result<TraceWriter> {
        TraceWriter::open_with_segment_size(
            directory,
            RECORDS_PER_SEGMENT,
            "/arm/motor_cycles".into(),
            BTreeMap::new(),
        )
    }

    fn cycles(path: &Path) -> Vec<serde_json::Value> {
        let bytes = std::fs::read(path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        let compression = if cfg!(feature = "host") { "zstd" } else { "" };
        assert_eq!(
            summary
                .chunk_indexes
                .iter()
                .map(|chunk| chunk.compression.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([compression])
        );
        let samples: Vec<_> = mcap::MessageStream::new(&bytes)
            .unwrap()
            .map(|message| {
                let message = message.unwrap();
                assert_eq!(message.channel.topic, "/arm/motor_cycles");
                let cycle: serde_json::Value = serde_json::from_slice(&message.data).unwrap();
                assert_eq!(message.log_time.to_string(), cycle["capturedUnixNano"]);
                cycle
            })
            .collect();
        assert_eq!(summary.stats.unwrap().message_count, samples.len() as u64);
        samples
    }

    fn record(cycle: u64) -> TraceRecord {
        TraceRecord {
            cycle,
            captured_unix_nano: hebbian_contracts::UnixNanos(123),
            timings: CycleTimings::default(),
            seconds: 0.02 * f64::from(u32::try_from(cycle).unwrap()),
            integration_step_seconds: 0.02,
            command: vec![0.1],
            positions: vec![0.0],
            velocities: vec![0.0],
            efforts: vec![0.0],
            temperatures_celsius: vec![32.0, 35.0],
            voltages_volts: vec![12.0, 11.8],
            feedback_fault: Some("over temperature".to_owned()),
            environment_confirmations: vec![crate::plant::EnvironmentConfirmation {
                motor_id: 2,
                temperature_celsius: 32.0,
                voltage_volts: 11.9,
                status: 0,
                packet_status: 0,
            }],
            read_time: 0.001,
            command_start_time: 0.0015,
            write_time: 0.002,
        }
    }

    #[test]
    fn controllers_opened_at_the_same_instant_get_distinct_trace_files() {
        let directory =
            std::env::temp_dir().join(format!("trace-collision-test-{}", std::process::id()));
        let mut paths = std::collections::BTreeSet::new();
        let writers: Vec<_> = (0..200)
            .map(|_| start_writer(&directory).unwrap())
            .collect();
        for writer in writers {
            assert!(paths.insert(writer.finish().path));
        }
        assert_eq!(paths.len(), 200);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_running_writer_publishes_full_segments_and_flushes_the_final_segment() {
        let directory = tempfile::tempdir().unwrap();
        let writer = TraceWriter::open_with_segment_size(
            directory.path(),
            2,
            "/arm/motor_cycles".into(),
            BTreeMap::new(),
        )
        .unwrap();
        for cycle in 0..3 {
            writer.record(record(cycle));
            writer
                .recycled
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        }
        let completed: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().unwrap() == "mcap")
            .collect();
        assert_eq!(completed.len(), 1);
        assert_eq!(cycles(&completed[0]).len(), 2);

        let summary = writer.finish();
        assert!(summary.error.is_none());
        assert_eq!(summary.written, 3);
        assert_eq!(
            summary.segments,
            [completed[0].clone(), summary.path.clone()]
        );
        assert_eq!(cycles(&summary.path).len(), 1);
    }

    #[test]
    fn each_cycle_preserves_telemetry_in_one_timestamped_mcap_message() {
        let directory = std::env::temp_dir().join(format!("trace-test-{}", std::process::id()));
        let writer = start_writer(&directory).unwrap();
        let pending = std::fs::read_dir(&directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(pending.file_name().to_string_lossy().ends_with(".partial"));
        for cycle in 0..60 {
            writer.record(record(cycle));
        }
        let summary = writer.finish();
        assert_eq!((summary.written, summary.dropped), (60, 0));
        assert!(summary.error.is_none());
        assert_eq!(summary.path.extension().unwrap(), "mcap");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        let samples = cycles(&summary.path);
        assert_eq!(samples.len(), 60);
        assert_eq!(samples[59]["cycle"], 59);
        let first = &samples[0];
        for field in [
            "cycle",
            "seconds",
            "cycleSeconds",
            "command",
            "positions",
            "velocities",
            "efforts",
            "temperaturesCelsius",
            "voltagesVolts",
            "feedbackFault",
            "environmentConfirmations",
            "readTime",
            "writeTime",
        ] {
            assert!(first.get(field).is_some(), "missing {field}");
        }
        assert_eq!(
            first["temperaturesCelsius"],
            serde_json::json!([32.0, 35.0])
        );
        assert_eq!(first["voltagesVolts"], serde_json::json!([12.0, 11.8]));
        assert_eq!(first["feedbackFault"], "over temperature");
        assert_eq!(first["commandStartTime"], 0.0015);
        assert_eq!(first["environmentConfirmations"][0]["motorId"], 2);
        assert_eq!(
            first["environmentConfirmations"][0]["temperatureCelsius"],
            32.0
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_full_trace_queue_drops_and_counts_the_next_record_without_waiting() {
        let (sender, queued) = sync_channel(1);
        let (_, recycled) = sync_channel(0);
        let writer = TraceWriter {
            sender: Some(sender),
            recycled,
            dropped: Arc::new(AtomicU64::new(0)),
            writer: None,
        };
        writer.record(record(10));
        let (finished, result) = sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                writer.record(record(11));
                finished.send(writer.finish()).unwrap();
            });
            let summary = result.recv_timeout(std::time::Duration::from_secs(2));
            let first_record = queued.try_recv().unwrap();
            drop(queued);
            assert_eq!(first_record.cycle, 10);
            assert_eq!(
                summary
                    .expect("trace recording waited for the queue")
                    .dropped,
                1
            );
        });
    }

    #[test]
    fn a_written_trace_returns_its_command_buffer_for_the_next_cycle() {
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let writer = start_writer(directory.path()).unwrap();
        let mut submitted = record(42);
        let sentinel_capacity = 17;
        submitted.command = Vec::with_capacity(sentinel_capacity);
        submitted.command.push(0.1);
        writer.record(submitted);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let recycled = writer.checkout();
            if recycled.cycle == 42 && recycled.command.capacity() == sentinel_capacity {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "trace command buffer was not returned"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let summary = writer.finish();
        assert_eq!((summary.written, summary.dropped), (1, 0));
    }

    #[test]
    fn a_trace_writer_refuses_a_file_as_its_output_directory() {
        let file = std::env::temp_dir().join(format!("trace-blocker-{}", std::process::id()));
        std::fs::write(&file, "not a directory").unwrap();
        assert!(start_writer(&file.join("inside")).is_err());
        std::fs::remove_file(file).unwrap();
    }
}
