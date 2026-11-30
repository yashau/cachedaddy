//! A fake acme-dns, in process: accounts, `/update` checked as acme-dns checks it (the user and
//! key, a 43-character value of base64url), and the last two values of each account kept.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::Account;

#[derive(Debug, Default)]
struct State {
    /// Accounts by subdomain: the user, the key, and the last two values.
    accounts: HashMap<String, (String, String, VecDeque<String>)>,
    /// Subdomains by fulldomain.
    fulldomains: HashMap<String, String>,
}

/// A running fake.
#[derive(Debug)]
pub struct FakeAcmeDns {
    /// Its API, as `server`.
    pub server: String,
    state: Arc<Mutex<State>>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Drop for FakeAcmeDns {
    fn drop(&mut self) {
        self.go_away();
    }
}

fn answer(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

impl FakeAcmeDns {
    /// Starts a fake with no accounts.
    pub async fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let fake = Self {
            server: format!("http://{address}"),
            state: Arc::clone(&state),
            tasks: Arc::clone(&tasks),
        };
        let connections = Arc::clone(&tasks);
        let accept = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    continue;
                };
                let state = Arc::clone(&state);
                let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(handle(&state, request).await) }
                });
                let connection = tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
                connections
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(connection);
            }
        });
        tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(accept);
        fake
    }

    /// Registers an account whose fulldomain is `fulldomain` (without its dot), as `/register`
    /// would, and returns it.
    pub fn register(&self, fulldomain: &str) -> Account {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let n = state.accounts.len();
        let subdomain = format!("{n:08}-0000-4000-8000-000000000000");
        let username = format!("user-{n}");
        let password = format!("key-{n}-{}", "k".repeat(30));
        state.accounts.insert(
            subdomain.clone(),
            (username.clone(), password.clone(), VecDeque::new()),
        );
        state
            .fulldomains
            .insert(fulldomain.to_owned(), subdomain.clone());
        Account {
            fulldomain: fulldomain.to_owned(),
            subdomain,
            username,
            password: cachedaddy_api::Secret::new(password),
        }
    }

    /// The values served at `fulldomain` (with or without its dot).
    pub fn values(&self, fulldomain: &str) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .fulldomains
            .get(fulldomain.trim_end_matches('.'))
            .and_then(|subdomain| state.accounts.get(subdomain))
            .map_or_else(Vec::new, |(_, _, values)| values.iter().cloned().collect())
    }

    /// Stops answering.
    pub fn go_away(&self) {
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }
}

async fn handle(state: &Mutex<State>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .map_or_else(|_| Bytes::new(), http_body_util::Collected::to_bytes);
    if parts.method != Method::POST || parts.uri.path() != "/update" {
        return answer(StatusCode::NOT_FOUND, &json!({"error": "not found"}));
    }
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    let Ok(update) = serde_json::from_slice::<Value>(&body) else {
        return answer(
            StatusCode::BAD_REQUEST,
            &json!({"error": "malformed_json_payload"}),
        );
    };
    let subdomain = update["subdomain"].as_str().unwrap_or("");
    let txt = update["txt"].as_str().unwrap_or("");
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some((user, key, values)) = state.accounts.get_mut(subdomain) else {
        return answer(StatusCode::UNAUTHORIZED, &json!({"error": "forbidden"}));
    };
    if *user != header("X-Api-User") || *key != header("X-Api-Key") {
        return answer(StatusCode::UNAUTHORIZED, &json!({"error": "forbidden"}));
    }
    if txt.len() != 43
        || !txt
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return answer(StatusCode::BAD_REQUEST, &json!({"error": "bad_txt"}));
    }
    values.push_back(txt.to_owned());
    while values.len() > 2 {
        values.pop_front();
    }
    answer(StatusCode::OK, &json!({"txt": txt}))
}
