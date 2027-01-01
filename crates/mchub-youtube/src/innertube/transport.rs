//! How requests to `www.youtube.com` leave the process. The engine only knows [`Transport`], so
//! tests can put a scripted YouTube behind it.

use crate::error::YouTubeError;
use crate::util::read_body_limited;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::FutureExt;
use http::header::SET_COOKIE;
use serde_json::Value;
use std::fmt;

/// One request. A JSON `body` makes it a POST.
#[derive(Clone)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<Value>,
    /// Largest answer accepted.
    pub limit: usize,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers = self.headers.iter().map(|(name, value)| match *name {
            "Cookie" | "Authorization" => (*name, "(hidden)"),
            _ => (*name, value.as_str()),
        });
        f.debug_struct("HttpRequest")
            .field("url", &self.url)
            .field("headers", &headers.collect::<Vec<_>>())
            .field("body", &self.body)
            .field("limit", &self.limit)
            .finish()
    }
}

/// An answer, whatever its status.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Bytes,
    /// The `Set-Cookie` headers.
    pub set_cookies: Vec<String>,
}

impl fmt::Debug for HttpReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpReply")
            .field("status", &self.status)
            .field("body", &self.body)
            .field("set_cookies", &self.set_cookies.len())
            .finish()
    }
}

pub trait Transport: Send + Sync + 'static {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>>;
}

/// The real thing: reqwest behind the egress rules of [`crate::egress`].
pub struct HttpTransport(pub reqwest::Client);

impl Transport for HttpTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
        let mut req = match &request.body {
            Some(body) => self.0.post(&request.url).json(body),
            None => self.0.get(&request.url),
        };
        for (name, value) in request.headers {
            req = req.header(name, value);
        }
        async move {
            let resp = req.send().await?;
            let set_cookies = resp
                .headers()
                .get_all(SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok().map(String::from))
                .collect();
            Ok(HttpReply {
                status: resp.status().as_u16(),
                body: read_body_limited(resp, request.limit).await?,
                set_cookies,
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_what_signs_a_request_in() {
        let request = HttpRequest {
            url: "https://www.youtube.com/".into(),
            headers: vec![
                ("Cookie", "SAPISID=secret".into()),
                ("Authorization", "SAPISIDHASH 1_secret".into()),
                ("Origin", "https://www.youtube.com".into()),
            ],
            body: None,
            limit: 1,
        };
        let reply = HttpReply {
            status: 200,
            set_cookies: vec!["SIDCC=secret".into()],
            ..Default::default()
        };
        let text = format!("{request:?} {reply:?}");
        assert!(
            text.contains("Origin") && !text.contains("secret"),
            "{text}"
        );
    }
}
