//! Environment overrides: `CACHEDADDY_` plus a key path, `__` between levels.
//!
//! `CACHEDADDY_LOG__LEVEL=debug` sets `log.level`. A segment after an array of tables picks one
//! element, by its zero-based index or by its `name` (its `type` when it has no name), with `_`
//! standing for `-`: `CACHEDADDY_CACHE__PYPI_TORCH__UPSTREAM` sets `upstream` in the cache named
//! `pypi-torch`. Missing tables are created; array elements are not.
//!
//! The value is read as a TOML value (`42`, `true`, `["a", "b"]`, `"quoted"`), or as a string if
//! it is not one. Where the file already has a string at that key, the value is always a string,
//! so a numeric token stays text.

use std::ffi::OsString;

use toml::{Table, Value};

use crate::config::Problems;

/// The prefix every override starts with.
pub const PREFIX: &str = "CACHEDADDY_";

/// Applies every `CACHEDADDY_` variable in `vars` to `table`, in name order, so a variable setting
/// a whole table comes before one setting a key inside it. Problems are reported under the
/// variable's name.
pub(crate) fn apply(
    table: &mut Table,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    problems: &mut Problems,
) {
    let mut overrides = Vec::new();
    for (name, value) in vars {
        let Some(name) = name.to_str().map(str::to_owned) else {
            continue; // Not UTF-8, so it cannot start with the prefix as text.
        };
        if !name.starts_with(PREFIX) {
            continue;
        }
        match value.into_string() {
            Ok(value) => overrides.push((name, value)),
            Err(_) => problems.push(&name, "the value is not UTF-8"),
        }
    }
    overrides.sort();
    for (name, value) in overrides {
        if let Err(message) = set(table, &name, &value) {
            problems.push(&name, message);
        }
    }
}

fn set(table: &mut Table, name: &str, raw: &str) -> Result<(), String> {
    let segments: Vec<String> = name[PREFIX.len()..]
        .split("__")
        .map(str::to_ascii_lowercase)
        .collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || segment.starts_with('_') || segment.ends_with('_'))
    {
        return Err("malformed key path; separate levels with exactly `__`".to_owned());
    }
    let mut current = table;
    let mut i = 0;
    loop {
        let key = &segments[i];
        if i + 1 == segments.len() {
            let value = match current.get(key) {
                Some(Value::String(_)) => Value::String(raw.to_owned()),
                _ => parse_value(raw),
            };
            current.insert(key.clone(), value);
            return Ok(());
        }
        let path = segments[..=i].join(".");
        current = match current
            .entry(key.clone())
            .or_insert_with(|| Value::Table(Table::new()))
        {
            Value::Table(next) => {
                i += 1;
                next
            }
            Value::Array(items) => {
                let selector = &segments[i + 1];
                let item = select(items, selector)
                    .ok_or_else(|| format!("`{path}` has no element {selector:?}"))?;
                i += 2;
                match item {
                    Value::Table(next) if i < segments.len() => next,
                    Value::Table(_) => {
                        return Err(format!(
                            "names a whole element of `{path}`; name a key inside it"
                        ));
                    }
                    _ => return Err(format!("`{path}` is not an array of tables")),
                }
            }
            _ => return Err(format!("`{path}` is not a table")),
        };
    }
}

/// The element of an array of tables that `selector` names: by index, or by name (or type).
fn select<'a>(items: &'a mut [Value], selector: &str) -> Option<&'a mut Value> {
    if selector.bytes().all(|b| b.is_ascii_digit()) {
        return selector.parse().ok().and_then(|i: usize| items.get_mut(i));
    }
    let wanted = selector.replace('_', "-");
    items.iter_mut().find(|item| {
        let field = |key| item.get(key).and_then(Value::as_str);
        field("name").or_else(|| field("type")) == Some(wanted.as_str())
    })
}

/// `raw` as a TOML value if it is exactly one, otherwise as a string.
fn parse_value(raw: &str) -> Value {
    match format!("value = {raw}").parse::<Table>() {
        Ok(mut parsed) if parsed.len() == 1 => parsed
            .remove("value")
            .unwrap_or_else(|| Value::String(raw.to_owned())),
        _ => Value::String(raw.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use toml::{Table, Value};

    use super::apply;
    use crate::config::Problems;

    const FILE: &str = r#"
        [log]
        level = "info"

        [[cache]]
        name = "npm"
        token = "abc"

        [[cache]]
        name = "pypi-torch"

        [[exporter]]
        type = "otlp"
    "#;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    /// The file with `pairs` applied, and the problems as text.
    fn overridden(pairs: &[(&str, &str)]) -> (Table, Vec<String>) {
        let mut table: Table = FILE.parse().unwrap();
        let mut problems = Problems::default();
        apply(&mut table, vars(pairs), &mut problems);
        (table, problems.texts())
    }

    fn at<'a>(table: &'a Table, path: &[&str]) -> &'a Value {
        let mut value = &table[path[0]];
        for segment in &path[1..] {
            value = match segment.parse::<usize>() {
                Ok(i) => &value[i],
                Err(_) => &value[*segment],
            };
        }
        value
    }

    #[test]
    fn sets_a_key_by_its_path() {
        let (table, problems) = overridden(&[("CACHEDADDY_LOG__LEVEL", "debug")]);
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(at(&table, &["log", "level"]).as_str(), Some("debug"));
    }

    #[test]
    fn creates_missing_tables() {
        let (table, problems) = overridden(&[("CACHEDADDY_LIMITS__MAX_SIZE", "500GiB")]);
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(at(&table, &["limits", "max_size"]).as_str(), Some("500GiB"));
    }

    #[test]
    fn picks_array_elements_by_name_type_or_index() {
        let (table, problems) = overridden(&[
            (
                "CACHEDADDY_CACHE__PYPI_TORCH__UPSTREAM",
                "https://download.pytorch.org/whl/",
            ),
            ("CACHEDADDY_CACHE__0__MAX_IDLE", "7d"),
            (
                "CACHEDADDY_EXPORTER__OTLP__ENDPOINT",
                "http://collector:4318",
            ),
        ]);
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(
            at(&table, &["cache", "1", "upstream"]).as_str(),
            Some("https://download.pytorch.org/whl/")
        );
        assert_eq!(at(&table, &["cache", "0", "max_idle"]).as_str(), Some("7d"));
        assert_eq!(
            at(&table, &["exporter", "0", "endpoint"]).as_str(),
            Some("http://collector:4318")
        );
    }

    #[test]
    fn values_are_toml_unless_the_file_has_a_string_there() {
        let (table, problems) = overridden(&[
            ("CACHEDADDY_CACHE__NPM__TOKEN", "1234"),
            ("CACHEDADDY_CACHE__NPM__RETRIES", "3"),
            (
                "CACHEDADDY_CACHE__NPM__HOSTS",
                r#"["a.example.org", "b.example.org"]"#,
            ),
            ("CACHEDADDY_CACHE__NPM__LABEL", "not toml"),
            ("CACHEDADDY_CACHE__NPM__QUOTED", r#""42""#),
            ("CACHEDADDY_CACHE__NPM__SMUGGLED", "1\nother = 2"),
        ]);
        assert_eq!(problems, Vec::<String>::new());
        let npm = |key| at(&table, &["cache", "0", key]);
        assert_eq!(npm("token").as_str(), Some("1234"));
        assert_eq!(npm("retries").as_integer(), Some(3));
        assert_eq!(npm("hosts").as_array().map(Vec::len), Some(2));
        assert_eq!(npm("label").as_str(), Some("not toml"));
        assert_eq!(npm("quoted").as_str(), Some("42"));
        assert_eq!(npm("smuggled").as_str(), Some("1\nother = 2"));
    }

    #[test]
    fn ignores_other_variables() {
        let (table, problems) = overridden(&[("HOME", "/root"), ("CACHEDADDYX", "1")]);
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(table, FILE.parse::<Table>().unwrap());
    }

    #[test]
    fn reports_bad_paths_under_the_variable() {
        let (_, problems) = overridden(&[
            ("CACHEDADDY_CACHE__NOPE__UPSTREAM", "x"),
            ("CACHEDADDY_CACHE__NPM", "x"),
            ("CACHEDADDY_LOG__LEVEL__X", "x"),
            ("CACHEDADDY_LOG___LEVEL", "x"),
            ("CACHEDADDY_LOG__", "x"),
        ]);
        assert_eq!(
            problems,
            [
                "CACHEDADDY_CACHE__NOPE__UPSTREAM: `cache` has no element \"nope\"",
                "CACHEDADDY_CACHE__NPM: names a whole element of `cache`; name a key inside it",
                "CACHEDADDY_LOG__: malformed key path; separate levels with exactly `__`",
                "CACHEDADDY_LOG__LEVEL__X: `log.level` is not a table",
                "CACHEDADDY_LOG___LEVEL: malformed key path; separate levels with exactly `__`",
            ]
        );
    }
}
