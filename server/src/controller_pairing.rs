use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const CODE_TTL: Duration = Duration::from_mins(15);
const MAXIMUM_CODE_FILE_BYTES: u64 = 1024;

#[derive(Clone)]
pub struct PairingIssuer {
    path: PathBuf,
    issuer_credential: Uuid,
}

impl PairingIssuer {
    #[must_use]
    pub fn new(path: PathBuf, issuer_credential: Uuid) -> Self {
        Self {
            path,
            issuer_credential,
        }
    }

    pub(crate) async fn issue(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<axum::response::Response, crate::lease_routes::Refusal> {
        use crate::lease_routes::refusal;
        use axum::Json;
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse as _;

        let credential = headers
            .get(header::AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.strip_prefix("Bearer "))
            .and_then(|credential| Uuid::parse_str(credential).ok());
        if !credential.is_some_and(|credential| {
            bool::from(
                credential
                    .as_bytes()
                    .ct_eq(self.issuer_credential.as_bytes()),
            )
        }) {
            return Err(refusal(
                StatusCode::UNAUTHORIZED,
                "Invalid pairing issuer credential",
            ));
        }
        let path = self.path.clone();
        let code = tokio::task::spawn_blocking(move || issue_code(&path))
            .await
            .map_err(|error| {
                tracing::warn!(%error, "Controller pairing issuer stopped");
                refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Cannot issue a pairing code",
                )
            })?
            .map_err(|error| {
                tracing::warn!(%error, "Cannot write controller pairing code");
                refusal(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Cannot issue a pairing code",
                )
            })?;
        Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(hebbian_contracts::ControllerPairingCode {
                code: code.to_string(),
            }),
        )
            .into_response())
    }
}

#[derive(Serialize, Deserialize)]
struct PendingCode {
    code: Uuid,
    expires_at: u64,
}

fn open_code_file(path: &Path, create: bool) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Cannot open pairing code file {}", path.display()))?;
    ensure!(
        file.metadata()?.permissions().mode().trailing_zeros() >= 6,
        "Pairing code file must be private"
    );
    file.lock()?;
    Ok(file)
}

pub fn issue_code(path: &Path) -> anyhow::Result<Uuid> {
    let code = Uuid::new_v4();
    let expires_at = (SystemTime::now().duration_since(UNIX_EPOCH)? + CODE_TTL).as_secs();
    let mut file = open_code_file(path, true)?;
    let payload = serde_json::to_vec(&PendingCode { code, expires_at })?;
    file.set_len(0)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    Ok(code)
}

pub(crate) fn redeem_code(path: &Path, code: Uuid) -> anyhow::Result<bool> {
    let mut file = match open_code_file(path, false) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let mut payload = Vec::new();
    (&mut file)
        .take(MAXIMUM_CODE_FILE_BYTES)
        .read_to_end(&mut payload)?;
    if payload.is_empty() {
        return Ok(false);
    }
    let pending: PendingCode = serde_json::from_slice(&payload)?;
    if pending.code != code
        || pending.expires_at <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()
    {
        return Ok(false);
    }
    // INVARIANT: Consume the code under the file lock before returning a credential.
    file.rewind()?;
    file.set_len(0)?;
    file.sync_all()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_consumed_once_across_file_opens() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("pairing.json");
        let code = issue_code(&path)?;
        assert!(!redeem_code(&path, Uuid::new_v4())?);
        assert!(redeem_code(&path, code)?);
        assert!(!redeem_code(&path, code)?);
        assert!(redeem_code(&path, issue_code(&path)?)?);
        Ok(())
    }
}
