use std::sync::Arc;

use anyhow::Result;
use hebbian_contracts::{CameraRecord, ControllerProvisioning, GroupConfiguration};
use sqlx_postgres::{PgConnection, PgPool};

use crate::workspace_catalog::Actor;

pub struct PostgresInventory {
    pub pool: PgPool,
    pub policy: Arc<dyn InventoryPolicy>,
}

#[derive(Clone, Copy)]
pub enum Change<'a> {
    CommitGroup(&'a GroupConfiguration),
    VerifyGroup,
    CommitCamera(&'a CameraRecord),
    CommitController(&'a ControllerProvisioning),
    ConfirmController(&'a ControllerProvisioning),
    RetireController,
}

// INVARIANT: Policy operations use the server's open transaction. Authorization,
// assignment locks and proof consumption must cover the corresponding write.
#[async_trait::async_trait]
pub trait InventoryPolicy: Send + Sync {
    async fn begin(&self, connection: &mut PgConnection) -> Result<()>;

    // INVARIANT: Only a controller redeeming a pairing code has no actor.
    async fn authorize_enrollment(
        &self,
        connection: &mut PgConnection,
        actor: Option<&Actor>,
    ) -> Result<()>;

    async fn lock_robot(&self, connection: &mut PgConnection, controller: &str) -> Result<()>;

    // INVARIANT: Consume the signed proof even for an unchanged revision.
    async fn approve(
        &self,
        connection: &mut PgConnection,
        target: &str,
        expected: u64,
        proof: &str,
        change: Change<'_>,
    ) -> Result<serde_json::Value>;
}
