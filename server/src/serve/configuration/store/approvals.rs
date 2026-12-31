use anyhow::Result;
use hebbian_contracts::{CameraRecord, ControllerProvisioning, GroupConfiguration};

use super::{ConfigurationDenial, Store};
use crate::database::{Connection, params};

pub(super) struct Approval<'a> {
    namespace: &'a str,
    proof: &'a str,
}

#[derive(Clone, Copy)]
pub(super) enum Change<'a> {
    CommitGroup(&'a GroupConfiguration),
    VerifyGroup,
    CommitCamera(&'a CameraRecord),
    CommitController(&'a ControllerProvisioning),
    ConfirmController(&'a ControllerProvisioning),
    RetireController,
}

impl Store {
    pub(super) fn edit<T>(
        &self,
        operator_proof: Option<&str>,
        operation: impl FnOnce(&Connection<'_>, Option<Approval<'_>>) -> Result<T>,
    ) -> Result<T> {
        let approval = match self.database.namespace() {
            Some(namespace) => Some(Approval {
                namespace,
                proof: operator_proof.ok_or(ConfigurationDenial::Forbidden)?,
            }),
            None => None,
        };
        self.database
            .write(|connection| operation(connection, approval))
            .map_err(database_error)
    }
}

impl Approval<'_> {
    // INVARIANT: Only the authority can apply an approved change. It rechecks
    // the revision under lock and consumes the proof even on identical edits.
    // Named arguments prevent a match on an old operator-name signature.
    pub(super) fn apply<T: serde::de::DeserializeOwned>(
        self,
        connection: &Connection<'_>,
        target: &str,
        expected: u64,
        change: Change<'_>,
    ) -> Result<T> {
        let (statement, document) = match change {
            Change::CommitGroup(configuration) => (
                "SELECT rua_configuration.commit_group($1, $2, $3, $4::text::jsonb, p_proof => $5)::text",
                Some(serde_json::to_string(configuration)?),
            ),
            Change::VerifyGroup => (
                "SELECT rua_configuration.verify_group($1, $2, $3, p_proof => $4)::text",
                None,
            ),
            Change::CommitCamera(camera) => (
                "SELECT rua_configuration.commit_camera($1, $2, $3, $4::text::jsonb, p_proof => $5)::text",
                Some(serde_json::to_string(camera)?),
            ),
            Change::CommitController(provisioning) => (
                "SELECT rua_configuration.commit_controller($1, $2, $3, $4::text::jsonb, p_proof => $5)::text",
                Some(serde_json::to_string(provisioning)?),
            ),
            Change::ConfirmController(provisioning) => (
                "SELECT rua_configuration.confirm_controller($1, $2, $3, $4::text::jsonb, p_proof => $5)::text",
                Some(serde_json::to_string(provisioning)?),
            ),
            Change::RetireController => (
                "SELECT rua_configuration.retire_controller($1, $2, $3, p_proof => $4)::text",
                None,
            ),
        };
        let revision = i64::try_from(expected)?;
        let serialized: String = match document {
            Some(document) => connection.query_row(
                statement,
                params![self.namespace, target, revision, document, self.proof],
                |row| row.get(0),
            )?,
            None => connection.query_row(
                statement,
                params![self.namespace, target, revision, self.proof],
                |row| row.get(0),
            )?,
        };
        Ok(serde_json::from_str(&serialized)?)
    }
}

fn database_error(error: anyhow::Error) -> anyhow::Error {
    let code = error
        .downcast_ref::<sqlx_core::Error>()
        .and_then(sqlx_core::Error::as_database_error)
        .and_then(sqlx_core::error::DatabaseError::code);
    let denial = match code.as_deref() {
        Some("42501") => ConfigurationDenial::Forbidden,
        Some("22023") => ConfigurationDenial::InvalidBinding,
        Some("23505") => ConfigurationDenial::Occupied,
        Some("40001") => ConfigurationDenial::Stale,
        _ => return error,
    };
    error.context(denial)
}
