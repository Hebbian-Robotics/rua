use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use axum::Json;
use axum::http::StatusCode;
use hebbian_rua_controller::control_link::LinkHandle;
use serde::{Deserialize, Serialize};

pub type ServedControlGroups = Arc<OnceLock<BTreeMap<String, LinkHandle>>>;

#[derive(Deserialize, Serialize)]
pub struct RefusalBody {
    pub detail: String,
}

pub type Refusal = (StatusCode, Json<RefusalBody>);

pub fn refusal(status: StatusCode, detail: impl Into<String>) -> Refusal {
    (
        status,
        Json(RefusalBody {
            detail: detail.into(),
        }),
    )
}
