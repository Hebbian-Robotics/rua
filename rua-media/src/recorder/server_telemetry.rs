use super::{RecorderError, TelemetryArguments, archive::RecordingArchive};
use hebbian_contracts::server_sent_events::ServerSentEventDecoder;
use hebbian_contracts::{
    Backoff, Event, Frame, ServerEventSnapshot, ServerMessage, unix_nanoseconds,
};
use std::{collections::BTreeMap, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum IncomingMessage {
    Known(Box<ServerMessage>),
    SourceGap(SourceGap),
    Unknown(serde_json::Value),
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SourceGap {
    ResyncRequired {
        detail: Option<String>,
        control_group: Option<String>,
    },
}

const RUN_CURSOR_HEADER: &str = "x-rua-run-cursor";

#[derive(Default)]
struct ReplayCursors {
    server: Option<String>,
    run: Option<String>,
}

pub(super) async fn subscribe(
    telemetry: &TelemetryArguments,
    archive: Option<&RecordingArchive>,
    stopped: CancellationToken,
) -> Result<(), RecorderError> {
    let mut base = reqwest::Url::parse(&telemetry.server_url)
        .map_err(|error| RecorderError::InvalidData(error.to_string()))?;
    match base.scheme() {
        "http" | "https" => {}
        _ => return Err(RecorderError::InvalidData("unsupported server URL".into())),
    }
    let events_path = format!("{}/events", base.path().trim_end_matches('/'));
    base.set_path(&events_path);
    base.set_query(None);
    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(token) = std::env::var("RUA_TELEMETRY_TOKEN") {
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| RecorderError::InvalidData("Invalid recorder credential".into()))?;
        value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    if !telemetry.expected_control_groups.is_empty() {
        let control_groups = serde_json::to_vec(&telemetry.expected_control_groups)?;
        headers.insert(
            "x-rua-expected-control-groups",
            reqwest::header::HeaderValue::from_bytes(&control_groups)
                .map_err(|error| RecorderError::InvalidData(error.to_string()))?,
        );
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .read_timeout(Duration::from_secs(30))
        .build()?;
    subscribe_to_events(&client, &base, archive, stopped).await
}

#[derive(Debug, PartialEq, Eq)]
enum StreamEnd {
    Rotated,
    Closed,
    Lagged,
}

async fn subscribe_to_events(
    client: &reqwest::Client,
    events_url: &reqwest::Url,
    archive: Option<&RecordingArchive>,
    stopped: CancellationToken,
) -> Result<(), RecorderError> {
    let mut cursors = ReplayCursors::default();
    let mut backoff = Backoff::new(Duration::from_secs(1));
    loop {
        let result = connection(
            client,
            events_url,
            archive,
            &mut cursors,
            &mut backoff,
            &stopped,
        )
        .await;
        if stopped.is_cancelled() {
            return Ok(());
        }
        let detail = match result {
            Ok(StreamEnd::Rotated) => continue,
            Ok(StreamEnd::Lagged) => "server event stream fell behind".to_owned(),
            Ok(StreamEnd::Closed) => "server event stream closed".to_owned(),
            Err(error) => error.to_string(),
        };
        tracing::warn!(%detail, "Server disconnected; reconnecting with resume");
        if let Some(archive) = archive {
            archive.json(
                "/server/recording_errors",
                &serde_json::json!({"source": "server", "detail": detail}),
                unix_nanoseconds(),
            )?;
        }
        tokio::select! { () = stopped.cancelled() => return Ok(()), () = tokio::time::sleep(backoff.next_delay()) => {} }
    }
}

async fn connection(
    client: &reqwest::Client,
    events_url: &reqwest::Url,
    archive: Option<&RecordingArchive>,
    cursors: &mut ReplayCursors,
    backoff: &mut Backoff,
    stopped: &CancellationToken,
) -> Result<StreamEnd, RecorderError> {
    let mut request = client.get(events_url.clone()).header(
        RUN_CURSOR_HEADER,
        cursors.run.as_deref().unwrap_or("latest"),
    );
    let mut requested_server_cursor = cursors.server.clone();
    if let Some(cursor) = &requested_server_cursor {
        request = request.header("Last-Event-ID", cursor);
    }
    let mut response = tokio::select! {
        () = stopped.cancelled() => return Ok(StreamEnd::Closed),
        result = tokio::time::timeout(Duration::from_secs(5), request.send()) => {
            result.map_err(|_| RecorderError::Timeout("server event stream handshake"))??
        }
    }
    .error_for_status()?;
    let run_instance = response
        .headers()
        .get(RUN_CURSOR_HEADER)
        .and_then(|header| header.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            RecorderError::InvalidData("Missing server instance in X-RUA-Run-Cursor".into())
        })?
        .to_owned();
    let mut decoder = ServerSentEventDecoder::default();
    let mut delivered = false;
    let mut end = StreamEnd::Closed;
    loop {
        let chunk = tokio::select! {
            () = stopped.cancelled() => return Ok(StreamEnd::Closed),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = chunk else {
            return Ok(end);
        };
        decoder.push(&chunk);
        while let Some(event) = decoder
            .next_event()
            .map_err(|error| RecorderError::InvalidData(error.to_string()))?
        {
            // WHY: Only a clean EOF after a final rotation marker and real progress
            // can resume immediately without writing a failure into the archive.
            end = StreamEnd::Closed;
            let delivery = match event.kind.as_str() {
                "rua_stream_rotate" if delivered => {
                    end = StreamEnd::Rotated;
                    continue;
                }
                "snapshot" => Delivery::Snapshot,
                "server" => Delivery::Event,
                "run" => {
                    if let Some(sequence) = record_run(&event.data, archive)? {
                        cursors.run = Some(format!("{run_instance}:{sequence}"));
                    }
                    backoff.reset();
                    continue;
                }
                "resync_required" => return Ok(StreamEnd::Lagged),
                _ => continue,
            };
            let after = requested_server_cursor.take();
            if delivery == Delivery::Snapshot
                && let (Some(archive), Some(after)) = (archive, after.as_deref())
            {
                record_gap(archive, "Server event history has a gap", Some(after), None)?;
            }
            if let Some(run_baseline) = delivery.record(&event.data, &run_instance, archive)? {
                // WHY: The initial snapshot supplies the run position before any live records arrive.
                cursors.run.get_or_insert(run_baseline);
            }
            // INVARIANT: Only a successfully applied delivery can change the replay position.
            if let Some(identifier) = event.identifier {
                cursors.server = (!identifier.is_empty()).then_some(identifier);
            }
            delivered = true;
            backoff.reset();
        }
    }
}

fn record_run(
    data: &str,
    archive: Option<&RecordingArchive>,
) -> Result<Option<u64>, RecorderError> {
    let incoming = serde_json::from_str(data)?;
    let sequence = match &incoming {
        IncomingMessage::Known(message) => match message.as_ref() {
            ServerMessage::RunEvent { seq, .. } | ServerMessage::RunSpan { seq, .. } => Some(*seq),
            ServerMessage::RunResync { newest, .. } => Some(*newest),
            ServerMessage::Frame { .. }
            | ServerMessage::State { .. }
            | ServerMessage::JobRunState { .. }
            | ServerMessage::Run { .. } => None,
        },
        IncomingMessage::SourceGap(_) | IncomingMessage::Unknown(_) => None,
    };
    if let Some(archive) = archive {
        record_message(incoming, archive, Delivery::Event)?;
    }
    Ok(sequence)
}

fn record_gap(
    archive: &RecordingArchive,
    detail: &str,
    after: Option<&str>,
    control_group: Option<&str>,
) -> Result<(), RecorderError> {
    archive.json(
        "/server/recording_errors",
        &serde_json::json!({"source": "server", "detail": detail, "after": after, "control_group": control_group}),
        unix_nanoseconds(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    Snapshot,
    Event,
}

impl Delivery {
    fn record(
        self,
        data: &str,
        run_instance: &str,
        archive: Option<&RecordingArchive>,
    ) -> Result<Option<String>, RecorderError> {
        match self {
            Self::Snapshot => {
                let snapshot: ServerEventSnapshot<IncomingMessage> = serde_json::from_str(data)?;
                if snapshot.server_instance_id != run_instance {
                    return Err(RecorderError::InvalidData(
                        "Event snapshot belongs to another server".into(),
                    ));
                }
                if let Some(archive) = archive {
                    for message in snapshot.items {
                        record_message(message, archive, self)?;
                    }
                    archive.snapshot_written()?;
                }
                Ok(Some(format!(
                    "{}:{}",
                    snapshot.server_instance_id, snapshot.run_sequence
                )))
            }
            Self::Event => {
                if let Some(archive) = archive {
                    record_message(serde_json::from_str(data)?, archive, self)?;
                }
                Ok(None)
            }
        }
    }
}

fn record_message(
    incoming: IncomingMessage,
    archive: &RecordingArchive,
    delivery: Delivery,
) -> Result<(), RecorderError> {
    let message = match incoming {
        IncomingMessage::SourceGap(SourceGap::ResyncRequired {
            detail,
            control_group,
        }) => {
            return record_gap(
                archive,
                detail
                    .as_deref()
                    .unwrap_or("Server source history has a gap"),
                None,
                control_group.as_deref(),
            );
        }
        IncomingMessage::Known(message) => *message,
        IncomingMessage::Unknown(raw) => {
            archive.json("/server/unknown_messages", &raw, unix_nanoseconds())?;
            return Ok(());
        }
    };
    match message {
        ServerMessage::State { state } => record_state(archive, &state)?,
        ServerMessage::Frame {
            control_group,
            frame,
        } => record_frame(&control_group, &frame, archive, delivery)?,
        ServerMessage::JobRunState {
            job_run: Some(job_run),
        } => archive.json(
            "/server/job_runs",
            &serde_json::to_value(&job_run)?,
            unix_nanoseconds(),
        )?,
        ServerMessage::Run { run } => archive.json(
            "/run/snapshot",
            &serde_json::to_value(&run)?,
            unix_nanoseconds(),
        )?,
        ServerMessage::RunEvent {
            seq,
            received_unix_nano,
            event,
        } => {
            archive.json("/model/events", &serde_json::json!({"seq": seq, "received_unix_nano": received_unix_nano, "event": event}), received_unix_nano.0)?;
        }
        ServerMessage::RunSpan {
            seq,
            received_unix_nano,
            span,
        } => {
            let mut output = serde_json::to_value(recorded_span(&span)?)?;
            output["received_unix_nano"] = serde_json::to_value(received_unix_nano)?;
            output["seq"] = seq.into();
            archive.json("/trace/spans", &output, received_unix_nano.0)?;
        }
        ServerMessage::RunResync {
            oldest_retained,
            newest,
        } => {
            archive.json("/server/recording_errors", &serde_json::json!({"source": "run", "detail": "Run telemetry resume gap", "oldest_retained": oldest_retained, "newest": newest}), unix_nanoseconds())?;
        }
        ServerMessage::JobRunState { job_run: None } => {}
    }
    Ok(())
}

fn record_frame(
    control_group: &str,
    frame: &Frame,
    archive: &RecordingArchive,
    delivery: Delivery,
) -> Result<(), RecorderError> {
    let emitted_at = frame.emitted_unix_nano.0;
    match &frame.event {
        Event::Record(record) if delivery == Delivery::Event => record_command(control_group, record, archive, emitted_at)?,
        Event::State(sample) => {
            archive.control_sample(control_group, sample, emitted_at)?;
            if let Some(positions) = &sample.commanded_positions {
                archive.json(&format!("/{control_group}/commanded_positions"), &serde_json::json!({"position": positions}), emitted_at)?;
            }
        }
        Event::Snapshot { log, .. } => {
            // WHY: A snapshot is a baseline. Its embedded log overlaps the journal.
            if let Some(status) = log.iter().rev().find(|entry| matches!(
                entry.event, Event::ControllerAvailable | Event::ControllerUnavailable { .. }
            )) {
                record_controller(control_group, &status.event, archive, emitted_at, true)?;
            }
        }
        Event::Resync { after, oldest_retained, newest } => archive.json(
            "/server/recording_errors",
            &serde_json::json!({"source": "server", "control_group": control_group, "detail": "Control group resume gap", "after": after, "oldest_retained": oldest_retained, "newest": newest}),
            emitted_at,
        )?,
        Event::Rejected { reason } | Event::Tripped { reason } => archive.json(
            "/server/rejections",
            &serde_json::json!({"control_group": control_group, "detail": reason}),
            emitted_at,
        )?,
        Event::ControllerAvailable | Event::ControllerUnavailable { .. } => {
            record_controller(control_group, &frame.event, archive, emitted_at, false)?;
        }
        Event::Record(_) | Event::Mode { .. } => {}
    }
    Ok(())
}

fn record_controller(
    control_group: &str,
    event: &Event,
    archive: &RecordingArchive,
    emitted_at: u64,
    baseline: bool,
) -> Result<(), RecorderError> {
    let state = match event {
        Event::ControllerUnavailable { reason } => {
            archive.mark_controller_interrupted(emitted_at, baseline)?;
            serde_json::json!({"control_group": control_group, "state": "unavailable", "reason": reason})
        }
        Event::ControllerAvailable => {
            serde_json::json!({"control_group": control_group, "state": "available"})
        }
        Event::State(_)
        | Event::Snapshot { .. }
        | Event::Resync { .. }
        | Event::Record(_)
        | Event::Mode { .. }
        | Event::Rejected { .. }
        | Event::Tripped { .. } => return Ok(()),
    };
    archive.json("/server/controller", &state, emitted_at)
}

// CONSTRAINT: MCAP stores spans in the viewer's OpenTelemetry JSON format.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordedSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    start_time_unix_nano: String,
    end_time_unix_nano: String,
    attributes: BTreeMap<String, serde_json::Value>,
    status: RecordedSpanStatus,
}

#[derive(serde::Serialize)]
struct RecordedSpanStatus {
    code: String,
    message: Option<String>,
}

fn recorded_span(span: &hebbian_contracts::TraceSpan) -> Result<RecordedSpan, RecorderError> {
    Ok(RecordedSpan {
        trace_id: span.trace_id.clone(),
        span_id: span.span_id.clone(),
        parent_span_id: span.parent_span_id.clone(),
        name: span.name.clone(),
        start_time_unix_nano: span.start_time_unix_nano.0.to_string(),
        end_time_unix_nano: span.end_time_unix_nano.0.to_string(),
        attributes: span.attributes.clone(),
        status: RecordedSpanStatus {
            code: serde_json::from_value(serde_json::to_value(span.status.code)?)?,
            message: span.status.message.clone(),
        },
    })
}

fn record_command(
    control_group: &str,
    record: &hebbian_contracts::CommandRecord,
    archive: &RecordingArchive,
    timestamp: u64,
) -> Result<(), RecorderError> {
    archive.json(
        "/server/command_records",
        &serde_json::to_value(hebbian_contracts::ControlGroupRecord {
            control_group: control_group.into(),
            record: record.clone(),
        })?,
        timestamp,
    )?;
    archive.json(
        "/trace/spans",
        &serde_json::to_value(command_span(control_group, record))?,
        timestamp,
    )
}

fn command_span(control_group: &str, record: &hebbian_contracts::CommandRecord) -> RecordedSpan {
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(format!(
        "{control_group}\0{}",
        record.command_id
    )));
    let parent = record.trace_context.as_ref().and_then(|context| {
        let parts: Vec<_> = context.traceparent.split('-').collect();
        (parts.len() == 4
            && parts[0] == "00"
            && parts[3].len() == 2
            && parts[3]
                .bytes()
                .all(|character| character.is_ascii_hexdigit())
            && parts[1].len() == 32
            && parts[2].len() == 16
            && parts[1]
                .bytes()
                .chain(parts[2].bytes())
                .all(|character| character.is_ascii_hexdigit())
            && parts[1] != "00000000000000000000000000000000"
            && parts[2] != "0000000000000000")
            .then(|| (parts[1].to_owned(), parts[2].to_owned()))
    });
    if record.trace_context.is_some() && parent.is_none() {
        tracing::warn!(
            command_id = %record.command_id,
            "Invalid traceparent; retaining its context and using a root span"
        );
    }
    RecordedSpan {
        trace_id: parent
            .as_ref()
            .map_or_else(|| digest[..32].into(), |(trace, _)| trace.clone()),
        span_id: digest[32..48].into(),
        parent_span_id: parent.map(|(_, span)| span),
        name: format!("{control_group}: {}", record.label),
        start_time_unix_nano: record.accepted_unix_nano.0.to_string(),
        end_time_unix_nano: record
            .finished_unix_nano()
            .map_or_else(|| "0".to_owned(), |time| time.0.to_string()),
        attributes: BTreeMap::from([
            ("hebbian.active".into(), record.is_pending().into()),
            ("hebbian.kind".into(), "command".into()),
            ("arm".into(), control_group.into()),
            ("command_id".into(), record.command_id.to_string().into()),
            ("outcome".into(), serde_json::json!(record.outcome())),
            (
                "trace_context".into(),
                serde_json::json!(record.trace_context),
            ),
        ]),
        status: RecordedSpanStatus {
            code: match record.outcome() {
                None => "STATUS_CODE_UNSET",
                Some(
                    hebbian_contracts::CommandOutcome::Completed
                    | hebbian_contracts::CommandOutcome::Stopped
                    | hebbian_contracts::CommandOutcome::Superseded,
                ) => "STATUS_CODE_OK",
                Some(
                    hebbian_contracts::CommandOutcome::StoppedShort
                    | hebbian_contracts::CommandOutcome::Tripped
                    | hebbian_contracts::CommandOutcome::TimedOut
                    | hebbian_contracts::CommandOutcome::Faulted
                    | hebbian_contracts::CommandOutcome::Interrupted
                    | hebbian_contracts::CommandOutcome::Failed,
                ) => "STATUS_CODE_ERROR",
            }
            .into(),
            message: record.detail().map(str::to_owned),
        },
    }
}

fn record_state(
    archive: &RecordingArchive,
    state: &hebbian_contracts::RobotState,
) -> Result<(), RecorderError> {
    let now = unix_nanoseconds();
    archive.json("/server/state", &serde_json::to_value(state)?, now)?;
    for sample in &state.control_groups {
        if sample.sampled_unix_nano.is_some()
            && sample.measured_joints.len() == sample.joint_names.len()
        {
            archive.joint_states(sample, now)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn different_joint_layouts_reach_their_own_recording_channels()
    -> Result<(), Box<dyn std::error::Error>> {
        use hebbian_contracts::{EffortUnit, SimulationModelConfig};
        use hebbian_rua_controller::{
            config::ControllerConfig, control_link::Link, motion_authority::MotionAuthority,
        };
        use std::sync::Arc;

        let mut pair_config = ControllerConfig::parse(include_str!(
            "../../../server-core/tests/support/two_joint_config.json"
        ))?
        .into_input();
        let mut axis = pair_config.clone();
        pair_config.simulation_model = Some(SimulationModelConfig {
            effort_unit: EffortUnit::PercentOfRatedLoad,
            initial_joint_positions_radians: None,
            gripper_force_fraction: None,
        });
        let pair_config = ControllerConfig::try_from(pair_config)?;
        axis.driven_joints = vec!["spin".into()];
        axis.joint_count = 1;
        axis.lower_limits.truncate(1);
        axis.upper_limits.truncate(1);
        axis.joint_effort_limits.truncate(1);
        axis.max_joint_speed = 2.0;
        let authority = Arc::new(MotionAuthority::new());
        let (pair, _pair_server) = Link::for_server(&pair_config, Arc::clone(&authority))?;
        let (table, _table_server) =
            Link::for_server(&ControllerConfig::try_from(axis)?, authority)?;
        let (_, mut pair_frames) = pair.handle().connect(1);
        let source_frame = "82a6c53c-8e72-4b48-a145-046b2399db4b";
        let frame_id = serde_json::from_value(serde_json::json!(source_frame))?;
        let mut sample = hebbian_contracts::Sample::blank();
        sample.source_frame_id = Some(frame_id);
        sample.positions = vec![0.1, 0.2];
        sample.efforts = vec![5.0, -6.0];
        pair.publish_sample(sample);
        let mut rotation = hebbian_contracts::Sample::blank();
        rotation.source_frame_id = Some(frame_id);
        rotation.positions = vec![0.75];
        rotation.velocities = vec![0.5];
        rotation.efforts = vec![0.25];
        rotation.effort_unit = Some(EffortUnit::NewtonMetres);
        table.publish_sample(rotation.clone());

        let links = BTreeMap::from([
            ("pair".into(), pair.handle()),
            ("table".into(), table.handle()),
        ]);
        let state = hebbian_rua_core::runtime::server_state(&links)
            .await
            .ok_or("missing state")?;
        let pair_frame = pair_frames.try_recv()?;
        rotation.mode = hebbian_contracts::ControlGroupMode::Disconnected;
        table.publish_sample(rotation);
        let outage = hebbian_rua_core::runtime::server_state(&links)
            .await
            .ok_or("missing outage state")?;
        pair.close();
        table.close();
        let [pair, table] = state.control_groups.as_slice() else {
            return Err("expected two groups".into());
        };
        assert_eq!(pair.joint_names, ["a", "b"]);
        assert_eq!(pair.effort_unit, Some(EffortUnit::PercentOfRatedLoad));
        assert_eq!(table.joint_names, ["spin"]);
        assert_eq!(table.effort_unit, Some(EffortUnit::NewtonMetres));
        assert!(table.max_joint_speed < pair.max_joint_speed);
        assert_eq!(outage.control_groups[1].measured_joints, [0.75]);
        assert_eq!(outage.control_groups[1].sampled_unix_nano, None);
        assert_eq!(outage.control_groups[1].source_frame_id, None);

        let directory = tempfile::tempdir()?;
        let archive = RecordingArchive::create(directory.path(), false)?;
        record_frame("pair", &pair_frame, &archive, Delivery::Event)?;
        record_state(&archive, &state)?;
        record_state(&archive, &outage)?;
        archive.finish()?;
        let bytes = std::fs::read(directory.path().join("recording.mcap"))?;
        verify_recorded_joint_feedback(&bytes, source_frame)
    }

    fn verify_recorded_joint_feedback(
        bytes: &[u8],
        source_frame: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let messages = mcap::MessageStream::new(bytes)?.collect::<Result<Vec<_>, _>>()?;
        let count = |topic| {
            messages
                .iter()
                .filter(|message| message.channel.topic == topic)
                .count()
        };
        assert_eq!(count("/server/state"), 2);
        assert_eq!(count("/pair/joint_states"), 2);
        assert_eq!(count("/table/joint_states"), 1);
        let first = |topic| {
            messages
                .iter()
                .find(|message| message.channel.topic == topic)
                .ok_or("missing recorded topic")
        };
        let snapshot = serde_json::from_slice::<serde_json::Value>(&first("/server/state")?.data)?;
        assert_eq!(
            snapshot["control_groups"][0]["source_frame_id"],
            source_frame
        );
        assert_eq!(
            snapshot["control_groups"][1]["source_frame_id"],
            source_frame
        );
        assert_eq!(
            snapshot["control_groups"][0]["effort_unit"],
            "percent_of_rated_load"
        );
        assert_eq!(
            snapshot["control_groups"][1]["effort_unit"],
            "newton_metres"
        );
        let raw = first("/server/control/pair")?;
        assert_eq!(raw.channel.metadata["effort_unit"], "percent_of_rated_load");
        let sample = serde_json::from_slice::<serde_json::Value>(&raw.data)?;
        assert_eq!(sample["source_frame_id"], source_frame);
        assert_eq!(sample["effort_unit"], "percent_of_rated_load");
        assert_eq!(
            first("/pair/joint_states")?.channel.metadata["effort_unit"],
            "percent_of_rated_load"
        );
        let recorded = first("/table/joint_states")?;
        assert_eq!(recorded.channel.metadata["effort_unit"], "newton_metres");
        let expected = hebbian_mcap::messages::joint_state::encode(
            recorded.log_time,
            "table",
            &["spin".into()],
            &[0.75],
            &[0.5],
            &[0.25],
        )?;
        assert_eq!(recorded.data.as_ref(), expected);
        Ok(())
    }

    #[test]
    fn a_reused_control_topic_preserves_each_declared_unit_and_unknown_readings()
    -> Result<(), Box<dyn std::error::Error>> {
        use hebbian_contracts::{EffortUnit, Sample};
        let directory = tempfile::tempdir()?;
        let archive = RecordingArchive::create(directory.path(), false)?;
        let mut sample = Sample::blank();
        sample.efforts = vec![0.5];
        for (timestamp, unit) in [
            (10, None),
            (20, Some(EffortUnit::NewtonMetres)),
            (30, Some(EffortUnit::PercentOfRatedLoad)),
            (40, Some(EffortUnit::NewtonMetres)),
        ] {
            sample.effort_unit = unit;
            archive.control_sample("table", &sample, timestamp)?;
        }
        archive.finish()?;
        let bytes = std::fs::read(directory.path().join("recording.mcap"))?;
        let messages = mcap::MessageStream::new(&bytes)?.collect::<Result<Vec<_>, _>>()?;
        let [unknown, torque, load, torque_again] = messages.as_slice() else {
            return Err("missing control samples".into());
        };
        assert!(!unknown.channel.metadata.contains_key("effort_unit"));
        assert_eq!(torque.channel.metadata["effort_unit"], "newton_metres");
        assert_eq!(
            load.channel.metadata["effort_unit"],
            "percent_of_rated_load"
        );
        assert_eq!(torque.channel.id, torque_again.channel.id);
        Ok(())
    }

    #[test]
    fn actions_only_include_setpoints_sent_by_the_controller()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let archive = RecordingArchive::create(directory.path(), false)?;
        for (timestamp, commanded_positions) in [(10, None), (20, Some(vec![0.5])), (30, None)] {
            let mut sample = hebbian_contracts::Sample::blank();
            sample.positions = vec![0.25];
            sample.commanded_positions = commanded_positions;
            record_frame(
                "left",
                &Frame {
                    seq: None,
                    emitted_unix_nano: hebbian_contracts::UnixNanos(timestamp),
                    event: Event::State(sample),
                },
                &archive,
                Delivery::Event,
            )?;
        }
        archive.finish()?;
        let data = std::fs::read(directory.path().join("recording.mcap"))?;
        let mut actions = Vec::new();
        let mut samples = Vec::new();
        for message in mcap::MessageStream::new(&data)? {
            let message = message?;
            match message.channel.topic.as_str() {
                "/server/control/left" => samples.push(message.log_time),
                "/left/commanded_positions" => actions.push((
                    message.log_time,
                    serde_json::from_slice::<serde_json::Value>(&message.data)?,
                )),
                _ => {}
            }
        }
        assert_eq!(samples, [10, 20, 30]);
        assert_eq!(actions, [(20, serde_json::json!({"position":[0.5]}))]);
        Ok(())
    }

    #[tokio::test]
    async fn a_silent_event_stream_reconnects_with_both_replay_cursors()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            Router,
            http::HeaderMap,
            response::sse::{Event as SseEvent, Sse},
            routing::get,
        };

        let (cursors, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let router = Router::new().route(
            "/events",
            get(move |headers: HeaderMap| {
                let cursors = cursors.clone();
                async move {
                    let read_cursor = |name| {
                        headers
                            .get(name)
                            .and_then(|header| header.to_str().ok())
                            .map(str::to_owned)
                    };
                    let _ = cursors
                        .send((read_cursor("last-event-id"), read_cursor(RUN_CURSOR_HEADER)));
                    let events = [
                        SseEvent::default()
                            .id("event-42")
                            .event("server")
                            .data("{}"),
                        SseEvent::default()
                            .event("run")
                            .data(r#"{"kind":"run_resync","oldest_retained":4,"newest":7}"#),
                    ];
                    (
                        [(RUN_CURSOR_HEADER, "server-instance")],
                        Sse::new(futures_util::StreamExt::chain(
                            futures_util::stream::iter(
                                events.into_iter().map(Ok::<_, std::convert::Infallible>),
                            ),
                            futures_util::stream::pending(),
                        )),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let events_url = reqwest::Url::parse(&format!("http://{}/events", listener.local_addr()?))?;
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let stopped = CancellationToken::new();
        let client = reqwest::Client::builder()
            .read_timeout(Duration::from_millis(300))
            .build()?;
        let client_stopped = stopped.clone();
        let subscriber = tokio::spawn(async move {
            subscribe_to_events(&client, &events_url, None, client_stopped).await
        });
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            (requests.recv().await, requests.recv().await)
        })
        .await;
        stopped.cancel();
        subscriber.await??;
        server.abort();
        assert_eq!(
            observed?,
            (
                Some((None, Some("latest".to_owned()))),
                Some((
                    Some("event-42".to_owned()),
                    Some("server-instance:7".to_owned()),
                )),
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn replay_resumes_after_the_last_applied_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{Router, routing::get};
        let snapshot = "id: applied\nevent: snapshot\ndata: {\"server_instance_id\":\"server\",\"sequence\":1,\"run_sequence\":0,\"items\":[]}\n\n";
        for (next_event, expected_cursor, expected_end) in [
            (
                "event: rua_stream_rotate\ndata: {}\n\n",
                Some("applied"),
                Some(StreamEnd::Rotated),
            ),
            (
                "id: gap\nevent: resync_required\ndata: lagged\n\n",
                Some("applied"),
                Some(StreamEnd::Lagged),
            ),
            (
                "id: broken\nevent: snapshot\ndata: {}\n\n",
                Some("applied"),
                None,
            ),
            (
                "id:\nevent: server\ndata: {\"kind\":\"job_run_state\",\"job_run\":null}\n\n",
                None,
                Some(StreamEnd::Closed),
            ),
        ] {
            let body = format!("{snapshot}{next_event}");
            let router = Router::new().route(
                "/events",
                get(move || async move { ([(RUN_CURSOR_HEADER, "server")], body) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = reqwest::Url::parse(&format!("http://{}/events", listener.local_addr()?))?;
            let server = tokio::spawn(async move { axum::serve(listener, router).await });
            let directory = tempfile::tempdir()?;
            let archive = RecordingArchive::create(directory.path(), false)?;
            let mut cursors = ReplayCursors::default();
            let result = connection(
                &reqwest::Client::new(),
                &url,
                Some(&archive),
                &mut cursors,
                &mut Backoff::new(Duration::from_secs(1)),
                &CancellationToken::new(),
            )
            .await;
            server.abort();
            assert_eq!(
                (cursors.server.as_deref(), result.ok()),
                (expected_cursor, expected_end)
            );
            assert_eq!(cursors.run.as_deref(), Some("server:0"));
        }
        Ok(())
    }

    #[test]
    fn command_revisions_and_arm_gaps_keep_trace_and_emission_times()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let archive = RecordingArchive::create(directory.path(), false)?;
        let mut record: hebbian_contracts::CommandRecord = serde_json::from_value(
            serde_json::json!({
                "command_id": "command-1", "label": "move", "accepted_unix_nano": "1250000000",
                "phase": {"kind": "pending"},
                "command": {"kind": "joint_stream", "goal_joints": [0.1], "joint_speed": 1.0},
                "checkpoints": [], "trace_context": {"traceparent": "00-11111111111111111111111111111111-2222222222222222-01"}
            }),
        )?;
        for (sequence, timestamp) in [(1, 1_300_000_000), (2, 2_600_000_000)] {
            if sequence == 2 {
                record.phase = hebbian_contracts::CommandPhase::Finished {
                    completion: hebbian_contracts::CommandCompletion {
                        finished_unix_nano: hebbian_contracts::UnixNanos(2_500_000_000),
                        outcome: hebbian_contracts::KnownCommandOutcome::Completed,
                        detail: None,
                        gripper: None,
                    },
                    achieved: None,
                };
            }
            record_frame(
                "left",
                &Frame {
                    seq: Some(sequence),
                    emitted_unix_nano: hebbian_contracts::UnixNanos(timestamp),
                    event: Event::Record(record.clone()),
                },
                &archive,
                Delivery::Event,
            )?;
        }
        let interrupted: hebbian_contracts::CommandRecord = serde_json::from_value(
            serde_json::json!({
                "command_id": "command-2", "label": "interrupted move", "accepted_unix_nano": "1500000000",
                "phase": {"kind": "outcome_unknown", "finished_unix_nano": "2650000000", "detail": "Disconnected"},
                "command": {"kind": "joint_stream", "goal_joints": [0.2], "joint_speed": 1.0},
                "checkpoints": [], "trace_context": {"traceparent": "00-11111111111111111111111111111111-2222222222222222-01"}
            }),
        )?;
        record_frame(
            "left",
            &Frame {
                seq: Some(3),
                emitted_unix_nano: hebbian_contracts::UnixNanos(2_700_000_000),
                event: Event::Record(interrupted),
            },
            &archive,
            Delivery::Event,
        )?;
        record_frame(
            "left",
            &Frame {
                seq: None,
                emitted_unix_nano: hebbian_contracts::UnixNanos(3_000_000_000),
                event: Event::Resync {
                    after: 3,
                    oldest_retained: 8,
                    newest: 10,
                },
            },
            &archive,
            Delivery::Event,
        )?;
        archive.finish()?;
        let data = std::fs::read(directory.path().join("recording.mcap"))?;
        let messages = mcap::MessageStream::new(&data)?.collect::<Result<Vec<_>, _>>()?;
        let spans = messages
            .iter()
            .filter(|message| message.channel.topic == "/trace/spans")
            .map(|message| serde_json::from_slice::<serde_json::Value>(&message.data))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0]["spanId"], spans[1]["spanId"]);
        assert_eq!(spans[1]["traceId"], "11111111111111111111111111111111");
        assert_eq!(spans[1]["parentSpanId"], "2222222222222222");
        assert_eq!(spans[1]["startTimeUnixNano"], "1250000000");
        assert_eq!(spans[1]["endTimeUnixNano"], "2500000000");
        assert_eq!(spans[1]["attributes"]["outcome"], "completed");
        assert_eq!(spans[2]["startTimeUnixNano"], "1500000000");
        assert_eq!(spans[2]["endTimeUnixNano"], "2650000000");
        assert_eq!(spans[2]["attributes"]["outcome"], "interrupted");
        assert_eq!(spans[2]["status"]["code"], "STATUS_CODE_ERROR");
        assert_eq!(spans[2]["status"]["message"], "Disconnected");
        assert_eq!(messages[0].log_time, 1_300_000_000);
        let gap = messages.last().ok_or("missing gap")?;
        assert_eq!(gap.channel.topic, "/server/recording_errors");
        assert_eq!(gap.log_time, 3_000_000_000);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&gap.data)?["after"],
            3
        );
        Ok(())
    }
}
