use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};

use serde_json::{Value, json};

use super::*;

#[test]
fn profiles_can_reference_an_endpoint_but_cannot_choose_paths_or_override_units() {
    let prepare = |settings| {
        profile_backend(
            &BackendConfig {
                name: BACKEND_NAME.into(),
                settings,
            },
            EffortUnit::NewtonMetres,
        )
    };
    assert_eq!(
        prepare(json!({"endpoint": "LEFT_2"})).unwrap().settings,
        json!({"endpoint": "LEFT_2", "effort_unit": "newton_metres"})
    );
    for invalid in [
        json!({"endpoint": ""}),
        json!({"endpoint": "/tmp/socket"}),
        json!({"endpoint": "left"}),
        json!({"endpoint": "LEFT_2", "socket_path": "/tmp/socket"}),
        json!({"endpoint": "LEFT_2", "effort_unit": "percent_of_rated_load"}),
        json!({"endpoint": "LEFT_2", "executable": "driver"}),
    ] {
        assert!(prepare(invalid).is_err());
    }
}

fn config(has_gripper: bool) -> ControllerConfig {
    let mut input = ControllerConfig::parse(include_str!(
        "../../../controller/tests/support/minimal_controller.json"
    ))
    .unwrap()
    .into_input();
    input.server = Some(hebbian_contracts::RobotSetupDescription {
        robot: "head".into(),
        description: String::new(),
        joint_names: vec!["pan".into(), "tilt".into()],
        effort_unit: None,
    });
    if has_gripper {
        input.driven_joints.push("gripper".into());
        input.gripper = Some(hebbian_contracts::GripperLimits {
            closed_radians: 0.0,
            open_radians: 1.0,
            position_tolerance_radians: 0.05,
            contact_dwell_seconds: 0.1,
        });
    }
    input.backend = Some(
        profile_backend(
            &BackendConfig {
                name: BACKEND_NAME.into(),
                settings: json!({"endpoint":"HEAD"}),
            },
            EffortUnit::NewtonMetres,
        )
        .unwrap(),
    );
    ControllerConfig::try_from(input).unwrap()
}

#[test]
fn a_short_read_deadline_does_not_make_an_infrequent_sensor_live() {
    let mut input = config(false).into_input();
    input.loop_deadline_seconds = 0.1;
    for (rate, supported) in [(2.0, true), (1.0, false), (0.1, false)] {
        input.frequency_hertz = rate;
        let controller = ControllerConfig::try_from(input.clone()).unwrap();
        assert_eq!(validate(&controller).is_ok(), supported, "{rate} Hz");
    }
}

fn exercise(
    gripper: bool,
    budget: Duration,
    driver: impl FnOnce(UnixListener) + Send + 'static,
    controller: impl FnOnce(&mut ExternalObservation),
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("feedback.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let config = config(gripper);
    validate(&config).unwrap();
    let mut source =
        ExternalObservation::new(&path, "bench", &config, EffortUnit::NewtonMetres, budget)
            .unwrap();
    let peer = std::thread::spawn(move || driver(listener));
    controller(&mut source);
    drop(source);
    peer.join().unwrap();
}

fn request(stream: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn hello(listener: &UnixListener, gripper: bool) -> (BufReader<UnixStream>, Value) {
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut stream = BufReader::new(stream);
    let greeting = request(&mut stream);
    assert_eq!(greeting["protocol_version"], 1);
    let connection = greeting["connection_id"].as_str().unwrap();
    assert!(!Uuid::parse_str(connection).unwrap().is_nil());
    (
        stream,
        json!({
            "connection_id": connection,
            "protocol_version": 1,
            "control_group": "bench",
            "joint_names": ["pan","tilt"],
            "angle_unit": "radians",
            "velocity_unit": "radians_per_second",
            "effort_unit": "newton_metres",
            "has_gripper": gripper,
        }),
    )
}

fn sample(connection_id: &Value, request_id: u64) -> Value {
    json!({
        "connection_id": connection_id,
        "request_id": request_id,
        "captured_monotonic_ns": monotonic_nanoseconds().unwrap(),
        "positions_radians": [0.125, -0.25],
        "velocities_radians_per_second": [0.5, 1.0],
        "efforts": [0.75, 0.625],
    })
}

fn start_reads(listener: &UnixListener, gripper: bool) -> (BufReader<UnixStream>, Value) {
    let (mut stream, description) = hello(listener, gripper);
    writeln!(stream.get_mut(), "{description}").unwrap();
    let first = request(&mut stream);
    assert_eq!(
        first,
        json!({"connection_id": description["connection_id"], "request_id": 1})
    );
    (stream, first["connection_id"].clone())
}

#[test]
fn fresh_measurements_follow_each_request_and_disconnection_requires_a_new_handshake() {
    let frame = Uuid::new_v4();
    exercise(
        true,
        Duration::from_secs(1),
        move |listener| {
            let (mut stream, connection) = start_reads(&listener, true);
            let mut first = sample(&connection, 1);
            first["source_frame_id"] = json!(frame);
            first["contacts"] = json!({"thumb": true, "index": false});
            first["gripper_radians"] = json!(0.375);
            writeln!(stream.get_mut(), "{first}").unwrap();
            assert_eq!(
                request(&mut stream),
                json!({"connection_id": connection,"request_id": 2})
            );
            drop(stream);
            let (mut stream, replacement) = start_reads(&listener, true);
            assert_ne!(replacement, connection);
            let mut next = sample(&replacement, 1);
            next["positions_radians"] = json!([0.25, -0.5]);
            next["gripper_radians"] = json!(0.625);
            writeln!(stream.get_mut(), "{next}").unwrap();
        },
        |source| {
            let mut feedback = Feedback {
                fault: Some("old fault".into()),
                ..Feedback::default()
            };
            source.read_feedback_into(&mut feedback).unwrap();
            assert_eq!(feedback.positions, [0.125, -0.25]);
            assert_eq!(feedback.velocities, [0.5, 1.0]);
            assert_eq!(feedback.efforts, [0.75, 0.625]);
            assert_eq!(source.effort_unit(), Some(EffortUnit::NewtonMetres));
            assert_eq!(feedback.gripper_angle, Some(0.375));
            assert_eq!(feedback.source_frame_id, Some(frame.try_into().unwrap()));
            assert_eq!(
                json!(feedback.contacts),
                json!({"thumb": true, "index": false})
            );
            assert!(feedback.fault.is_none());
            let failure = source.read_feedback_into(&mut feedback).unwrap_err();
            assert!(format!("{failure:#}").contains("disconnected"));
            source.read_feedback_into(&mut feedback).unwrap();
            assert_eq!(feedback.positions, [0.25, -0.5]);
            assert_eq!(feedback.gripper_angle, Some(0.625));
            assert!(feedback.source_frame_id.is_none());
            assert!(feedback.contacts.is_empty());
        },
    );
}

#[test]
fn incompatible_drivers_are_rejected_before_any_sample_request() {
    for (field, invalid) in [
        ("connection_id", json!(Uuid::nil())),
        ("protocol_version", json!(2)),
        ("control_group", json!("head")),
        ("joint_names", json!(["tilt", "pan"])),
        ("angle_unit", json!("degrees")),
        ("velocity_unit", json!("degrees_per_second")),
        ("effort_unit", json!("percent_of_rated_load")),
        ("has_gripper", json!(true)),
        ("can_write", json!(true)),
    ] {
        exercise(
            false,
            Duration::from_secs(1),
            move |listener| {
                let (mut stream, mut description) = hello(&listener, false);
                description[field] = invalid;
                writeln!(stream.get_mut(), "{description}").unwrap();
                assert_eq!(stream.read_line(&mut String::new()).unwrap(), 0, "{field}");
            },
            |source| {
                assert!(
                    source.read_feedback_into(&mut Feedback::default()).is_err(),
                    "{field}"
                );
            },
        );
    }
}

#[test]
fn stale_mismatched_and_malformed_samples_are_not_feedback() {
    for (field, invalid) in [
        ("connection_id", json!(Uuid::nil())),
        ("request_id", json!(2)),
        ("source_frame_id", json!(Uuid::nil())),
        (
            "source_frame_id",
            json!("00000000-0000-1000-8000-000000000000"),
        ),
        (
            "source_frame_id",
            json!("00000000-0000-4000-0000-000000000000"),
        ),
        ("source_frame_id", json!("not-a-uuid")),
        ("captured_monotonic_ns", json!(1)),
        ("captured_monotonic_ns", json!(u64::MAX)),
        ("positions_radians", json!([0.0])),
        ("velocities_radians_per_second", json!([0.0, 0.1, 0.2])),
        ("efforts", json!([])),
        ("contacts", json!({"": false})),
        ("gripper_radians", json!(0.0)),
        ("nonfinite", Value::Null),
    ] {
        exercise(
            false,
            Duration::from_secs(1),
            move |listener| {
                let (mut stream, connection) = start_reads(&listener, false);
                let mut reply = sample(&connection, 1);
                if field == "nonfinite" {
                    writeln!(
                        stream.get_mut(),
                        "{}",
                        reply.to_string().replace("0.125", "1e999")
                    )
                    .unwrap();
                } else {
                    reply[field] = invalid;
                    writeln!(stream.get_mut(), "{reply}").unwrap();
                }
            },
            |source| {
                assert!(
                    source.read_feedback_into(&mut Feedback::default()).is_err(),
                    "{field}"
                );
            },
        );
    }
}

#[test]
fn a_gripper_description_requires_a_gripper_measurement() {
    exercise(
        true,
        Duration::from_secs(1),
        |listener| {
            let (mut stream, connection) = start_reads(&listener, true);
            writeln!(stream.get_mut(), "{}", sample(&connection, 1)).unwrap();
            // WHY: Keep the peer connected until the controller rejects the incomplete sample.
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        },
        |source| {
            let error = source
                .read_feedback_into(&mut Feedback::default())
                .unwrap_err();
            assert!(error.to_string().contains("gripper"), "{error:#}");
        },
    );
}

#[test]
fn oversized_replies_are_rejected_even_when_the_sample_is_valid() {
    exercise(
        false,
        Duration::from_secs(1),
        |listener| {
            let (mut stream, connection) = start_reads(&listener, false);
            let mut padded = sample(&connection, 1).to_string().into_bytes();
            // WHY: A full buffer leaves no room for the required newline. Keep the
            // peer connected so only the frame limit can terminate the read.
            padded.resize(transport::MAX_FRAME_BYTES, b' ');
            stream.get_mut().write_all(&padded).unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        },
        |source| {
            let error = source
                .read_feedback_into(&mut Feedback::default())
                .unwrap_err();
            assert!(format!("{error:#}").contains("exceeds"), "{error:#}");
        },
    );
}

#[test]
fn neither_a_repeated_reply_nor_a_relabelled_sample_can_refresh_feedback() {
    for replace_request_id in [false, true] {
        exercise(
            false,
            Duration::from_secs(1),
            move |listener| {
                let (mut stream, connection) = start_reads(&listener, false);
                let mut initial = sample(&connection, 1);
                writeln!(stream.get_mut(), "{initial}").unwrap();
                assert_eq!(request(&mut stream)["request_id"], 2);
                if replace_request_id {
                    initial["request_id"] = json!(2);
                }
                writeln!(stream.get_mut(), "{initial}").unwrap();
            },
            |source| {
                let mut feedback = Feedback::default();
                source.read_feedback_into(&mut feedback).unwrap();
                assert!(feedback.gripper_angle.is_none());
                assert!(source.read_feedback_into(&mut feedback).is_err());
            },
        );
    }
}

#[test]
fn a_partial_reply_cannot_keep_a_cycle_waiting() {
    exercise(
        false,
        Duration::from_millis(100),
        |listener| {
            let (mut stream, _) = start_reads(&listener, false);
            for _ in 0..40 {
                if stream.get_mut().write_all(b" ").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        },
        |source| {
            let started = Instant::now();
            assert!(source.read_feedback_into(&mut Feedback::default()).is_err());
            assert!(started.elapsed() < Duration::from_millis(500));
        },
    );
}
