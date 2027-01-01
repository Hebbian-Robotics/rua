use std::sync::Arc;

use anyhow::Context;
use clap::{CommandFactory, FromArgMatches};

use crate::commands::{Arguments, Command, ControllerCli, ControllerCommand};
use crate::workspace_catalog::{WorkspaceCatalogFactory, WorkspaceIdentityFactory};
use crate::{commands, companion, media, run, serve, status, telemetry, tools};

pub type RecordingArchiveFactory =
    Arc<dyn Fn(&str) -> anyhow::Result<recordings::RecordingArchive> + Send + Sync>;

#[derive(Clone, Copy)]
pub struct WorkspaceStorage {
    pub catalog: WorkspaceCatalogFactory,
    pub inventory: fn() -> anyhow::Result<Option<crate::inventory::PostgresInventory>>,
}

#[derive(Clone, Copy, Default)]
pub struct ServerExtensions {
    pub backends: &'static [crate::Backend],
    pub policies: &'static [&'static dyn crate::policy::PolicyDefinition],
    pub workspace: Option<WorkspaceSelector>,
    pub recording_archive: Option<RecordingArchiveSelector>,
}

pub type WorkspaceSelector = fn(&str) -> anyhow::Result<WorkspaceExtensions>;
pub type RecordingArchiveSelector = fn() -> anyhow::Result<Option<RecordingArchiveFactory>>;

#[derive(Clone, Copy, Default)]
pub struct WorkspaceExtensions {
    pub storage: Option<WorkspaceStorage>,
    pub identity: Option<WorkspaceIdentityFactory>,
}

#[derive(Clone, Copy)]
pub(crate) struct ServeExtensions {
    pub workspace: WorkspaceExtensions,
    pub recording_archive: Option<RecordingArchiveSelector>,
}

impl ServerExtensions {
    fn configured_workspace(self) -> anyhow::Result<Option<WorkspaceExtensions>> {
        let catalog = match std::env::var("RUA_WORKSPACE_CATALOG") {
            Ok(catalog) => Some(catalog),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error).context("Read RUA_WORKSPACE_CATALOG"),
        };
        if let Some(select) = self.workspace {
            return catalog.as_deref().map(select).transpose();
        }
        anyhow::ensure!(
            matches!(catalog.as_deref(), None | Some("built-in")),
            "This server launcher only supports the built-in workspace catalog"
        );
        Ok(Some(WorkspaceExtensions::default()))
    }
}

pub fn run_controller_cli() -> anyhow::Result<()> {
    initialize(&ServerExtensions::default())?;
    let matches = ControllerCli::command()
        .mut_subcommand("controller", |command| {
            command.override_usage("rua controller start [OPTIONS]")
        })
        .get_matches();
    let arguments = ControllerCli::from_arg_matches(&matches)?;
    let _telemetry = telemetry::initialize(false)?;
    run_controller_command(arguments.command)
}

fn run_controller_command(command: ControllerCommand) -> anyhow::Result<()> {
    match command {
        ControllerCommand::EnrollmentSo101 { serial } => {
            let arm = crate::so101::connected_enrollment(&serial).map_err(|_| {
                anyhow::anyhow!(hebbian_contracts::ControllerPairingFailure::HardwareUnavailable)
            })?;
            serde_json::to_writer(std::io::stdout(), &arm)?;
            Ok(())
        }
        ControllerCommand::Controller(arguments) => run::run_controller(arguments),
        ControllerCommand::MotorRuntime {
            directory,
            hardware,
            protocol,
            health_address,
            managed_child,
        } => {
            if protocol {
                println!("{}", run::MOTOR_PROTOCOL);
                Ok(())
            } else {
                run::run_motor_runtime(
                    directory.context("Missing motor runtime directory")?,
                    hardware,
                    managed_child,
                    health_address,
                )
            }
        }
        ControllerCommand::Guard {
            config,
            controller_pid,
        } => tools::run_guard(&config, controller_pid),
    }
}

fn initialize(extensions: &ServerExtensions) -> anyhow::Result<()> {
    crate::controller_backend::install(extensions.backends)?;
    crate::policy::install(extensions.policies)?;
    // WHY: Tonic needs a default when AWS-LC and ring are both enabled.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("A rustls crypto provider is already installed"))?;
    let _ = dotenvy::dotenv();
    Ok(())
}

pub(crate) fn started_by_cli() -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|name| name == "rua server start")
}

pub fn run_server_cli(extensions: ServerExtensions) -> anyhow::Result<()> {
    initialize(&extensions)?;
    let mut parser = Arguments::command();
    if started_by_cli() {
        parser = parser.mut_subcommand("serve", |command| {
            command.override_usage("rua server start [OPTIONS]")
        });
    }
    let command = Arguments::from_arg_matches(&parser.get_matches())?.command;
    let _telemetry = telemetry::initialize(matches!(command, Command::Serve { .. }))?;
    run_command(command, extensions)
}

fn run_command(command: Command, extensions: ServerExtensions) -> anyhow::Result<()> {
    match command {
        Command::Adapter { package, arguments } => companion::run_adapter(&package, &arguments),
        Command::Client { arguments } => companion::run_client("rua client", &arguments),
        Command::Configuration { arguments } => {
            companion::run_client("rua configuration", &arguments)
        }
        Command::Auth { arguments } => companion::run_client("rua auth", &arguments),
        Command::ControlGroups { arguments } => {
            companion::run_client("rua control-groups", &arguments)
        }
        Command::Camera(commands::CameraCommand::Devices) => media::list_camera_devices(None),
        Command::Camera(commands::CameraCommand::Publish { arguments }) => {
            companion::run_camera_publish(&arguments)
        }
        Command::Camera(commands::CameraCommand::Livekit { arguments }) => {
            companion::run_camera_publisher(&arguments)
        }
        Command::So101 { arguments } => companion::run_so101(&arguments),
        Command::Serve { arguments, web } => serve::serve(
            *arguments,
            &web.settings(),
            ServeExtensions {
                workspace: extensions
                    .configured_workspace()?
                    .context("Set RUA_WORKSPACE_CATALOG to select a workspace catalog")?,
                recording_archive: extensions.recording_archive,
            },
        ),
        Command::Control(command) => run_controller_command(command),
        Command::ControllerCredential { controller } => write_controller_credential(&controller),
        Command::PairingCode { file } => write_pairing_code(&file),
        Command::Drivers => crate::controller_backend::discovery::print_drivers(),
        Command::Discover(source) => source.print_inventory(),
        Command::Status {
            api_url,
            robot,
            camera,
            require_livekit_video,
        } => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(status::check(
                &api_url,
                robot.as_deref(),
                camera.as_deref(),
                require_livekit_video,
            )),
        Command::CameraDevices { media_executable } => media::list_camera_devices(media_executable),
        Command::CheckControlGroup { config } => tools::check_control_group(&config),
        Command::Disable { config } => tools::disable_control_group(&config),
        Command::ProbeRobot { trace } => tools::probe_robot(&trace),
        Command::ReplayPolicy { trace } => tools::replay_policy(&trace),
        Command::CheckSetup { arguments, web } => {
            let storage = extensions
                .configured_workspace()?
                .and_then(|workspace| workspace.storage);
            serve::check_setup(*arguments, web.settings(), storage)
        }
        Command::CheckConfig { config } => tools::check_config(&config),
        Command::Config {
            profile,
            selection,
            control_group,
            profile_directory,
            urdf_limits,
        } => tools::print_profile_config(
            &profile,
            &selection,
            &control_group,
            profile_directory.as_deref(),
            urdf_limits,
        ),
        Command::Schema {
            sim_plant,
            observation,
            group_configuration,
            ..
        } => {
            let kind = if observation {
                tools::SchemaKind::Observation
            } else if sim_plant {
                tools::SchemaKind::SimPlant
            } else if group_configuration {
                tools::SchemaKind::GroupConfiguration
            } else {
                tools::SchemaKind::OpenApi
            };
            tools::print_schema(kind);
            Ok(())
        }
    }
}

fn write_controller_credential(controller: &str) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        !std::io::stdout().is_terminal(),
        "Pipe the credential directly to a trusted destination"
    );
    println!("{}", serve::controller_credential(controller)?);
    Ok(())
}

fn write_pairing_code(file: &std::path::Path) -> anyhow::Result<()> {
    println!(
        "{}",
        hebbian_rua_server::controller_pairing::issue_code(file)?
    );
    Ok(())
}
