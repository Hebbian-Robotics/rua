//! The command line: its arguments and commands.
mod serve;
pub(crate) use serve::{HttpArguments, ServeArguments};

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::controller_backend::discovery::{DiscoverySource, SelectionArguments};

#[derive(Parser)]
#[command(
    name = "rua",
    about = "Set up, run, and operate a robot with RUA",
    version
)]
pub(crate) struct Arguments {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Parser)]
#[command(name = "rua", version)]
pub(crate) struct ControllerCli {
    #[command(subcommand)]
    pub(crate) command: ControllerCommand,
}

#[derive(Subcommand)]
pub(crate) enum ControllerCommand {
    #[command(name = "enrollment-so101", hide = true)]
    EnrollmentSo101 { serial: String },
    /// Run the motor controller and attach it to a RUA server.
    Controller(ControllerArguments),
    /// Supervise the motor loop separately from a replaceable controller.
    MotorRuntime {
        /// Private directory shared with one controller (owned by the service user, mode 0700).
        #[arg(long, required_unless_present = "protocol")]
        directory: Option<PathBuf>,
        /// Open the configured hardware backends. Without this flag only stand-ins are accepted.
        #[arg(long, conflicts_with = "protocol")]
        hardware: bool,
        /// Serve HTTP liveness and readiness probes on this address.
        #[arg(long, requires = "directory", conflicts_with = "managed_child")]
        health_address: Option<std::net::SocketAddr>,
        /// Print the local protocol version and exit without opening devices.
        #[arg(long, conflicts_with = "directory")]
        protocol: bool,
        #[arg(long, hide = true, requires = "directory")]
        managed_child: bool,
    },
    /// Internal watchdog for an enabled control group. The controller sends heartbeats on stdin.
    #[command(hide = true)]
    Guard {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        controller_pid: u32,
    },
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run a trusted native adapter package with its own robot profiles.
    Adapter {
        /// Absolute directory containing bin/rua-adapter and robots/.
        package: PathBuf,
        /// Command and arguments to pass to the package executable.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Send commands to a running RUA server.
    #[command(disable_help_flag = true)]
    Client {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Inspect, plan and apply changes to a provisioned controller.
    #[command(disable_help_flag = true)]
    Configuration {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Sign in to Hebbian RUA Cloud.
    #[command(disable_help_flag = true)]
    Auth {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// List control groups assigned to a hosted workspace.
    #[command(disable_help_flag = true)]
    ControlGroups {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Discover and publish cameras on this machine.
    #[command(subcommand)]
    Camera(CameraCommand),
    /// Configure and calibrate an SO-101.
    #[command(disable_help_flag = true)]
    So101 {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Run the RUA server and listen for independently started controllers.
    Serve {
        #[command(flatten)]
        arguments: Box<serve::ServeArguments>,
        #[command(flatten)]
        web: WebArguments,
    },
    #[command(flatten)]
    Control(ControllerCommand),
    /// Write one remote controller credential to a pipe on the trusted host.
    ControllerCredential { controller: String },
    /// Issue a one-time code for a remote controller group.
    PairingCode {
        /// The `pairing_code_file` configured for the controller group.
        #[arg(long)]
        file: PathBuf,
    },
    /// List drivers and their support for profiles and device discovery.
    Drivers,
    /// List a driver's devices without opening them or installing calibration.
    #[command(alias = "so101-discover")]
    Discover(DiscoverySource),
    /// Check server connectivity, control group feedback, `LiveKit` and an optional camera snapshot.
    Status {
        /// RUA API URL.
        #[arg(long, env = "RUA_API_URL", default_value = "http://127.0.0.1:8792")]
        api_url: String,
        /// Robot ID or alias. Defaults to the API's only robot.
        #[arg(long, env = "RUA_ROBOT")]
        robot: Option<String>,
        /// Camera whose latest frame must be available.
        #[arg(long)]
        camera: Option<String>,
        /// Fail unless the server's `LiveKit` room has a published video track.
        #[arg(long)]
        require_livekit_video: bool,
    },
    /// List local video capture devices and their selectors for serve --camera.
    CameraDevices {
        /// Media companion to run. Defaults to the companion selected by serve.
        #[arg(long, env = "HEBBIAN_MEDIA")]
        media_executable: Option<PathBuf>,
    },
    /// Inspect the configured hardware without changing torque.
    CheckControlGroup {
        #[arg(long)]
        config: PathBuf,
    },
    /// Turn torque off, which drops the control group.
    Disable {
        #[arg(long)]
        config: PathBuf,
    },
    /// Print the lowest point of the moving geometry for sampled joints, for
    /// comparing the table guard's model of the control group with another one.
    ProbeRobot {
        #[arg(long)]
        trace: PathBuf,
    },
    /// Run recorded observations through the ONNX policy, for comparing against
    /// a reference implementation.
    ReplayPolicy {
        #[arg(long)]
        trace: PathBuf,
    },
    /// Write a server or adapter schema to stdout.
    #[command(hide = true)]
    Schema {
        #[arg(long, conflicts_with = "openapi")]
        sim_plant: bool,
        #[arg(long, conflicts_with_all = ["openapi", "sim_plant", "group_configuration"])]
        observation: bool,
        #[arg(long, conflicts_with_all = ["openapi", "sim_plant"])]
        group_configuration: bool,
        /// The `OpenAPI` 3.1 document: the one description of the server's API.
        #[arg(long)]
        openapi: bool,
    },
    /// Print controller JSON with calibrated joint limits when the driver provides them.
    Config {
        /// Bundled profile name, absolute local profile path, or auto for device discovery.
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        selection: SelectionArguments,
        #[arg(long)]
        control_group: String,
        /// Defaults to `$HEBBIAN_PROFILE_DIRECTORY`, else the installed or checkout
        /// robot catalog above the server binary or the working directory.
        #[arg(long)]
        profile_directory: Option<PathBuf>,
        /// Use the URDF's joint limits, as in simulation.
        #[arg(long)]
        urdf_limits: bool,
    },
    /// Resolve the database controller records and static server settings without starting devices.
    CheckSetup {
        #[command(flatten)]
        arguments: Box<serve::ServeArguments>,
        #[command(flatten)]
        web: WebArguments,
    },
    /// Parse and validate a config file, then exit.
    CheckConfig {
        #[arg(long)]
        config: PathBuf,
    },
}

/// What the HTTP server serves beside control: recordings and `LiveKit` access. The
/// `LiveKit` credentials come from `LIVEKIT_URL`, `LIVEKIT_API_KEY` and
/// `LIVEKIT_API_SECRET`, or the project saved by `lk cloud auth`.
#[derive(clap::Args)]
pub(crate) struct WebArguments {
    /// Stream and capture snapshots from local cameras only. Disables remote cameras and recording.
    ///
    /// Use this fallback when `LiveKit` is unavailable and you cannot run a local
    /// `livekit-server`. Open the RUA example viewer to watch local USB cameras. For
    /// remote cameras, configure `LIVEKIT_URL`, `LIVEKIT_API_KEY` and `LIVEKIT_API_SECRET`
    /// in the environment or `.env`, or run `lk cloud auth` on the server.
    #[arg(long = "local-only-no-remote-cameras")]
    local_cameras_only: bool,
    /// Where `hebbian-rua-media` writes recordings, one directory per recording.
    #[arg(
        long,
        env = "HEBBIAN_RECORDINGS_DIRECTORY",
        default_value = "recordings"
    )]
    recordings_directory: PathBuf,
    /// Keep `LiveKit` streaming active without requiring `FFmpeg` or accepting recording requests.
    #[arg(long, env = "HEBBIAN_NO_RECORDING")]
    no_recording: bool,
    /// The installed `hebbian-rua-media`, which records the cameras.
    /// Default: beside this executable, else on `PATH`, else `target/debug`.
    #[arg(long, env = "HEBBIAN_MEDIA")]
    media_executable: Option<PathBuf>,
    /// Disable camera listings and live snapshots on the robot HTTP server.
    #[arg(long)]
    disable_camera_forwarding: bool,
    /// The `LiveKit` room every camera publishes to; a new one each start by default.
    #[arg(long, env = "HEBBIAN_LIVEKIT_ROOM")]
    room: Option<String>,
    /// The page a camera invite opens; the room's access goes in its fragment.
    #[arg(
        long,
        env = "HEBBIAN_CAMERA_PAGE_URL",
        default_value = hebbian_rua_server::web::DEFAULT_CAMERA_PAGE_URL
    )]
    camera_page_url: String,
}

impl WebArguments {
    pub(crate) fn settings(self) -> hebbian_rua_server::web::WebSettings {
        use hebbian_rua_server::web::WebSettings;

        WebSettings {
            local_cameras_only: self.local_cameras_only,
            camera_publish_issuer: hebbian_rua_server::web::CameraPublishIssuer::AllowLocal,
            recordings_directory: self.recordings_directory,
            recording_archive: None,
            enable_recording: !self.local_cameras_only && !self.no_recording,
            media_address: None,
            disable_camera_forwarding: self.disable_camera_forwarding,
            media_executable: crate::media::find_media(self.media_executable),
            room: self.room,
            shared_cameras: std::collections::BTreeMap::new(),
            camera_page_url: self.camera_page_url,
            media_status: hebbian_rua_server::media_status::MediaStatus::default(),
        }
    }
}

fn parse_control_group(text: &str) -> Result<(String, PathBuf), String> {
    match text.split_once('=') {
        Some((name, path)) if !name.is_empty() && !path.is_empty() => {
            Ok((name.to_owned(), PathBuf::from(path)))
        }
        _ => Err("expected NAME=CONFIG.json".to_owned()),
    }
}

#[derive(clap::Args)]
pub(crate) struct PairingArguments {
    /// Redeem a one-time pairing code and remember this controller group.
    #[arg(long, requires = "server_endpoint", conflicts_with_all = ["control_groups"])]
    pub(crate) pair: bool,
    /// Redeem a pairing code from stdin into a new private connection file and exit.
    #[arg(long, requires = "server_endpoint", conflicts_with_all = [
        "pair", "control_groups", "motor_runtime", "hardware", "socket_directory",
        "plant_lag_seconds", "managed_child", "health_address"
    ])]
    pub(crate) pair_only: bool,
    #[arg(long, requires = "pair_only", hide = true)]
    pub(crate) so101: Option<String>,
}

#[derive(clap::Args)]
pub(crate) struct ControllerArguments {
    /// Use the independently supervised motor runtime in this private directory.
    #[arg(long, conflicts_with_all = ["control_groups", "socket_directory", "hardware", "managed_child", "plant_lag_seconds"])]
    pub(crate) motor_runtime: Option<PathBuf>,
    /// Serve HTTP liveness and readiness probes for the split network worker.
    #[arg(long, requires = "motor_runtime")]
    pub(crate) health_address: Option<std::net::SocketAddr>,
    /// Use a local control group configuration. With no control group arguments, fetch the assigned configuration over HTTPS.
    #[arg(long = "control-group", value_parser = parse_control_group)]
    pub(crate) control_groups: Vec<(String, PathBuf)>,
    #[arg(long)]
    pub(crate) server_endpoint: Option<String>,
    #[command(flatten)]
    pub(crate) pairing: PairingArguments,
    /// Use the private connection file printed by serve or saved by --pair or --pair-only.
    #[arg(long)]
    pub(crate) connection_file: Option<PathBuf>,
    #[arg(long, hide = true, requires = "connection_file", conflicts_with_all = ["control_groups", "pair", "server_endpoint"])]
    pub(crate) managed_child: bool,
    #[arg(long)]
    pub(crate) socket_directory: Option<PathBuf>,
    #[arg(long, default_value_t = crate::controller_setup::DEFAULT_STAND_IN_LAG_SECONDS)]
    pub(crate) plant_lag_seconds: f64,
    #[arg(long)]
    /// Open each configured hardware backend instead of the no-physics stand-in.
    pub(crate) hardware: bool,
}

#[derive(Subcommand)]
pub(crate) enum CameraCommand {
    /// List local camera devices and their identifiers.
    Devices,
    /// Publish a local camera to a RUA control group with scoped credentials.
    #[command(disable_help_flag = true)]
    Publish {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
    /// Publish a local camera with the `LiveKit` Cameras CLI.
    #[command(disable_help_flag = true)]
    Livekit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<OsString>,
    },
}
