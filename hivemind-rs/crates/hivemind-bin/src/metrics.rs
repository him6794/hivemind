//! Operator metrics in the Prometheus text format, read from the database at scrape time.
//!
//! Off unless `HIVEMIND_METRICS_ADDR` is set, and it accepts only a loopback or private address:
//! the figures are for the operator, never for the public network. Labels carry status names
//! only — no account, task, Worker or prompt.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{bail, Result};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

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
        help: "Consensus replicas by state.",
        label: "state",
        query:
            "SELECT state::text, COUNT(*)::float8 FROM managed_consensus_replicas GROUP BY state",
    },
    Gauge {
        name: "hivemind_consensus_divergent_tasks",
        help: "Tasks whose successful replicas reported more than one result.",
        label: "",
        query: "SELECT '', COUNT(*)::float8 FROM (
                    SELECT task_id FROM managed_consensus_replicas WHERE result_digest IS NOT NULL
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

/// The whole exposition. A query that fails is reported, not silently left out.
pub async fn render(pool: &PgPool) -> Result<String> {
    let mut out = String::new();
    for gauge in GAUGES {
        let rows: Vec<(String, f64)> = sqlx::query_as(gauge.query).fetch_all(pool).await?;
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
    Ok(out)
}

/// Serves `GET /metrics` until the process stops.
pub async fn serve(listener: TcpListener, pool: PgPool) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let pool = pool.clone();
        tokio::spawn(async move {
            let exchange = async {
                let mut request = [0_u8; 1024];
                let read = stream.read(&mut request).await?;
                let (status, body) = if !request[..read].starts_with(b"GET /metrics ") {
                    ("404 Not Found", String::new())
                } else {
                    match render(&pool).await {
                        Ok(body) => ("200 OK", body),
                        Err(error) => {
                            tracing::warn!(%error, "metrics could not be read");
                            ("500 Internal Server Error", String::new())
                        }
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(body.as_bytes()).await?;
                stream.shutdown().await
            };
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, exchange).await;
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

    #[tokio::test]
    async fn every_gauge_reads_the_migrated_schema_and_reports_a_queued_task() {
        let config = hivemind_config::HivemindConfig::for_test();
        let fixture = match hivemind_database::postgres::create_isolated_test_pool_with_config(
            &config, "metrics",
        )
        .await
        {
            Ok(fixture) => fixture,
            Err(error) => {
                assert!(
                    std::env::var("HIVEMIND_REQUIRE_TEST_DATABASE").is_err(),
                    "{error}"
                );
                return;
            }
        };
        hivemind_database::postgres::run_migrations(&fixture.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tasks (task_id, owner) VALUES ('secret-task', 'secret-owner')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, fixture.pool.clone()));
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        server.abort();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(
            reply.contains("hivemind_tasks{status=\"PENDING\"} 1\n"),
            "{reply}"
        );
        assert!(!reply.contains("secret"), "no identifiers may appear");
        fixture.cleanup().await.ok();
    }
}
