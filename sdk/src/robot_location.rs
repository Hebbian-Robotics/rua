//! Where a robot client sends its requests.

use std::fmt;

use tokio::sync::OnceCell;

use crate::api::{RobotSelector, RuaApi};
use crate::authentication::ServerAuthentication;
use crate::error::Result;

/// Robot selection and credentials shared by every client transport.
pub(crate) struct RobotEndpoint {
    pub(crate) location: RobotLocation,
    pub(crate) authentication: ServerAuthentication,
}

/// The robot URL a client uses. It is known up front for a robot ID. For an
/// alias or the API's only robot, it is found through the API on first use, so
/// opening a client never waits on the network.
pub(crate) enum RobotLocation {
    Known(String),
    Selected(Box<SelectedRobot>),
}

/// A robot chosen by alias, or as the API's only robot, and its URL once found.
pub(crate) struct SelectedRobot {
    api: RuaApi,
    selector: RobotSelector,
    found: OnceCell<String>,
}

impl RobotLocation {
    /// A robot whose URL is already known.
    pub(crate) fn known(url: &str) -> Self {
        Self::Known(url.trim_end_matches('/').to_owned())
    }

    /// The robot `selector` picks among the robots `api` offers.
    pub(crate) fn selected(api: &RuaApi, selector: RobotSelector) -> Result<Self> {
        if let RobotSelector::Id(id) = &selector {
            return Ok(Self::known(api.robot_url(&id.to_string())?.as_str()));
        }
        Ok(Self::Selected(Box::new(SelectedRobot {
            api: api.clone(),
            selector,
            found: OnceCell::new(),
        })))
    }

    /// The robot URL, found through the API the first time it is needed.
    ///
    /// # Errors
    /// The API cannot be reached, or no single robot matches. A later call retries.
    pub(crate) async fn url(&self) -> Result<&str> {
        match self {
            Self::Known(url) => Ok(url),
            Self::Selected(selected) => selected
                .found
                .get_or_try_init(|| async {
                    let robot = selected.api.find_robot(&selected.selector).await?;
                    Ok(selected
                        .api
                        .robot_url(&robot.id)?
                        .as_str()
                        .trim_end_matches('/')
                        .to_owned())
                })
                .await
                .map(String::as_str),
        }
    }
}

impl fmt::Display for RobotLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(url) => formatter.write_str(url),
            Self::Selected(selected) => match selected.found.get() {
                Some(url) => formatter.write_str(url),
                None => write!(formatter, "{} at {}", selected.selector, selected.api.url()),
            },
        }
    }
}
