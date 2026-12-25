//! Operator metrics in the Prometheus text format, read from the database at scrape time.
//!
//! Off unless `HIVEMIND_METRICS_ADDR` is set, and it accepts only a loopback or private address:
//! the figures are for the operator, never for the public network. Labels carry status names
//! only — no account, task, Worker or prompt.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// For reading the request and for sending the reply, not for the queries.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// PostgreSQL gives up on one figure after this long, so that a slow one costs only itself.
const QUERY_TIMEOUT: &str = "SET LOCAL statement_timeout = '2s'";
/// Scrapes within this time of each other get the same figures.
const REUSE_FOR: Duration = Duration::from_secs(10);

/// Parses the configured address and refuses any that the public network could reach.
pub fn metrics_address(value: &str) -> Result<SocketAddr> {
    let address: SocketAddr = value.trim().parse()?;
    let private = match address.ip() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    };
    if !private {
        bail!("HIVEMIND_METRICS_ADDR must be a loopback or private address");
    }
    Ok(address)
}

/// One gauge whose query returns (label value, number) rows. An empty label name means one series.
struct Gauge {
    name: &'static str,
    help: &'static str,
    label: &'static str,
    query: &'static str,
}

const GAUGES: &[Gauge] = &[
    Gauge {
        name: "hivemind_tasks",
        help: "Tasks by status. PENDING and QUEUED are the queue depth.",
        label: "status",
        query: "SELECT status::text, COUNT(*)::float8 FROM tasks GROUP BY status",
    },
    Gauge {
        name: "hivemind_oldest_waiting_task_seconds",
        help: "Age of the oldest task not yet dispatched.",
        label: "",
        query: "SELECT '', COALESCE(EXTRACT(EPOCH FROM NOW() - MIN(created_at)), 0)::float8
                FROM tasks WHERE status IN ('PENDING', 'QUEUED')",
    },
    Gauge {
        name: "hivemind_dispatch_latency_seconds",
        help: "Mean time from task creation to replica assignment over the last hour.",
        label: "",
        query:
            "SELECT '', COALESCE(AVG(EXTRACT(EPOCH FROM r.assigned_at - t.created_at)), 0)::float8
                FROM managed_consensus_replicas r JOIN tasks t ON t.task_id = r.task_id
                WHERE r.assigned_at > NOW() - INTERVAL '1 hour'",
    },
    Gauge {
        name: "hivemind_consensus_replicas",
        help: "Consensus replicas assigned in the last 24 hours, by state.",
        label: "state",
        query: "SELECT state::text, COUNT(*)::float8 FROM managed_consensus_replicas
                WHERE assigned_at > NOW() - INTERVAL '24 hours' GROUP BY state",
    },
    Gauge {
        name: "hivemind_consensus_divergent_tasks",
        help: "Tasks of the last 24 hours whose replicas reported more than one result.",
        label: "",
        query: "SELECT '', COUNT(*)::float8 FROM (
                    SELECT task_id FROM managed_consensus_replicas
                    WHERE result_digest IS NOT NULL AND assigned_at > NOW() - INTERVAL '24 hours'
                    GROUP BY task_id HAVING COUNT(DISTINCT result_digest) > 1) d",
    },
    Gauge {
        name: "hivemind_unsettled_completed_tasks",
        help: "Completed tasks still unsettled after five minutes: settlement is failing.",
        label: "",
        query: "SELECT '', COUNT(*)::float8 FROM tasks
                WHERE status = 'COMPLETED' AND NOT billing_settled
                  AND last_update < NOW() - INTERVAL '5 minutes'",
    },
    Gauge {
        name: "hivemind_output_shards",
        help: "Stored-output shards by state. Anything but stored is awaiting upload or repair.",
        label: "state",
        query: "SELECT state::text, COUNT(*)::float8 FROM output_shards GROUP BY state",
    },
    Gauge {
        name: "hivemind_llm_requests",
        help: "LLM requests by settlement status, including refunds and interrupted streams.",
        label: "status",
        query: "SELECT status::text, COUNT(*)::float8 FROM llm_inference_requests GROUP BY status",
    },
    Gauge {
        name: "hivemind_llm_answer_checks",
        help: "Sampled model answers by verdict.",
        label: "verdict",
        query: "SELECT verdict::text, COUNT(*)::float8 FROM llm_answer_checks GROUP BY verdict",
    },
];

async fn read(pool: &PgPool, query: &'static str) -> sqlx::Result<Vec<(String, f64)>> {
    let mut tx = pool.begin().await?;
    sqlx::query(QUERY_TIMEOUT).execute(&mut *tx).await?;
    let rows = sqlx::query_as(query).fetch_all(&mut *tx).await?;
    tx.rollback().await?;
    Ok(rows)
}

/// The whole exposition. A figure that cannot be read is left out, logged and counted in
/// `hivemind_metrics_unreadable`; it is an error only when none can be read.
async fn render(pool: &PgPool, gauges: &[Gauge]) -> Result<String> {
    let mut out = String::new();
    let mut unreadable = 0;
    for gauge in gauges {
        let rows = match read(pool, gauge.query).await {
            Ok(rows) => rows,
            // Without a connection the others would only wait for one in turn.
            Err(error @ (sqlx::Error::PoolTimedOut | sqlx::Error::Io(_))) => {
                return Err(error.into())
            }
            Err(error) => {
                tracing::warn!(gauge = gauge.name, %error, "a metric could not be read");
                unreadable += 1;
                continue;
            }
        };
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n",
            name = gauge.name,
            help = gauge.help
        ));
        for (label, value) in rows {
            if gauge.label.is_empty() {
                out.push_str(&format!("{} {value}\n", gauge.name));
            } else {
                // Status names come from Nodepool; anything unexpected is made harmless.
                let label_value: String = label
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                out.push_str(&format!(
                    "{}{{{}=\"{label_value}\"}} {value}\n",
                    gauge.name, gauge.label
                ));
            }
        }
    }
    if unreadable == gauges.len() {
        bail!("no metric could be read");
    }
    out.push_str(&format!(
        "# HELP hivemind_metrics_unreadable Metrics left out of this reply because reading them failed.\n\
         # TYPE hivemind_metrics_unreadable gauge\nhivemind_metrics_unreadable {unreadable}\n"
    ));
    Ok(out)
}

/// The figures last read. The lock is held while reading, so there is one reader at a time
/// however many scrapes arrive.
#[derive(Default)]
struct Latest(Mutex<Option<(Instant, String)>>);

impl Latest {
    async fn get(&self, pool: &PgPool) -> Result<String> {
        let mut latest = self.0.lock().await;
        if let Some((read_at, body)) = latest.as_ref() {
            if read_at.elapsed() < REUSE_FOR {
                return Ok(body.clone());
            }
        }
        let body = render(pool, GAUGES).await?;
        *latest = Some((Instant::now(), body.clone()));
        Ok(body)
    }
}

/// Serves `GET /metrics` until the process stops.
pub async fn serve(listener: TcpListener, pool: PgPool) {
    let latest = Arc::new(Latest::default());
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (pool, latest) = (pool.clone(), latest.clone());
        tokio::spawn(async move {
            let mut request = [0_u8; 1024];
            let Ok(Ok(read)) =
                tokio::time::timeout(REQUEST_TIMEOUT, stream.read(&mut request)).await
            else {
                return;
            };
            let (status, body) = if !request[..read].starts_with(b"GET /metrics ") {
                ("404 Not Found", String::new())
            } else {
                match latest.get(&pool).await {
                    Ok(body) => ("200 OK", body),
                    Err(error) => {
                        tracing::warn!(%error, "metrics could not be read");
                        ("503 Service Unavailable", String::new())
                    }
                }
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, async {
                stream.write_all(reply.as_bytes()).await?;
                stream.shutdown().await
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_and_private_addresses_are_accepted() {
        for good in [
            "127.0.0.1:9100",
            "10.1.2.3:9100",
            "192.168.0.5:1",
            "[::1]:9100",
        ] {
            assert!(metrics_address(good).is_ok(), "{good}");
        }
        for bad in ["0.0.0.0:9100", "8.8.8.8:9100", "[::]:9100", "localhost", ""] {
            assert!(metrics_address(bad).is_err(), "{bad}");
        }
    }

    async fn migrated(name: &str) -> Option<hivemind_database::postgres::IsolatedTestPool> {
        let config = hivemind_config::HivemindConfig::for_test();
        let fixture =
            match hivemind_database::postgres::create_isolated_test_pool_with_config(&config, name)
                .await
            {
                Ok(fixture) => fixture,
                Err(error) => {
                    assert!(
                        std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err(),
                        "{error}"
                    );
                    return None;
                }
            };
        hivemind_database::postgres::run_migrations(&fixture.pool)
            .await
            .unwrap();
        Some(fixture)
    }

    async fn scrape(address: SocketAddr) -> String {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    #[tokio::test]
    async fn a_figure_that_fails_or_is_too_slow_costs_only_itself() {
        let Some(fixture) = migrated("metrics_slow").await else {
            return;
        };
        let gauge = |name, query| Gauge {
            name,
            help: "h",
            label: "",
            query,
        };
        let good = "SELECT '', 7::float8";
        let gauges = [
            gauge("slow", "SELECT '', 1::float8 FROM pg_sleep(30)"),
            gauge("broken", "SELECT '', 1::float8 FROM no_such_table"),
            gauge("good", good),
        ];
        let begun = Instant::now();
        let body = render(&fixture.pool, &gauges).await.unwrap();
        assert!(begun.elapsed() < Duration::from_secs(15));
        assert!(body.contains("\ngood 7\n"), "{body}");
        assert!(body.contains("hivemind_metrics_unreadable 2\n"), "{body}");
        assert!(!body.contains("broken") && !body.contains("slow"), "{body}");
        assert!(render(&fixture.pool, &gauges[1..2]).await.is_err());
        fixture.cleanup().await.ok();
    }

    #[tokio::test]
    async fn every_gauge_reads_the_migrated_schema_and_reports_a_queued_task() {
        let Some(fixture) = migrated("metrics").await else {
            return;
        };
        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('secret-task', 'secret-owner')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, fixture.pool.clone()));
        let reply = scrape(address).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(
            reply.contains("hivemind_tasks{status=\"PENDING\"} 1\n"),
            "{reply}"
        );
        assert!(reply.contains("hivemind_metrics_unreadable 0\n"), "{reply}");
        assert!(!reply.contains("secret"), "no identifiers may appear");

        // A second scrape straight away does not go to the database again.
        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('second', 'owner')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(scrape(address).await, reply);
        server.abort();
        fixture.cleanup().await.ok();
    }
}
