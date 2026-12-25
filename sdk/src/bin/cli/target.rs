//! Which API and robot a command uses, and the credentials to reach them.
//!
//! Precedence: `--api-url`/`--robot`, then `RUA_API_URL`/`RUA_ROBOT` (clap reads
//! both), then the choice saved by `rua select`, then the account's API (from an
//! account token or the saved sign-in), then the local server. Without a robot,
//! the API's only robot is used.

use std::path::PathBuf;
use std::sync::Arc;

use hebbian_rua::{ConnectOptions, Error, RobotSelector, RuaApi, RuaClient};
use serde::{Deserialize, Serialize};

use crate::hosted_session;
use crate::paths::configuration_directory;

/// The API and the robot a command operates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) api_url: String,
    pub(super) robot: Option<String>,
}

/// The choice `rua select` saves.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SavedTarget {
    api_url: String,
    robot: String,
}

impl Target {
    /// Combine explicit settings with the saved choice. A saved robot applies
    /// only to the API it was chosen on.
    pub(super) async fn resolve(api_url: Option<&str>, robot: Option<&str>) -> Result<Self, Error> {
        let saved = read_saved()?;
        let account_api = if api_url.is_none() && saved.is_none() {
            hosted_session::default_api_origin().await?
        } else {
            None
        };
        Ok(choose(api_url, robot, saved, account_api.as_deref()))
    }
}

fn choose(
    api_url: Option<&str>,
    robot: Option<&str>,
    saved: Option<SavedTarget>,
    account_api: Option<&str>,
) -> Target {
    let api_url = api_url
        .map(str::to_owned)
        .or_else(|| saved.as_ref().map(|saved| saved.api_url.clone()))
        .or_else(|| account_api.map(|origin| origin.trim_end_matches('/').to_owned()))
        .unwrap_or_else(|| hebbian_rua::DEFAULT_SERVER.to_owned());
    let robot = robot.map(str::to_owned).or_else(|| {
        saved
            .filter(|saved| same_api(&saved.api_url, &api_url))
            .map(|saved| saved.robot)
    });
    Target { api_url, robot }
}

fn same_api(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

fn saved_target_path() -> Result<PathBuf, Error> {
    Ok(configuration_directory()?.join("robot.json"))
}

fn read_saved() -> Result<Option<SavedTarget>, Error> {
    // WHY: Without a configuration directory, no robot can have been selected.
    let Ok(path) = saved_target_path() else {
        return Ok(None);
    };
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            Error::Connection(format!(
                "{}: {error}. Run rua select --clear to forget the saved robot",
                path.display()
            ))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Connection(format!("{}: {error}", path.display()))),
    }
}

/// Remember the robot for later commands on this API.
pub(super) fn save(api_url: &str, robot_id: &str) -> Result<(), Error> {
    let path = saved_target_path()?;
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let saved = SavedTarget {
            api_url: api_url.to_owned(),
            robot: robot_id.to_owned(),
        };
        // INVARIANT: A reader sees the old choice or the new one, never a partial file.
        let partial = path.with_extension("json.partial");
        std::fs::write(&partial, serde_json::to_vec_pretty(&saved)?)?;
        std::fs::rename(&partial, &path)
    };
    write().map_err(|error| Error::Connection(format!("{}: {error}", path.display())))
}

/// Forget the saved robot.
pub(super) fn clear() -> Result<(), Error> {
    let path = saved_target_path()?;
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::Connection(format!("{}: {error}", path.display())))
        }
        _ => Ok(()),
    }
}

/// Run a request against the API with this computer's credentials: an
/// explicit `RUA_API_TOKEN`, else a saved sign-in for this API, else none.
pub(super) async fn with_api<T, E: From<Error>>(
    api_url: &str,
    request: impl AsyncFnOnce(&RuaApi) -> Result<T, E>,
) -> Result<T, E> {
    let explicit_token = crate::read_bearer_token()?;
    if explicit_token.is_none()
        && let Some(origin) = hosted_session::signed_in_api_origin(api_url).await?
    {
        return with_signed_in_api(origin, api_url, request).await;
    }
    let api = RuaApi::open(api_url, explicit_token.as_deref())?;
    request(&api).await
}

/// Run a request against the API with the saved sign-in for `origin`.
pub(super) async fn with_signed_in_api<T, E: From<Error>>(
    origin: reqwest::Url,
    api_url: &str,
    request: impl AsyncFnOnce(&RuaApi) -> Result<T, E>,
) -> Result<T, E> {
    let credentials = Arc::new(hosted_session::RobotSession::new(origin)?);
    let provider = Arc::clone(&credentials);
    let api = RuaApi::open_with_token_provider(api_url, move || {
        let provider = Arc::clone(&provider);
        async move { provider.bearer().await }
    });
    let result = match api {
        Ok(api) => request(&api).await,
        Err(error) => Err(error.into()),
    };
    credentials.finish_refresh().await;
    result
}

/// Run a request against the target robot.
pub(super) async fn with_robot<T, E: From<Error>>(
    target: &Target,
    request: impl AsyncFnOnce(&RuaClient) -> Result<T, E>,
) -> Result<T, E> {
    with_api(&target.api_url, async |api| {
        let robot = RuaClient::connect_through(
            api,
            ConnectOptions {
                server: target.api_url.clone(),
                robot: target.robot.clone(),
                run_after: None,
            },
        )
        .await?;
        request(&robot).await
    })
    .await
}

/// Resolve a robot by ID or alias, for commands that address several robots.
pub(super) async fn find_robot(
    api: &RuaApi,
    selection: Option<&str>,
) -> Result<hebbian_rua::contracts::Robot, Error> {
    api.find_robot(&RobotSelector::parse(selection)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_settings_override_the_saved_robot_only_on_its_api() {
        let saved = || {
            Some(SavedTarget {
                api_url: "https://api.example.com/".into(),
                robot: "picker".into(),
            })
        };
        assert_eq!(
            choose(None, None, saved(), None),
            Target {
                api_url: "https://api.example.com/".into(),
                robot: Some("picker".into())
            }
        );
        assert_eq!(
            choose(Some("https://api.example.com"), Some("left"), saved(), None).robot,
            Some("left".into())
        );
        assert_eq!(
            choose(Some("http://127.0.0.1:8792"), None, saved(), None).robot,
            None
        );
        assert_eq!(
            choose(None, None, None, Some("https://signed-in.example/")).api_url,
            "https://signed-in.example"
        );
        assert_eq!(
            choose(None, None, None, None),
            Target {
                api_url: hebbian_rua::DEFAULT_SERVER.into(),
                robot: None
            }
        );
    }
}
