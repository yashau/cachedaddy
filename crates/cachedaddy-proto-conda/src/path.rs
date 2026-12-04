//! A conda channel's layout, read from a request's path: a channel (one segment or several:
//! `conda-forge`, `conda-forge/label/broken`, `pkgs/main`), then a subdir (`linux-64`, `noarch`),
//! then a file of that subdir; or a file of the channel itself.

/// What a request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    /// `<channel>/channeldata.json`: the channel's summary of its packages.
    ChannelData { channel: &'a str },
    /// A subdir's repodata in one of its forms (`repodata.json` and its `.zst` and `.bz2`,
    /// `current_repodata.json`, the `repodata.jlap` patch log, `run_exports.json`).
    Index {
        channel: &'a str,
        subdir: &'a str,
        file: &'a str,
        /// Plain JSON, which may travel coded.
        json: bool,
    },
    /// `<subdir>/repodata_shards.msgpack.zst`: the shard index (CEP 16).
    ShardIndex { channel: &'a str, subdir: &'a str },
    /// A shard, named by its SHA-256: `<subdir>/<sha256>.msgpack.zst`, or below `shards/`.
    Shard {
        channel: &'a str,
        subdir: &'a str,
        sha256: &'a str,
    },
    /// `<subdir>/_shard/<name>`: the shard of one package, found through the shard index (the
    /// cache's own path, which no channel has: `_shard` is not a subdir).
    ShardOf {
        channel: &'a str,
        subdir: &'a str,
        name: &'a str,
    },
    /// A package file, `<name>-<version>-<build>.conda` or `.tar.bz2`.
    Package {
        channel: &'a str,
        subdir: &'a str,
        name: &'a str,
        version: &'a str,
        file: &'a str,
    },
}

/// The subdir's files that are repodata, and whether each is plain JSON.
const INDEXES: [(&str, bool); 10] = [
    ("repodata.json", true),
    ("repodata.json.zst", false),
    ("repodata.json.bz2", false),
    ("current_repodata.json", true),
    ("current_repodata.json.zst", false),
    ("current_repodata.json.bz2", false),
    ("repodata.jlap", false),
    ("run_exports.json", true),
    ("run_exports.json.zst", false),
    ("run_exports.json.bz2", false),
];

/// The shard index's file name.
pub(crate) const SHARD_INDEX: &str = "repodata_shards.msgpack.zst";

/// A shard's suffix.
const SHARD_SUFFIX: &str = ".msgpack.zst";

/// The segment of the cache's own per-package shard path.
pub(crate) const SHARD_OF: &str = "_shard";

/// Whether `segment` may stand in a path: letters, digits and `._+!-`, not `.` or `..`.
fn segment_ok(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+!-".contains(&b))
}

/// Whether `subdir` is one: `noarch`, or `<platform>-<arch>` in lowercase letters, digits and
/// `_` (`linux-64`, `osx-arm64`, `win-64`, `linux-aarch64`, `emscripten-wasm32`).
pub(crate) fn subdir_ok(subdir: &str) -> bool {
    subdir == "noarch"
        || subdir.split_once('-').is_some_and(|(platform, arch)| {
            !platform.is_empty()
                && !arch.is_empty()
                && platform
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                && arch
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Whether `name` is a package name: lowercase letters, digits and `._-`, not starting with a
/// `.` (conda's own names; capitals are let through, as some old channels have them).
pub(crate) fn name_ok(name: &str) -> bool {
    segment_ok(name)
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Whether `text` is 64 lowercase hex digits.
fn sha256_ok(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A package file's name, version and build: the stem split at its last two `-`, which a
/// version or a build never holds.
pub(crate) fn package(file: &str) -> Option<(&str, &str)> {
    let stem = file
        .strip_suffix(".conda")
        .or_else(|| file.strip_suffix(".tar.bz2"))?;
    let mut parts = stem.rsplitn(3, '-');
    let (build, version, name) = (parts.next()?, parts.next()?, parts.next()?);
    (!build.is_empty() && !version.is_empty() && name_ok(name)).then_some((name, version))
}

/// Reads `path` (below the cache's prefix, starting with `/`); `None` for anything else.
pub(crate) fn target(path: &str) -> Option<Target<'_>> {
    let path = path.strip_prefix('/')?;
    if !path.split('/').all(segment_ok) {
        return None;
    }
    let (rest, file) = path.rsplit_once('/')?;
    if file == "channeldata.json" {
        return Some(Target::ChannelData { channel: rest });
    }
    let (rest, last) = rest.rsplit_once('/')?;
    // Two levels below the subdir: a shard below `shards/`, or the cache's own shard path.
    if matches!(last, "shards" | SHARD_OF) {
        let (channel, subdir) = rest.rsplit_once('/')?;
        if subdir_ok(subdir) {
            if last == SHARD_OF {
                return name_ok(file).then_some(Target::ShardOf {
                    channel,
                    subdir,
                    name: file,
                });
            }
            let sha256 = file.strip_suffix(SHARD_SUFFIX).filter(|s| sha256_ok(s))?;
            return Some(Target::Shard {
                channel,
                subdir,
                sha256,
            });
        }
    }
    let (channel, subdir) = (rest, last);
    if !subdir_ok(subdir) {
        return None;
    }
    if let Some(&(file, json)) = INDEXES.iter().find(|(name, _)| *name == file) {
        return Some(Target::Index {
            channel,
            subdir,
            file,
            json,
        });
    }
    if file == SHARD_INDEX {
        return Some(Target::ShardIndex { channel, subdir });
    }
    if let Some(sha256) = file.strip_suffix(SHARD_SUFFIX).filter(|s| sha256_ok(s)) {
        return Some(Target::Shard {
            channel,
            subdir,
            sha256,
        });
    }
    let (name, version) = package(file)?;
    Some(Target::Package {
        channel,
        subdir,
        name,
        version,
        file,
    })
}

impl Target<'_> {
    /// The channel the target is in.
    pub(crate) fn channel(&self) -> &str {
        match self {
            Self::ChannelData { channel }
            | Self::Index { channel, .. }
            | Self::ShardIndex { channel, .. }
            | Self::Shard { channel, .. }
            | Self::ShardOf { channel, .. }
            | Self::Package { channel, .. } => channel,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, package, subdir_ok, target};

    #[test]
    fn a_channels_files_are_read_from_their_paths() {
        assert_eq!(
            target("/conda-forge/channeldata.json"),
            Some(Target::ChannelData {
                channel: "conda-forge"
            })
        );
        assert_eq!(
            target("/conda-forge/label/broken/linux-64/repodata.json.zst"),
            Some(Target::Index {
                channel: "conda-forge/label/broken",
                subdir: "linux-64",
                file: "repodata.json.zst",
                json: false,
            })
        );
        assert_eq!(
            target("/pkgs/main/noarch/current_repodata.json"),
            Some(Target::Index {
                channel: "pkgs/main",
                subdir: "noarch",
                file: "current_repodata.json",
                json: true,
            })
        );
        assert_eq!(
            target("/conda-forge/osx-arm64/repodata_shards.msgpack.zst"),
            Some(Target::ShardIndex {
                channel: "conda-forge",
                subdir: "osx-arm64",
            })
        );
        let hash = "d7bba98d05f73dd7fdfb798e12b9c2de9eac2e1b1d1845056b94cff641778fa7";
        for path in [
            format!("/conda-forge/linux-64/{hash}.msgpack.zst"),
            format!("/conda-forge/linux-64/shards/{hash}.msgpack.zst"),
        ] {
            assert_eq!(
                target(&path),
                Some(Target::Shard {
                    channel: "conda-forge",
                    subdir: "linux-64",
                    sha256: hash,
                }),
                "{path}"
            );
        }
        assert_eq!(
            target("/bioconda/noarch/_shard/r-base"),
            Some(Target::ShardOf {
                channel: "bioconda",
                subdir: "noarch",
                name: "r-base",
            })
        );
        assert_eq!(
            target("/conda-forge/linux-64/python-dateutil-2.9.0.post0-pyhd8ed1ab_1.conda"),
            Some(Target::Package {
                channel: "conda-forge",
                subdir: "linux-64",
                name: "python-dateutil",
                version: "2.9.0.post0",
                file: "python-dateutil-2.9.0.post0-pyhd8ed1ab_1.conda",
            })
        );
        assert_eq!(
            target("/c/win-64/_openmp_mutex-4.5-2_gnu.tar.bz2")
                .unwrap()
                .channel(),
            "c"
        );
    }

    #[test]
    fn anything_else_is_not_a_target() {
        for path in [
            "",
            "/",
            "/repodata.json",
            "/linux-64/repodata.json",
            "/conda-forge/linux64/repodata.json",
            "/conda-forge/Linux-64/repodata.json",
            "/conda-forge/linux-64/repodata.xml",
            "/conda-forge/linux-64/numpy.conda",
            "/conda-forge/linux-64/numpy-1.0.conda",
            "/conda-forge/linux-64/numpy-1.0-0.zip",
            "/conda-forge/linux-64/-1.0-0.conda",
            "/conda-forge/../linux-64/repodata.json",
            "/conda-forge//linux-64/repodata.json",
            "/conda-forge/linux-64/abc.msgpack.zst",
            "/conda-forge/linux-64/shards/repodata.json",
            "/conda-forge/linux-64/_shard/Bad Name",
            "/conda-forge/linux-64/_shard/.hidden",
            "/conda-forge/linux-64/a%2Fb-1-0.conda",
            "conda-forge/linux-64/repodata.json",
        ] {
            assert_eq!(target(path), None, "{path:?}");
        }
    }

    #[test]
    fn subdirs_and_package_names() {
        for subdir in [
            "noarch",
            "linux-64",
            "osx-arm64",
            "linux-ppc64le",
            "emscripten-wasm32",
            "zos-z",
        ] {
            assert!(subdir_ok(subdir), "{subdir}");
        }
        for subdir in [
            "",
            "linux",
            "-64",
            "linux-",
            "Linux-64",
            "linux-6.4",
            "shards",
            "_shard",
        ] {
            assert!(!subdir_ok(subdir), "{subdir}");
        }
        assert_eq!(
            package("libgcc-ng-15.2.0-h767d61c_7.conda"),
            Some(("libgcc-ng", "15.2.0"))
        );
        assert_eq!(
            package("python-3.13.0-h9ebbce0_100_cp313.tar.bz2"),
            Some(("python", "3.13.0"))
        );
        assert_eq!(package("numpy-1.0-0.tar.gz"), None);
    }
}
