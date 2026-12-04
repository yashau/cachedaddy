//! Content codings: a compressible document served in the best coding each client accepts
//! (rewritten documents too), small documents and artefacts never coded, and a large document
//! coded both ways.

use crate::fetch::coding::{Coding, MIN_DERIVE};

use super::{Harness, Reply, coding_named, decoded, document, encoded};

fn varies_by_encoding(reply: &Reply) -> bool {
    reply
        .headers
        .get_all("vary")
        .iter()
        .any(|v| v.to_str().unwrap_or("").contains("accept-encoding"))
}

#[tokio::test]
async fn a_compressible_document_is_served_in_the_best_coding_each_client_accepts() {
    let plain = document(20_000);
    for upstream in ["identity", "gzip", "br", "zstd"] {
        let h = Harness::new().await;
        let path = format!("/g/coded/{upstream}/20000");
        // Cold, to a client that takes gzip alone: as upstream sent it, or decoded on the way.
        let cold = h
            .get_with(&path, &[("accept-encoding", "gzip, deflate")])
            .await;
        assert_eq!(cold.status, 200, "{upstream}: {cold:?}");
        let asked = &h.upstream.seen(&format!("/coded/{upstream}/20000"))[0].headers;
        assert_eq!(asked["accept-encoding"], "zstd, br, gzip");
        let cold_coding = if upstream == "gzip" { "gzip" } else { "" };
        assert_eq!(cold.header("content-encoding"), cold_coding, "{upstream}");
        let body = cold.body.clone().unwrap();
        assert!(
            decoded(coding_named(cold_coding), body).await == plain,
            "{upstream}: the cold body"
        );
        assert!(varies_by_encoding(&cold), "{upstream}: {cold:?}");
        assert_eq!(
            cold.header("accept-ranges"),
            "",
            "a coded document is served whole"
        );

        // Warm, with every coding derived: each client gets the best it accepts.
        let mut tags = std::collections::HashSet::new();
        for (accept, served) in [
            ("zstd", "zstd"),
            ("br", "br"),
            ("gzip", "gzip"),
            ("gzip, zstd", "zstd"),
            ("br;q=1, zstd;q=0.5", "br"),
            ("identity", ""),
            ("", ""),
        ] {
            let mut fields = vec![];
            if !accept.is_empty() {
                fields.push(("accept-encoding", accept));
            }
            let reply = h.get_with(&path, &fields).await;
            assert_eq!(reply.status, 200, "{upstream}, {accept:?}: {reply:?}");
            assert_eq!(
                reply.header("content-encoding"),
                served,
                "{upstream}, {accept:?}"
            );
            assert!(varies_by_encoding(&reply), "{upstream}, {accept:?}");
            let body = reply.body.clone().unwrap();
            if served.is_empty() {
                // Decoded as it streams, with no length, or the stored plain bytes.
                let length = if upstream == "identity" {
                    plain.len().to_string()
                } else {
                    String::new()
                };
                assert_eq!(reply.header("content-length"), length, "{upstream}");
            } else {
                assert_eq!(reply.header("content-length"), body.len().to_string());
                assert!(body.len() * 3 < plain.len(), "{upstream}, {served}: coded");
            }
            assert!(
                decoded(coding_named(served), body).await == plain,
                "{upstream}, {accept:?}: the document"
            );
            let etag = reply.header("etag").to_owned();
            tags.insert((served, etag.clone()));
            fields.push(("if-none-match", &etag));
            let again = h.get_with(&path, &fields).await;
            assert_eq!(again.status, 304, "{upstream}, {accept:?}: its own tag");
        }
        let served: std::collections::HashSet<&str> = tags.iter().map(|(s, _)| *s).collect();
        let distinct: std::collections::HashSet<&String> = tags.iter().map(|(_, t)| t).collect();
        assert_eq!(
            served.len(),
            distinct.len(),
            "{upstream}: one tag per coding: {tags:?}"
        );
        // A range of a coded document is not served: the whole one is.
        let ranged = h
            .get_with(
                &path,
                &[("accept-encoding", "gzip"), ("range", "bytes=0-9")],
            )
            .await;
        assert_eq!(ranged.status, 200, "{upstream}");
        let head = Reply::read(h.send("HEAD", &path, &[("accept-encoding", "zstd")]).await).await;
        assert_eq!(head.header("content-encoding"), "zstd", "{upstream}: HEAD");
        assert_eq!(
            h.upstream.count(&format!("/coded/{upstream}/20000")),
            1,
            "{upstream}: fetched once"
        );
        let derived = if upstream == "identity" { 3 } else { 2 };
        assert_eq!(h.metric("cachedaddy_variants_total"), derived, "{upstream}");
        h.stop().await;
    }
}

#[tokio::test]
async fn a_rewritten_compressible_document_is_decoded_rewritten_and_coded_again() {
    let h = Harness::new().await;
    let path = "/e/coded/br/20000";
    let expected = String::from_utf8(document(20_000))
        .unwrap()
        .replace("{{BASE}}", "http://cache.test")
        .into_bytes();
    for (accept, served) in [("gzip", "gzip"), ("zstd", "zstd"), ("", ""), ("br", "br")] {
        let mut fields = vec![];
        if !accept.is_empty() {
            fields.push(("accept-encoding", accept));
        }
        let reply = h.get_with(path, &fields).await;
        assert_eq!(reply.status, 200, "{accept:?}: {reply:?}");
        assert_eq!(reply.header("content-encoding"), served, "{accept:?}");
        assert!(
            decoded(coding_named(served), reply.body.clone().unwrap()).await == expected,
            "{accept:?}: rewritten"
        );
    }
    assert_eq!(h.upstream.count("/coded/br/20000"), 1);
    assert_eq!(
        h.metric("cachedaddy_variants_total"),
        3,
        "stored plain, each coding derived"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_small_document_has_no_variants_and_an_artefact_is_never_coded() {
    let h = Harness::new().await;
    // Below the threshold: stored and served as upstream sent it.
    let small = usize::try_from(MIN_DERIVE).unwrap() / 2;
    let path = format!("/g/coded/identity/{small}");
    h.get(&path).await;
    let reply = h.get_with(&path, &[("accept-encoding", "gzip")]).await;
    assert_eq!(reply.header("content-encoding"), "");
    assert_eq!(h.metric("cachedaddy_variants_total"), 0);

    // An object no protocol marked compressible: asked as identity, and an upstream's
    // `Content-Encoding` regardless (a static server's for a `.tar.gz`) is not passed on, so no
    // client unpacks the file it asked for.
    let gz = h
        .get_with("/i/coded/gzip/20000", &[("accept-encoding", "gzip")])
        .await;
    assert_eq!(
        h.upstream.seen("/coded/gzip/20000")[0].headers["accept-encoding"],
        "identity"
    );
    assert_eq!(gz.header("content-encoding"), "", "{gz:?}");
    assert_eq!(gz.header("accept-ranges"), "bytes");
    let stored = h.get("/i/coded/gzip/20000").await;
    assert_eq!(stored.header("content-encoding"), "");
    assert!(
        stored.body.unwrap() == encoded(Some(Coding::Gzip), document(20_000)).await,
        "the bytes as upstream sent them"
    );
    assert_eq!(h.metric("cachedaddy_variants_total"), 0);
    h.stop().await;
}

/// The bytes from upstream and to clients for a large packument, before (fetched and served as
/// identity, as an object no protocol marks compressible) and after.
#[tokio::test]
async fn a_large_packument_travels_coded_both_ways() {
    const LEN: usize = 4 << 20;
    let h = Harness::new().await;
    let measure = |before: (u64, u64)| {
        (
            h.metric("cachedaddy_upstream_bytes_bytes_total") - before.0,
            h.metric("cachedaddy_bytes_served_bytes_total") - before.1,
        )
    };
    let start = (0, 0);
    let npm = [("accept-encoding", "gzip,deflate")];
    // Before: npm asks as it does; the cache takes and serves identity.
    h.get_with(&format!("/i/packument/{LEN}"), &npm).await;
    let (up_before, cold_before) = measure(start);
    let mark = measure((0, 0));
    h.get_with(&format!("/i/packument/{LEN}"), &npm).await;
    let (_, warm_before) = measure(mark);
    // After.
    let mark = measure((0, 0));
    h.get_with(&format!("/g/packument/{LEN}"), &npm).await;
    let (up_after, cold_after) = measure(mark);
    let mark = measure((0, 0));
    h.get_with(&format!("/g/packument/{LEN}"), &npm).await;
    let (_, warm_after) = measure(mark);
    let mark = measure((0, 0));
    h.get_with(
        &format!("/g/packument/{LEN}"),
        &[("accept-encoding", "gzip, zstd")],
    )
    .await;
    let (_, warm_zstd) = measure(mark);
    println!(
        "a {LEN}-byte packument: from upstream {up_before} -> {up_after} bytes; to npm cold \
         {cold_before} -> {cold_after}, warm {warm_before} -> {warm_after}; to pnpm or uv (zstd) \
         warm {warm_zstd}"
    );
    assert!(up_before >= LEN as u64 && cold_before >= LEN as u64);
    assert!(up_after * 3 < up_before, "{up_after} of {up_before}");
    assert!(cold_after * 3 < cold_before && warm_after * 3 < warm_before);
    assert!(warm_zstd <= warm_after, "{warm_zstd} > {warm_after}");
    h.stop().await;
}
