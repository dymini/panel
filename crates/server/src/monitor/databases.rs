//! Database health history for the console charts.
//!
//! Every 30 seconds each running managed database reports its overview
//! numbers (the same ones `GET …/db/overview` shows). Gauges are stored as
//! they are; counters become per-second rates. Samples go to
//! `metrics_samples` with source `database`, so `GET /api/v1/metrics` and the
//! rollups serve them like any other metric.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use dymini_panel_core::dbconsole::DbStat;
use futures_util::StreamExt;
use uuid::Uuid;

use super::{insert_samples, Sample};
use crate::routes::db_console::{sample_stats, SampleTarget};
use crate::AppState;

pub const DATABASE_SAMPLE_SECS: u64 = 30;
const CONCURRENCY: usize = 4;

/// Gauges copied from a stat key to a metric name.
const GAUGES: &[(&str, &str)] = &[
    ("connections", "db_connections"),
    ("active_connections", "db_active_connections"),
    ("cache_hit_ratio", "db_cache_hit_ratio"),
    ("size_bytes", "db_size_bytes"),
    ("used_memory", "db_memory_bytes"),
    ("keys", "db_keys"),
    ("longest_query_secs", "db_longest_query_secs"),
    ("waiting_locks", "db_waiting_locks"),
    ("blocked_clients", "db_blocked_clients"),
];

/// Rates: metric name and the counters summed for it.
const RATES: &[(&str, &[&str])] = &[
    (
        "db_ops_per_sec",
        &["commits", "rollbacks", "queries", "commands"],
    ),
    ("db_reads_per_sec", &["rows_read", "selects"]),
    (
        "db_writes_per_sec",
        &[
            "rows_inserted",
            "rows_updated",
            "rows_deleted",
            "inserts",
            "updates",
            "deletes",
        ],
    ),
];

/// Metric names the sampler writes, for the docs and the clients.
pub const DATABASE_METRICS: &[&str] = &[
    "db_connections",
    "db_active_connections",
    "db_cache_hit_ratio",
    "db_size_bytes",
    "db_memory_bytes",
    "db_keys",
    "db_longest_query_secs",
    "db_waiting_locks",
    "db_blocked_clients",
    "db_ops_per_sec",
    "db_reads_per_sec",
    "db_writes_per_sec",
];

/// The metrics recorded for an engine, in display order.
pub fn metrics_for(engine: dymini_panel_core::Engine) -> Vec<&'static str> {
    use dymini_panel_core::Engine;
    let skip: &[&str] = match engine {
        Engine::Postgres => &["db_memory_bytes", "db_keys", "db_blocked_clients"],
        Engine::Mysql | Engine::Mariadb => &[
            "db_memory_bytes",
            "db_keys",
            "db_blocked_clients",
            "db_longest_query_secs",
            "db_waiting_locks",
        ],
        Engine::Redis => &[
            "db_active_connections",
            "db_size_bytes",
            "db_longest_query_secs",
            "db_waiting_locks",
            "db_reads_per_sec",
            "db_writes_per_sec",
        ],
        Engine::Mongo => &[
            "db_cache_hit_ratio",
            "db_keys",
            "db_longest_query_secs",
            "db_waiting_locks",
            "db_blocked_clients",
            "db_reads_per_sec",
            "db_writes_per_sec",
        ],
    };
    DATABASE_METRICS
        .iter()
        .copied()
        .filter(|metric| !skip.contains(metric))
        .collect()
}

/// Counter totals of the previous sample of one database.
#[derive(Clone)]
pub struct Previous {
    at: DateTime<Utc>,
    totals: HashMap<&'static str, f64>,
}

/// Samples for one database. A counter that went down (restart) gives no
/// rate for that interval.
pub fn database_samples(
    server_id: Uuid,
    service_id: Uuid,
    stats: &[DbStat],
    at: DateTime<Utc>,
    previous: Option<&Previous>,
) -> (Vec<Sample>, Previous) {
    let value = |key: &str| stats.iter().find(|s| s.key == key).map(|s| s.value);
    let mut samples = Vec::new();
    for (key, metric) in GAUGES {
        if let Some(value) = value(key) {
            samples.push(Sample {
                server_id,
                service_id: Some(service_id),
                source: "database",
                metric,
                value,
            });
        }
    }
    let mut totals = HashMap::new();
    for (metric, keys) in RATES {
        let parts: Vec<f64> = keys.iter().filter_map(|key| value(key)).collect();
        if parts.is_empty() {
            continue;
        }
        let total: f64 = parts.iter().sum();
        totals.insert(*metric, total);
        if let Some(previous) = previous {
            let seconds = (at - previous.at).num_milliseconds() as f64 / 1000.0;
            if let Some(before) = previous.totals.get(metric) {
                if seconds > 0.0 && total >= *before {
                    samples.push(Sample {
                        server_id,
                        service_id: Some(service_id),
                        source: "database",
                        metric,
                        value: (total - before) / seconds,
                    });
                }
            }
        }
    }
    (samples, Previous { at, totals })
}

pub async fn run(state: AppState) {
    let mut previous = HashMap::new();
    let mut ticker = tokio::time::interval(Duration::from_secs(DATABASE_SAMPLE_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if let Err(error) = sample(&state, &mut previous).await {
            tracing::debug!(%error, "database metrics sample failed");
        }
    }
}

async fn sample(
    state: &AppState,
    previous: &mut HashMap<Uuid, (SampleTarget, Previous)>,
) -> anyhow::Result<()> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid)>(
        r#"
        SELECT id, server_id FROM services
        WHERE kind = 'database' AND status = 'running' AND current_container_id IS NOT NULL
          AND spec->>'engine' IN ('postgres', 'mysql', 'mariadb', 'mongo', 'redis')
        UNION ALL
        SELECT db.id, stack.server_id FROM compose_databases db
        JOIN services stack ON stack.id = db.stack_id
        WHERE stack.kind = 'compose' AND stack.status = 'running'
        "#,
    )
    .fetch_all(&state.pool)
    .await?;
    previous.retain(|id, _| rows.iter().any(|(target, _)| target == id));
    let results: Vec<_> = futures_util::stream::iter(rows)
        .map(|(id, server_id)| async move {
            let stats = tokio::time::timeout(Duration::from_secs(20), sample_stats(state, id))
                .await
                .ok()
                .and_then(Result::ok);
            (id, server_id, stats)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let at = Utc::now();
    let mut samples = Vec::new();
    for (service_id, server_id, stats) in results {
        let Some((target, stats)) = stats else {
            previous.remove(&service_id);
            continue;
        };
        // A Compose connection can keep its ID while switching databases.
        let last = previous
            .get(&service_id)
            .filter(|(before, _)| before == &target)
            .map(|(_, counters)| counters);
        let (found, next) = database_samples(server_id, service_id, &stats, at, last);
        samples.extend(found);
        previous.insert(service_id, (target, next));
    }
    insert_samples(&state.pool, at, &samples).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(key: &str, value: f64) -> DbStat {
        DbStat {
            key: key.into(),
            label: key.into(),
            value,
            unit: "count".into(),
        }
    }

    #[test]
    fn gauges_now_and_rates_from_the_second_sample() {
        let (server, service) = (Uuid::new_v4(), Uuid::new_v4());
        let start = Utc::now();
        let first = [
            stat("connections", 4.0),
            stat("commits", 100.0),
            stat("rollbacks", 10.0),
            stat("rows_inserted", 10.0),
            stat("rows_updated", 5.0),
        ];
        let (samples, previous) = database_samples(server, service, &first, start, None);
        let names: Vec<&str> = samples.iter().map(|s| s.metric).collect();
        assert_eq!(names, ["db_connections"]);
        let later = [
            stat("connections", 6.0),
            stat("commits", 400.0),
            stat("rollbacks", 40.0),
            stat("rows_inserted", 40.0),
            stat("rows_updated", 35.0),
        ];
        let (samples, previous) = database_samples(
            server,
            service,
            &later,
            start + chrono::Duration::seconds(30),
            Some(&previous),
        );
        let rate = |name: &str| samples.iter().find(|s| s.metric == name).map(|s| s.value);
        assert_eq!(rate("db_ops_per_sec"), Some(11.0));
        assert_eq!(rate("db_writes_per_sec"), Some(2.0));
        assert!(samples
            .iter()
            .all(|s| s.source == "database" && s.service_id == Some(service)));
        let restarted = [stat("commits", 3.0)];
        let (samples, _) = database_samples(
            server,
            service,
            &restarted,
            start + chrono::Duration::seconds(60),
            Some(&previous),
        );
        assert!(samples.iter().all(|s| s.metric != "db_ops_per_sec"));
    }

    #[test]
    fn engines_list_their_metrics() {
        let redis = metrics_for(dymini_panel_core::Engine::Redis);
        assert!(redis.contains(&"db_memory_bytes") && !redis.contains(&"db_size_bytes"));
        assert!(metrics_for(dymini_panel_core::Engine::Postgres).contains(&"db_waiting_locks"));
        assert_eq!(
            metrics_for(dymini_panel_core::Engine::Mongo),
            [
                "db_connections",
                "db_active_connections",
                "db_size_bytes",
                "db_memory_bytes",
                "db_ops_per_sec",
            ]
        );
    }

    #[test]
    fn every_written_metric_is_listed() {
        for (_, metric) in GAUGES {
            assert!(DATABASE_METRICS.contains(metric));
        }
        for (metric, _) in RATES {
            assert!(DATABASE_METRICS.contains(metric));
        }
    }
}
