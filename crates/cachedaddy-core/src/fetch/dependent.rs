//! Requests planned from another document of their cache ([`Class::Dependent`]): a Composer
//! dist mirror's archive, whose origin is in its package's metadata. The document is served to
//! the fetcher as to any client (looked up, coalesced, revalidated, stale on upstream failure),
//! read whole within the memory cap, and handed to [`cachedaddy_api::Protocol::resolve`] on a
//! blocking-task pool; the plan it makes is then served as if the request had been classified so.
//! A dependency out of reach (not found, refused, failed with nothing cached) answers the client,
//! unless the protocol has a plan without it ([`cachedaddy_api::Protocol::unresolved`]).

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use cachedaddy_api::{Class, Document, Error, Headers, Method, Plan, Request, Result};
use http::{StatusCode, header};
use http_body_util::BodyExt as _;

use super::memory::Reservation;
use super::{Inner, Lookup, REWRITE_FACTOR, plain, with_outcome};
use crate::handler::Response;
use crate::route::Route;

/// A plan, or the answer a client gets instead of one.
type Resolved<T> = Result<std::result::Result<T, Response>>;

/// A protocol broke the contract of [`Class::Dependent`]: answered 500 and logged.
fn broken(message: String) -> Error {
    Error::Other(message.into())
}

/// The 502 for the dependency at `path`, which `why`.
fn bad_gateway(path: &str, why: &str) -> Response {
    with_outcome(
        plain(
            StatusCode::BAD_GATEWAY,
            &format!("bad gateway: the document this request depends on, {path}, {why}"),
        ),
        "error",
        None,
    )
}

impl Inner {
    /// The plan for `request`, classified [`Class::Dependent`], from its dependency; or the
    /// answer the client gets instead (the dependency failed upstream, or cannot be read). A
    /// dependency upstream does not have, or a document that names no such object, is
    /// [`Error::NotFound`].
    pub(super) async fn resolve(
        self: &Arc<Self>,
        route: &Arc<Route>,
        request: &Request,
    ) -> Resolved<Plan> {
        let protocol = &route.protocol;
        let dependency = Request {
            method: Method::Get,
            path: protocol.dependency(request)?,
            query: None,
            headers: Headers::new(),
            base_url: request.base_url.clone(),
            body: Bytes::new(),
        };
        let plan = protocol.classify(&dependency)?;
        if !matches!(plan.class, Class::Immutable | Class::Mutable { .. }) {
            return Err(broken(format!(
                "the document {} a request depends on is classified {:?}: only a cached document \
                 may be depended on",
                dependency.path, plan.class
            )));
        }
        let path = dependency.path.clone();
        let response = Arc::clone(self)
            .cached(
                Arc::clone(route),
                dependency,
                plan,
                Lookup::For("dependency"),
            )
            .await?;
        let read = self.read(&path, response).await;
        // Out of reach: the protocol's plan without it, if it has one.
        if !matches!(read, Ok(Ok(_)))
            && let Some(plan) = protocol.unresolved(request)
        {
            if plan.class == Class::Dependent {
                return Err(broken(format!(
                    "the plan made without {path} depends on a document: only one may be \
                     depended on"
                )));
            }
            return Ok(Ok(plan));
        }
        let (document, held) = match read? {
            Ok(read) => read,
            Err(answer) => return Ok(Err(answer)),
        };
        let protocol = Arc::clone(protocol);
        let original = request.clone();
        let size = document.body.len() as u64;
        let resolved = self
            .heavy
            .run(size, move || protocol.resolve(&original, document))
            .await;
        drop(held);
        match resolved {
            Ok(Ok(plan)) if plan.class == Class::Dependent => Err(broken(format!(
                "the plan made from {path} depends on another document: only one may be \
                 depended on"
            ))),
            Ok(Ok(plan)) => Ok(Ok(plan)),
            Ok(Err(Error::Invalid(why))) => {
                Ok(Err(bad_gateway(&path, &format!("cannot be read: {why}"))))
            }
            Ok(Err(error)) => Err(error),
            Err(error) => Err(broken(format!("resolving from {path} failed: {error}"))),
        }
    }

    /// The dependency at `path`, as `response` served it, read whole within the memory cap,
    /// with the reservations that hold its room; or the answer the client gets instead.
    pub(super) async fn read(
        &self,
        path: &str,
        response: Response,
    ) -> Resolved<(Document, Vec<Reservation>)> {
        let status = response.status();
        if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Err(Error::NotFound);
        }
        // Its upstream is held: the client is told when to come back, as for the document.
        if status == StatusCode::SERVICE_UNAVAILABLE
            && let Some(retry_after) = response.headers().get(header::RETRY_AFTER)
        {
            let mut answer = plain(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!(
                    "service unavailable: the document this request depends on, {path}, is \
                     held upstream; try again later"
                ),
            );
            answer
                .headers_mut()
                .insert(header::RETRY_AFTER, retry_after.clone());
            return Ok(Err(with_outcome(answer, "error", None)));
        }
        if status != StatusCode::OK {
            return Ok(Err(bad_gateway(path, &format!("was answered {status}"))));
        }
        if let Some(coding) = response.headers().get(header::CONTENT_ENCODING) {
            let why = format!(
                "is held in a coding the cache does not decode ({})",
                coding.to_str().unwrap_or_default()
            );
            return Ok(Err(bad_gateway(path, &why)));
        }
        let (parts, mut body) = response.into_parts();
        let mut headers = Headers::new();
        for (name, value) in &parts.headers {
            if let Ok(value) = value.to_str() {
                headers.append(name.as_str(), value);
            }
        }
        // Reserved as the document grows, as a rewrite's is: three times its size.
        let mut held = Vec::new();
        let mut reserved = 0u64;
        let mut whole = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let chunk = match frame {
                Ok(frame) => match frame.into_data() {
                    Ok(chunk) => chunk,
                    Err(_) => continue,
                },
                Err(error) => {
                    let why = format!("failed as it was read: {error}");
                    return Ok(Err(bad_gateway(path, &why)));
                }
            };
            let needed = ((whole.len() + chunk.len()) as u64).saturating_mul(REWRITE_FACTOR);
            if needed > reserved {
                let Some(reservation) = self.memory.try_reserve(needed - reserved) else {
                    let message = format!(
                        "service unavailable: the document this request depends on, {path}, is \
                         too large to read within the memory cap"
                    );
                    return Ok(Err(with_outcome(
                        plain(StatusCode::SERVICE_UNAVAILABLE, &message),
                        "error",
                        None,
                    )));
                };
                held.push(reservation);
                reserved = needed;
            }
            whole.extend_from_slice(&chunk);
        }
        let document = Document {
            headers,
            body: whole.freeze(),
        };
        Ok(Ok((document, held)))
    }
}
