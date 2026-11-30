//! A minimum release age for a cargo registry: release times from each index entry's `pubtime`
//! (the Cargo book's *Registry Index*: "the publish time of this package version", optional,
//! `yyyy-mm-ddThh:mm:ssZ`), and index files served without the held versions' lines. Every other
//! line is kept byte for byte. An entry without a `pubtime` is of unknown time and held: crates.io
//! gives one for every version (checked 2026-11-30: serde's 316 lines all have one), another
//! registry may not.

use std::collections::HashSet;

use cachedaddy_api::{Error, Released, Result, rfc3339};
use serde::Deserialize;

/// What an index line says of its version's release.
#[derive(Deserialize)]
struct Entry {
    vers: String,
    #[serde(default)]
    pubtime: Option<String>,
}

fn entry(line: &str) -> Result<Entry> {
    serde_json::from_str(line)
        .map_err(|error| Error::Invalid(format!("an index line cannot be read: {error}")))
}

fn lines(document: &[u8]) -> Result<impl Iterator<Item = &str>> {
    let text = std::str::from_utf8(document)
        .map_err(|error| Error::Invalid(format!("the index file is not UTF-8: {error}")))?;
    Ok(text.split('\n').filter(|line| !line.trim().is_empty()))
}

/// Each version of an index file with its `pubtime`, or unknown.
pub(crate) fn release_times(document: &[u8]) -> Result<Vec<(String, Released)>> {
    lines(document)?
        .map(|line| {
            let entry = entry(line)?;
            let released = entry
                .pubtime
                .as_deref()
                .and_then(rfc3339)
                .map_or(Released::Unknown, Released::At);
            Ok((entry.vers, released))
        })
        .collect()
}

/// The index file without the lines of the versions in `held`.
pub(crate) fn withhold(document: &[u8], held: &[String]) -> Result<Vec<u8>> {
    let held: HashSet<&str> = held.iter().map(String::as_str).collect();
    let mut out = Vec::with_capacity(document.len());
    for line in lines(document)? {
        if held.contains(entry(line)?.vers.as_str()) {
            continue;
        }
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use cachedaddy_api::{Error, Released};

    use super::{release_times, withhold};

    const INDEX: &str = concat!(
        r#"{"name":"demo","vers":"0.1.0","deps":[],"cksum":"aa","features":{},"yanked":false,"pubtime":"2014-12-05T20:20:39Z"}"#,
        "\n",
        r#"{"name":"demo","vers":"0.2.0","deps":[],"cksum":"bb","features":{},"yanked":true}"#,
        "\n",
        r#"{"name":"demo","vers":"0.3.0","deps":[],"cksum":"cc","features":{},"yanked":false,"pubtime":"2026-11-29T00:00:00Z"}"#,
        "\n",
    );

    #[test]
    fn each_line_is_dated_by_its_pubtime_or_unknown() {
        let times = release_times(INDEX.as_bytes()).unwrap();
        assert_eq!(
            times,
            [
                (
                    "0.1.0".to_owned(),
                    Released::At(SystemTime::UNIX_EPOCH + Duration::from_secs(1_417_810_839))
                ),
                ("0.2.0".to_owned(), Released::Unknown),
                (
                    "0.3.0".to_owned(),
                    Released::At(SystemTime::UNIX_EPOCH + Duration::from_hours(498_864))
                ),
            ]
        );
        assert!(matches!(
            release_times(b"{\"vers\":1}\n"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn held_lines_go_and_the_rest_stay_as_written() {
        let out = withhold(INDEX.as_bytes(), &["0.3.0".to_owned()]).unwrap();
        let expected: String = INDEX
            .lines()
            .take(2)
            .flat_map(|line| [line, "\n"])
            .collect();
        assert_eq!(String::from_utf8(out).unwrap(), expected);
        assert_eq!(withhold(INDEX.as_bytes(), &[]).unwrap(), INDEX.as_bytes());
    }
}
