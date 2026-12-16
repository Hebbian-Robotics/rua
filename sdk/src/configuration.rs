//! Typed, operator-only controller configuration. A separate HTTP client keeps management
//! credentials out of participant requests and the event stream.

use std::time::Duration;

use hebbian_contracts::{
    ConfigurationPlan, ConfigurationRevision, ConfigurationStatus, DesiredConfiguration,
    GroupConfiguration, MaintenanceReservation,
};
use reqwest::{Client, Method, RequestBuilder, Response, Url, header};
use serde::de::DeserializeOwned;

use crate::{Error, Result, transport};

/// The operator must confirm the physical changes separately from generating a plan.
#[derive(Default, Clone, Copy)]
pub struct Confirmations {
    pub layout: bool,
    pub cameras: bool,
}

/// An operator session for exactly one group. Mutations are never retried automatically.
#[derive(Clone)]
pub struct ConfigurationClient {
    http: Client,
    endpoint: Url,
    operator_proof: Option<header::HeaderValue>,
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::Http {
        status: 400,
        body: detail.into(),
    }
}

async fn checked(request: RequestBuilder) -> Result<Response> {
    let response = crate::telemetry::send(request).await?;
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let body = response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|value| value.get("detail")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            String::from("Configuration request failed. Read status before retrying.")
        });
    Err(Error::Http { status, body })
}

async fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    Ok(checked(request).await?.json().await?)
}

impl ConfigurationClient {
    /// Connect to an HTTPS or loopback HTTP origin with a separate operator credential.
    ///
    /// # Errors
    /// Rejects invalid origins, controller identifiers or credentials.
    pub fn new(origin: &str, group: &str, bearer: &str) -> Result<Self> {
        Self::with_prefix(origin, &["v1"], group, bearer)
    }

    /// Use a gateway that exposes the same management operations under a path prefix.
    ///
    /// # Errors
    /// Rejects invalid origins, path segments and credentials.
    pub fn with_prefix(origin: &str, prefix: &[&str], group: &str, bearer: &str) -> Result<Self> {
        let origin = crate::hosted::parse_origin(origin)?;
        if prefix.iter().copied().chain([group]).any(|segment| {
            segment.is_empty()
                || !segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }) {
            return Err(invalid("Invalid management API path or controller name"));
        }
        let base = transport::endpoint(origin.as_str(), prefix)?;
        let endpoint =
            transport::endpoint(base.as_str(), &["controllers", group, "configuration"])?;
        if bearer.trim().is_empty() || bearer.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(invalid("Invalid management credential"));
        }
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {bearer}"))
            .map_err(|_| invalid("Invalid management credential"))?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            endpoint,
            operator_proof: None,
        })
    }

    /// Use a short-lived proof when writing directly to a PostgreSQL-backed origin.
    /// Obtain a new proof for each apply or verify. An authenticated gateway can
    /// supply this on behalf of the caller instead.
    ///
    /// # Errors
    /// Rejects empty proofs and characters that cannot be sent in a header.
    pub fn with_operator_proof(mut self, proof: &str) -> Result<Self> {
        if proof.is_empty() || !proof.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(invalid("Invalid operator proof"));
        }
        let mut value =
            header::HeaderValue::from_str(proof).map_err(|_| invalid("Invalid operator proof"))?;
        value.set_sensitive(true);
        self.operator_proof = Some(value);
        Ok(self)
    }

    fn authorize_write(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.operator_proof {
            Some(proof) => request.header("X-Rua-Operator-Proof", proof),
            None => request,
        }
    }

    fn mutation(
        &self,
        method: Method,
        suffix: &[&str],
        revision: u64,
        reservation: Option<&MaintenanceReservation>,
    ) -> Result<RequestBuilder> {
        let url = transport::endpoint(self.endpoint.as_str(), suffix)?;
        let request = self
            .http
            .request(method, url)
            .header(header::IF_MATCH, format!("\"{revision}\""));
        Self::with_reservation(request, reservation)
    }

    fn with_reservation(
        mut request: RequestBuilder,
        reservation: Option<&MaintenanceReservation>,
    ) -> Result<RequestBuilder> {
        if let Some(reservation) = reservation {
            let mut id = header::HeaderValue::from_str(&reservation.id)
                .map_err(|_| invalid("Invalid reservation"))?;
            id.set_sensitive(true);
            request = request.header("X-Rua-Maintenance", id);
        }
        Ok(request)
    }

    /// Inspect the desired configuration. Read status to include the last verified baseline.
    ///
    /// # Errors
    /// Returns the server refusal or network error.
    pub async fn read(&self) -> Result<DesiredConfiguration> {
        json(self.http.get(self.endpoint.clone())).await
    }

    /// Inspect current runtime evidence without starting a control session.
    ///
    /// # Errors
    /// Returns the server refusal or network error.
    pub async fn status(&self) -> Result<ConfigurationStatus> {
        self.check_status(None).await
    }

    /// Require the same reservation before acting on a maintenance observation.
    ///
    /// # Errors
    /// Returns a conflict after expiry or release, or a server or network error.
    pub async fn status_in_maintenance(
        &self,
        reservation: &MaintenanceReservation,
    ) -> Result<ConfigurationStatus> {
        self.check_status(Some(reservation)).await
    }

    async fn check_status(
        &self,
        reservation: Option<&MaintenanceReservation>,
    ) -> Result<ConfigurationStatus> {
        let url = transport::endpoint(self.endpoint.as_str(), &["status"])?;
        json(Self::with_reservation(self.http.get(url), reservation)?).await
    }

    /// Compute an edit from a fresh revision. Planning never reserves a group.
    ///
    /// # Errors
    /// Returns the inspection error or a rejected binding.
    pub async fn plan(&self, target: GroupConfiguration) -> Result<ConfigurationPlan> {
        let status = self.status().await?;
        ConfigurationPlan::new(&status.desired, &status.provisioned_arms, target).map_err(invalid)
    }

    /// Reserve one idle group before changing the host. Reservations expire on their own.
    ///
    /// # Errors
    /// Refuses stale or busy groups and returns connection failures.
    pub async fn reserve(&self, expected: u64) -> Result<MaintenanceReservation> {
        json(self.mutation(Method::POST, &["maintenance"], expected, None)?).await
    }

    fn with_motor_attachment(
        request: RequestBuilder,
        attachment: uuid::Uuid,
    ) -> Result<RequestBuilder> {
        let mut receipt = header::HeaderValue::from_str(&attachment.to_string())
            .map_err(|_| invalid("Invalid motor attachment"))?;
        receipt.set_sensitive(true);
        Ok(request.header("X-Rua-Motor-Attachment", receipt))
    }

    /// Verify the live attachment receipt read from the motor runtime's locked file.
    ///
    /// # Errors
    /// Returns a conflict for a stale receipt or reservation, or a server or network error.
    pub async fn status_for_motor_attachment(
        &self,
        reservation: &MaintenanceReservation,
        attachment: uuid::Uuid,
    ) -> Result<ConfigurationStatus> {
        let url = transport::endpoint(self.endpoint.as_str(), &["status"])?;
        let request = Self::with_reservation(self.http.get(url), Some(reservation))?;
        json(Self::with_motor_attachment(request, attachment)?).await
    }

    /// Fence new work while replacing the network controller of a settled, supervised group.
    /// The motor runtime must stay running. This reservation cannot authorize configuration changes.
    /// Read the attachment from the host's locked motor.lock file, independently of status.
    ///
    /// # Errors
    /// Refuses stale, offline, busy or unsettled groups and returns connection failures.
    pub async fn reserve_controller_update(
        &self,
        expected: u64,
        attachment: uuid::Uuid,
    ) -> Result<MaintenanceReservation> {
        let request = self.mutation(
            Method::POST,
            &["maintenance", "controller-update"],
            expected,
            None,
        )?;
        json(Self::with_motor_attachment(request, attachment)?).await
    }

    /// Release using the revision active after the change.
    ///
    /// # Errors
    /// Refuses an expired or unrelated reservation and returns connection failures.
    pub async fn release(&self, revision: u64, reservation: &MaintenanceReservation) -> Result<()> {
        checked(self.mutation(
            Method::DELETE,
            &["maintenance"],
            revision,
            Some(reservation),
        )?)
        .await?;
        Ok(())
    }

    /// Recheck the reviewed plan and reconcile only the expected revision or an exact retry.
    /// Success indicates committed intent. It does not establish operational readiness.
    ///
    /// # Errors
    /// Returns validation, authorization, stale, busy or connection errors.
    pub async fn apply(
        &self,
        plan: &ConfigurationPlan,
        confirmed: Confirmations,
        reservation: Option<&MaintenanceReservation>,
    ) -> Result<DesiredConfiguration> {
        let status = self.check_status(reservation).await?;
        plan.validate_against(&status)
            .map_err(|body| Error::Http { status: 412, body })?;
        if plan.confirm_layout && !confirmed.layout {
            return Err(invalid("Confirm the physical arm layout before applying"));
        }
        if plan.confirm_cameras && !confirmed.cameras {
            return Err(invalid(
                "Confirm the camera roles and connections before applying",
            ));
        }
        let mut request = self
            .mutation(Method::PUT, &[], status.desired.revision, reservation)?
            .json(&plan.target);
        if confirmed.layout {
            request = request.header("X-Rua-Confirm-Layout", "true");
        }
        if confirmed.cameras {
            request = request.header("X-Rua-Confirm-Cameras", "true");
        }
        let result: DesiredConfiguration = json(self.authorize_write(request)).await?;
        if result.revision != plan.target_revision().map_err(invalid)?
            || result.configuration != plan.target
        {
            return Err(Error::Connection(
                "Unexpected configuration reply. Inspect status before retrying.".into(),
            ));
        }
        Ok(result)
    }

    /// Advance the baseline only when the server independently verifies the live group.
    ///
    /// # Errors
    /// Returns the precise readiness blocker, stale revision or transport failure.
    pub async fn verify(
        &self,
        revision: u64,
        reservation: Option<&MaintenanceReservation>,
    ) -> Result<ConfigurationRevision> {
        let request = self.mutation(Method::POST, &["verify"], revision, reservation)?;
        json(self.authorize_write(request)).await
    }
}
