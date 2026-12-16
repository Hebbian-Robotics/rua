use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use hebbian_contracts::{
    HostIdentity, RecordedRobotCorrection, RelatedRobot, RelatedRobots, RobotCorrection,
    RobotCorrectionRequest, RobotId, RobotRecord, SharedPart,
};
use serde::Deserialize;

use super::{Problem, Result, authorize, management_token};
use crate::run::Management;
use crate::run::groups::Fleet;

struct RobotApi {
    store: Arc<dyn Management>,
    fleet: Arc<Fleet>,
}

pub(in crate::run) fn routes(
    store: &Arc<dyn Management>,
    fleet: Arc<Fleet>,
) -> anyhow::Result<Router> {
    let robots = Arc::new(RobotApi {
        store: Arc::clone(store),
        fleet,
    });
    Ok(Router::new()
        .route("/v1/robot-records/{robot_id}/related", get(related))
        .route("/v1/robot-corrections", post(correct).get(corrections))
        .with_state(robots)
        .route_layer(middleware::from_fn_with_state(
            management_token()?,
            authorize,
        )))
}

fn parts(record: &RobotRecord) -> BTreeSet<SharedPart> {
    let Some(composition) = &record.composition else {
        return BTreeSet::new();
    };
    let host = match &composition.host {
        HostIdentity::Board { serial } => Some(SharedPart::Host {
            serial: serial.clone(),
        }),
        HostIdentity::Unidentified | HostIdentity::Simulated | HostIdentity::StandIn => None,
    };
    let arms = composition.arms.values().filter_map(|arm| {
        arm.adapter_serial
            .clone()
            .map(|adapter_serial| SharedPart::Arm { adapter_serial })
    });
    let cameras = composition.cameras.values().filter_map(|camera| {
        camera
            .camera
            .clone()
            .map(|camera| SharedPart::Camera { camera })
    });
    host.into_iter().chain(arms).chain(cameras).collect()
}

fn unordered(robots: &[RobotId; 2]) -> (RobotId, RobotId) {
    let [first, second] = robots.clone();
    if first <= second {
        (first, second)
    } else {
        (second, first)
    }
}

// INVARIANT: Sameness is decided here, at query time, and nowhere else. Two
// robots are the same setup when they share a part, unless the latest
// correction about the pair says otherwise. Records are never changed.
pub(crate) fn related_robots(
    robot: &RobotRecord,
    records: &[RobotRecord],
    corrections: &[RecordedRobotCorrection],
    controller_robots: &BTreeMap<String, RobotId>,
) -> Vec<RelatedRobot> {
    let mut verdicts: BTreeMap<(RobotId, RobotId), bool> = BTreeMap::new();
    for recorded in corrections {
        let same = matches!(recorded.correction, RobotCorrection::SameSetup { .. });
        verdicts.insert(unordered(recorded.correction.robots()), same);
    }
    let own = parts(robot);
    let mut related: Vec<RelatedRobot> = records
        .iter()
        .filter(|other| other.id != robot.id)
        .filter_map(|other| {
            let shared: Vec<SharedPart> = own.intersection(&parts(other)).cloned().collect();
            let verdict = verdicts
                .get(&unordered(&[robot.id.clone(), other.id.clone()]))
                .copied();
            let same = verdict.unwrap_or(!shared.is_empty());
            same.then(|| RelatedRobot {
                record: other.clone(),
                controller_robot: controller_robots.get(&other.controller).cloned(),
                corrected: shared.is_empty(),
                shared,
            })
        })
        .collect();
    related.sort_by(|left, right| {
        right
            .record
            .minted_unix_millis
            .cmp(&left.record.minted_unix_millis)
            .then_with(|| left.record.id.cmp(&right.record.id))
    });
    related
}

#[derive(Deserialize)]
struct RelatedQuery {
    // WHY: Raw records stay queryable; corrections apply by default.
    #[serde(default)]
    raw: bool,
}

async fn related(
    State(robots): State<Arc<RobotApi>>,
    Path(raw_id): Path<String>,
    Query(query): Query<RelatedQuery>,
) -> Result<Json<RelatedRobots>> {
    let id =
        RobotId::try_from(raw_id).map_err(|detail| Problem(StatusCode::BAD_REQUEST, detail))?;
    let controller_robots: BTreeMap<String, RobotId> = robots
        .fleet
        .groups()
        .iter()
        .filter_map(|group| {
            group
                .current_robot()
                .map(|robot| (group.id().to_owned(), robot.id))
        })
        .collect();
    let store = Arc::clone(&robots.store);
    tokio::task::spawn_blocking(move || {
        let records = store.list_robots()?;
        let corrections = if query.raw {
            Vec::new()
        } else {
            store.list_corrections()?
        };
        Ok::<_, anyhow::Error>((records, corrections))
    })
    .await
    .map_err(|_| Problem::unavailable())?
    .map_err(|_| Problem::unavailable())
    .and_then(|(records, corrections)| {
        let robot = records
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .ok_or_else(|| Problem(StatusCode::NOT_FOUND, "No such robot".into()))?;
        let related = related_robots(&robot, &records, &corrections, &controller_robots);
        Ok(Json(RelatedRobots { robot, related }))
    })
}

async fn correct(
    State(robots): State<Arc<RobotApi>>,
    Json(request): Json<RobotCorrectionRequest>,
) -> Result<(StatusCode, Json<RecordedRobotCorrection>)> {
    let [first, second] = request.correction.robots();
    if first == second {
        return Err(Problem(
            StatusCode::BAD_REQUEST,
            "A correction relates two different robots".into(),
        ));
    }
    if request.author.trim().is_empty() || request.reason.trim().is_empty() {
        return Err(Problem(
            StatusCode::BAD_REQUEST,
            "A correction needs an author and a reason".into(),
        ));
    }
    let store = Arc::clone(&robots.store);
    let ids = [first.clone(), second.clone()];
    tokio::task::spawn_blocking(move || {
        for id in &ids {
            if store.read_robot(id)?.is_none() {
                return Ok(Err(Problem(
                    StatusCode::NOT_FOUND,
                    format!("No robot {id} was recorded"),
                )));
            }
        }
        store.record_correction(request).map(Ok)
    })
    .await
    .map_err(|_| Problem::unavailable())?
    .map_err(|_| Problem::unavailable())?
    .map(|recorded| (StatusCode::CREATED, Json(recorded)))
}

async fn corrections(
    State(robots): State<Arc<RobotApi>>,
) -> Result<Json<Vec<RecordedRobotCorrection>>> {
    let store = Arc::clone(&robots.store);
    tokio::task::spawn_blocking(move || store.list_corrections())
        .await
        .map_err(|_| Problem::unavailable())?
        .map(Json)
        .map_err(|_| Problem::unavailable())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn robot(id: u8, controller: &str, composition: serde_json::Value) -> RobotRecord {
        RobotRecord {
            id: RobotId::try_from(format!("00000000-0000-4000-8000-0000000000{id:02x}"))
                .expect("a valid robot ID"),
            controller: controller.into(),
            composition: Some(serde_json::from_value(composition).expect("a valid composition")),
            composition_sha256: None,
            minted_unix_millis: i64::from(id),
            retired_unix_millis: None,
        }
    }

    fn correction(
        kind: &str,
        first: &RobotRecord,
        second: &RobotRecord,
    ) -> RecordedRobotCorrection {
        RecordedRobotCorrection {
            id: format!("{kind}-{}-{}", first.id, second.id),
            recorded_unix_millis: 0,
            author: "operator".into(),
            reason: "checked on the bench".into(),
            correction: serde_json::from_value(serde_json::json!({
                "kind": kind,
                "robots": [first.id, second.id]
            }))
            .expect("a valid correction"),
        }
    }

    fn ids(related: &[RelatedRobot]) -> Vec<&RobotId> {
        related.iter().map(|robot| &robot.record.id).collect()
    }

    #[test]
    fn robots_sharing_a_part_are_related_until_a_later_correction_says_otherwise() {
        let board = serde_json::json!({"kind": "board", "serial": "10000000abcdef01"});
        let original = robot(
            1,
            "pair",
            serde_json::json!({
                "host": board,
                "arms": {"left": {"adapter_serial": "ARM1"}},
                "cameras": {"wrist": {"camera": "c0000000-0000-4000-8000-000000000001"}}
            }),
        );
        let arm_moved = robot(
            2,
            "other",
            serde_json::json!({
                "host": {"kind": "board", "serial": "20000000abcdef02"},
                "arms": {"right": {"adapter_serial": "ARM1"}}
            }),
        );
        let rebuilt = robot(
            3,
            "spare",
            serde_json::json!({
                "host": {"kind": "unidentified"},
                "arms": {"left": {"adapter_serial": "ARM9"}}
            }),
        );
        let simulated = robot(
            4,
            "sim",
            serde_json::json!({
                "host": {"kind": "simulated"},
                "arms": {"left": {}}
            }),
        );
        let records = [
            original.clone(),
            arm_moved.clone(),
            rebuilt.clone(),
            simulated,
        ];
        let controllers = BTreeMap::from([("other".to_owned(), arm_moved.id.clone())]);

        let by_parts = related_robots(&original, &records, &[], &controllers);
        assert_eq!(ids(&by_parts), vec![&arm_moved.id]);
        assert_eq!(
            by_parts[0].shared,
            vec![SharedPart::Arm {
                adapter_serial: "ARM1".to_owned().try_into().expect("a valid serial")
            }]
        );
        assert_eq!(by_parts[0].controller_robot.as_ref(), Some(&arm_moved.id));
        assert!(!by_parts[0].corrected);

        let corrections = [
            correction("same_setup", &rebuilt, &original),
            correction("different_setup", &original, &arm_moved),
        ];
        let corrected = related_robots(&original, &records, &corrections, &controllers);
        assert_eq!(ids(&corrected), vec![&rebuilt.id]);
        assert!(corrected[0].corrected);

        let reverted = [
            corrections[0].clone(),
            corrections[1].clone(),
            correction("same_setup", &arm_moved, &original),
        ];
        let latest = related_robots(&original, &records, &reverted, &controllers);
        assert_eq!(ids(&latest), vec![&rebuilt.id, &arm_moved.id]);
    }
}
