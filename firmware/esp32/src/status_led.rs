use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use anyhow::Result;
use esp_idf_hal::gpio::{Gpio21, Level, PinDriver};

pub enum StatusLedState {
    WaitingForSetup,
    Connecting,
    Online,
}

pub struct StatusLed(Sender<StatusLedState>);

impl StatusLed {
    pub fn start(pin: Gpio21<'static>) -> Result<Option<Self>> {
        if !cfg!(feature = "xiao-esp32s3") {
            return Ok(None);
        }

        let mut led = PinDriver::output(pin)?;
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("rua status LED".into())
            .spawn(move || {
                let mut state = StatusLedState::WaitingForSetup;
                let mut level = Level::Low;
                loop {
                    if let Err(error) = led.set_level(level) {
                        eprintln!("Status LED unavailable: {error}");
                        break;
                    }
                    let next_state = match state {
                        StatusLedState::WaitingForSetup => {
                            receiver.recv_timeout(Duration::from_millis(500))
                        }
                        StatusLedState::Connecting => {
                            receiver.recv_timeout(Duration::from_millis(125))
                        }
                        StatusLedState::Online => {
                            receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
                        }
                    };
                    match next_state {
                        Ok(next_state) => {
                            state = next_state;
                            level = Level::Low;
                        }
                        Err(RecvTimeoutError::Timeout) => level = !level,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = led.set_high();
            })?;
        Ok(Some(Self(sender)))
    }

    pub fn set(&self, state: StatusLedState) {
        let _ = self.0.send(state);
    }
}
