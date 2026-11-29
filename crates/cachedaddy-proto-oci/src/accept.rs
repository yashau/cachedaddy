//! Content negotiation for manifests by tag. A tag may name an image index, a manifest list or
//! one image's manifest, and the registry answers with what the client's `Accept` allows. Every
//! current client (containerd, dockerd, podman and skopeo, crane, oras) accepts all four types
//! below, so they share one cached answer; a client that accepts fewer gets an entry of its own,
//! fetched with its own set.

/// The manifest media types the cache negotiates, in the order it asks for them.
pub(crate) const TYPES: [(&str, &str); 4] = [
    ("oci-index", "application/vnd.oci.image.index.v1+json"),
    (
        "docker-list",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    ),
    ("oci-manifest", "application/vnd.oci.image.manifest.v1+json"),
    (
        "docker-manifest",
        "application/vnd.docker.distribution.manifest.v2+json",
    ),
];

/// The `Accept` the cache sends for a manifest fetched by digest, whose bytes the digest fixes:
/// every type it negotiates.
pub(crate) fn all() -> String {
    TYPES.map(|(_, media)| media).join(", ")
}

/// Which of [`TYPES`] a client accepts, as a mask (bit `i` for `TYPES[i]`).
fn accepted(accept: &str) -> u8 {
    let mut mask = 0;
    for item in accept.split(',') {
        let mut params = item.split(';');
        let media = params.next().unwrap_or("").trim().to_ascii_lowercase();
        // `q=0` means "not acceptable" (RFC 9110, 12.4.2).
        let refused = params.any(|param| {
            let param = param.trim();
            param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
                .and_then(|q| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q <= 0.0)
        });
        if refused {
            continue;
        }
        if media == "*/*" || media == "application/*" {
            mask = 0b1111;
            continue;
        }
        if let Some(i) = TYPES.iter().position(|(_, known)| *known == media) {
            mask |= 1 << i;
        }
    }
    mask
}

/// The variant a client's `Accept` selects: its key suffix and the `Accept` to fetch it with.
/// No `Accept`, a wildcard, all four types, or none of them (an old client asking for schema 1,
/// which the cache does not serve) is the shared variant `all`.
pub(crate) fn variant(accept: Option<&str>) -> (String, String) {
    let mask = accept.map_or(0b1111, accepted);
    if mask == 0 || mask == 0b1111 {
        return ("all".to_owned(), all());
    }
    let chosen: Vec<(&str, &str)> = TYPES
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, pair)| *pair)
        .collect();
    (
        chosen
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join("+"),
        chosen
            .iter()
            .map(|(_, media)| *media)
            .collect::<Vec<_>>()
            .join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::variant;

    /// containerd's resolver (`core/remotes/docker/resolver.go`).
    const CONTAINERD: &str = "application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, */*";

    /// containers/image (podman, skopeo), schema 1 included.
    const PODMAN: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.v1+prettyjws, application/vnd.docker.distribution.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.index.v1+json";

    #[test]
    fn current_clients_share_one_variant() {
        for accept in [Some(CONTAINERD), Some(PODMAN), None, Some("*/*")] {
            let (key, upstream) = variant(accept);
            assert_eq!(key, "all", "{accept:?}");
            assert!(upstream.starts_with("application/vnd.oci.image.index.v1+json, "));
            assert_eq!(upstream.matches(", ").count(), 3);
        }
        // Only schema 1: still the shared variant, which never asks for schema 1.
        let (key, _) = variant(Some(
            "application/vnd.docker.distribution.manifest.v1+prettyjws",
        ));
        assert_eq!(key, "all");
    }

    #[test]
    fn a_narrower_accept_is_its_own_variant() {
        let (key, upstream) = variant(Some(
            "application/vnd.docker.distribution.manifest.v2+json; q=0.9, application/vnd.oci.image.manifest.v1+json",
        ));
        assert_eq!(key, "oci-manifest+docker-manifest");
        assert_eq!(
            upstream,
            "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"
        );
        let (key, _) = variant(Some(
            "application/vnd.oci.image.index.v1+json;q=0, application/vnd.oci.image.manifest.v1+json",
        ));
        assert_eq!(key, "oci-manifest", "q=0 is not acceptable");
    }
}
