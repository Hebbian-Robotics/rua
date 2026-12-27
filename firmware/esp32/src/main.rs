mod platform;
mod status_led;
mod uart;

use std::{path::Path, sync::Arc, time::Duration};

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
use hebbian_rua_controller::{
    config::ControllerConfig, controller_session::run_control_group_session,
    controller_transport::ControllerInstanceId, plant::Plant,
};
use hebbian_rua_controller_cloud::{
    assets::install_assets, connect_controller, controller_channel, fetch_controller_manifest,
    fetch_controller_model,
};
use hebbian_rua_so101::open_uart_plant;
use prost::Message;

use crate::{
    platform::{ASSET_DIRECTORY, AssetVolume, Settings},
    status_led::{StatusLed, StatusLedState},
    uart::FeetechUart,
};

const ASSIGNMENT_LIMIT: usize = 6 * 1024 * 1024;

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
    let status_led = match StatusLed::start(peripherals.pins.gpio21) {
        Ok(status_led) => status_led,
        Err(error) => {
            eprintln!("Status LED unavailable: {error:#}");
            None
        }
    };
    let mut storage = EspNvs::new(nvs.clone(), "rua", true)?;
    let mut settings = Settings::load(&storage)?;
    if let Some(status_led) = &status_led {
        status_led.set(StatusLedState::Connecting);
    }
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
    let channel = runtime.block_on(async { controller_channel(endpoint.clone()) });
    let configuration = runtime.block_on(fetch_controller_manifest(
        channel.clone(),
        &credential,
        ASSIGNMENT_LIMIT,
    ))?;
    let configuration_id = uuid::Uuid::from_slice(&configuration.configuration_id)?;
    let model_limit = ASSIGNMENT_LIMIT
        .checked_sub(configuration.encoded_len())
        .context("Controller assignment exceeds the transfer limit")?;
    ensure!(
        configuration.control_groups.len() == 1,
        "This firmware drives one assigned control group"
    );
    let assigned_control_group = configuration
        .control_groups
        .into_iter()
        .next()
        .context("Missing assigned control group")?;
    let name = assigned_control_group.name.clone();
    let model = runtime.block_on(fetch_controller_model(
        channel,
        &credential,
        &assigned_control_group.expected_model_digest()?,
        model_limit,
    ))?;
    let mut input = install_assets(
        &assigned_control_group.config_json,
        model,
        &Path::new(ASSET_DIRECTORY).join("assignment"),
    )?;
    // ROBOT-SAFETY: This UART path opens the SO-101 directly without the Unix
    // driver registry's check for a supported coordinate mapping.
    ensure!(
        input.command_space.is_none(),
        "This firmware only supports the SO-101 joint layout"
    );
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
    if let Some(status_led) = &status_led {
        status_led.set(StatusLedState::Online);
    }
    run_control_group_session(socket, instance, name, configuration, plant)
}
