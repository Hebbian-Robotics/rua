use std::sync::Arc;

use crate::workspace_catalog::Principal;
use anyhow::Result;
use hebbian_contracts::{
    CameraId, CameraRecord, CameraRevision, ConfigurationRevision, ControllerProvisioning,
    ControllerProvisioningRevision, GroupConfiguration, Identifier,
};
use sqlx_postgres::{PgConnection, PgPool};

pub struct PostgresInventory {
    pub pool: PgPool,
    pub policy: Arc<dyn InventoryPolicy>,
}

#[derive(Clone, Copy)]
pub enum EnrollmentAccess<'a> {
    Reserve(Principal<'a>),
    Redeem,
}

#[derive(Clone, Copy)]
pub enum GroupChange<'a> {
    Commit(&'a GroupConfiguration),
    Verify,
}

#[derive(Clone, Copy)]
pub enum ControllerChange<'a> {
    Commit(&'a ControllerProvisioning),
    Confirm(&'a ControllerProvisioning),
    Retire,
}

// INVARIANT: Policy operations use the server's open transaction. Authorization,
// assignment locks and proof consumption must cover the corresponding write.
#[async_trait::async_trait]
pub trait InventoryPolicy: Send + Sync {
    async fn begin(&self, connection: &mut PgConnection) -> Result<()>;

    async fn authorize_enrollment(
        &self,
        connection: &mut PgConnection,
        access: EnrollmentAccess<'_>,
    ) -> Result<()>;

    async fn lock_robot(&self, connection: &mut PgConnection, controller: &str) -> Result<()>;

    async fn approve_group(
        &self,
        connection: &mut PgConnection,
        group: &str,
        expected: u64,
        proof: &str,
        change: GroupChange<'_>,
    ) -> Result<ConfigurationRevision>;

    async fn approve_camera(
        &self,
        connection: &mut PgConnection,
        id: &CameraId,
        expected: u64,
        proof: &str,
        camera: &CameraRecord,
    ) -> Result<CameraRevision>;

    // INVARIANT: Confirmation consumes the proof even for an unchanged revision.
    async fn approve_controller(
        &self,
        connection: &mut PgConnection,
        controller: &Identifier,
        expected: u64,
        proof: &str,
        change: ControllerChange<'_>,
    ) -> Result<ControllerProvisioningRevision>;
}
