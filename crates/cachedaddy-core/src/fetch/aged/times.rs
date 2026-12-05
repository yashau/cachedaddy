//! Release times: read from a listing's document, with the further documents the protocol
//! asks for fetched as it asks.

use std::sync::Arc;
use std::time::SystemTime;

use cachedaddy_api::{Class, Document, Error, Released, Request, Result, Sourced};

use super::{MAX_ROUNDS, MAX_SOURCES, Read, SOURCES_AT_ONCE, bad_times, cacheable, source_request};
use crate::fetch::{Inner, Lookup};
use crate::handler::Response;
use crate::route::Route;

impl Inner {
    /// The release times in `document` (the document `base` asks for), with the further
    /// documents the protocol asks for fetched as it asks; or the answer the client gets when
    /// they cannot be read.
    pub(super) async fn release_times(
        self: &Arc<Self>,
        route: &Arc<Route>,
        base: &Request,
        document: Document,
        cutoff: SystemTime,
    ) -> Result<std::result::Result<(Vec<(String, Released)>, Vec<Sourced>), Response>> {
        let mut sources: Vec<Sourced> = Vec::new();
        let mut held_room = Vec::new();
        for _ in 0..MAX_ROUNDS {
            let protocol = Arc::clone(&route.protocol);
            let request = base.clone();
            let doc = document.clone();
            let known = sources.clone();
            let size = doc.body.len() as u64;
            let read = self
                .heavy
                .run(size, move || {
                    protocol.release_times(&request, &doc, &known, cutoff)
                })
                .await
                .map_err(|error| {
                    Error::Other(format!("reading release times failed: {error}").into())
                })?;
            let releases = match read {
                Ok(releases) => releases,
                Err(error) => return Ok(Err(bad_times(&base.path, &error.to_string()))),
            };
            if releases.more.is_empty() {
                return Ok(Ok((releases.versions, sources)));
            }
            if sources.len() + releases.more.len() > MAX_SOURCES {
                return Ok(Err(bad_times(
                    &base.path,
                    &format!("they need more than {MAX_SOURCES} further documents"),
                )));
            }
            for batch in releases.more.chunks(SOURCES_AT_ONCE) {
                let mut tasks = tokio::task::JoinSet::new();
                for (index, source) in batch.iter().enumerate() {
                    let inner = Arc::clone(self);
                    let route = Arc::clone(route);
                    let request = source_request(base, source);
                    tasks.spawn(async move { (index, inner.source(&route, request).await) });
                }
                let mut found: Vec<Option<Result<Option<Read>>>> =
                    (0..batch.len()).map(|_| None).collect();
                while let Some(joined) = tasks.join_next().await {
                    let (index, result) = joined.map_err(|error| {
                        Error::Other(
                            format!("fetching a release time source failed: {error}").into(),
                        )
                    })?;
                    found[index] = Some(result);
                }
                for (source, result) in batch.iter().zip(found) {
                    match result.unwrap_or(Ok(None)) {
                        Ok(Some(read)) => {
                            held_room.extend(read.held);
                            sources.push(Sourced {
                                source: source.clone(),
                                document: Some(read.document),
                            });
                        }
                        Ok(None) => sources.push(Sourced {
                            source: source.clone(),
                            document: None,
                        }),
                        Err(Error::Invalid(why)) => {
                            return Ok(Err(bad_times(&source.path, &why)));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(Err(bad_times(
            &base.path,
            &format!("they need more than {MAX_ROUNDS} rounds of further documents"),
        )))
    }

    /// A further document for release times: served to the fetcher, read whole; `None` when
    /// upstream does not have it. [`Error::Invalid`] when it cannot be had otherwise. One whose
    /// own path is in another document ([`Class::Dependent`]: a `NuGet` package's registration,
    /// whose URL the feed's service index gives) is planned from that one first; a document
    /// that names none is as one upstream does not have.
    async fn source(self: Arc<Self>, route: &Arc<Route>, request: Request) -> Result<Option<Read>> {
        let plan = route.protocol.classify(&request)?;
        let plan = if plan.class == Class::Dependent {
            match self.resolve(route, &request).await {
                Ok(Ok(plan)) => plan,
                Ok(Err(answer)) => {
                    return Err(Error::Invalid(format!(
                        "the document it depends on was answered {}",
                        answer.status()
                    )));
                }
                Err(Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            plan
        };
        cacheable(&request, &plan)?;
        let path = request.path.clone();
        let response = Arc::clone(&self)
            .cached(
                Arc::clone(route),
                request,
                plan,
                Lookup::For("release_time"),
            )
            .await?;
        match self.read(&path, response).await {
            Ok(Ok((document, held))) => Ok(Some(Read { document, held })),
            Ok(Err(answer)) => Err(Error::Invalid(format!(
                "it was answered {}",
                answer.status()
            ))),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
