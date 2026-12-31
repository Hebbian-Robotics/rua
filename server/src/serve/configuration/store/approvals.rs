use anyhow::Result;

use super::{ConfigurationDenial, Store};
use crate::database::Connection;
pub(super) use crate::inventory::Change;
use crate::inventory::InventoryPolicy;

pub(super) struct Approval<'a> {
    policy: &'a dyn InventoryPolicy,
    proof: &'a str,
}

impl Store {
    pub(super) fn edit<T>(
        &self,
        operator_proof: Option<&str>,
        operation: impl FnOnce(&Connection<'_>, Option<Approval<'_>>) -> Result<T>,
    ) -> Result<T> {
        let approval = match self.database.inventory_policy() {
            Some(policy) => Some(Approval {
                policy,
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
    pub(super) fn apply<T: serde::de::DeserializeOwned>(
        self,
        connection: &Connection<'_>,
        target: &str,
        expected: u64,
        change: Change<'_>,
    ) -> Result<T> {
        let approved = connection.with_postgres(async |transaction| {
            self.policy
                .approve(transaction, target, expected, self.proof, change)
                .await
        })?;
        Ok(serde_json::from_value(approved)?)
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
