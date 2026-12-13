use std::future::pending;
use std::io::{self, IsTerminal as _};

use crossterm::event::{EventStream, KeyCode, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use futures_util::StreamExt as _;

use super::{Callback, PendingSignIn, parse_pasted_callback};

struct HiddenInput;

impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

pub(super) async fn wait_for_paste(sign_in: &PendingSignIn) -> Callback {
    // WHY: A blocking stdin read would outlive a successful browser callback.
    // Only offer the prompt when input can be hidden and canceled on drop.
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() || enable_raw_mode().is_err() {
        return pending().await;
    }
    let hidden_input = HiddenInput;
    let mut events = EventStream::new();
    eprintln!(
        "On a remote machine or can't reach localhost? Paste the full redirect URL here and press Enter. Input is hidden. Don't share this URL.\r"
    );
    let mut input = String::new();
    while let Some(Ok(event)) = events.next().await {
        let Some(key) = event.as_key_press_event() else {
            continue;
        };
        match (key.code, key.modifiers.contains(KeyModifiers::CONTROL)) {
            (KeyCode::Char('c' | 'd'), true) => return Callback::Denied,
            (KeyCode::Enter, _) | (KeyCode::Char('j'), true) => {
                if let Some(callback) =
                    parse_pasted_callback(&input, &sign_in.state, sign_in.issuer.as_deref())
                {
                    return callback;
                }
                input.clear();
                eprintln!(
                    "That URL doesn't match this sign-in. Paste the full redirect URL again.\r"
                );
            }
            (KeyCode::Backspace, _) => {
                input.pop();
            }
            (KeyCode::Char(character), false) => input.push(character),
            _ => {}
        }
    }
    drop(hidden_input);
    eprintln!("Terminal input closed. Waiting for the browser callback.");
    pending().await
}
