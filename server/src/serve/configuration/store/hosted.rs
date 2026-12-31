// WHY: The Hosted inventory owns placement and authorizes operator changes
// inside its own transactions. Only the extension calls these functions.

use crate::database::postgres;
use anyhow::{Context, Result, ensure};
use hebbian_contracts::{
    CameraId, CameraRecord, CameraRevision, Composition, ConfigurationRevision, ControllerFleet,
    ControllerProvisioning, ControllerProvisioningRevision, GroupConfiguration, Identifier,
    RecordedRobotCorrection, RobotId, RobotRecord,
};
use sqlx_core::query_scalar::{QueryScalar, query_scalar};
use sqlx_postgres::{PgArguments, PgPool, Postgres};

use super::ConfigurationDenial;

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

type InventoryQuery<'a> = QueryScalar<'a, Postgres, Option<serde_json::Value>, PgArguments>;

pub(in crate::serve::configuration) struct HostedStore {
    namespace: String,
    pool: PgPool,
}

impl HostedStore {
    pub(super) fn configured() -> Result<Option<Self>> {
        let url = std::env::var_os("RUA_CONFIGURATION_DATABASE_URL");
        let namespace = std::env::var_os("RUA_CONFIGURATION_NAMESPACE");
        if url.is_none() && namespace.is_none() {
            return Ok(None);
        }
        ensure!(
            std::env::var_os("RUA_DATABASE_URL").is_none(),
            "RUA_DATABASE_URL cannot be combined with Hosted configuration settings"
        );
        let url = url.context("Configuration namespace requires RUA_CONFIGURATION_DATABASE_URL")?;
        let namespace = namespace
            .and_then(|value| value.into_string().ok())
            .filter(|value| !value.trim().is_empty())
            .context("Hosted configuration requires RUA_CONFIGURATION_NAMESPACE")?;
        let pool = postgres::pool(url.to_str().context("Invalid Hosted database URL")?, 2)?;
        Ok(Some(Self { namespace, pool }))
    }

    pub(in crate::serve::configuration) fn enrollment(
        &self,
    ) -> crate::enrollment::EnrollmentDatabase {
        crate::enrollment::EnrollmentDatabase {
            database: crate::database::Database::Postgres(self.pool.clone()),
            namespace: Some(self.namespace.clone()),
        }
    }

    fn inventory(&self, statement: &'static str) -> InventoryQuery<'_> {
        query_scalar(statement).bind(&self.namespace)
    }

    fn required<Value: serde::de::DeserializeOwned>(
        &self,
        query: InventoryQuery<'_>,
    ) -> Result<Value> {
        self.optional(query)?.context("No such record")
    }

    fn optional<Value: serde::de::DeserializeOwned>(
        &self,
        query: InventoryQuery<'_>,
    ) -> Result<Option<Value>> {
        postgres::wait(query.fetch_one(&self.pool))
            .map_err(database_error)?
            .map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) fn read(&self, group: &str) -> Result<ConfigurationRevision> {
        self.optional(
            self.inventory("SELECT rua_configuration.read_group($1, $2)")
                .bind(group),
        )?
        .with_context(|| format!("No configuration has been provisioned for {group}"))
    }

    // INVARIANT: Named proof arguments prevent a signature match on a legacy
    // function that interpreted the last parameter as an operator name.
    pub(super) fn commit(
        &self,
        group: &str,
        expected: u64,
        target: &GroupConfiguration,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.commit_group($1, $2, $3, $4, p_proof => $5)")
                .bind(group)
                .bind(i64::try_from(expected)?)
                .bind(serde_json::to_value(target)?)
                .bind(operator_proof.ok_or(ConfigurationDenial::Forbidden)?),
        )
    }

    pub(super) fn verify(
        &self,
        group: &str,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ConfigurationRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.verify_group($1, $2, $3, p_proof => $4)")
                .bind(group)
                .bind(i64::try_from(expected)?)
                .bind(operator_proof.ok_or(ConfigurationDenial::Forbidden)?),
        )
    }

    pub(super) fn list_cameras(&self) -> Result<Vec<CameraRevision>> {
        self.required(self.inventory("SELECT rua_configuration.list_cameras($1)"))
    }

    pub(super) fn read_camera(&self, id: &CameraId) -> Result<CameraRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.read_camera($1, $2)")
                .bind(id.as_str()),
        )
    }

    pub(super) fn read_camera_revision(
        &self,
        id: &CameraId,
        revision: u64,
    ) -> Result<CameraRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.read_camera_revision($1, $2, $3)")
                .bind(id.as_str())
                .bind(i64::try_from(revision)?),
        )
    }

    pub(super) fn commit_camera(
        &self,
        id: &CameraId,
        expected: u64,
        camera: &CameraRecord,
        operator_proof: Option<&str>,
    ) -> Result<CameraRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.commit_camera($1, $2, $3, $4, p_proof => $5)")
                .bind(id.as_str())
                .bind(i64::try_from(expected)?)
                .bind(serde_json::to_value(camera)?)
                .bind(operator_proof.ok_or(ConfigurationDenial::Forbidden)?),
        )
    }

    pub(super) fn list_controllers(&self) -> Result<ControllerFleet> {
        self.required(self.inventory("SELECT rua_configuration.list_controllers($1)"))
    }

    pub(super) fn read_controller(
        &self,
        controller: &Identifier,
    ) -> Result<Option<ControllerProvisioningRevision>> {
        self.optional(
            self.inventory("SELECT rua_configuration.read_controller($1, $2)")
                .bind(controller.as_str()),
        )
    }

    pub(super) fn commit_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        provisioning: &ControllerProvisioning,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.required(
            self.inventory(
                "SELECT rua_configuration.commit_controller($1, $2, $3, $4, p_proof => $5)",
            )
            .bind(controller.as_str())
            .bind(i64::try_from(expected)?)
            .bind(serde_json::to_value(provisioning)?)
            .bind(operator_proof.ok_or(ConfigurationDenial::Forbidden)?),
        )
    }

    pub(super) fn retire_controller(
        &self,
        controller: &Identifier,
        expected: u64,
        operator_proof: Option<&str>,
    ) -> Result<ControllerProvisioningRevision> {
        self.required(
            self.inventory("SELECT rua_configuration.retire_controller($1, $2, $3, p_proof => $4)")
                .bind(controller.as_str())
                .bind(i64::try_from(expected)?)
                .bind(operator_proof.ok_or(ConfigurationDenial::Forbidden)?),
        )
    }

    pub(super) fn record_robot(
        &self,
        controller: &str,
        composition: &Composition,
        sha256: String,
    ) -> Result<RobotRecord> {
        self.required(
            self.inventory("SELECT rua_configuration.record_robot($1, $2, $3, $4)")
                .bind(controller)
                .bind(serde_json::to_value(composition)?)
                .bind(sha256),
        )
    }

    pub(super) fn current_robot(&self, controller: &str) -> Result<Option<RobotRecord>> {
        self.optional(
            self.inventory("SELECT rua_configuration.current_robot($1, $2)")
                .bind(controller),
        )
    }

    pub(super) fn read_robot(&self, id: &RobotId) -> Result<Option<RobotRecord>> {
        self.optional(
            self.inventory("SELECT rua_configuration.read_robot($1, $2)")
                .bind(id.as_str()),
        )
    }

    pub(super) fn list_robots(&self) -> Result<Vec<RobotRecord>> {
        self.required(self.inventory("SELECT rua_configuration.list_robot_records($1)"))
    }

    pub(super) fn record_correction(
        &self,
        recorded: &RecordedRobotCorrection,
    ) -> Result<RecordedRobotCorrection> {
        self.required(
            self.inventory("SELECT rua_configuration.record_robot_correction($1, $2)")
                .bind(serde_json::to_value(recorded)?),
        )
    }

    pub(super) fn list_corrections(&self) -> Result<Vec<RecordedRobotCorrection>> {
        self.required(self.inventory("SELECT rua_configuration.list_robot_corrections($1)"))
    }
}
