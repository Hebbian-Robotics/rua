use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hebbian_rua::{Error, Result};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const CALLBACK_ADDRESS: &str = "127.0.0.1:8764";
const CALLBACK_URL: &str = "http://127.0.0.1:8764/oauth/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);

#[derive(Serialize, Deserialize)]
pub(super) struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
}

#[derive(Serialize)]
#[serde(tag = "grant_type", rename_all = "snake_case")]
pub(super) enum Grant<'a> {
    AuthorizationCode {
        client_id: Uuid,
        code: &'a str,
        code_verifier: &'a str,
        redirect_uri: &'a str,
    },
    RefreshToken {
        client_id: Uuid,
        refresh_token: &'a str,
    },
}

pub(super) async fn exchange_tokens(issuer: &Url, grant: Grant<'_>) -> Result<TokenResponse> {
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let endpoint = issuer
        .join("/auth/v1/oauth/token")
        .map_err(|_| Error::Connection("invalid RUA authorization server URL".into()))?;
    let response = client.post(endpoint).form(&grant).send().await?;
    if !response.status().is_success() {
        return Err(Error::Http {
            status: response.status().as_u16(),
            body: "RUA authorization was declined or expired. Run rua auth login again.".into(),
        });
    }
    Ok(response.json().await?)
}

pub(super) async fn sign_in(issuer: &Url, client_id: Uuid) -> Result<TokenResponse> {
    let callback = TcpListener::bind(CALLBACK_ADDRESS).map_err(|error| {
        Error::Connection(format!(
            "could not listen for RUA sign-in on {CALLBACK_ADDRESS}: {error}"
        ))
    })?;
    callback
        .set_nonblocking(true)
        .map_err(|error| callback_error(&error))?;
    let state = Uuid::new_v4().simple().to_string();
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut authorization_url = issuer
        .join("/auth/v1/oauth/authorize")
        .map_err(|_| Error::Connection("invalid RUA authorization server URL".into()))?;
    authorization_url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &client_id.to_string()),
        ("redirect_uri", CALLBACK_URL),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ]);

    eprintln!("Open this URL in your browser to sign in:\n{authorization_url}");
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(authorization_url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();

    let code = tokio::task::spawn_blocking(move || wait_for_callback(&callback, &state))
        .await
        .map_err(|_| Error::Connection("RUA sign-in callback stopped".into()))??;
    exchange_tokens(
        issuer,
        Grant::AuthorizationCode {
            client_id,
            code: &code,
            code_verifier: &verifier,
            redirect_uri: CALLBACK_URL,
        },
    )
    .await
}

fn callback_error(error: &std::io::Error) -> Error {
    Error::Connection(format!("RUA sign-in callback failed: {error}"))
}

enum Callback {
    Code(String),
    Denied,
}

fn read_callback(stream: &mut TcpStream, expected_state: &str) -> Option<Callback> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut request_line = String::new();
    BufReader::new(stream.take(8192))
        .read_line(&mut request_line)
        .ok()?;
    let mut fields = request_line.split_ascii_whitespace();
    if fields.next()? != "GET" {
        return None;
    }
    parse_callback_target(fields.next()?, expected_state)
}

fn parse_callback_target(target: &str, expected_state: &str) -> Option<Callback> {
    let (path, query) = target.split_once('?')?;
    if path != "/oauth/callback" {
        return None;
    }

    let mut state = None;
    let mut outcome = None;
    for (key, value) in reqwest::Url::parse(&format!("{CALLBACK_URL}?{query}"))
        .ok()?
        .query_pairs()
    {
        match key.as_ref() {
            "state" if state.is_none() => state = Some(value.into_owned()),
            "code" if outcome.is_none() && !value.is_empty() => {
                outcome = Some(Callback::Code(value.into_owned()));
            }
            "error" if outcome.is_none() => outcome = Some(Callback::Denied),
            "state" | "code" | "error" => return None,
            _ => {}
        }
    }
    (state.as_deref() == Some(expected_state))
        .then_some(outcome)
        .flatten()
}

fn wait_for_callback(listener: &TcpListener, state: &str) -> Result<String> {
    let started = Instant::now();
    while started.elapsed() < CALLBACK_TIMEOUT {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(callback_error(&error)),
        };
        let outcome = read_callback(&mut stream, state);
        let (status, message) = match outcome {
            Some(Callback::Code(_)) => ("200 OK", "Return to your terminal to finish RUA sign-in."),
            Some(Callback::Denied) => ("200 OK", "RUA sign-in was canceled."),
            None => (
                "400 Bad Request",
                "This request does not match the current RUA sign-in.",
            ),
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
            message.len()
        );
        match outcome {
            Some(Callback::Code(code)) => return Ok(code),
            Some(Callback::Denied) => {
                return Err(Error::Connection("RUA sign-in was canceled".into()));
            }
            None => {}
        }
    }
    Err(Error::Timeout("browser sign-in"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callbacks_match_only_the_active_sign_in() {
        assert!(parse_callback_target("/oauth/callback?code=ok&state=wrong", "pending").is_none());
        assert!(
            parse_callback_target(
                "/oauth/callback?code=ok&state=pending&state=wrong",
                "pending"
            )
            .is_none()
        );
        assert!(matches!(
            parse_callback_target("/oauth/callback?code=ok&state=pending", "pending"),
            Some(Callback::Code(code)) if code == "ok"
        ));
        assert!(matches!(
            parse_callback_target(
                "/oauth/callback?error=access_denied&state=pending",
                "pending"
            ),
            Some(Callback::Denied)
        ));
    }
}
