use super::{below, moved, rewrite_links, rewrite_values};

const UPSTREAM: &str = "https://registry.example.org/api";
const CACHE: &str = "http://cache.test/r";

#[test]
fn a_url_below_the_base_in_any_spelling_is_found_and_nothing_else_is() {
    for (url, rest) in [
        ("https://registry.example.org/api", Some("")),
        ("https://registry.example.org/api/", Some("/")),
        ("https://registry.example.org/api/a/b?c=d", Some("/a/b?c=d")),
        ("https://registry.example.org/api?page=2", Some("?page=2")),
        ("https://registry.example.org/api#top", Some("#top")),
        // The default port written, scheme and host in another case.
        ("https://registry.example.org:443/api/a", Some("/a")),
        ("HTTPS://Registry.Example.ORG/api/a", Some("/a")),
        ("https://registry.example.org:/api/a", Some("/a")),
        // Not below it: another scheme, port, host or path, a longer segment or host.
        ("http://registry.example.org/api/a", None),
        ("https://registry.example.org:8443/api/a", None),
        ("https://registry.example.org:80/api/a", None),
        ("https://registry.example.org.evil.example/api/a", None),
        ("https://user@registry.example.org/api/a", None),
        ("https://registry.example.org/apis", None),
        ("https://registry.example.org/API/a", None),
        ("https://registry.example.org/", None),
        ("https://registry.example.org", None),
        // Not absolute.
        ("/api/a", None),
        ("//registry.example.org/api/a", None),
        ("registry.example.org/api/a", None),
        ("", None),
    ] {
        assert_eq!(below(url, UPSTREAM), rest, "{url}");
    }
}

#[test]
fn the_base_may_carry_a_port_a_trailing_slash_or_an_ipv6_host() {
    // A default port or a trailing slash in the base is the same as none.
    assert_eq!(
        below(
            "https://registry.example.org/api/a",
            "https://registry.example.org:443/api/"
        ),
        Some("/a")
    );
    assert_eq!(
        below(
            "http://market.example.org:80/sm/x",
            "http://market.example.org/sm"
        ),
        Some("/x")
    );
    assert_eq!(
        below(
            "https://registry.example.org/a",
            "https://registry.example.org/"
        ),
        Some("/a")
    );
    // Another port is kept.
    let base = "https://market.example.org:8443";
    assert_eq!(below("https://market.example.org:8443/x", base), Some("/x"));
    assert_eq!(below("https://market.example.org/x", base), None);
    assert_eq!(
        below("https://market.example.org:08443/x", base),
        Some("/x")
    );
    // A colon of an IPv6 literal is not a port.
    let base = "https://[2001:db8::1]";
    assert_eq!(below("https://[2001:db8::1]:443/x", base), Some("/x"));
    assert_eq!(below("https://[2001:DB8::1]/x", base), Some("/x"));
    assert_eq!(below("https://[2001:db8::1]:8443/x", base), None);
    assert_eq!(below("https://[2001:db8::2]/x", base), None);
    // A port that is not a number matches only itself; a scheme without a default has none.
    assert_eq!(below("https://h.example:x/a", "https://h.example:y"), None);
    assert_eq!(below("https://h.example/a", "https://h.example:x"), None);
    assert_eq!(below("ftp://h.example/a", "ftp://h.example"), Some("/a"));
    assert_eq!(below("ftp://h.example:21/a", "ftp://h.example"), None);
}

#[test]
fn a_moved_url_keeps_what_follows_the_base() {
    assert_eq!(
        moved("https://registry.example.org:443/api/a?b", UPSTREAM, CACHE).as_deref(),
        Some("http://cache.test/r/a?b")
    );
    assert_eq!(
        moved("https://registry.example.org/api", UPSTREAM, CACHE).as_deref(),
        Some("http://cache.test/r")
    );
    assert_eq!(
        moved("https://elsewhere.example/api", UPSTREAM, CACHE),
        None
    );
}

#[test]
fn every_link_below_the_upstream_moves_and_every_other_byte_stays() {
    let document = br#"{
  "self" : "https://registry.example.org:443/api/x",
  "list": ["https://registry.example.org/api/y", "https://elsewhere.example/api/z", 1.50e3],
  "https://registry.example.org/api/key": "text",
  "nested": {"url":"https://registry.example.org/api"}
}"#;
    assert_eq!(
        String::from_utf8(rewrite_links(document, UPSTREAM, CACHE).unwrap()).unwrap(),
        r#"{
  "self" : "http://cache.test/r/x",
  "list": ["http://cache.test/r/y", "https://elsewhere.example/api/z", 1.50e3],
  "https://registry.example.org/api/key": "text",
  "nested": {"url":"http://cache.test/r"}
}"#
    );
}

fn upper(_: Option<&str>, text: &str) -> Option<String> {
    text.starts_with('x').then(|| text.to_uppercase())
}

#[test]
fn only_values_change_and_every_other_byte_stays() {
    let document = br#"{ "x1" : "x2", "a": ["x3", 1, "y", {"x4" :"x5"}], "n": null }"#;
    assert_eq!(
        String::from_utf8(rewrite_values(document, upper).unwrap()).unwrap(),
        r#"{ "x1" : "X2", "a": ["X3", 1, "y", {"x4" :"X5"}], "n": null }"#
    );
    // A bare string is a value.
    assert_eq!(rewrite_values(br#""x""#, upper).unwrap(), br#""X""#);
    // Nothing to replace: the same bytes.
    let document = b" [1, {\"a\": [true]}]\n";
    assert_eq!(rewrite_values(document, upper).unwrap(), document);
}

#[test]
fn escapes_are_read_and_written_as_json() {
    let document = br#"{"k":"x\"q&\\","l":"x\/","m":"x\u00e9\ud83d\ude00"}"#;
    assert_eq!(
        String::from_utf8(rewrite_values(document, upper).unwrap()).unwrap(),
        "{\"k\":\"X\\\"Q&\\\\\",\"l\":\"X/\",\"m\":\"X\u{c9}\u{1f600}\"}"
    );
    // A key ending in an escaped backslash is still a key.
    let document = br#"{"x\\":"x"}"#;
    assert_eq!(rewrite_values(document, upper).unwrap(), br#"{"x\\":"X"}"#);
}

#[test]
fn a_value_is_given_its_member_s_key_and_an_item_none() {
    let document =
        br#"{"a" : "1", "b": ["2", {"c":"3"}], "d\u0065": "4", "f": {"g": "5"}, "h": 6, "i": "7"}"#;
    let mut seen = Vec::new();
    rewrite_values(document, |key, value| {
        seen.push((key.map(str::to_owned), value.to_owned()));
        None
    })
    .unwrap();
    let expected = [
        (Some("a"), "1"),
        (None, "2"),
        (Some("c"), "3"),
        (Some("de"), "4"),
        (Some("g"), "5"),
        (Some("i"), "7"),
    ];
    assert_eq!(
        seen,
        expected.map(|(key, value)| (key.map(str::to_owned), value.to_owned()))
    );
    // Only members named `url` change.
    let out = rewrite_values(br#"{"url":"a","urls":["a"],"x":{"url":"a"}}"#, |key, _| {
        (key == Some("url")).then(|| "b".to_owned())
    })
    .unwrap();
    assert_eq!(out, br#"{"url":"b","urls":["a"],"x":{"url":"b"}}"#);
}

#[test]
fn what_is_not_json_is_refused() {
    for document in [
        &b"{\"a\":"[..],
        b"<html>",
        b"\"x",
        b"{\"a\":\"\xff\"}",
        b"",
        b"{\"a\":\"\\u\"}",
        b"[\"a\"] x",
    ] {
        assert!(rewrite_values(document, upper).is_err(), "{document:?}");
        assert!(
            rewrite_links(document, UPSTREAM, CACHE).is_err(),
            "{document:?}"
        );
    }
}
