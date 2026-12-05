//! Origin-scoped credentials shared by HTTP requests and the event stream.

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Method, RequestBuilder, Url};

use crate::error::{Error, Result};

#[derive(Default)]
pub(crate) enum ServerAuthentication {
    #[default]
    Unauthenticated,
    Bearer {
        server_url: Url,
        header: HeaderValue,
    },
}

impl ServerAuthentication {
    pub(crate) fn new(server: &Url, token: Option<&str>) -> Result<Self> {
        let Some(token) = token else {
            return Ok(Self::Unauthenticated);
        };
        let unpadded = token.trim_end_matches('=');
        if unpadded.is_empty()
            || !unpadded.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'-')
            })
        {
            return Err(Error::Connection("invalid RUA bearer token".into()));
        }
        let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Connection("invalid RUA bearer token".into()))?;
        header.set_sensitive(true);
        Ok(Self::Bearer {
            server_url: server.clone(),
            header,
        })
    }

    pub(crate) fn configure(&self, client: ClientBuilder) -> ClientBuilder {
        match self {
            Self::Unauthenticated => client,
            Self::Bearer { server_url, .. } => {
                let origin = server_url.origin();
                let default_policy = Policy::default();
                client.redirect(Policy::custom(move |attempt| {
                    if attempt
                        .previous()
                        .first()
                        .is_some_and(|url| url.origin() == origin)
                    {
                        attempt.error("authenticated RUA requests do not follow redirects")
                    } else {
                        default_policy.redirect(attempt)
                    }
                }))
            }
        }
    }

    pub(crate) fn request(&self, client: &Client, method: Method, url: Url) -> RequestBuilder {
        match self {
            Self::Bearer { server_url, header } if url.origin() == server_url.origin() => client
                .request(method, url)
                .header(AUTHORIZATION, header.clone()),
            _ => client.request(method, url),
        }
    }
}
