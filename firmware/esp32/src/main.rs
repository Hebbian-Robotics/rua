mod platform;
mod uart;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use esp_idf_hal::{
    gpio::AnyIOPin,
    peripherals::Peripherals,
    uart::{UartDriver, config},
};
use esp_idf_svc::{
    io::vfs::{BlockingStdIo, MountedEventfs},
    nvs::{EspDefaultNvsPartition, EspNvs},
};
use hebbian_rua_controller_cloud::{
    assets::install_assets, connect_controller, fetch_configuration_with_limit,
};
use hebbian_rua_core::{
    config::ControllerConfig,
    control_loop::{ArmSetup, run_connected_arm},
    controller_session::{
        ControllerEvents, DEFAULT_FEEDBACK_TIMEOUT, SessionArm, serve_controller_session,
    },
    controller_transport::{ControllerConnection, ControllerInstanceId},
    plant::Plant,
    so101::open_uart_plant,
};

use crate::{
    platform::{ASSET_DIRECTORY, AssetVolume, Settings},
    uart::FeetechUart,
};

fn main() {
    esp_idf_hal::sys::link_patches();
    if let Err(error) = run_controller() {
        eprintln!("Controller stopped: {error:#}");
    }
}

fn run_controller() -> Result<()> {
    let peripherals = Peripherals::take()?;
    let nvs = EspDefaultNvsPartition::take()?;
    let console = esp_idf_hal::usb_serial::UsbSerialDriver::new(
        peripherals.usb_serial,
        peripherals.pins.gpio19,
        peripherals.pins.gpio20,
        &esp_idf_hal::usb_serial::config::Config::new(),
    )?;
    let _console = BlockingStdIo::usb_serial(console)?;
    let mut storage = EspNvs::new(nvs.clone(), "rua", true)?;
    let mut settings = Settings::load(&storage)?;
    let _wifi = settings.connect_wifi(peripherals.modem, nvs)?;
    let _clock = platform::synchronize_clock()?;
    let _assets = AssetVolume::mount()?;
    let _event_fds = MountedEventfs::mount(4)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_stack_size(64 * 1024)
        .enable_all()
        .build()?;
    let endpoint = settings.endpoint()?;

    let credential = runtime.block_on(settings.enroll(&mut storage, endpoint.clone()))?;
    let configuration = runtime.block_on(fetch_configuration_with_limit(
        endpoint.clone(),
        &credential,
        6 * 1024 * 1024,
    ))?;
    let configuration_id = uuid::Uuid::from_slice(&configuration.configuration_id)?;
    ensure!(
        configuration.arms.len() == 1,
        "This firmware drives one assigned arm"
    );
    let assigned_arm = configuration
        .arms
        .into_iter()
        .next()
        .context("Missing assigned arm")?;
    let name = assigned_arm.name.clone();
    let mut input = install_assets(assigned_arm, &Path::new(ASSET_DIRECTORY).join("assignment"))?;
    if input.guard.take().is_some() {
        println!(
            "The firmware uses in-loop safety checks without the independent Unix guard process"
        );
    }
    let configuration = ControllerConfig::try_from(input)?;
    let uart = UartDriver::new(
        peripherals.uart1,
        peripherals.pins.gpio5,
        peripherals.pins.gpio6,
        None::<AnyIOPin>,
        Some(peripherals.pins.gpio7),
        &config::Config::new()
            .baudrate(1_000_000_u32.into())
            .mode(config::Mode::RS485HalfDuplex),
    )?;
    let transport = FeetechUart::new(Arc::new(uart), Duration::from_millis(50));
    let mut plant = open_uart_plant(&configuration, move || Ok(Box::new(transport.clone())))?;
    let startup = plant.observe_recovery()?;
    ensure!(
        startup.motor_torque.iter().all(|(_, enabled)| !enabled),
        "The motors must start with torque disabled"
    );
    let instance = ControllerInstanceId(*uuid::Uuid::new_v4().as_bytes());
    let socket = runtime.block_on(connect_controller(
        endpoint,
        &credential,
        instance,
        vec![name.clone()],
        configuration_id,
    ))?;
    let close_socket = socket.duplicate()?;
    let events = ControllerEvents::new(32);
    let (arm, control_endpoint) = events.endpoint(name.clone(), &socket)?;
    let mut setup = ArmSetup::new(name.clone(), configuration, plant, control_endpoint);
    let shutdown = AtomicBool::new(false);
    let disconnected = AtomicBool::new(false);

    thread::scope(|scope| -> Result<()> {
        let service = thread::Builder::new()
            .name("rua link".into())
            .stack_size(32 * 1024)
            .spawn_scoped(scope, || {
                let result = serve_controller_session(
                    socket,
                    instance,
                    BTreeMap::from([(
                        name,
                        SessionArm {
                            handle: arm,
                            feedback_timeout: DEFAULT_FEEDBACK_TIMEOUT,
                        },
                    )]),
                    events,
                    &shutdown,
                    8,
                );
                disconnected.store(true, Ordering::Release);
                result
            })?;
        let report = run_connected_arm(&mut setup, &shutdown, &disconnected);
        close_socket.close()?;
        let session = service
            .join()
            .map_err(|_| anyhow::anyhow!("Controller session panicked"))?;
        if let Some(trip) = report.trip {
            anyhow::bail!("{trip}");
        }
        if !shutdown.load(Ordering::Acquire) {
            session.context("Cloud controller session ended")?;
        }
        Ok(())
    })
}
