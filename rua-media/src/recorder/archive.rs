use super::{RecorderError, unix_nanoseconds};
use hebbian_contracts::{ControlGroupState, EffortUnit, Sample};
use hebbian_mcap::{
    GroupedWriter, WriterOptions,
    messages::{self, VIDEO_SCHEMA, joint_state},
};
use mcap::records::MessageHeader;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufWriter, Seek, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Copy)]
enum Payload {
    Json(Option<EffortUnit>),
    Video,
    JointState(Option<EffortUnit>),
}

pub(super) struct Archive {
    writer: GroupedWriter<Box<dyn WriteSeek>>,
    video_schema: u16,
    joint_state_schema: u16,
    channels: HashMap<Option<EffortUnit>, BTreeMap<String, u16>>,
    started_at: u64,
    controller_interrupted: bool,
    notify_ready: bool,
}

trait WriteSeek: Write + Seek + Send {}

impl<T: Write + Seek + Send> WriteSeek for T {}

#[derive(Clone)]
pub(crate) struct RecordingArchive(Arc<Mutex<Archive>>);

impl RecordingArchive {
    pub fn create(directory: &Path, notify_ready: bool) -> Result<Self, RecorderError> {
        std::fs::create_dir_all(directory)?;
        Self::from_output(
            BufWriter::new(File::create(directory.join("recording.mcap"))?),
            notify_ready,
        )
    }

    #[cfg(test)]
    pub(super) fn create_with_output<W: Write + Seek + Send + 'static>(
        output: W,
        notify_ready: bool,
    ) -> Result<Self, RecorderError> {
        Self::from_output(output, notify_ready)
    }

    fn from_output<W: Write + Seek + Send + 'static>(
        output: W,
        notify_ready: bool,
    ) -> Result<Self, RecorderError> {
        let mut writer = GroupedWriter::new(
            Box::new(output) as Box<dyn WriteSeek>,
            WriterOptions {
                chunk_size: 512 * 1024,
                max_chunk_age: Some(Duration::from_secs(1)),
                ..WriterOptions::default()
            },
        )?;
        let video_schema =
            writer.add_schema("foxglove.CompressedVideo", "protobuf", VIDEO_SCHEMA)?;
        let joint_state_schema =
            writer.add_schema("sensor_msgs/msg/JointState", "ros2msg", joint_state::SCHEMA)?;
        Ok(Self(Arc::new(Mutex::new(Archive {
            writer,
            video_schema,
            joint_state_schema,
            channels: HashMap::new(),
            started_at: unix_nanoseconds(),
            controller_interrupted: false,
            notify_ready,
        }))))
    }

    pub fn mark_controller_interrupted(
        &self,
        event_time: u64,
        unavailable_at_start: bool,
    ) -> Result<(), RecorderError> {
        let mut archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        if unavailable_at_start || event_time >= archive.started_at {
            archive.controller_interrupted = true;
        }
        Ok(())
    }

    pub fn controller_interrupted(&self) -> Result<bool, RecorderError> {
        Ok(self
            .0
            .lock()
            .map_err(|_| RecorderError::WriterPoisoned)?
            .controller_interrupted)
    }

    pub fn json(&self, topic: &str, data: &Value, timestamp: u64) -> Result<(), RecorderError> {
        self.write(
            topic,
            timestamp,
            &serde_json::to_vec(data)?,
            Payload::Json(None),
        )
    }

    pub fn control_sample(
        &self,
        control_group: &str,
        sample: &Sample,
        timestamp: u64,
    ) -> Result<(), RecorderError> {
        self.write(
            &format!("/server/control/{control_group}"),
            timestamp,
            &serde_json::to_vec(sample)?,
            Payload::Json(sample.effort_unit),
        )
    }

    pub fn video(&self, camera: &str, timestamp: u64, packet: &[u8]) -> Result<(), RecorderError> {
        self.write(
            &format!("/cameras/{camera}/video"),
            timestamp,
            &messages::encode_compressed_video(timestamp, camera, packet, "h264"),
            Payload::Video,
        )
    }

    // CONSTRAINT: ROS JointState velocities and efforts are each empty or one per joint.
    pub fn joint_states(
        &self,
        sample: &ControlGroupState,
        timestamp: u64,
    ) -> Result<(), RecorderError> {
        fn one_per_joint(values: &[f64], joint_count: usize) -> &[f64] {
            if values.len() == joint_count {
                values
            } else {
                &[]
            }
        }
        let joint_count = sample.joint_names.len();
        self.write(
            &format!("/{}/joint_states", sample.control_group),
            timestamp,
            &joint_state::encode(
                timestamp,
                &sample.control_group,
                &sample.joint_names,
                &sample.measured_joints,
                one_per_joint(&sample.measured_joint_velocities, joint_count),
                one_per_joint(&sample.measured_joint_efforts, joint_count),
            )?,
            Payload::JointState(sample.effort_unit),
        )
    }

    fn write(
        &self,
        topic: &str,
        timestamp: u64,
        data: &[u8],
        payload: Payload,
    ) -> Result<(), RecorderError> {
        let mut archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        let (schema, encoding, group, effort_unit) = match payload {
            Payload::Json(unit) => (0, "json", "telemetry", unit),
            // WHY: Index each camera separately so playback can skip other video streams.
            Payload::Video => (archive.video_schema, "protobuf", topic, None),
            Payload::JointState(unit) => (archive.joint_state_schema, "cdr", "telemetry", unit),
        };
        // INVARIANT: Channel metadata describes every message on the channel, even
        // if a replacement source reuses the topic with different units.
        let Archive {
            writer, channels, ..
        } = &mut *archive;
        let channels = channels.entry(effort_unit).or_default();
        let channel_id = if let Some(channel_id) = channels.get(topic) {
            *channel_id
        } else {
            let mut metadata = BTreeMap::new();
            if let Some(unit) = effort_unit {
                let Value::String(name) = serde_json::to_value(unit)? else {
                    return Err(RecorderError::InvalidData(
                        "Expected an effort unit name".into(),
                    ));
                };
                metadata.insert("effort_unit".into(), name);
            }
            let channel_id = writer.add_channel(schema, topic, encoding, &metadata, group)?;
            channels.insert(topic.into(), channel_id);
            channel_id
        };
        writer.write_message(
            MessageHeader {
                channel_id,
                sequence: 0,
                log_time: timestamp,
                publish_time: timestamp,
            },
            data,
        )?;
        Ok(())
    }

    pub fn metadata(&self, room: &str) -> Result<(), RecorderError> {
        self.json("/recording/metadata", &json!({
            "room": room,
            "timestampSource": "video: publisher capture time or arrival; control group frames: controller emission; run telemetry: server receipt; server snapshots: recorder arrival",
            "stateSamplingHz": 10,
            "limitations": [
                "Server telemetry resumes only while the server retains the requested event range",
            ],
        }), unix_nanoseconds())
    }

    pub fn snapshot_written(&self) -> Result<(), RecorderError> {
        let mut archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        if archive.notify_ready {
            archive.writer.flush()?;
            let mut output = std::io::stdout().lock();
            output.write_all(hebbian_contracts::RECORDER_READY)?;
            output.flush()?;
            archive.notify_ready = false;
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<(), RecorderError> {
        let mut archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        archive.writer.flush()?;
        Ok(())
    }

    pub fn check_startup(&self) -> Result<(), RecorderError> {
        let archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        if archive.notify_ready {
            return Err(RecorderError::InvalidData(
                "Recording ended before receiving the first server snapshot".into(),
            ));
        }
        Ok(())
    }

    pub fn finish(&self) -> Result<(), RecorderError> {
        let mut archive = self.0.lock().map_err(|_| RecorderError::WriterPoisoned)?;
        archive.writer.finish()?;
        Ok(())
    }
}
