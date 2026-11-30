//! A repository's `repodata/repomd.xml`: the list of its metadata files, each with its location
//! and the checksum of the file as stored (`createrepo_c`'s `repomd.xml`: `<data type=…>` with
//! `<checksum type=…>`, `<open-checksum>` of the uncompressed file, and
//! `<location href=…>`).

use cachedaddy_api::{Algorithm, Checksum};
use serde::Deserialize;

#[derive(Deserialize)]
struct Repomd {
    #[serde(default, rename = "data")]
    data: Vec<Data>,
}

#[derive(Deserialize)]
struct Data {
    checksum: Option<Sum>,
    location: Option<Location>,
}

#[derive(Deserialize)]
struct Sum {
    #[serde(rename = "@type")]
    kind: String,
    #[serde(rename = "$text")]
    value: String,
}

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "@href")]
    href: String,
    /// A location elsewhere than the repository (`xml:base`): not a file of this one.
    #[serde(rename = "@xml:base", alias = "@base", default)]
    base: Option<String>,
}

/// The checksum `repomd.xml` gives the metadata file at `href` (relative to the repository's
/// root, `repodata/<name>`), when it gives one in an algorithm the core verifies (SHA-1,
/// SHA-256, SHA-512; `createrepo_c`'s default is SHA-256, `openSUSE`'s SHA-512). `None` for
/// a document that cannot be read, a file it does not list, or another algorithm (MD5, SHA-224,
/// SHA-384), which leaves the file unverified rather than refused.
#[must_use]
pub fn checksum(document: &[u8], href: &str) -> Option<Checksum> {
    let text = std::str::from_utf8(document).ok()?;
    let repomd: Repomd = quick_xml::de::from_str(text).ok()?;
    let data = repomd.data.into_iter().find(|data| {
        data.location
            .as_ref()
            .is_some_and(|location| location.base.is_none() && location.href == href)
    })?;
    let sum = data.checksum?;
    let algorithm = match sum.kind.as_str() {
        "sha" | "sha1" => Algorithm::Sha1,
        "sha256" => Algorithm::Sha256,
        "sha512" => Algorithm::Sha512,
        _ => return None,
    };
    Checksum::from_hex(sum.value.trim()).filter(|checksum| checksum.algorithm == algorithm)
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Algorithm, Checksum};

    use super::checksum;

    const SHA256: &str = "4f91ba38153532356274486d93c1d5c94d6f3781c0a2ef59bc3994f2164a8ba1";

    fn repomd(kind: &str, value: &str, href: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<repomd xmlns="http://linux.duke.edu/metadata/repo" xmlns:rpm="http://linux.duke.edu/metadata/rpm">
  <revision>1795998459</revision>
  <tags><content>binary-x86_64</content></tags>
  <data type="other">
    <checksum type="sha256">c198149fd57a658f4e2e9fc48d65dfa982b3bc1ddc34a0d2489373f064d7d0b7</checksum>
    <location href="repodata/c198-other.xml.zst"/>
  </data>
  <data type="primary">
    <checksum type="{kind}">{value}</checksum>
    <open-checksum type="sha256">d5160ceb27ecb78dfb8b0389dc09422763c3068b3783463a42e01226199b46e5</open-checksum>
    <location href="{href}"/>
    <timestamp>1795998450</timestamp>
    <size>6079653</size>
    <open-size>83339925</open-size>
  </data>
  <data type="primary_zck">
    <checksum type="sha256">cf4d40f5f33d5d0f0d36107d26d786a20c0532352644988fde51e6b86a53ea6f</checksum>
    <header-checksum type="sha256">731e7fa20b5bd649a07aa37d4964380215cc742d3310d6e22a5453cc1f9eec61</header-checksum>
    <location href="repodata/cf4d-primary.xml.zck"/>
    <zck-header-size>1</zck-header-size>
  </data>
</repomd>
"#
        )
    }

    #[test]
    fn a_listed_file_has_its_checksum() {
        let href = format!("repodata/{SHA256}-primary.xml.zst");
        let document = repomd("sha256", SHA256, &href);
        assert_eq!(
            checksum(document.as_bytes(), &href),
            Checksum::from_hex(SHA256)
        );
        let zck = checksum(document.as_bytes(), "repodata/cf4d-primary.xml.zck").unwrap();
        assert_eq!(zck.algorithm, Algorithm::Sha256);
        assert_eq!(
            checksum(document.as_bytes(), "repodata/other.xml.zst"),
            None
        );
    }

    #[test]
    fn sha1_and_sha512_are_read_and_other_algorithms_are_not() {
        let sha1 = "cf5367aadb2f681d5cebe4b32cf91d90934c1a4b";
        let found = checksum(
            repomd("sha", sha1, "repodata/p.xml.gz").as_bytes(),
            "repodata/p.xml.gz",
        );
        assert_eq!(found.unwrap().algorithm, Algorithm::Sha1);
        let sha512 = "ab".repeat(64);
        let found = checksum(
            repomd("sha512", &sha512, "repodata/p.xml.gz").as_bytes(),
            "repodata/p.xml.gz",
        );
        assert_eq!(found.unwrap().algorithm, Algorithm::Sha512);
        for (kind, value) in [
            ("md5", "eb1201ea58bfcdd3f7f0ded027233771"),
            ("sha384", &"ab".repeat(48)),
            ("sha256", sha1),
            ("sha256", "not hex"),
        ] {
            let document = repomd(kind, value, "repodata/p.xml.gz");
            assert_eq!(
                checksum(document.as_bytes(), "repodata/p.xml.gz"),
                None,
                "{kind} {value}"
            );
        }
    }

    #[test]
    fn a_document_that_is_not_repomd_names_nothing() {
        for document in [
            &b"not xml <"[..],
            b"<html><body>502</body></html>",
            &[0xff, 0xfe],
        ] {
            assert_eq!(checksum(document, "repodata/p.xml.gz"), None);
        }
        let elsewhere = repomd("sha256", SHA256, "repodata/p.xml.gz").replace(
            r#"<location href="repodata/p.xml.gz"/>"#,
            r#"<location xml:base="https://elsewhere.test/" href="repodata/p.xml.gz"/>"#,
        );
        assert_eq!(checksum(elsewhere.as_bytes(), "repodata/p.xml.gz"), None);
    }
}
