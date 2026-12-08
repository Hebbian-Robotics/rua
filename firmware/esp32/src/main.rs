mod uart;

use std::{sync::Mutex, time::Duration};

use anyhow::{Context, Result, anyhow};
use esp_idf_hal::{
    gpio::AnyIOPin,
    peripherals::Peripherals,
    uart::{UartDriver, config},
};
use hebbian_so101::driver::{FeetechBus, ServoBus};

use crate::uart::FeetechUart;

const MOTOR_IDS: [u8; 6] = [1, 2, 3, 4, 5, 6];
const SERVO_BAUD_RATE: u32 = 1_000_000;
const READ_TIMEOUT: Duration = Duration::from_millis(50);

fn main() -> Result<()> {
    esp_idf_hal::sys::link_patches();

    let peripherals = Peripherals::take()?;
    let uart_config = config::Config::new()
        .baudrate(SERVO_BAUD_RATE.into())
        .mode(config::Mode::RS485HalfDuplex);
    let driver = UartDriver::new(
        peripherals.uart1,
        peripherals.pins.gpio5,
        peripherals.pins.gpio6,
        None::<AnyIOPin>,
        Some(peripherals.pins.gpio7),
        &uart_config,
    )
    .context("Opening UART1 for SO-101")?;
    let transport = Mutex::new(Some(FeetechUart::new(driver, READ_TIMEOUT)));
    let mut bus = FeetechBus::open_with_transport("UART1", &MOTOR_IDS, move || {
        transport
            .lock()
            .map_err(|_| anyhow!("UART1 transport lock was poisoned"))?
            .take()
            .map(|transport| Box::new(transport) as _)
            .context("UART1 is already in use")
    })?;

    for (id, state) in MOTOR_IDS.into_iter().zip(bus.read_state_block(&MOTOR_IDS)?) {
        println!("Motor {id}: {state:?}");
    }

    Ok(())
}
