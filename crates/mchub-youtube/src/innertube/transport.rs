//! How requests to `www.youtube.com` leave the process. The engine only knows [`Transport`], so
//! tests can put a scripted YouTube behind it.

use crate::error::YouTubeError;
use crate::util::read_body_limited;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::Value;

/// One request. A JSON `body` makes it a POST.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<Value>,
    /// Largest answer accepted.
    pub limit: usize,
}

/// An answer, whatever its status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Bytes,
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
            Ok(HttpReply {
                status: resp.status().as_u16(),
                body: read_body_limited(resp, request.limit).await?,
            })
        }
        .boxed()
    }
}
