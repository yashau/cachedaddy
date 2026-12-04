//! The lists of Hex and rebar3 builds on Hex's builds host, `/installs/hex.csv` and
//! `/installs/rebar.csv`, read for a build's digest. Each line is `<version>,<SHA-512 of the
//! build, hex>,<Elixir version>,<OTP release>`, the build at
//! `/installs/<Elixir version>/hex-<version>-otp-<OTP release>.ez` (or
//! `rebar3-<version>-otp-<OTP release>`): what `mix local.hex` and `mix local.rebar` read before
//! they download one, and check it against (Elixir's `Mix.Local.find_matching_versions!`).

use cachedaddy_api::{Algorithm, Checksum};

use crate::path::Build;

/// The SHA-512 `list` gives for `build`, if a line names it.
pub(crate) fn checksum(list: &[u8], build: &Build<'_>) -> Option<Checksum> {
    let text = std::str::from_utf8(list).ok()?;
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.trim().split(',').map(str::trim).collect();
        match fields.as_slice() {
            [version, digest, elixir, otp, ..]
                if *version == build.version && *elixir == build.elixir && *otp == build.otp =>
            {
                Checksum::from_hex(digest).filter(|sum| sum.algorithm == Algorithm::Sha512)
            }
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use cachedaddy_api::{Algorithm, Checksum};

    use super::checksum;
    use crate::path::Build;

    #[test]
    fn finds_the_line_of_the_build() {
        let a = "a".repeat(128);
        let b = "b".repeat(128);
        let list = format!(
            "2.6.0,{a},1.18.0,27\n2.7.0,{a},1.18.0,26\n2.7.0,{b},1.18.0,27\r\n2.7.0,{a},1.20.0,27\n"
        );
        let build = Build {
            list: "/installs/hex.csv",
            elixir: "1.18.0",
            version: "2.7.0",
            otp: "27",
        };
        assert_eq!(
            checksum(list.as_bytes(), &build),
            Some(Checksum {
                algorithm: Algorithm::Sha512,
                value: vec![0xbb; 64],
            })
        );
        let missing = Build { otp: "29", ..build };
        assert_eq!(checksum(list.as_bytes(), &missing), None);
        // A digest that is not SHA-512 names nothing.
        let short = format!("2.7.0,{},1.18.0,27\n", "c".repeat(64));
        assert_eq!(checksum(short.as_bytes(), &build), None);
        assert_eq!(checksum(b"\xff\xfe", &build), None);
    }
}
