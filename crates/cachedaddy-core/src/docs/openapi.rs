//! `/openapi.json`, `OpenAPI` 3.1: generated from what the code serves, never written by hand. A
//! client listener's describes its host's caches in summary (each cache's paths, from its
//! protocol's [`cachedaddy_api::Protocol::describe`]); the admin listener's describes the admin
//! API, from its route table ([`crate::admin::ROUTES`]) and the schemas of its answers
//! ([`super::schema`]).

use cachedaddy_api::Method;
use serde_json::{Map, Value, json};

use super::{Access, REPOSITORY, View, schema};
use crate::admin::{AdminMethod, Answer, GUARD_ANSWERS, ROUTES};

/// The version of the documents themselves, not of the software (`OpenAPI`'s `info.version`): a
/// listener never says which release it runs.
const DOCUMENT_VERSION: &str = "1";

/// The `OpenAPI` version written.
const OPENAPI: &str = "3.1.0";

/// The licence of the project, which the documents name.
fn licence() -> Value {
    json!({ "name": "MIT", "identifier": "MIT" })
}

/// The security schemes every credential the core reads fits (design.md, *Credentials*).
fn security_schemes() -> Value {
    json!({
        "basic": {
            "type": "http",
            "scheme": "basic",
            "description": "a user name and a password or token; a token alone as the password \
                            (any user name) or as the user name (no password)",
        },
        "bearer": {
            "type": "http",
            "scheme": "bearer",
            "description": "a token; cargo sends its token with no scheme word, which is read \
                            the same",
        },
    })
}

/// Either credential.
fn credentials() -> Value {
    json!([{ "basic": [] }, { "bearer": [] }])
}

fn method_name(method: Method) -> &'static str {
    match method {
        Method::Get => "get",
        Method::Head => "head",
        Method::Post => "post",
        Method::Put => "put",
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the document's parts in its own order, read in one place"
)]
/// The `OpenAPI` document of `view`: the host's caches, each a tag, with the paths each answers
/// below its prefix, and the documents this host serves about itself.
#[must_use]
pub fn client_openapi(view: &View) -> Value {
    let origin = view.origin();
    let mut tags = Vec::new();
    let mut paths = Map::new();
    let mut secured = false;
    for shown in &view.caches {
        let (base, _) = shown.bases(&view.scheme, &view.authority);
        let description = shown.describe(&base);
        let name = shown.route.name.as_str();
        let access = match shown.access {
            Access::Open => "No credentials needed.",
            Access::Anonymous => {
                "Credentials needed, but not from your address: either scheme, or none."
            }
            Access::Credentials => "Credentials needed: either scheme.",
        };
        let mut tag = json!({
            "name": name,
            "description": format!(
                "The {} cache at `{}/`. {access}",
                description.title,
                base.url(),
            ),
        });
        if !description.reference.is_empty() {
            tag["externalDocs"] = json!({
                "description": format!("{}: layout, freshness and every client's settings", description.title),
                "url": format!("{REPOSITORY}/blob/main/docs/design.md#{}", description.reference),
            });
        }
        tags.push(tag);
        let security = match shown.access {
            Access::Open => None,
            Access::Anonymous => Some(json!([{ "basic": [] }, { "bearer": [] }, {}])),
            Access::Credentials => Some(credentials()),
        };
        secured |= security.is_some();
        for (index, path) in description.paths.iter().enumerate() {
            let template = format!("{}{}", base.prefix(), path.path);
            let parameters: Vec<Value> = path
                .parameters()
                .into_iter()
                .map(|parameter| {
                    json!({
                        "name": parameter,
                        "in": "path",
                        "required": true,
                        "schema": { "type": "string" },
                    })
                })
                .collect();
            let Value::Object(item) = paths.entry(template).or_insert_with(|| json!({})) else {
                continue;
            };
            for method in path.methods {
                let verb = method_name(*method);
                let mut operation = json!({
                    "tags": [name],
                    "summary": path.summary,
                    "operationId": format!("{name}-{index}-{verb}"),
                    "responses": {
                        "200": { "description": "the object, from the cache or fetched upstream now" },
                        "404": { "description": "not here, or a path the cache does not serve" },
                        "default": { "description": "an error, worded as the ecosystem's clients read errors" },
                    },
                });
                if !parameters.is_empty() {
                    operation["parameters"] = Value::Array(parameters.clone());
                }
                if let Some(security) = &security {
                    operation["security"] = security.clone();
                    operation["responses"]["401"] = json!({
                        "description": "credentials needed, or refused (with a `Basic` challenge)"
                    });
                }
                item.insert(verb.to_owned(), operation);
            }
        }
    }
    let documents = [
        (
            "/llms.txt",
            view.docs.llms_txt,
            "This host's caches and their clients' settings, for people and agents (llmstxt.org)",
            "text/markdown",
        ),
        (
            "/openapi.json",
            view.docs.openapi,
            "This document",
            "application/json",
        ),
        (
            "/openapi",
            view.docs.openapi,
            "This document as a page",
            "text/html",
        ),
    ];
    let mut any = false;
    for (path, on, summary, content) in documents {
        if !on || paths.contains_key(path) {
            continue;
        }
        any = true;
        let operation = json!({
            "tags": ["documents"],
            "summary": summary,
            "operationId": format!("document{}", path.replace(['/', '.'], "-")),
            "responses": {
                "200": {
                    "description": "the document, for the caches the request may use",
                    "content": { content: {} },
                },
                "401": { "description": "every cache here needs credentials, or the ones sent were refused" },
                "403": { "description": "the address may use no cache on this host" },
            },
        });
        paths.insert(path.to_owned(), json!({ "get": operation }));
    }
    if any {
        tags.push(json!({
            "name": "documents",
            "description": "What this host serves, described from its configuration.",
        }));
    }
    let mut document = json!({
        "openapi": OPENAPI,
        "info": {
            "title": format!("cachedaddy at {}", view.authority),
            "version": DOCUMENT_VERSION,
            "summary": "A read-through caching proxy for CI/CD",
            "description": format!(
                "The caches on this host, in summary: each cache is a tag, with the paths its \
                 ecosystem's clients ask for below its prefix. Clients need no change but the \
                 cache's URL; `/llms.txt` gives each client's setting.{}",
                if view.withheld {
                    " More caches on this host need credentials: ask with them to see those too."
                } else {
                    ""
                }
            ),
            "license": licence(),
        },
        "servers": [{ "url": origin }],
        "tags": tags,
        "paths": paths,
        "externalDocs": {
            "description": "cachedaddy",
            "url": REPOSITORY,
        },
    });
    if secured {
        document["components"] = json!({ "securitySchemes": security_schemes() });
    }
    document
}

/// The admin API's `OpenAPI` document; `auth` says whether `[admin] auth` guards it.
#[must_use]
pub fn admin_openapi(auth: bool) -> Value {
    let mut paths = Map::new();
    for route in &ROUTES {
        let mut responses = Map::new();
        let answers = route
            .answers
            .iter()
            .chain(GUARD_ANSWERS.iter().filter(|_| auth && route.guarded));
        for (status, meaning, body) in answers {
            let key = status.to_string();
            if responses.contains_key(&key) {
                // A status the endpoint answers itself and the guard too (503): one entry.
                continue;
            }
            let content = match body {
                Answer::Text => json!({ "text/plain": { "schema": { "type": "string" } } }),
                Answer::Metrics => {
                    json!({ "text/plain; version=0.0.4": { "schema": { "type": "string" } } })
                }
                Answer::Json(name) => {
                    json!({ "application/json": { "schema": { "$ref": format!("#/components/schemas/{name}") } } })
                }
                Answer::Either(one, other) => json!({ "application/json": { "schema": { "oneOf": [
                    { "$ref": format!("#/components/schemas/{one}") },
                    { "$ref": format!("#/components/schemas/{other}") },
                ] } } }),
                Answer::Spec => json!({ "application/json": { "schema": { "type": "object" } } }),
                Answer::Html => json!({ "text/html": { "schema": { "type": "string" } } }),
            };
            responses.insert(key, json!({ "description": meaning, "content": content }));
        }
        let parameters: Vec<Value> = route
            .parameters
            .iter()
            .filter_map(|name| {
                let (description, schema) = schema::parameter(name)?;
                let required = route.method == AdminMethod::Post;
                Some(json!({
                    "name": name,
                    "in": "query",
                    "required": required,
                    "description": description,
                    "schema": schema,
                }))
            })
            .collect();
        let verb = match route.method {
            AdminMethod::Get => "get",
            AdminMethod::Post => "post",
        };
        let mut operation = json!({
            "summary": route.summary,
            "operationId": route.path.trim_start_matches('/').replace(['/', '.'], "-"),
            "tags": [if route.guarded { "admin" } else { "probes" }],
            "responses": responses,
        });
        if !parameters.is_empty() {
            operation["parameters"] = Value::Array(parameters);
        }
        if route.guarded && auth {
            operation["security"] = credentials();
        }
        paths.insert(route.path.to_owned(), json!({ verb: operation }));
    }
    let mut components = json!({ "schemas": schema::schemas() });
    if auth {
        components["securitySchemes"] = security_schemes();
    }
    json!({
        "openapi": OPENAPI,
        "info": {
            "title": "cachedaddy admin API",
            "version": DOCUMENT_VERSION,
            "summary": "Probes, metrics, the stats history and purges",
            "description": format!(
                "The admin listener: local by default and behind `[admin] allow`. {}",
                if auth {
                    "`[admin] auth` guards every endpoint but the probes."
                } else {
                    "Without `[admin] auth`, `allow` alone guards it, and `/purge` is refused."
                }
            ),
            "license": licence(),
        },
        "tags": [
            { "name": "probes", "description": "Health, for the kubelet and systemd; never behind credentials." },
            { "name": "admin", "description": "Metrics, the stats history, purges and this document." },
        ],
        "paths": paths,
        "components": components,
        "externalDocs": {
            "description": "cachedaddy",
            "url": format!("{REPOSITORY}/blob/main/docs/design.md#observability"),
        },
    })
}
