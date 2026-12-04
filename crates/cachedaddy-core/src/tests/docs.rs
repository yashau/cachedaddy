//! The documents a host serves about itself (`/llms.txt`, `/openapi.json`, `/openapi`) on a
//! client listener, and the admin API's on the admin listener: which caches each request sees
//! (allowlists, credentials, `anonymous_from`), the fall-through to a cache that owns the path,
//! `[docs]`, and the admin document following the admin listener's own routes.

use std::sync::Arc;
use std::time::Duration;

use cachedaddy_api::{
    ApiPath, CacheKey, Class, ClientBase, ClientSetting, Description, Error, HumanDuration, Plan,
    Protocol, Request, Result,
};

use super::{PlanStub, Token, admin, local, prefixes, route, send, with_headers};
use crate::settings::{AuthFailures, Docs, Listener};
use crate::{Inherited, Metrics, Route, RouteTable, Server, Spec};

/// A protocol that answers only below `/pkg/`, and describes itself.
#[derive(Debug)]
struct Described;

impl Protocol for Described {
    fn classify(&self, request: &Request) -> Result<Plan> {
        if !request.path.starts_with("/pkg/") {
            return Err(Error::NotFound);
        }
        Ok(Plan {
            key: CacheKey::new(&request.path),
            class: Class::Immutable,
            upstreams: Vec::new(),
            expected_digest: None,
            rewrite: false,
            group: None,
            fresh_after: Vec::new(),
        })
    }

    fn describe(&self, base: &ClientBase) -> Description {
        Description {
            title: "test registry".to_owned(),
            reference: "npm",
            clients: vec![ClientSetting::new(
                "tool",
                format!("TOOL_URL={}/", base.url()),
            )],
            credentials: vec![ClientSetting::in_file(
                "tool",
                ".toolrc",
                format!("//{}/:token=$TOKEN", base.host_path()),
            )],
            paths: vec![ApiPath::read("/pkg/{name}", "A package")],
        }
    }
}

fn cache(name: &str, prefix: &str) -> Route {
    let mut route = route(name, &["docs.example.org", "alias.example.org"], prefix);
    route.protocol = Arc::new(Described);
    route
}

/// On `docs.example.org`: an open cache, one only for the documentation network, one that
/// needs credentials, one that needs them but not from the documentation network; and a host
/// whose one cache needs credentials.
fn caches() -> Vec<Route> {
    let open = cache("open", "/open");
    let mut members = cache("members", "/members");
    members.allow = prefixes(&["192.0.2.0/24"]);
    let mut private = cache("private", "/private");
    private.auth = vec![("token".to_owned(), Arc::new(Token))];
    let mut lab = cache("lab", "/lab");
    lab.auth = vec![("token".to_owned(), Arc::new(Token))];
    lab.anonymous_from = prefixes(&["192.0.2.0/24"]);
    let mut locked = route("locked", &["locked.example.org"], "/");
    locked.protocol = Arc::new(Described);
    locked.auth = vec![("token".to_owned(), Arc::new(Token))];
    // A cache at the root that answers every path, the documents' included.
    let owner = route("owner", &["owner.example.org"], "/");
    vec![open, members, private, lab, locked, owner]
}

async fn start(docs: Docs, failures: Option<AuthFailures>) -> (Server, std::net::SocketAddr) {
    let mut listener = Listener::new(local());
    // Clients are placed with `X-Forwarded-For`.
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    if let Some(failures) = failures {
        listener.auth_failures = failures;
    }
    let server = Server::start(
        Spec {
            listeners: vec![listener],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(caches()).unwrap().with_docs(docs),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .await
    .unwrap();
    let address = server.addresses().await[0];
    (server, address)
}

/// A request from `client`, with `headers`.
fn from(client: &str, host: &str, path: &str, headers: &str) -> Vec<u8> {
    with_headers(
        host,
        path,
        &format!("X-Forwarded-For: {client}\r\n{headers}"),
    )
}

const OUTSIDE: &str = "198.51.100.7";
const MEMBER: &str = "192.0.2.7";
const GOOD: &str = "Authorization: Bearer good\r\n";
const WRONG: &str = "Authorization: Bearer wrong\r\n";

#[tokio::test]
async fn each_request_sees_the_caches_it_may_use() {
    let (_server, address) = start(Docs::default(), None).await;
    // From outside, without credentials: the open cache only, and word of more.
    let reply = send(address, &from(OUTSIDE, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(
        reply.head.contains("content-type: text/markdown"),
        "{reply:?}"
    );
    assert!(
        reply.head.contains("cache-control: private, no-cache"),
        "{reply:?}"
    );
    assert!(
        reply.body.starts_with("# cachedaddy at docs.example.org\n"),
        "{reply:?}"
    );
    assert!(
        reply
            .body
            .contains("- **open**: test registry, at `http://docs.example.org/open/`")
    );
    assert!(
        reply
            .body
            .contains("`TOOL_URL=http://docs.example.org/open/`")
    );
    assert!(
        reply
            .body
            .contains("Also answers as `http://alias.example.org/open/`")
    );
    for hidden in ["**members**", "**private**", "**lab**", "locked"] {
        assert!(!reply.body.contains(hidden), "{hidden}: {reply:?}");
    }
    assert!(
        reply
            .body
            .contains("More caches on this host need credentials")
    );
    // From the documentation network: the members' cache too, and the lab without credentials.
    let reply = send(address, &from(MEMBER, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(reply.body.contains("**members**"), "{reply:?}");
    assert!(reply.body.contains("**lab**"), "{reply:?}");
    assert!(
        reply.body.contains("none needed from your address"),
        "{reply:?}"
    );
    assert!(!reply.body.contains("**private**"), "{reply:?}");
    // No address prefix is ever named.
    assert!(!reply.body.contains("192.0.2"), "{reply:?}");
    // With credentials: every cache that takes them, and how to send them.
    let reply = send(
        address,
        &from(OUTSIDE, "docs.example.org", "/llms.txt", GOOD),
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(reply.body.contains("**private**"), "{reply:?}");
    assert!(reply.body.contains("**lab**"), "{reply:?}");
    assert!(reply.body.contains("some networks need none"), "{reply:?}");
    assert!(
        reply
            .body
            .contains("`//docs.example.org/private/:token=$TOKEN`"),
        "{reply:?}"
    );
    assert!(!reply.body.contains("**members**"), "{reply:?}");
    assert!(!reply.body.contains("More caches"), "{reply:?}");
    // The OpenAPI document shows the same caches, the private one behind credentials.
    let reply = send(
        address,
        &from(OUTSIDE, "docs.example.org", "/openapi.json", GOOD),
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let spec: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(spec["openapi"], "3.1.0");
    assert_eq!(spec["servers"][0]["url"], "http://docs.example.org");
    let private = &spec["paths"]["/private/pkg/{name}"]["get"];
    assert_eq!(
        private["security"],
        serde_json::json!([{ "basic": [] }, { "bearer": [] }])
    );
    assert!(spec["paths"]["/open/pkg/{name}"]["get"]["security"].is_null());
    assert!(spec["paths"]["/members/pkg/{name}"].is_null(), "{spec}");
    assert!(spec["paths"]["/llms.txt"]["get"].is_object(), "{spec}");
    // The page renders the same document, with no script.
    let reply = send(address, &from(OUTSIDE, "docs.example.org", "/openapi", "")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(reply.head.contains("content-type: text/html"), "{reply:?}");
    assert!(
        reply
            .head
            .contains("content-security-policy: default-src 'none'"),
        "{reply:?}"
    );
    assert!(
        reply.body.contains("<code>/open/pkg/{name}</code>"),
        "{reply:?}"
    );
    assert!(!reply.body.contains("<script"), "{reply:?}");
}

#[tokio::test]
async fn a_host_whose_caches_all_need_credentials_needs_them_for_its_documents() {
    let (_server, address) = start(
        Docs::default(),
        Some(AuthFailures {
            max: 2,
            per: HumanDuration(Duration::from_hours(1)),
        }),
    )
    .await;
    for path in ["/llms.txt", "/openapi.json", "/openapi"] {
        let reply = send(address, &from(OUTSIDE, "locked.example.org", path, "")).await;
        assert_eq!(reply.status, 401, "{path}: {reply:?}");
        assert!(
            reply
                .head
                .contains("www-authenticate: basic realm=\"cachedaddy\""),
            "{reply:?}"
        );
        assert!(!reply.body.contains("locked"), "{reply:?}");
    }
    let reply = send(
        address,
        &from(OUTSIDE, "locked.example.org", "/llms.txt", GOOD),
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(reply.body.contains("**locked**"), "{reply:?}");
    // Refused credentials count as a cache's do, and past the limit wait unchecked.
    for _ in 0..2 {
        let reply = send(
            address,
            &from(OUTSIDE, "locked.example.org", "/llms.txt", WRONG),
        )
        .await;
        assert_eq!(reply.status, 401, "{reply:?}");
    }
    let reply = send(
        address,
        &from(OUTSIDE, "locked.example.org", "/llms.txt", GOOD),
    )
    .await;
    assert_eq!(reply.status, 429, "{reply:?}");
    // A wrong credential is refused even where open caches would show, as a cache refuses it.
    let reply = send(
        address,
        &from(MEMBER, "docs.example.org", "/llms.txt", WRONG),
    )
    .await;
    assert_eq!(reply.status, 401, "{reply:?}");
}

#[tokio::test]
async fn an_address_no_cache_takes_is_refused() {
    let mut only = cache("only", "/only");
    only.allow = prefixes(&["192.0.2.0/24"]);
    let mut listener = Listener::new(local());
    listener.trusted_proxies = prefixes(&["127.0.0.0/8"]);
    let server = Server::start(
        Spec {
            listeners: vec![listener],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(vec![only]).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .await
    .unwrap();
    let address = server.addresses().await[0];
    let reply = send(address, &from(OUTSIDE, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 403, "{reply:?}");
    assert!(!reply.body.contains("only"), "{reply:?}");
    let reply = send(address, &from(MEMBER, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
}

#[tokio::test]
async fn a_cache_that_answers_the_path_keeps_it_and_docs_turn_each_off() {
    let (_server, address) = start(Docs::default(), None).await;
    // The cache at the root of owner.example.org answers every path: the request is its.
    let reply = send(
        address,
        &from(OUTSIDE, "owner.example.org", "/llms.txt", ""),
    )
    .await;
    assert_eq!(reply.status, 501, "{reply:?}");
    assert!(reply.body.contains("cache: owner\n"), "{reply:?}");
    // A host no cache names has no documents.
    let reply = send(
        address,
        &from(OUTSIDE, "nobody.example.org", "/llms.txt", ""),
    )
    .await;
    assert_eq!(reply.status, 404, "{reply:?}");
    // A write is never a document.
    let raw = format!(
        "POST /llms.txt HTTP/1.1\r\nHost: docs.example.org\r\nContent-Length: 0\r\n\
         X-Forwarded-For: {OUTSIDE}\r\nConnection: close\r\n\r\n"
    );
    assert_eq!(send(address, raw.as_bytes()).await.status, 404);

    let (_server, address) = start(
        Docs {
            llms_txt: false,
            openapi: true,
        },
        None,
    )
    .await;
    let reply = send(address, &from(OUTSIDE, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    let reply = send(
        address,
        &from(OUTSIDE, "docs.example.org", "/openapi.json", ""),
    )
    .await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let spec: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert!(spec["paths"]["/llms.txt"].is_null(), "{spec}");
    let (_server, address) = start(
        Docs {
            llms_txt: true,
            openapi: false,
        },
        None,
    )
    .await;
    for path in ["/openapi.json", "/openapi"] {
        let reply = send(address, &from(OUTSIDE, "docs.example.org", path, "")).await;
        assert_eq!(reply.status, 404, "{path}: {reply:?}");
    }
    let reply = send(address, &from(OUTSIDE, "docs.example.org", "/llms.txt", "")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(!reply.body.contains("openapi"), "{reply:?}");
}

#[tokio::test]
async fn the_admin_document_follows_the_admin_routes() {
    let (server, _) = start(Docs::default(), None).await;
    let admin = server.admin_address();
    let reply = send(admin, &super::get("localhost", "/openapi.json")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    let spec: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    let documented: Vec<&String> = spec["paths"].as_object().unwrap().keys().collect();
    let mut routes: Vec<&str> = crate::admin::ROUTES.iter().map(|r| r.path).collect();
    routes.sort_unstable();
    assert_eq!(documented, routes);
    // Every documented path is served (none is the listener's 404), by its documented method.
    for (path, item) in spec["paths"].as_object().unwrap() {
        let method = item
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .to_uppercase();
        let raw = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let reply = send(admin, raw.as_bytes()).await;
        assert!(
            !reply
                .body
                .starts_with("not found: the admin listener serves"),
            "{path}: {reply:?}"
        );
        assert_ne!(reply.status, 405, "{path}: {reply:?}");
    }
    let reply = send(admin, &super::get("localhost", "/openapi")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(reply.body.contains("<code>/stats/top</code>"), "{reply:?}");
    let reply = send(admin, &super::get("localhost", "/nope")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert!(reply.body.contains("/openapi.json"), "{reply:?}");

    let (server, _) = start(
        Docs {
            llms_txt: true,
            openapi: false,
        },
        None,
    )
    .await;
    let reply = send(
        server.admin_address(),
        &super::get("localhost", "/openapi.json"),
    )
    .await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert!(!reply.body.contains("/openapi"), "{reply:?}");
}

#[tokio::test]
async fn a_listener_describes_only_its_own_caches() {
    let other = std::net::SocketAddr::from(([127, 0, 0, 2], 0));
    // `open` on the second listener only; `locked`, the one cache of its host, too.
    let routes = caches()
        .into_iter()
        .map(|mut route| {
            if matches!(route.name.as_str(), "open" | "locked") {
                route.listeners = Some(vec![other]);
            }
            route
        })
        .collect();
    let server = Server::start(
        Spec {
            listeners: vec![Listener::new(local()), Listener::new(other)],
            admin: admin(),
            admin_auth: Vec::new(),
            routes: RouteTable::new(routes).unwrap(),
            certificates: crate::Certificates::new(),
        },
        Arc::new(PlanStub),
        Arc::new(Metrics::new().unwrap()),
        Inherited::default(),
    )
    .await
    .unwrap();
    let bound = server.addresses().await;
    let (first, second) = (bound[0], bound[1]);
    let get = |host: &str, path: &str| from(OUTSIDE, host, path, GOOD);
    let shown = send(second, &get("docs.example.org", "/llms.txt")).await;
    assert!(shown.body.contains("- **open**: "), "{shown:?}");
    let hidden = send(first, &get("docs.example.org", "/llms.txt")).await;
    assert_eq!(hidden.status, 200, "{hidden:?}");
    assert!(!hidden.body.contains("**open**"), "{hidden:?}");
    assert!(hidden.body.contains("- **private**: "), "{hidden:?}");
    let openapi = send(first, &get("docs.example.org", "/openapi.json")).await;
    assert_eq!(openapi.status, 200, "{openapi:?}");
    assert!(!openapi.body.contains("/open/"), "{openapi:?}");
    // A host whose caches are all elsewhere has no documents here: the 404 of an unknown host.
    let reply = send(first, &get("locked.example.org", "/llms.txt")).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert_eq!(
        reply.body,
        "not found: no cache answers at locked.example.org/llms.txt\n"
    );
    let reply = send(second, &get("locked.example.org", "/llms.txt")).await;
    assert_eq!(reply.status, 200, "{reply:?}");
}
