//! The JSON schemas of the admin API's answers and the descriptions of its parameters, for its
//! `OpenAPI` document. The counts' schema is read off [`StatsCounts`] itself; the answers built
//! around them are checked against these schemas, strictly (no field left out, none extra), by
//! the stats and admin tests on what the code really answers, so a field added, renamed or
//! dropped in the code fails a test until the schema follows.

use cachedaddy_api::StatsCounts;
use serde_json::{Map, Value, json};

/// A count: a whole number, never negative.
fn count() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

/// The properties of [`StatsCounts`], as it serialises, and those always present.
fn counts_properties() -> (Map<String, Value>, Vec<String>) {
    let full = StatsCounts {
        storage_bytes: Some(0),
        ..StatsCounts::default()
    };
    let empty = serde_json::to_value(StatsCounts::default()).unwrap_or_default();
    let mut properties = Map::new();
    let mut required = Vec::new();
    if let Ok(Value::Object(fields)) = serde_json::to_value(full) {
        for name in fields.keys() {
            properties.insert(name.clone(), count());
            if empty.get(name).is_some() {
                required.push(name.clone());
            }
        }
    }
    (properties, required)
}

/// An object of `properties`, `required` of them always present, and nothing else.
fn object(properties: Map<String, Value>, required: &[String], description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": Value::Object(properties),
        "required": required,
        "additionalProperties": false,
    })
}

/// `fields` (name, schema) followed by the counts' properties: a row with its counts flattened
/// into it, as the answers write them.
fn with_counts(
    fields: &[(&str, Value)],
    required: &[&str],
    extra: &[(&str, Value)],
    description: &str,
) -> Value {
    let (counts, counts_required) = counts_properties();
    let mut properties = Map::new();
    for (name, schema) in fields {
        properties.insert((*name).to_owned(), schema.clone());
    }
    properties.extend(counts);
    for (name, schema) in extra {
        properties.insert((*name).to_owned(), schema.clone());
    }
    let mut all: Vec<String> = required.iter().map(|name| (*name).to_owned()).collect();
    all.extend(counts_required);
    object(properties, &all, description)
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn nullable(description: &str) -> Value {
    json!({ "type": ["string", "null"], "description": description })
}

fn time(description: &str) -> Value {
    json!({ "type": "string", "format": "date-time", "description": description })
}

fn reference(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

/// The windows `/stats` sums over.
const WINDOWS: [&str; 3] = ["24h", "7d", "30d"];

/// Every schema the admin API's answers name, by name.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "every schema of the admin API, read in one place"
)]
pub(crate) fn schemas() -> Map<String, Value> {
    let (counts, counts_required) = counts_properties();
    let mut schemas = Map::new();
    schemas.insert(
        "Counts".to_owned(),
        object(
            counts,
            &counts_required,
            "What a cache, group, client or type did over a window or in a bucket. \
             `evictions` and `storage_bytes` are counted per cache only; client and type rows \
             have no upstream counts, and only cache and group rows have saves.",
        ),
    );
    schemas.insert(
        "HistoryStart".to_owned(),
        object(
            Map::from_iter([
                (
                    "hour".to_owned(),
                    time("the earliest hourly bucket kept (the current one if none is stored)"),
                ),
                (
                    "day".to_owned(),
                    time("the earliest daily bucket kept (today if none is stored)"),
                ),
            ]),
            &["hour", "day"].map(str::to_owned),
            "Where the history begins: the bucket it started in, or the oldest retention kept. \
             A window reaching back before it counts only from it.",
        ),
    );
    let mut cache = Map::new();
    cache.insert("cache".to_owned(), string("the cache's name"));
    cache.insert(
        "ecosystem".to_owned(),
        nullable("its protocol, `null` for a cache no longer configured"),
    );
    cache.insert(
        "configured".to_owned(),
        json!({ "type": "boolean", "description": "whether it is in the configuration now" }),
    );
    cache.insert("storage_bytes".to_owned(), count());
    cache.insert("objects".to_owned(), count());
    cache.insert("history_start".to_owned(), reference("HistoryStart"));
    for window in WINDOWS {
        cache.insert(window.to_owned(), reference("Counts"));
    }
    schemas.insert(
        "CacheSummary".to_owned(),
        object(
            cache,
            &["cache", "ecosystem", "configured", "history_start"].map(str::to_owned),
            "One cache: its storage and objects now (configured caches only), where its history \
             begins, and its counts per window.",
        ),
    );
    let mut total = Map::new();
    for window in WINDOWS {
        total.insert(window.to_owned(), reference("Counts"));
    }
    for name in ["storage_bytes", "storage_bytes_cached", "objects"] {
        total.insert(name.to_owned(), count());
    }
    total.insert("history_start".to_owned(), reference("HistoryStart"));
    let total_required: Vec<String> = total.keys().cloned().collect();
    schemas.insert(
        "Total".to_owned(),
        object(
            total,
            &total_required,
            "Every cache together: `storage_bytes` counts every blob once, orphans included; \
             `storage_bytes_cached` adds up the caches' sizes; `history_start`, where the \
             earliest cache's history begins.",
        ),
    );
    schemas.insert(
        "Summary".to_owned(),
        object(
            Map::from_iter([
                ("generated_at".to_owned(), time("when it was made")),
                ("bucket_seconds".to_owned(), count()),
                (
                    "caches".to_owned(),
                    json!({ "type": "array", "items": reference("CacheSummary") }),
                ),
                ("total".to_owned(), reference("Total")),
            ]),
            &["generated_at", "bucket_seconds", "caches", "total"].map(str::to_owned),
            "`GET /stats`: every cache's counts over the last 24 hours, 7 and 30 days.",
        ),
    );
    schemas.insert(
        "Point".to_owned(),
        with_counts(
            &[("start", time("the bucket's start"))],
            &["start"],
            &[],
            "One bucket of a series.",
        ),
    );
    schemas.insert(
        "Series".to_owned(),
        object(
            Map::from_iter([
                (
                    "period".to_owned(),
                    json!({ "type": "string", "enum": ["hour", "day"] }),
                ),
                ("bucket_seconds".to_owned(), count()),
                ("from".to_owned(), time("the first bucket's start")),
                ("to".to_owned(), time("the last bucket's start")),
                ("cache".to_owned(), nullable("the cache asked for, if any")),
                ("group".to_owned(), nullable("the group asked for, if any")),
                (
                    "client".to_owned(),
                    nullable("the named client asked for, if any"),
                ),
                ("type".to_owned(), nullable("the type asked for, if any")),
                (
                    "history_start".to_owned(),
                    time(
                        "the earliest bucket of the period kept, of the cache asked for or of \
                         any (the current one if none is stored); points before it are zeros \
                         for want of history, not of traffic",
                    ),
                ),
                (
                    "points".to_owned(),
                    json!({ "type": "array", "items": reference("Point") }),
                ),
            ]),
            &[
                "period",
                "bucket_seconds",
                "from",
                "to",
                "cache",
                "group",
                "client",
                "type",
                "history_start",
                "points",
            ]
            .map(str::to_owned),
            "`GET /stats?period=hour|day`: one point per bucket, zeros included.",
        ),
    );
    schemas.insert(
        "TopItem".to_owned(),
        with_counts(
            &[
                ("cache", string("the cache")),
                ("name", string("the group, the named client or the type")),
            ],
            &["cache", "name"],
            &[("objects", count())],
            "One group, named client or type and its counts over the window; a group also with \
             its storage and objects now.",
        ),
    );
    schemas.insert(
        "Top".to_owned(),
        object(
            Map::from_iter([
                (
                    "by".to_owned(),
                    json!({ "type": "string", "enum": ["group", "client", "type"] }),
                ),
                (
                    "window".to_owned(),
                    json!({ "type": "string", "enum": WINDOWS }),
                ),
                ("sort".to_owned(), string("the count ranked by")),
                ("cache".to_owned(), nullable("the cache asked for, if any")),
                (
                    "items".to_owned(),
                    json!({ "type": "array", "items": reference("TopItem") }),
                ),
            ]),
            &["by", "window", "sort", "cache", "items"].map(str::to_owned),
            "`GET /stats/top`: the most first, ties by cache and name.",
        ),
    );
    schemas.insert(
        "Purged".to_owned(),
        object(
            Map::from_iter([
                ("cache".to_owned(), string("the cache")),
                ("prefix".to_owned(), string("the key prefix")),
                ("purged".to_owned(), count()),
                ("in_use".to_owned(), count()),
            ]),
            &["cache", "prefix", "purged", "in_use"].map(str::to_owned),
            "`POST /purge`: the entries dropped, and those kept because a reader held them.",
        ),
    );
    schemas.insert(
        "PurgeStopped".to_owned(),
        object(
            Map::from_iter([
                ("error".to_owned(), string("what stopped it")),
                ("cache".to_owned(), string("the cache")),
                ("prefix".to_owned(), string("the key prefix")),
                ("purged".to_owned(), count()),
            ]),
            &["error", "cache", "prefix", "purged"].map(str::to_owned),
            "A purge that stopped part way: what it dropped before; nothing is applied in part, \
             so purging again finishes it.",
        ),
    );
    schemas.insert(
        "LogLevel".to_owned(),
        object(
            Map::from_iter([
                ("level".to_owned(), string("the level in force")),
                (
                    "configured".to_owned(),
                    string("the configured level, which comes back when the time is up"),
                ),
                (
                    "until".to_owned(),
                    json!({
                        "type": ["string", "null"],
                        "format": "date-time",
                        "description": "when the configured level comes back; null if in force",
                    }),
                ),
            ]),
            &["level", "configured", "until"].map(str::to_owned),
            "`POST /log-level`: the level now and when the configured one returns.",
        ),
    );
    schemas.insert(
        "Error".to_owned(),
        object(
            Map::from_iter([("error".to_owned(), string("what went wrong"))]),
            &["error".to_owned()],
            "An error.",
        ),
    );
    schemas
}

/// A query parameter of the admin API: what it is and its schema.
#[must_use]
pub(crate) fn parameter(name: &str) -> Option<(&'static str, Value)> {
    let counts: Vec<String> = counts_properties().0.keys().cloned().collect();
    Some(match name {
        "period" => (
            "a series of hourly or daily buckets in place of the summary",
            json!({ "type": "string", "enum": ["hour", "day"] }),
        ),
        "from" => (
            "the first bucket: RFC 3339, a date, or seconds since the epoch (default: 24 hours \
             or 30 days before `to`)",
            json!({ "type": "string" }),
        ),
        "to" => (
            "the last bucket, as `from` (default: the current one)",
            json!({ "type": "string" }),
        ),
        "cache" => ("one cache's rows only", json!({ "type": "string" })),
        "group" => (
            "one stats group's rows (a package, image, module...) in place of the caches'",
            json!({ "type": "string" }),
        ),
        "client" => (
            "one named client's rows in place of the caches'",
            json!({ "type": "string" }),
        ),
        "type" => (
            "one type's rows (an OCI `manifest` or `blob`...) in place of the caches'",
            json!({ "type": "string" }),
        ),
        "by" => (
            "rank groups, named clients or types (default `group`)",
            json!({ "type": "string", "enum": ["group", "client", "type"] }),
        ),
        "window" => (
            "the window counted (default `24h`)",
            json!({ "type": "string", "enum": WINDOWS }),
        ),
        "sort" => (
            "the count ranked by (default `requests`); `storage_bytes` and `objects` rank groups \
             by what they hold now",
            {
                let mut names = counts;
                names.retain(|name| name != "storage_bytes");
                names.extend(["storage_bytes".to_owned(), "objects".to_owned()]);
                json!({ "type": "string", "enum": names })
            },
        ),
        "limit" => (
            "the most items (default 20)",
            json!({ "type": "integer", "minimum": 1, "maximum": 1000 }),
        ),
        "prefix" => (
            "the key prefix: every entry of the cache whose key starts with it; empty for all",
            json!({ "type": "string" }),
        ),
        "level" => (
            "the level: `debug`, `info`, `warning` (or `warn`), `error`, `trace`, or `tracing` \
             filter directives such as `info,cachedaddy_core::fetch=debug`",
            json!({ "type": "string" }),
        ),
        "for" => (
            "how long, such as `10m` (at most `24h`); then the configured level again",
            json!({ "type": "string" }),
        ),
        _ => return None,
    })
}

/// Checks `value` against `schema`, resolving references in `schemas`: the subset of JSON
/// Schema these schemas use (`type`, `enum`, `minimum`, `maximum`, `properties`, `required`,
/// `additionalProperties: false`, `items`, `oneOf`, `$ref`). The first mismatch, by its path.
///
/// # Errors
///
/// What did not match, and where.
#[cfg(test)]
pub(crate) fn check(value: &Value, schema: &Value, at: &str) -> Result<(), String> {
    let schemas = schemas();
    check_in(&schemas, value, schema, at)
}

/// [`check`] against the named schema.
#[cfg(test)]
pub(crate) fn check_named(value: &Value, name: &str) -> Result<(), String> {
    check(value, &reference(name), name)
}

/// [`check`] of an admin endpoint's JSON answer against the schema its route documents for
/// `status`; an error if it documents no JSON for it.
#[cfg(test)]
pub(crate) fn check_answer(path: &str, status: u16, value: &Value) -> Result<(), String> {
    use crate::admin::{Answer, ROUTES};
    let answer = ROUTES
        .iter()
        .find(|route| route.path == path)
        .and_then(|route| route.answers.iter().find(|(code, ..)| *code == status))
        .map(|(_, _, answer)| *answer);
    match answer {
        Some(Answer::Json(name)) => check_named(value, name),
        Some(Answer::Either(one, other)) => check(
            value,
            &json!({ "oneOf": [reference(one), reference(other)] }),
            path,
        ),
        _ => Err(format!("{path} documents no JSON answer with {status}")),
    }
}

#[cfg(test)]
fn check_in(
    schemas: &Map<String, Value>,
    value: &Value,
    schema: &Value,
    at: &str,
) -> Result<(), String> {
    if let Some(target) = schema.get("$ref").and_then(Value::as_str) {
        let name = target.trim_start_matches("#/components/schemas/");
        let resolved = schemas
            .get(name)
            .ok_or_else(|| format!("{at}: no schema {name}"))?;
        return check_in(schemas, value, resolved, at);
    }
    if let Some(options) = schema.get("oneOf").and_then(Value::as_array) {
        let matching = options
            .iter()
            .filter(|option| check_in(schemas, value, option, at).is_ok())
            .count();
        return if matching == 1 {
            Ok(())
        } else {
            Err(format!("{at}: matches {matching} of oneOf, not one"))
        };
    }
    if let Some(types) = schema.get("type") {
        let types: Vec<&str> = match types {
            Value::String(one) => vec![one.as_str()],
            Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let fits = types.iter().any(|kind| match *kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_u64() || value.is_i64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        });
        if !fits {
            return Err(format!("{at}: {value} is not {types:?}"));
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.contains(value)
    {
        return Err(format!("{at}: {value} is not one of {options:?}"));
    }
    if let (Some(minimum), Some(number)) = (schema.get("minimum"), value.as_f64())
        && number < minimum.as_f64().unwrap_or(f64::MIN)
    {
        return Err(format!("{at}: {value} is below {minimum}"));
    }
    if let (Some(maximum), Some(number)) = (schema.get("maximum"), value.as_f64())
        && number > maximum.as_f64().unwrap_or(f64::MAX)
    {
        return Err(format!("{at}: {value} is above {maximum}"));
    }
    if let Some(fields) = value.as_object() {
        let properties = schema.get("properties").and_then(Value::as_object);
        for name in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !fields.contains_key(name) {
                return Err(format!("{at}: {name} is missing"));
            }
        }
        for (name, field) in fields {
            match properties.and_then(|properties| properties.get(name)) {
                Some(property) => check_in(schemas, field, property, &format!("{at}.{name}"))?,
                None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                    return Err(format!("{at}: {name} is not in the schema"));
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        for (index, item) in values.iter().enumerate() {
            check_in(schemas, item, items, &format!("{at}[{index}]"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_schema_is_read_off_the_counts_type() {
        let (properties, required) = counts_properties();
        let counts = serde_json::to_value(StatsCounts {
            requests: 3,
            storage_bytes: Some(9),
            ..StatsCounts::default()
        })
        .unwrap();
        assert_eq!(
            properties.keys().collect::<Vec<_>>(),
            counts.as_object().unwrap().keys().collect::<Vec<_>>()
        );
        assert!(!required.contains(&"storage_bytes".to_owned()));
        check_named(&counts, "Counts").unwrap();
    }

    #[test]
    fn the_check_is_strict() {
        let purged = json!({ "cache": "npm", "prefix": "", "purged": 2, "in_use": 0 });
        check_named(&purged, "Purged").unwrap();
        let extra = json!({ "cache": "npm", "prefix": "", "purged": 2, "in_use": 0, "x": 1 });
        assert!(
            check_named(&extra, "Purged")
                .unwrap_err()
                .contains("x is not")
        );
        let missing = json!({ "cache": "npm", "prefix": "", "purged": 2 });
        assert!(
            check_named(&missing, "Purged")
                .unwrap_err()
                .contains("in_use is missing")
        );
        let wrong = json!({ "cache": "npm", "prefix": "", "purged": -1, "in_use": 0 });
        assert!(check_named(&wrong, "Purged").is_err());
    }

    #[test]
    fn every_parameter_the_admin_api_takes_is_described() {
        for route in &crate::admin::ROUTES {
            for name in route.parameters {
                assert!(parameter(name).is_some(), "{} {name}", route.path);
            }
        }
    }
}
