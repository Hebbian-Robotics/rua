use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use uuid::Uuid;

#[cfg(test)]
use crate::database::Database;
use crate::database::{Connection, params};
use crate::enrollment::{EnrollmentDatabase, EnrollmentPool};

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
    ) -> Result<axum::response::Response, crate::web_types::Refusal> {
        use crate::web_types::refusal;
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

#[derive(Clone)]
pub(crate) enum PairingSource {
    File(PathBuf),
    Enrollment {
        store: EnrollmentDatabase,
        endpoint: String,
        workspace: Option<Uuid>,
        controller: String,
    },
}

impl PairingSource {
    pub(crate) fn for_listener(
        file: Option<PathBuf>,
        pool: Option<&EnrollmentPool>,
        provisioning: &hebbian_contracts::ControllerProvisioning,
        controller: &str,
    ) -> Option<Self> {
        use hebbian_contracts::ProvisionedControlGroup;
        if let Some(path) = file {
            return Some(Self::File(path));
        }
        let pool = pool?;
        // INVARIANT: Removing a listener or disabling physical enrollment also
        // disables outstanding codes for that template on the next startup.
        let arm = provisioning
            .control_groups
            .values()
            .find_map(|group| match group {
                ProvisionedControlGroup::PairedSo101 { arm } => Some(arm.as_ref()),
                ProvisionedControlGroup::Registered { .. }
                | ProvisionedControlGroup::Profile { .. } => None,
            });
        let slot = pool.slots.iter().find(|slot| {
            slot.provisioning(controller, arm)
                .is_ok_and(|expected| &expected == provisioning)
        })?;
        Some(Self::Enrollment {
            store: pool.store.clone(),
            endpoint: slot.endpoint.clone(),
            workspace: slot.workspace_id,
            controller: controller.to_owned(),
        })
    }

    pub(crate) fn redeem(&self, code: Uuid) -> anyhow::Result<bool> {
        match self {
            Self::File(path) => redeem_code(path, code),
            Self::Enrollment {
                store,
                endpoint,
                workspace,
                controller,
            } => store.redeem_pairing(controller, code, endpoint, *workspace),
        }
    }
}

pub(crate) fn enrollment_cutoff() -> anyhow::Result<i64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(i64::try_from(now.saturating_sub(CODE_TTL.as_secs()))?)
}

// INVARIANT: Only a new reservation creates a code. A retry cannot recreate
// a code that was consumed or invalidated by the operator.
pub(crate) fn issue_enrollment_code(
    connection: &Connection,
    controller: &str,
) -> anyhow::Result<()> {
    connection.execute(
        "INSERT INTO rua_enrollment_codes (controller_id, code) VALUES ($1, $2)",
        params![controller, Uuid::new_v4().to_string()],
    )?;
    Ok(())
}

pub(crate) fn pending_enrollment_code(
    connection: &Connection,
    controller: &str,
    request: Uuid,
) -> anyhow::Result<Option<Uuid>> {
    connection.query_optional(
        "SELECT code FROM rua_enrollment_codes JOIN robot_enrollments USING (controller_id)
         WHERE controller_id = $1 AND request_id = $2 AND created_at > $3",
        params![controller, request.to_string(), enrollment_cutoff()?],
        |row| Uuid::parse_str(&row.get::<String>(0)?).context("Invalid enrollment code"),
    )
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
pub(crate) fn seed_enrollment(
    database: &Database,
    controller: &str,
    request: Uuid,
) -> anyhow::Result<()> {
    database.write(|connection| {
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
        connection.execute(
            "INSERT INTO robot_enrollments
             (controller_id, workspace_id, name, endpoint, request_id, issuer, subject, created_at)
             SELECT $1, id, 'bench', 'https://bench.example', $2, '', '', $3
             FROM workspaces WHERE name = 'Default'",
            params![controller, request.to_string(), now],
        )?;
        connection.execute(
            "INSERT INTO arm_assignments (arm_id, workspace_id)
             SELECT controller_id, workspace_id FROM robot_enrollments WHERE controller_id = $1",
            params![controller],
        )?;
        issue_enrollment_code(connection, controller)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_can_recover_only_its_own_unredeemed_code() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rua.sqlite3");
        let database = Database::sqlite(&path)?;
        let request = Uuid::new_v4();
        let controller = "bench";
        seed_enrollment(&database, controller, request)?;
        let pending =
            |id| database.read(|connection| pending_enrollment_code(connection, controller, id));
        let code = pending(request)?.context("Missing code")?;
        assert!(pending(request)?.is_some_and(|existing| existing == code));
        assert!(pending(Uuid::new_v4())?.is_none());
        let restarted = EnrollmentDatabase::from(Database::sqlite(&path)?);
        let endpoint = "https://bench.example";
        assert!(!restarted.redeem_pairing(controller, code, "https://new.example", None)?);
        assert!(!restarted.redeem_pairing(controller, code, endpoint, Some(Uuid::new_v4()))?);
        assert!(!restarted.redeem_pairing(controller, Uuid::new_v4(), endpoint, None)?);
        assert!(restarted.redeem_pairing(controller, code, endpoint, None)?);
        assert!(pending(request)?.is_none());
        assert!(!restarted.redeem_pairing(controller, code, endpoint, None)?);
        Ok(())
    }

    #[test]
    fn expired_enrollment_cannot_be_recovered_or_redeemed() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let database = Database::sqlite(&directory.path().join("rua.sqlite3"))?;
        let request = Uuid::new_v4();
        let controller = "bench";
        seed_enrollment(&database, controller, request)?;
        let pending =
            || database.read(|connection| pending_enrollment_code(connection, controller, request));
        let code = pending()?.context("Missing code")?;
        database.write(|connection| {
            connection.execute(
                "UPDATE robot_enrollments SET created_at = 0 WHERE controller_id = $1",
                params![controller],
            )
        })?;
        assert!(pending()?.is_none());
        assert!(!EnrollmentDatabase::from(database.clone()).redeem_pairing(
            controller,
            code,
            "https://bench.example",
            None
        )?);
        Ok(())
    }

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
