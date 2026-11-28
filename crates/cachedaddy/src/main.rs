//! cachedaddy: an all-in-one, modular download cache.

/// The line printed at startup: the binary's name and version.
fn banner() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

fn main() {
    println!("{}", banner());
}

#[cfg(test)]
mod tests {
    use super::banner;

    #[test]
    fn banner_is_name_then_version() {
        assert_eq!(banner(), concat!("cachedaddy ", env!("CARGO_PKG_VERSION")));
    }
}
