//! What the protocols that mirror package repositories by path (apt, rpm, apk, arch, freebsd, cran,
//! cpan, galaxy) share: a repository's place below the cache ([`RepoPath`]), its upstream root and
//! ordered mirrors ([`Upstreams`]), the allowlist of paths below it ([`Pattern`]), the one spelling
//! a request path is keyed by ([`path`]), and which repository a request is for, by its own path
//! or, for a request naming an upstream's host (a client using the cache as its proxy), by that
//! upstream's path ([`find`]). No I/O, like the protocols themselves.

pub mod path;
mod pattern;
mod repo;

pub use pattern::Pattern;
pub use repo::{Mirrored, RepoPath, Upstream, Upstreams, check, find};
