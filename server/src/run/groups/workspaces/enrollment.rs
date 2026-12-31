use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use hebbian_contracts::{RobotEnrollment, RobotEnrollmentRequest};
use uuid::Uuid;

use super::{Actor, Workspaces};
use crate::enrollment::{EnrollmentDenial, EnrollmentPool, Reservation};
use crate::web_types::{Refusal, refusal};

async fn enrollment_operation<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(anyhow::Error::from)
        .flatten()
        .map_err(|error| {
            tracing::warn!(%error, "Robot enrollment failed");
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Robot enrollment unavailable",
            )
        })
}

fn enrollment_refusal(error: EnrollmentDenial) -> Refusal {
    match error {
        EnrollmentDenial::InvalidArm => refusal(
            StatusCode::BAD_REQUEST,
            "Invalid SO-101 setup or calibration. Check the arm on the controller computer.",
        ),
        EnrollmentDenial::Forbidden => refusal(
            StatusCode::FORBIDDEN,
            "A workspace administrator must add the robot",
        ),
        EnrollmentDenial::Conflict => refusal(
            StatusCode::CONFLICT,
            "This enrollment is no longer available",
        ),
        EnrollmentDenial::Ambiguous => refusal(
            StatusCode::BAD_REQUEST,
            "Choose a workspace with --workspace",
        ),
        EnrollmentDenial::Capacity => refusal(
            StatusCode::CONFLICT,
            "No enrollment listener is available in this workspace",
        ),
    }
}

pub(super) async fn enroll(
    State(state): State<Workspaces>,
    Extension(actor): Extension<Actor>,
    Extension(pool): Extension<Arc<EnrollmentPool>>,
    Json(request): Json<RobotEnrollmentRequest>,
) -> Result<Json<RobotEnrollment>, Refusal> {
    // WHY: Every client treats a UUID selector as a robot ID before matching names.
    if Uuid::parse_str(request.name.as_str()).is_ok() {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "Choose a robot name that cannot be mistaken for a UUID",
        ));
    }
    if request.request_id.get_version() != Some(uuid::Version::Random) {
        return Err(refusal(StatusCode::BAD_REQUEST, "Use a random request ID"));
    }
    let name = request.name.clone();
    let request_id = request.request_id;
    if !matches!(actor, Actor::Local | Actor::Account { .. }) {
        return Err(enrollment_refusal(EnrollmentDenial::Forbidden));
    }
    let reservation = enrollment_operation({
        let actor = actor.clone();
        let pool = Arc::clone(&pool);
        move || {
            if let Some(arm) = &request.so101 {
                if !pool.slots.iter().any(|slot| slot.allow_so101) {
                    return Ok(Reservation::denied(EnrollmentDenial::Capacity));
                }
                if crate::so101::validate_enrollment(arm, &pool.profile_directory).is_err() {
                    return Ok(Reservation::denied(EnrollmentDenial::InvalidArm));
                }
            }
            pool.store.reserve(&actor, &pool.slots, &request)
        }
    })
    .await?;
    let allocation = match reservation {
        Reservation::Reserved(allocation) => allocation,
        Reservation::Denied { error } => return Err(enrollment_refusal(error)),
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        while state
            .directory
            .group(allocation.controller.as_str())
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Controller is not ready. Retry the same enrollment.",
        )
    })?;

    // INVARIANT: Read the pending secret only after activation. Recheck permissions
    // and the assignment because both may have changed while the listener started.
    let endpoint = allocation.endpoint.clone();
    let pairing_code =
        enrollment_operation(move || pool.store.pending_pairing(&actor, &allocation, request_id))
            .await?
            .ok_or_else(|| enrollment_refusal(EnrollmentDenial::Conflict))?;
    Ok(Json(RobotEnrollment {
        name,
        endpoint,
        pairing_code,
    }))
}
