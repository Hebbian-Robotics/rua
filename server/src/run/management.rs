use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::ensure;
use axum::extract::{Query, Request, State, rejection::JsonRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hebbian_contracts::MAX_LIVE_FEEDBACK_AGE;
use hebbian_contracts::{
    ConfigurationPlan, ConfigurationRevision, ConfigurationStatus, ControllerStatus,
    DesiredConfiguration, GroupConfiguration, MaintenanceReservation,
};
use hebbian_rua_server::controller_supervisor::ControllerSupervisor;
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, OwnedSemaphorePermit};
use tokio::time::Instant;

use super::Management;
use super::groups::{Group, Installed};

pub(super) mod cameras;
pub(super) mod controllers;
pub(super) mod robots;

struct OperatorApi {
    group: Arc<Group>,
    id: String,
    // INVARIANT: Membership spans the control groups this server provisions plus the
    // registered arms the current revision adds, even while fewer run.
    provisioned: Vec<String>,
    membership: crate::web::Membership,
    store: Arc<dyn Management>,
    editing: Mutex<()>,
}

#[derive(serde::Deserialize, Default)]
struct MaintenanceOptions {
    duration_seconds: Option<std::num::NonZeroU32>,
}

impl MaintenanceOptions {
    fn duration(&self) -> Duration {
        Duration::from_secs(
            self.duration_seconds
                .map_or(120, |seconds| u64::from(seconds.get())),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MaintenanceScope {
    Configuration,
    ControllerUpdate,
}

struct Reservation {
    id: uuid::Uuid,
    deadline: Instant,
    scope: MaintenanceScope,
}

#[derive(Default)]
pub(super) struct Maintenance(std::sync::Mutex<Option<Reservation>>);

impl Maintenance {
    fn current(&self) -> std::sync::MutexGuard<'_, Option<Reservation>> {
        let mut reservation = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reservation
            .as_ref()
            .is_some_and(|held| held.deadline <= Instant::now())
        {
            *reservation = None;
        }
        reservation
    }

    pub(super) fn remaining(&self) -> Option<u64> {
        self.current().as_ref().map(|held| {
            held.deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .max(1)
        })
    }

    fn reserve(
        &self,
        scope: MaintenanceScope,
        duration: Duration,
    ) -> Result<MaintenanceReservation> {
        let mut current = self.current();
        if current.is_some() {
            return Err(Problem::blocked(
                "The controller is already reserved for maintenance",
            ));
        }
        let id = uuid::Uuid::new_v4();
        *current = Some(Reservation {
            id,
            deadline: Instant::now() + duration,
            scope,
        });
        Ok(MaintenanceReservation {
            id: id.to_string(),
            expires_in_seconds: duration.as_secs(),
        })
    }

    fn release(&self, id: uuid::Uuid) -> Result<()> {
        let mut current = self.current();
        if current.as_ref().is_some_and(|held| held.id == id) {
            *current = None;
            return Ok(());
        }
        Err(Problem::blocked(
            "Maintenance reservation expired or belongs to another operator",
        ))
    }

    fn check(&self, expected: Option<uuid::Uuid>) -> Result<Option<MaintenanceScope>> {
        let current = self.current();
        if current.as_ref().map(|held| held.id) == expected {
            Ok(current.as_ref().map(|held| held.scope))
        } else {
            Err(Problem::blocked(
                "Maintenance reservation expired or belongs to another operator",
            ))
        }
    }

    fn check_configuration(&self, expected: Option<uuid::Uuid>) -> Result<()> {
        if self.check(expected)? == Some(MaintenanceScope::ControllerUpdate) {
            return Err(Problem::blocked(
                "A controller update cannot change or verify the configuration",
            ));
        }
        Ok(())
    }
}

pub(super) fn management_token() -> anyhow::Result<Arc<str>> {
    let token = std::env::var("RUA_MANAGEMENT_TOKEN")?;
    ensure!(
        token.len() >= 32 && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "RUA_MANAGEMENT_TOKEN needs at least 32 visible ASCII characters"
    );
    Ok(Arc::from(token))
}

pub(super) fn routes(
    group: &Arc<Group>,
    id: &str,
    store: &Arc<dyn Management>,
    membership: &crate::web::Membership,
) -> anyhow::Result<Router> {
    let operations = Arc::new(OperatorApi {
        group: Arc::clone(group),
        id: id.to_owned(),
        provisioned: store.provisioned_control_groups(id),
        membership: Arc::clone(membership),
        store: Arc::clone(store),
        editing: Mutex::new(()),
    });
    Ok(Router::new()
        .route("/configuration", get(desired).put(replace))
        .route("/configuration/status", get(status))
        .route("/configuration/verify", post(verify))
        .route("/configuration/maintenance", post(reserve).delete(release))
        .route(
            "/configuration/maintenance/controller-update",
            post(reserve_controller_update),
        )
        .with_state(operations)
        .nest("/configuration/runtime", group.operator_runtime_routes())
        .route_layer(middleware::from_fn_with_state(
            management_token()?,
            authorize,
        )))
}

#[derive(Debug)]
struct Problem(StatusCode, String);

impl Problem {
    fn unavailable() -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            "Configuration unavailable. Check the group status before retrying.".to_owned(),
        )
    }

    fn stale() -> Self {
        Self(
            StatusCode::PRECONDITION_FAILED,
            "Configuration changed. Read it again and review a new plan.".to_owned(),
        )
    }

    fn blocked(detail: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, detail.into())
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let Self(status, detail) = self;
        let mut response = (
            status,
            Json(serde_json::json!({
                "type": "about:blank",
                "title": status.canonical_reason().unwrap_or("Configuration error"),
                "status": status.as_u16(),
                "detail": detail,
            })),
        )
            .into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

type Result<T> = std::result::Result<T, Problem>;

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if let Ok(value) = value.to_str()
        && values.next().is_none()
        && !value.is_empty()
    {
        return Ok(Some(value));
    }
    Err(Problem(
        StatusCode::BAD_REQUEST,
        format!("Invalid {name} header"),
    ))
}

fn motor_attachment(headers: &HeaderMap) -> Result<Option<uuid::Uuid>> {
    single(headers, "x-rua-motor-attachment")?
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| Problem(StatusCode::BAD_REQUEST, "Invalid motor attachment".into()))
}

fn maintenance_id(headers: &HeaderMap) -> Result<Option<uuid::Uuid>> {
    single(headers, "x-rua-maintenance")?
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| {
            Problem(
                StatusCode::BAD_REQUEST,
                "Invalid maintenance reservation".into(),
            )
        })
}

pub(super) async fn authorize(
    State(token): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Response {
    let supplied = single(request.headers(), "authorization")
        .ok()
        .flatten()
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, token)| token);
    if !supplied.is_some_and(|credential| bool::from(token.as_bytes().ct_eq(credential.as_bytes())))
    {
        return Problem(
            StatusCode::UNAUTHORIZED,
            "An operator credential is required".into(),
        )
        .into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

struct Conditions {
    expected: u64,
    operator_proof: Option<String>,
    cameras: bool,
    maintenance: Option<uuid::Uuid>,
}

impl Conditions {
    fn revision(headers: &HeaderMap) -> Result<u64> {
        let etag = single(headers, "if-match")?.ok_or_else(|| {
            Problem(
                StatusCode::PRECONDITION_REQUIRED,
                "Supply the current configuration ETag in If-Match".into(),
            )
        })?;
        etag.strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|revision| etag == format!("\"{revision}\""))
            .ok_or_else(|| {
                Problem(
                    StatusCode::BAD_REQUEST,
                    "If-Match must contain one quoted decimal revision".into(),
                )
            })
    }

    fn parse(headers: &HeaderMap) -> Result<Self> {
        let expected = Self::revision(headers)?;
        Ok(Self {
            expected,
            operator_proof: single(headers, "x-rua-operator-proof")?.map(str::to_owned),
            cameras: single(headers, "x-rua-confirm-cameras")? == Some("true"),
            maintenance: maintenance_id(headers)?,
        })
    }

    fn require_confirmations(
        &self,
        base: &GroupConfiguration,
        target: &GroupConfiguration,
    ) -> Result<()> {
        if base.requires_camera_confirmation(target) && !self.cameras {
            return Err(Problem::blocked(
                "Confirm the camera bindings before applying this configuration",
            ));
        }
        Ok(())
    }
}

fn desired_response(revision: ConfigurationRevision) -> Result<Response> {
    let etag = HeaderValue::from_str(&format!("\"{}\"", revision.revision))
        .map_err(|_| Problem::unavailable())?;
    Ok((
        [(header::ETAG, etag)],
        Json(DesiredConfiguration::from(revision)),
    )
        .into_response())
}

// WHY: Persistence and provisioning may use their own blocking runtimes. Once
// admitted, a handoff must finish even if the client drops its HTTP connection.
async fn blocking(
    operation: impl FnOnce() -> Result<Response> + Send + 'static,
) -> Result<Response> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| Problem::unavailable())?
}

async fn desired(State(api): State<Arc<OperatorApi>>) -> Result<Response> {
    blocking(move || {
        let current = api.group.current.blocking_read();
        let desired = api.read(current.as_ref())?;
        desired_response(desired)
    })
    .await
}

async fn status(State(api): State<Arc<OperatorApi>>, headers: HeaderMap) -> Result<Response> {
    let maintenance = maintenance_id(&headers)?;
    let attachment = motor_attachment(&headers)?;
    blocking(move || {
        let current = api.group.current.blocking_read();
        let desired = api.read(current.as_ref())?;
        let status = api
            .group
            .runtime
            .block_on(api.observe(current.as_ref(), desired));
        if maintenance.is_some() {
            api.group.maintenance.check(maintenance)?;
        }
        if let Some(expected) = attachment {
            api.check_motor_attachment(current.as_ref(), expected)?;
        }
        Ok(Json(status).into_response())
    })
    .await
}

async fn replace(
    State(api): State<Arc<OperatorApi>>,
    headers: HeaderMap,
    target: std::result::Result<Json<GroupConfiguration>, JsonRejection>,
) -> Result<Response> {
    let conditions = Conditions::parse(&headers)?;
    let Json(target) = target.map_err(|error| {
        Problem(
            error.status(),
            "Expected a valid controller group configuration".into(),
        )
    })?;
    blocking(move || {
        let revision = api.apply(&conditions, &target)?;
        desired_response(revision)
    })
    .await
}

async fn verify(State(api): State<Arc<OperatorApi>>, headers: HeaderMap) -> Result<Response> {
    let conditions = Conditions::parse(&headers)?;
    blocking(move || {
        let revision = api.verify(&conditions)?;
        Ok(Json(revision).into_response())
    })
    .await
}

async fn reserve(
    State(api): State<Arc<OperatorApi>>,
    Query(options): Query<MaintenanceOptions>,
    headers: HeaderMap,
) -> Result<Response> {
    reserve_for(api, &headers, options, MaintenanceScope::Configuration).await
}

async fn reserve_controller_update(
    Query(options): Query<MaintenanceOptions>,
    State(api): State<Arc<OperatorApi>>,
    headers: HeaderMap,
) -> Result<Response> {
    reserve_for(api, &headers, options, MaintenanceScope::ControllerUpdate).await
}

async fn reserve_for(
    api: Arc<OperatorApi>,
    headers: &HeaderMap,
    options: MaintenanceOptions,
    scope: MaintenanceScope,
) -> Result<Response> {
    let conditions = Conditions::parse(headers)?;
    let expected_attachment = motor_attachment(headers)?;
    blocking(move || {
        let _edit = api.edit()?;
        let desired = api.expected(&conditions)?;
        api.group.maintenance.check(conditions.maintenance)?;
        let current = api.reserve()?;
        if scope == MaintenanceScope::ControllerUpdate
            && !current
                .as_ref()
                .is_some_and(|active| installed_matches(active, &desired))
        {
            return Err(Problem::blocked(
                "Apply the active configuration before updating the controller",
            ));
        }
        let _attachment = api.reserve_idle(current.as_ref(), scope)?;
        if scope == MaintenanceScope::ControllerUpdate {
            // ROBOT-SAFETY: A controller's self-reported runtime ID is diagnostic only. The
            // operator separately reads the live host's receipt for this exact session.
            api.check_motor_attachment(
                current.as_ref(),
                expected_attachment.ok_or_else(|| {
                    Problem::blocked("Read the current motor attachment from the controller host")
                })?,
            )?;
        }
        Ok(Json(api.group.maintenance.reserve(scope, options.duration())?).into_response())
    })
    .await
}

async fn release(State(api): State<Arc<OperatorApi>>, headers: HeaderMap) -> Result<Response> {
    let conditions = Conditions::parse(&headers)?;
    blocking(move || {
        let _edit = api.edit()?;
        api.expected(&conditions)?;
        let id = conditions.maintenance.ok_or_else(|| {
            Problem(
                StatusCode::BAD_REQUEST,
                "Supply X-Rua-Maintenance to release a reservation".into(),
            )
        })?;
        api.group.maintenance.release(id)?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

fn same_target(left: &ConfigurationRevision, right: &ConfigurationRevision) -> bool {
    left.revision == right.revision && left.configuration == right.configuration
}

pub(super) fn installed_matches(active: &Installed, target: &ConfigurationRevision) -> bool {
    active
        .revision
        .as_ref()
        .is_some_and(|applied| same_target(applied, target))
}

impl OperatorApi {
    fn control_groups(&self) -> Vec<String> {
        self.membership
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    // WHY: Reading a remote authority can be slow. Stop and disable commands
    // must still reach a busy controller while we check the expected revision.
    fn expected(&self, conditions: &Conditions) -> Result<ConfigurationRevision> {
        let current = self.group.current.blocking_read();
        let desired = self.read(current.as_ref())?;
        if desired.revision != conditions.expected {
            return Err(Problem::stale());
        }
        Ok(desired)
    }

    fn read(&self, active: Option<&Installed>) -> Result<ConfigurationRevision> {
        let desired = self
            .store
            .read(&self.id)
            .map_err(|_| Problem::unavailable())?;
        if let Some(active) = active {
            let matches = installed_matches(active, &desired);
            active.observe_assignment(matches);
            if matches && !active.authority.current() {
                return Err(Problem::unavailable());
            }
        }
        Ok(desired)
    }

    fn edit(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        if self.group.shutdown_requested.load(Ordering::Acquire) {
            return Err(Problem::unavailable());
        }
        self.editing
            .try_lock()
            .map_err(|_| Problem::blocked("Another configuration change is in progress"))
    }

    fn reserve(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, Option<Installed>>> {
        let current = self.group.current.try_write().map_err(|_| {
            Problem::blocked("A request is still in progress. Retry when the group is idle.")
        })?;
        if self.group.shutdown_requested.load(Ordering::Acquire) {
            return Err(Problem::unavailable());
        }
        Ok(current)
    }

    fn apply(
        &self,
        conditions: &Conditions,
        target: &GroupConfiguration,
    ) -> Result<ConfigurationRevision> {
        let _edit = self.edit()?;
        self.group
            .maintenance
            .check_configuration(conditions.maintenance)?;
        let desired = {
            let current = self.group.current.blocking_read();
            let desired = self.read(current.as_ref())?;
            if desired.revision != conditions.expected {
                return Err(Problem::stale());
            }
            if &desired.configuration == target
                && current
                    .as_ref()
                    .is_some_and(|active| installed_matches(active, &desired))
            {
                // INVARIANT: Idempotence skips reactivation, never authorization.
                return self.commit(
                    current.as_ref(),
                    conditions,
                    &desired,
                    target,
                    desired.revision,
                );
            }
            conditions.require_confirmations(&desired.configuration, target)?;
            if let Some(applied) = current.as_ref().and_then(|active| active.revision.as_ref()) {
                conditions.require_confirmations(&applied.configuration, target)?;
            }
            desired
        };
        // WHY: Only control groups this server provisions may omit a serial; any other
        // control group, even one already installed, must name its adapter.
        let provisioned = self.provisioned.clone();
        let revision = ConfigurationPlan::new(&desired, &provisioned, target.clone())
            .and_then(|plan| plan.target_revision())
            .map_err(|error| Problem(StatusCode::UNPROCESSABLE_ENTITY, error))?;
        // INVARIANT: Build while holding the group, so the candidate carries the
        // camera registry as it stands when it is installed. A camera edit
        // applied in between could otherwise be reverted.
        let current = self.reserve()?;
        self.require_closed_session()?;
        let candidate = self.store.build(&self.id, target, revision).map_err(|_| {
            Problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Configuration is incompatible with the provisioned control groups, cameras or host".into(),
            )
        })?;
        let active = current.as_ref();
        let _attachment = if let Some(active) =
            active.filter(|active| active.can_retain_controller(&desired, target))
        {
            if !self.group.keeps_media(active, &candidate.media, target)
                && !active.mounted.recording.ready_for_maintenance()
            {
                return Err(Problem::blocked(
                    "Capture changes that restart media must wait for the recording to finish",
                ));
            }
            None
        } else {
            self.reserve_idle(active, MaintenanceScope::Configuration)?
        };
        self.group
            .maintenance
            .check_configuration(conditions.maintenance)?;
        let committed = self.commit(active, conditions, &desired, target, revision)?;
        if let Err(error) = self
            .group
            .install(current, candidate, &desired, committed.clone())
        {
            tracing::error!(group = self.id, revision, %error, "Committed controller configuration could not start");
            return Err(Problem(StatusCode::SERVICE_UNAVAILABLE, "Configuration committed but not applied. Retry the current desired revision to finish the change.".into()));
        }
        Ok(committed)
    }

    fn commit(
        &self,
        active: Option<&Installed>,
        conditions: &Conditions,
        desired: &ConfigurationRevision,
        target: &GroupConfiguration,
        revision: u64,
    ) -> Result<ConfigurationRevision> {
        match self.store.commit(
            &self.id,
            conditions.expected,
            target,
            conditions.operator_proof.as_deref(),
        ) {
            Ok(committed)
                if committed.revision == revision && &committed.configuration == target =>
            {
                let mut membership = self
                    .membership
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *membership = self.provisioned.iter().cloned().collect();
                membership.extend(target.control_groups.keys().cloned());
                Ok(committed)
            }
            Ok(_) => Err(self.failed_write(active, desired, None)),
            Err(error) => Err(self.failed_write(active, desired, Some(&error))),
        }
    }

    // WHY: A failed database round trip may still have committed. Never continue
    // admitting work on the old assignment until the authority confirms it.
    fn failed_write(
        &self,
        active: Option<&Installed>,
        previous: &ConfigurationRevision,
        error: Option<&anyhow::Error>,
    ) -> Problem {
        use crate::serve::ConfigurationDenial;
        let denial = error.and_then(anyhow::Error::downcast_ref::<ConfigurationDenial>);
        if let Some(active) = active
            && matches!(denial, None | Some(ConfigurationDenial::Stale))
        {
            active.authority.lose_confirmation();
        }
        match self.read(active) {
            Ok(latest) if !same_target(&latest, previous) => Problem::stale(),
            Err(_) => Problem::unavailable(),
            Ok(_) => match denial {
                Some(ConfigurationDenial::Forbidden) => Problem(
                    StatusCode::FORBIDDEN,
                    "Use the authenticated operator endpoint or supply a valid proof for this revision and operation".into(),
                ),
                Some(ConfigurationDenial::InvalidBinding) => Problem(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "The requested binding is not valid for this controller".into(),
                ),
                Some(ConfigurationDenial::Occupied) => {
                    Problem::blocked("Another assignment already owns a requested device or port")
                }
                Some(ConfigurationDenial::Stale) => Problem::stale(),
                None => Problem::unavailable(),
            },
        }
    }

    fn verify(&self, conditions: &Conditions) -> Result<ConfigurationRevision> {
        let _edit = self.edit()?;
        self.group
            .maintenance
            .check_configuration(conditions.maintenance)?;
        let desired = self.expected(conditions)?;
        let current = self.group.current.try_read().map_err(|_| {
            Problem::blocked("A configuration change is in progress. Retry when it is complete.")
        })?;
        let active = current.as_ref();
        active
            .filter(|active| installed_matches(active, &desired))
            .ok_or_else(|| Problem::blocked("The desired configuration has not been applied"))?;
        self.group
            .maintenance
            .check_configuration(conditions.maintenance)?;
        self.store
            .verify(
                &self.id,
                conditions.expected,
                conditions.operator_proof.as_deref(),
            )
            .map_err(|error| self.failed_write(active, &desired, Some(&error)))
    }

    fn supervisor<'a>(&self, installed: &'a Installed) -> Result<&'a ControllerSupervisor> {
        installed
            .api
            .controllers
            .supervisors
            .get(&self.id)
            .ok_or_else(Problem::unavailable)
    }

    fn check_motor_attachment(
        &self,
        active: Option<&Installed>,
        expected: uuid::Uuid,
    ) -> Result<()> {
        if !self
            .supervisor(active.ok_or_else(Problem::unavailable)?)?
            .matches_motor_attachment(expected)
        {
            return Err(Problem::blocked(
                "The motor attachment changed. Check the controller host.",
            ));
        }
        Ok(())
    }

    fn require_closed_session(&self) -> Result<()> {
        if self.group.sessions.is_closed() {
            return Ok(());
        }
        Err(Problem::blocked(
            "End the robot's session before changing its configuration: rua disconnect --all",
        ))
    }

    fn reserve_idle(
        &self,
        active: Option<&Installed>,
        scope: MaintenanceScope,
    ) -> Result<Option<OwnedSemaphorePermit>> {
        if scope == MaintenanceScope::Configuration {
            self.require_closed_session()?;
        }
        let Some(installed) = active else {
            return Ok(None);
        };
        let supervisor = self.supervisor(installed)?;
        let attachment = supervisor
            .reserve_attachment()
            .map_err(|_| Problem::blocked("The controller is attaching"))?;
        if !self
            .group
            .runtime
            .block_on(installed.job_runtime.ready_for_maintenance())
        {
            return Err(Problem::blocked(
                "An active command, reservation or job holds this controller",
            ));
        }
        if scope == MaintenanceScope::Configuration
            && !installed.mounted.recording.ready_for_maintenance()
        {
            return Err(Problem::blocked(
                "A recording is active or still finalizing",
            ));
        }
        if scope == MaintenanceScope::ControllerUpdate && attachment.is_none() {
            return Err(Problem::blocked(
                "Controller updates require an independently managed controller",
            ));
        }
        // WHY: A remote controller waiting for initial motor feedback has no
        // running trajectory to settle. Actual writes still validate hardware.
        if scope == MaintenanceScope::Configuration
            && matches!(supervisor.status(), ControllerStatus::Starting { .. })
        {
            return Ok(attachment);
        }
        if scope == MaintenanceScope::ControllerUpdate || !supervisor.awaiting_remote_connection() {
            self.group
                .runtime
                .block_on(require_idle_feedback(installed, supervisor, scope))?;
        }
        Ok(attachment)
    }

    async fn observe(
        &self,
        current: Option<&Installed>,
        desired: ConfigurationRevision,
    ) -> ConfigurationStatus {
        let mut report = ConfigurationStatus {
            desired,
            maintenance_remaining_seconds: self.group.maintenance.remaining(),
            applied_revision: None,
            provisioned_control_groups: self.control_groups(),
            active_control_groups: Vec::new(),
            controller: ControllerStatus::Unavailable {
                reason: "The requested controller configuration could not start".into(),
                guard_released: false,
                reports: Vec::new(),
            },
            configuration_id: None,
            motor_runtime_id: None,
            control_group_modes: BTreeMap::new(),
            feedback_age_ms: BTreeMap::new(),
            cameras: BTreeMap::new(),
        };
        let Some(installed) = current else {
            return report;
        };
        report.applied_revision = installed
            .revision
            .as_ref()
            .map(|revision| revision.revision);
        report.active_control_groups = installed.api.controllers.links.keys().cloned().collect();
        report.cameras = installed
            .mounted
            .camera_health(&report.desired.configuration.cameras)
            .await;
        let deadline = tokio::time::Instant::now() + MAX_LIVE_FEEDBACK_AGE;
        for (name, link) in &installed.api.controllers.links {
            if let Ok(Some(view)) = tokio::time::timeout_at(deadline, link.handle().view()).await {
                if let Some(sample) = view.sample {
                    report.control_group_modes.insert(name.clone(), sample.mode);
                }
                if let Some(age) = view.sample_age {
                    report.feedback_age_ms.insert(
                        name.clone(),
                        u64::try_from(age.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX),
                    );
                }
            }
        }
        if let Ok(supervisor) = self.supervisor(installed) {
            let (controller, id, motor_runtime) = supervisor.observation();
            report.motor_runtime_id = motor_runtime.map(|id| id.to_string());
            report.controller = controller;
            report.configuration_id = id.map(|value| value.to_string());
        }
        report
    }
}

async fn require_idle_feedback(
    installed: &Installed,
    supervisor: &ControllerSupervisor,
    scope: MaintenanceScope,
) -> Result<()> {
    if !matches!(supervisor.status(), ControllerStatus::Online) {
        return Err(Problem::blocked(
            "The controller is unavailable or its safety guard is still active",
        ));
    }
    let deadline = tokio::time::Instant::now() + MAX_LIVE_FEEDBACK_AGE;
    for (name, link) in &installed.api.controllers.links {
        let feedback = tokio::time::timeout_at(deadline, link.handle().view())
            .await
            .ok()
            .flatten();
        let Some(view) = feedback.filter(|view| {
            view.sample_age
                .is_some_and(|age| age <= MAX_LIVE_FEEDBACK_AGE)
        }) else {
            return Err(Problem::blocked(format!(
                "Waiting for fresh feedback from {name}"
            )));
        };
        // WHY: A disconnected servo bus is an idle state for maintenance.
        if view.active_record.is_none()
            && view
                .sample
                .as_ref()
                .is_some_and(hebbian_contracts::Sample::idle_disconnected)
        {
            continue;
        }
        if view.active_record.is_some()
            || view.sample.is_none_or(|sample| match scope {
                MaintenanceScope::Configuration => {
                    !sample.mode.accepts_enable()
                        || sample.active_command.is_some()
                        || sample.recovery_issue.is_some()
                        || sample.active_trip.is_some()
                        || sample.fault.is_some()
                }
                MaintenanceScope::ControllerUpdate => !super::controller::ready_for_update(&sample),
            })
        {
            return Err(Problem::blocked(match scope {
                MaintenanceScope::Configuration => format!(
                    "Disable {name} and resolve active commands or recovery checks before reconfiguration"
                ),
                MaintenanceScope::ControllerUpdate => format!(
                    "Wait for {name} to be idle and holding, disabled or disconnected before updating the controller"
                ),
            }));
        }
        if scope == MaintenanceScope::ControllerUpdate
            && !tokio::time::timeout_at(deadline, link.handle().wait_for_execution_stop())
                .await
                .unwrap_or(false)
        {
            return Err(Problem::blocked(format!("Waiting for {name} to settle")));
        }
    }
    if !matches!(supervisor.status(), ControllerStatus::Online) {
        return Err(Problem::blocked(
            "Controller connection changed during the idle check",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_arm_with_unresolved_recovery_is_not_idle() {
        let mut sample = hebbian_contracts::Sample::blank();
        sample.mode = hebbian_contracts::ControlGroupMode::Disconnected;
        assert!(!sample.idle_disconnected());
        assert!(!super::super::controller::ready_for_update(&sample));
        sample.disconnected_while_disabled = true;
        assert!(sample.idle_disconnected());
        assert!(super::super::controller::ready_for_update(&sample));
        sample.recovery_issue = Some(hebbian_contracts::ControlGroupRecoveryIssue {
            motors_without_torque: vec![1],
            detail: "Motor requires recovery".into(),
        });
        assert!(!sample.idle_disconnected());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_maintenance_cannot_modify_a_new_reservation() -> Result<()> {
        let maintenance = Maintenance::default();
        let first =
            maintenance.reserve(MaintenanceScope::ControllerUpdate, Duration::from_secs(47))?;
        assert_eq!(first.expires_in_seconds, 47);
        let expired = first.id.parse().map_err(|_| Problem::unavailable())?;
        assert!(
            maintenance
                .reserve(
                    MaintenanceScope::Configuration,
                    MaintenanceOptions::default().duration()
                )
                .is_err()
        );
        assert!(maintenance.check_configuration(Some(expired)).is_err());
        tokio::time::advance(Duration::from_secs(first.expires_in_seconds)).await;
        assert_eq!(maintenance.remaining(), None);
        let second = maintenance.reserve(
            MaintenanceScope::Configuration,
            MaintenanceOptions::default().duration(),
        )?;
        assert_eq!(second.expires_in_seconds, 120);
        assert!(maintenance.check(Some(expired)).is_err());
        assert!(maintenance.release(expired).is_err());
        assert!(maintenance.check(None).is_err());
        maintenance.release(second.id.parse().map_err(|_| Problem::unavailable())?)?;
        maintenance.check_configuration(None)
    }
}
