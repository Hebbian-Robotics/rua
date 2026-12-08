// CONSTRAINT: The motor loop drops records when the writer queue is full so disk I/O cannot stall it.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::Serialize;

const QUEUE_LENGTH: usize = 1024;
const FLUSH_EVERY: u64 = 25;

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
    pub written: u64,
    pub dropped: u64,
    pub error: Option<String>,
}

pub(crate) struct TraceWriter {
    sender: Option<SyncSender<TraceRecord>>,
    // WHY: Recycle trace record buffers to avoid allocations in the control loop.
    recycled: Receiver<TraceRecord>,
    dropped: Arc<AtomicU64>,
    writer: Option<JoinHandle<(u64, Option<String>)>>,
    pending_path: PathBuf,
    completed_path: PathBuf,
}

impl TraceWriter {
    // INVARIANT: Do not start a run if its trace file cannot be created.
    pub fn open(directory: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(directory).with_context(|| {
            format!("Cannot create the trace directory {}", directory.display())
        })?;
        let mut nanoseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("The system clock is before 1970")?
            .as_nanos();
        // CONSTRAINT: The clock ticks in microseconds on some platforms, so controllers starting in the same
        // tick would otherwise collide on the name; take the next free one.
        let (pending_path, completed_path, file) = loop {
            let name = format!("controller-{nanoseconds}-trace.jsonl");
            let completed_path = directory.join(&name);
            let pending_path = directory.join(format!(".{name}.partial"));
            match File::create_new(&pending_path) {
                Ok(file) => {
                    // INVARIANT: Check the finished name after reserving the pending name.
                    if !completed_path.try_exists()? {
                        break (pending_path, completed_path, file);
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
        };
        let (sender, queue) = sync_channel::<TraceRecord>(QUEUE_LENGTH);
        let (recycle, recycled) = sync_channel::<TraceRecord>(QUEUE_LENGTH);
        let writer = std::thread::spawn(move || {
            let mut output = BufWriter::new(file);
            let mut written = 0_u64;
            for record in queue {
                let result = serde_json::to_writer(&mut output, &record)
                    .map_err(std::io::Error::from)
                    .and_then(|()| output.write_all(b"\n"))
                    .and_then(|()| {
                        written += 1;
                        if written.is_multiple_of(FLUSH_EVERY) {
                            output.flush()
                        } else {
                            Ok(())
                        }
                    });
                if let Err(error) = result {
                    return (written, Some(error.to_string()));
                }
                // CONSTRAINT: A full return queue only costs the loop an allocation.
                let _ = recycle.try_send(record);
            }
            (written, output.flush().err().map(|error| error.to_string()))
        });
        Ok(Self {
            sender: Some(sender),
            recycled,
            dropped: Arc::new(AtomicU64::new(0)),
            writer: Some(writer),
            pending_path,
            completed_path,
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
        let (written, error) = self.writer.take().map_or((0, None), |writer| {
            writer
                .join()
                .unwrap_or_else(|_| (0, Some("The trace writer panicked".to_owned())))
        });
        let (path, error) = match error {
            Some(error) => (self.pending_path, Some(error)),
            None => match std::fs::rename(&self.pending_path, &self.completed_path) {
                Ok(()) => (self.completed_path, None),
                Err(error) => (self.pending_path, Some(error.to_string())),
            },
        };
        TraceSummary {
            path,
            written,
            dropped: self.dropped.load(Ordering::Relaxed),
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(cycle: u64) -> TraceRecord {
        TraceRecord {
            cycle,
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
            .map(|_| TraceWriter::open(&directory).unwrap())
            .collect();
        for writer in writers {
            assert!(paths.insert(writer.finish().path));
        }
        assert_eq!(paths.len(), 200);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn every_cycle_becomes_one_line_with_camel_case_field_names() {
        let directory = std::env::temp_dir().join(format!("trace-test-{}", std::process::id()));
        let writer = TraceWriter::open(&directory).unwrap();
        assert!(!writer.completed_path.exists());
        assert!(writer.pending_path.exists());
        for cycle in 0..60 {
            writer.record(record(cycle));
        }
        let summary = writer.finish();
        assert_eq!((summary.written, summary.dropped), (60, 0));
        assert!(summary.error.is_none());
        assert_eq!(summary.path.extension().unwrap(), "jsonl");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        let text = std::fs::read_to_string(&summary.path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 60);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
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
            pending_path: PathBuf::new(),
            completed_path: PathBuf::new(),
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
        let writer = TraceWriter::open(directory.path()).unwrap();
        let submitted = record(42);
        let command_buffer = submitted.command.as_ptr();
        writer.record(submitted);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let recycled = writer.checkout();
            if std::ptr::eq(recycled.command.as_ptr(), command_buffer) {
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
        assert!(TraceWriter::open(&file.join("inside")).is_err());
        std::fs::remove_file(file).unwrap();
    }
}
