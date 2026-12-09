use std::{
    error::Error,
    io::{self, Read, Write},
    sync::Arc,
    time::Duration,
};

use esp_idf_hal::{delay::TickType, uart::UartDriver};
use hebbian_rua_core::so101::SerialTransport;

#[derive(Clone)]
pub(crate) struct FeetechUart {
    driver: Arc<UartDriver<'static>>,
    timeout: Duration,
}

impl FeetechUart {
    pub(crate) fn new(driver: Arc<UartDriver<'static>>, timeout: Duration) -> Self {
        Self { driver, timeout }
    }
}

impl Read for FeetechUart {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let received = self
            .driver
            .read(buffer, TickType::from(self.timeout).ticks())
            .map_err(io::Error::other)?;
        if received == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(received)
    }
}

impl Write for FeetechUart {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.driver.write(buffer).map_err(io::Error::other)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.driver
            .wait_tx_done(TickType::from(self.timeout).ticks())
            .map_err(io::Error::other)
    }
}

impl SerialTransport for FeetechUart {
    fn bytes_to_read(&self) -> Result<u32, Box<dyn Error>> {
        Ok(u32::try_from(self.driver.remaining_read()?)?)
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<(), Box<dyn Error>> {
        self.timeout = timeout;
        Ok(())
    }

    fn baud_rate(&self) -> Result<u32, Box<dyn Error>> {
        Ok(self.driver.baudrate()?.0)
    }

    fn set_baud_rate(&mut self, baud_rate: u32) -> Result<(), Box<dyn Error>> {
        self.driver.change_baudrate(baud_rate)?;
        Ok(())
    }
}
