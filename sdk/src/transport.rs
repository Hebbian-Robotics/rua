use reqwest::Url;

use crate::error::{Error, Result};

pub(crate) fn endpoint(base: &str, segments: &[&str]) -> Result<Url> {
    let mut url =
        Url::parse(base).map_err(|error| Error::Connection(format!("{base}: {error}")))?;
    url.path_segments_mut()
        .map_err(|()| Error::Connection(format!("{base} cannot be a base URL")))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}
