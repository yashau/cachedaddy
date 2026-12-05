//! What the admin listener serves from the history: `/stats` (the summary of recent windows),
//! the series of buckets over a range, and `/stats/top` (groups or clients ranked), each with the
//! counts not flushed yet added to the current bucket.

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Duration;

use cachedaddy_api::{
    CacheName, DimensionKind, GroupUsage, Period, Result, StatsCounts, StatsQuery, StatsRow,
    UsageOrder,
};
use serde_json::{Map, Value, json};

use super::query::{Params, parse_time, rfc3339};
use super::{Stats, at, floor};

impl Stats {
    /// The rows of `query`, with the counts not flushed yet added to the current bucket's.
    async fn rows(&self, query: StatsQuery) -> Result<Vec<StatsRow>> {
        let mut rows = self.store.stats(query.clone()).await?;
        let length = match query.period {
            Period::Hour => self.bucket(),
            Period::Day => self.day(),
        };
        let start = at(floor(self.clock.now(), length));
        for (cache, dimension, counts) in self.accumulator.peek() {
            let Ok(cache) = CacheName::new(&cache) else {
                continue;
            };
            let row = StatsRow {
                start,
                cache,
                dimension,
                counts,
            };
            if query.matches(&row) {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// Where the kept history of `period` begins, for every cache or one: the start of the
    /// earliest bucket with a whole-cache row, or the current bucket's if none is stored yet
    /// (its counts are live until the first flush).
    async fn history_start(&self, period: Period, cache: Option<CacheName>) -> Result<Value> {
        let length = match period {
            Period::Hour => self.bucket(),
            Period::Day => self.day(),
        };
        let current = at(floor(self.clock.now(), length));
        let first = self.store.stats_start(period, cache).await?;
        Ok(json!(rfc3339(
            first.map_or(current, |first| first.min(current))
        )))
    }

    /// Where the hourly and the daily history of every cache or one begin.
    async fn history_starts(&self, cache: Option<CacheName>) -> Result<Value> {
        Ok(json!({
            "hour": self.history_start(Period::Hour, cache.clone()).await?,
            "day": self.history_start(Period::Day, cache).await?,
        }))
    }

    /// `/stats`: per cache and in total, the counts of the last 24 hours (hourly buckets) and of
    /// the last 7 and 30 days (daily buckets, today's included), with each cache's storage now
    /// and where its hourly and daily history begin.
    ///
    /// # Errors
    ///
    /// The store's error.
    pub async fn summary(&self) -> Result<Value> {
        let now = self.clock.now();
        let (bucket, day) = (self.bucket(), self.day());
        let windows = [
            (
                "24h",
                Period::Hour,
                floor(now, bucket).saturating_sub(23 * bucket),
            ),
            ("7d", Period::Day, floor(now, day).saturating_sub(6 * day)),
            ("30d", Period::Day, floor(now, day).saturating_sub(29 * day)),
        ];
        let caches = self
            .caches
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut per_cache: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut total = Map::new();
        for (window, period, from) in windows {
            let rows = self
                .rows(StatsQuery {
                    period,
                    from: at(from),
                    to: now + Duration::from_secs(day),
                    cache: None,
                    kind: Some(DimensionKind::Cache),
                    name: None,
                })
                .await?;
            let mut sums: BTreeMap<String, StatsCounts> = caches
                .iter()
                .map(|(name, _)| (name.as_str().to_owned(), StatsCounts::default()))
                .collect();
            let mut all = StatsCounts::default();
            for row in &rows {
                let counts = StatsCounts {
                    storage_bytes: None,
                    ..row.counts
                };
                sums.entry(row.cache.as_str().to_owned())
                    .or_default()
                    .add(&counts);
                all.add(&counts);
            }
            for (cache, counts) in sums {
                per_cache
                    .entry(cache)
                    .or_default()
                    .insert(window.to_owned(), json!(counts));
            }
            total.insert(window.to_owned(), json!(all));
        }
        let mut storage_total = 0u64;
        let mut objects_total = 0u64;
        let mut listed = Vec::new();
        for (cache, mut fields) in per_cache {
            let configured = caches.iter().find(|(name, _)| name.as_str() == cache);
            let mut item = Map::new();
            item.insert("cache".to_owned(), json!(cache));
            item.insert(
                "ecosystem".to_owned(),
                configured.map_or(Value::Null, |(_, ecosystem)| json!(ecosystem)),
            );
            item.insert("configured".to_owned(), json!(configured.is_some()));
            if let Ok(name) = CacheName::new(&cache) {
                item.insert(
                    "history_start".to_owned(),
                    self.history_starts(Some(name)).await?,
                );
            }
            if let Some((name, _)) = configured {
                let size = self.store.cache_size(name.clone()).await?;
                let objects = self.store.cache_objects(name.clone()).await?;
                storage_total += size;
                objects_total += objects;
                item.insert("storage_bytes".to_owned(), json!(size));
                item.insert("objects".to_owned(), json!(objects));
            }
            item.append(&mut fields);
            listed.push(Value::Object(item));
        }
        total.insert(
            "storage_bytes".to_owned(),
            json!(self.store.total_size().await?),
        );
        total.insert("storage_bytes_cached".to_owned(), json!(storage_total));
        total.insert("objects".to_owned(), json!(objects_total));
        total.insert("history_start".to_owned(), self.history_starts(None).await?);
        Ok(json!({
            "generated_at": rfc3339(now),
            "bucket_seconds": bucket,
            "caches": listed,
            "total": total,
        }))
    }

    /// `/stats?period=hour|day`: one point per bucket from `from` to `to` (zeros included), for
    /// every cache together or one, and for a whole cache or one group, client or type; with
    /// where that cache's (or every cache's) history of the period begins.
    ///
    /// # Errors
    ///
    /// [`cachedaddy_api::Error::Invalid`] for a bad parameter; the store's error.
    #[expect(
        clippy::too_many_lines,
        reason = "the parameters, the query and the points, read in one place"
    )]
    pub async fn series(&self, params: &Params) -> Result<Value> {
        let now = self.clock.now();
        let invalid = |message: String| cachedaddy_api::Error::Invalid(message);
        let period = match params.get("period") {
            Some("hour") => Period::Hour,
            Some("day") => Period::Day,
            other => {
                return Err(invalid(format!(
                    "period must be hour or day, not {:?}",
                    other.unwrap_or("")
                )));
            }
        };
        let length = match period {
            Period::Hour => self.bucket(),
            Period::Day => self.day(),
        };
        let current = floor(now, length);
        let to = match params.get("to") {
            Some(to) => floor(
                parse_time(to).ok_or_else(|| invalid(format!("to: {to:?} is not a time")))?,
                length,
            ),
            None => current,
        };
        let from = match params.get("from") {
            Some(from) => floor(
                parse_time(from).ok_or_else(|| invalid(format!("from: {from:?} is not a time")))?,
                length,
            ),
            None => to.saturating_sub(length * if period == Period::Hour { 23 } else { 29 }),
        };
        if from > to {
            return Err(invalid("from is after to".to_owned()));
        }
        let points = (to - from) / length + 1;
        if points > MAX_POINTS {
            return Err(invalid(format!(
                "{points} buckets asked for; at most {MAX_POINTS} at once"
            )));
        }
        let cache = params
            .get("cache")
            .map(|name| {
                CacheName::new(name)
                    .map_err(|_| invalid(format!("cache: {name:?} is not a cache name")))
            })
            .transpose()?;
        let named: Vec<(DimensionKind, &str)> = [
            (DimensionKind::Group, "group"),
            (DimensionKind::Client, "client"),
            (DimensionKind::Type, "type"),
        ]
        .into_iter()
        .filter_map(|(kind, key)| Some((kind, params.get(key)?)))
        .collect();
        let (kind, name) = match named.as_slice() {
            [] => (DimensionKind::Cache, None),
            [(kind, name)] => (*kind, Some((*name).to_owned())),
            _ => {
                return Err(invalid(
                    "give one of group, client and type, not several".to_owned(),
                ));
            }
        };
        let rows = self
            .rows(StatsQuery {
                period,
                from: at(from),
                to: at(to + length),
                cache: cache.clone(),
                kind: Some(kind),
                name: name.clone(),
            })
            .await?;
        let mut sums: BTreeMap<u64, StatsCounts> = (0..points)
            .map(|i| (from + i * length, StatsCounts::default()))
            .collect();
        // Storage is a level per cache: summed across caches, the latest level of each.
        let mut levels: BTreeMap<u64, BTreeMap<String, u64>> = BTreeMap::new();
        for row in rows {
            let start = floor(row.start, length);
            if let Some(level) = row.counts.storage_bytes {
                levels
                    .entry(start)
                    .or_default()
                    .insert(row.cache.as_str().to_owned(), level);
            }
            if let Some(sum) = sums.get_mut(&start) {
                sum.add(&StatsCounts {
                    storage_bytes: None,
                    ..row.counts
                });
            }
        }
        let points: Vec<Value> = sums
            .into_iter()
            .map(|(start, mut counts)| {
                counts.storage_bytes = levels.get(&start).map(|l| l.values().sum());
                let mut point = Map::new();
                point.insert("start".to_owned(), json!(rfc3339(at(start))));
                if let Value::Object(mut fields) = json!(counts) {
                    point.append(&mut fields);
                }
                Value::Object(point)
            })
            .collect();
        let history_start = self.history_start(period, cache.clone()).await?;
        Ok(json!({
            "period": match period { Period::Hour => "hour", Period::Day => "day" },
            "bucket_seconds": length,
            "from": rfc3339(at(from)),
            "to": rfc3339(at(to)),
            "cache": cache.as_ref().map(CacheName::as_str),
            "group": (kind == DimensionKind::Group).then_some(name.as_deref()).flatten(),
            "client": (kind == DimensionKind::Client).then_some(name.as_deref()).flatten(),
            "type": (kind == DimensionKind::Type).then_some(name.as_deref()).flatten(),
            "history_start": history_start,
            "points": points,
        }))
    }

    /// `/stats/top`: the groups, named clients or types with the most of one count over the last 24
    /// hours, 7 or 30 days, for every cache or one; or the groups holding the most storage or
    /// objects now. Groups carry their storage and objects now beside their counts.
    ///
    /// # Errors
    ///
    /// [`cachedaddy_api::Error::Invalid`] for a bad parameter; the store's error.
    #[expect(
        clippy::too_many_lines,
        reason = "the parameters, the two rankings and the items, read in one place"
    )]
    pub async fn top(&self, params: &Params) -> Result<Value> {
        let now = self.clock.now();
        let invalid = |message: String| cachedaddy_api::Error::Invalid(message);
        let kind = match params.get("by").unwrap_or("group") {
            "group" => DimensionKind::Group,
            "client" => DimensionKind::Client,
            "type" => DimensionKind::Type,
            other => {
                return Err(invalid(format!(
                    "by must be group, client or type, not {other:?}"
                )));
            }
        };
        let (bucket, day) = (self.bucket(), self.day());
        let window = params.get("window").unwrap_or("24h");
        let (period, from) = match window {
            "24h" => (Period::Hour, floor(now, bucket).saturating_sub(23 * bucket)),
            "7d" => (Period::Day, floor(now, day).saturating_sub(6 * day)),
            "30d" => (Period::Day, floor(now, day).saturating_sub(29 * day)),
            other => {
                return Err(invalid(format!(
                    "window must be 24h, 7d or 30d, not {other:?}"
                )));
            }
        };
        let sort = params.get("sort").unwrap_or("requests");
        let usage = match sort {
            "storage_bytes" => Some(UsageOrder::Bytes),
            "objects" => Some(UsageOrder::Objects),
            _ => None,
        };
        let index = SORTS.iter().position(|name| *name == sort);
        if index.is_none() && usage.is_none() {
            return Err(invalid(format!(
                "sort must be one of {}, storage_bytes, objects, not {sort:?}",
                SORTS.join(", ")
            )));
        }
        if usage.is_some() && kind != DimensionKind::Group {
            return Err(invalid(format!(
                "sort={sort} ranks groups by what they hold: it needs by=group"
            )));
        }
        let limit = match params.get("limit") {
            Some(limit) => limit
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=MAX_TOP).contains(n))
                .ok_or_else(|| invalid(format!("limit must be from 1 to {MAX_TOP}")))?,
            None => 20,
        };
        let cache = params
            .get("cache")
            .map(|name| {
                CacheName::new(name)
                    .map_err(|_| invalid(format!("cache: {name:?} is not a cache name")))
            })
            .transpose()?;
        let rows = self
            .rows(StatsQuery {
                period,
                from: at(from),
                to: now + Duration::from_secs(day),
                cache: cache.clone(),
                kind: Some(kind),
                name: None,
            })
            .await?;
        let mut sums: BTreeMap<(String, String), StatsCounts> = BTreeMap::new();
        for row in rows {
            sums.entry((
                row.cache.as_str().to_owned(),
                row.dimension.name().to_owned(),
            ))
            .or_default()
            .add(&row.counts);
        }
        // Ranked by what the groups hold now (the store keeps it with the entries), or by a
        // count over the window; most first, ties by cache and name, so the order is stable.
        let (items, held): (Vec<Ranked>, Vec<GroupUsage>) = if let Some(order) = usage {
            let held = self.store.top_groups(cache.clone(), order, limit).await?;
            let items = held
                .iter()
                .map(|usage| {
                    let key = (usage.cache.as_str().to_owned(), usage.group.clone());
                    let counts = sums.get(&key).copied().unwrap_or_default();
                    (key, counts)
                })
                .collect();
            (items, held)
        } else {
            let index = index.unwrap_or_default();
            let mut items: Vec<Ranked> = sums.into_iter().collect();
            items.sort_by(|a, b| {
                b.1.counts()[index]
                    .cmp(&a.1.counts()[index])
                    .then(a.0.cmp(&b.0))
            });
            items.truncate(limit);
            let held = if kind == DimensionKind::Group {
                let groups = items
                    .iter()
                    .filter_map(|((cache, name), _)| {
                        Some((CacheName::new(cache).ok()?, name.clone()))
                    })
                    .collect();
                self.store.group_usage(groups).await?
            } else {
                Vec::new()
            };
            (items, held)
        };
        let items: Vec<Value> = items
            .into_iter()
            .map(|((cache, name), counts)| {
                let mut item = Map::new();
                if let Value::Object(mut fields) = json!(counts) {
                    item.append(&mut fields);
                }
                if kind == DimensionKind::Group {
                    let now = held
                        .iter()
                        .find(|u| u.cache.as_str() == cache && u.group == name);
                    item.insert(
                        "storage_bytes".to_owned(),
                        json!(now.map_or(0, |u| u.bytes)),
                    );
                    item.insert("objects".to_owned(), json!(now.map_or(0, |u| u.objects)));
                }
                let mut named = Map::new();
                named.insert("cache".to_owned(), json!(cache));
                named.insert("name".to_owned(), json!(name));
                named.append(&mut item);
                Value::Object(named)
            })
            .collect();
        Ok(json!({
            "by": kind.as_str(),
            "window": window,
            "sort": sort,
            "cache": cache.as_ref().map(CacheName::as_str),
            "items": items,
        }))
    }
}

/// One item `/stats/top` ranks: (cache, group, client or type) and its counts over the window.
type Ranked = ((String, String), StatsCounts);

/// The counts `/stats/top` sorts by, in [`StatsCounts::counts`] order.
const SORTS: [&str; StatsCounts::LEN] = StatsCounts::NAMES;

/// The most buckets one `/stats?period=` answer has.
const MAX_POINTS: u64 = 10_000;

/// The most items `/stats/top` lists.
const MAX_TOP: usize = 1000;
