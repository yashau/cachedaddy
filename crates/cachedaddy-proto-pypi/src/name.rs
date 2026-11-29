//! Project names: their normal form (PEP 503) and what a valid one looks like (the core metadata
//! specification's `Name`).

/// The normal form of a valid project name: lowercase, every run of `-`, `_` and `.` one `-`
/// (`re.sub(r"[-_.]+", "-", name).lower()`). `None` for a name that is not valid: one that is
/// empty, holds anything but ASCII letters, digits, `-`, `_` and `.`, or does not start and end
/// with a letter or digit (`^([A-Z0-9]|[A-Z0-9][A-Z0-9._-]*[A-Z0-9])$`, case-insensitively).
pub(crate) fn normalise(name: &str) -> Option<String> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.ends_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return None;
    }
    let mut normal = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator {
                normal.push('-');
                separator = false;
            }
            normal.push(c.to_ascii_lowercase());
        }
    }
    Some(normal)
}

#[cfg(test)]
mod tests {
    use super::normalise;

    #[test]
    fn names_normalise_as_pep_503_says() {
        for (name, normal) in [
            ("requests", "requests"),
            ("Django", "django"),
            ("zope.interface", "zope-interface"),
            ("Foo__Bar", "foo-bar"),
            ("a-_.-b", "a-b"),
            ("nvidia_cublas_cu12", "nvidia-cublas-cu12"),
            ("X", "x"),
            ("0", "0"),
        ] {
            assert_eq!(normalise(name).as_deref(), Some(normal), "{name}");
        }
    }

    #[test]
    fn invalid_names_have_no_normal_form() {
        for name in [
            "",
            "-a",
            "a-",
            ".a",
            "a_",
            "a b",
            "a/b",
            "caf\u{e9}",
            "a%2Fb",
            "a+b",
        ] {
            assert_eq!(normalise(name), None, "{name:?}");
        }
    }
}
