//! Keeps Nodepool's view of the hosted models current.
//!
//! A Worker re-reports every hosted model each round. Nodepool routes only to models reported within its
//! freshness window, and it takes the quantization, backend, and output limit from these reports. Fields a
//! Worker cannot measure for itself (round-trip time, token rate, seeding) are sent as zero or false: Nodepool
//! measures them, and reads seeding from the swarm tracker, not from these reports.

use crate::host::LlmHost;
use hivemind_model_catalog::DeviceClass;
use hivemind_proto::llm_inference_service_client::LlmInferenceServiceClient;
use hivemind_proto::ReportWorkerModelStatusRequest;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How often a Worker re-reports its models. Nodepool stops routing to a model whose status is older than
/// 90 seconds.
pub const STATUS_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// How often a Worker looks for a change worth reporting at once.
const CHANGE_POLL: Duration = Duration::from_secs(2);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a report is due: the interval has passed, or what was last reported is no longer so.
fn report_due<T: PartialEq>(last: Option<&(Instant, T)>, now: Instant, state: &T) -> bool {
    last.is_none_or(|(at, reported)| {
        now.duration_since(*at) >= STATUS_REPORT_INTERVAL || reported != state
    })
}

/// Reports every hosted model as `loaded` until the returned sender is set to `true` or dropped.
///
/// `identity` is read on every report and returns the `(token, worker_id)` of the latest Nodepool
/// registration. The identity is read each time, not captured once, because a Worker can register through the
/// local UI after startup. While it returns `None` the Worker has not registered, so that round is skipped.
pub fn spawn_status_reporter(
    host: Arc<LlmHost>,
    nodepool_addr: Arc<Mutex<String>>,
    identity: impl Fn() -> Option<(String, String)> + Send + 'static,
    accepts_public: impl Fn() -> bool + Send + 'static,
) -> watch::Sender<bool> {
    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(CHANGE_POLL);
        let mut last = None;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Some((token, worker_id)) = identity() {
                        let public = accepts_public();
                        let state = (worker_id.clone(), host.model_ids(), public);
                        if !report_due(last.as_ref(), Instant::now(), &state) {
                            continue;
                        }
                        last = Some((Instant::now(), state));
                        let addr = nodepool_addr
                            .lock()
                            .map(|addr| addr.clone())
                            .unwrap_or_default();
                        if let Err(error) = report_once(&host, &addr, &token, &worker_id, public).await {
                            tracing::warn!(%error, "could not report hosted models to Nodepool");
                        }
                    }
                }
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });
    stop_tx
}

async fn report_once(
    host: &LlmHost,
    nodepool_addr: &str,
    token: &str,
    worker_id: &str,
    accepts_public_requests: bool,
) -> anyhow::Result<()> {
    let channel = tonic::transport::Endpoint::from_shared(nodepool_url(nodepool_addr))?
        .connect_timeout(CONNECT_TIMEOUT)
        .connect()
        .await?;
    let mut client = LlmInferenceServiceClient::new(channel);
    for report in host.hosted_reports() {
        let response = client
            .report_worker_model_status(ReportWorkerModelStatusRequest {
                token: token.to_owned(),
                worker_id: worker_id.to_owned(),
                model_id: report.model_id,
                state: "loaded".to_owned(),
                seeding_eligible: false,
                start_layer: 0,
                end_layer: 0,
                total_layers: 0,
                rtt_ms: 0.0,
                tokens_per_sec: 0.0,
                hardware_type: hardware_label(report.device_class).to_owned(),
                trust_tier: host.trust_tier().to_owned(),
                lan_endpoint: String::new(),
                artifact_format: "gguf".to_owned(),
                max_concurrent: u32::try_from(report.max_concurrent).unwrap_or(u32::MAX),
                backend_id: report.backend_id,
                quantization: report.quantization,
                max_output_tokens: report.max_output_tokens,
                context_size: report.context_size,
                accepts_public_requests,
            })
            .await?
            .into_inner();
        if !response.success {
            anyhow::bail!(
                "Nodepool refused the model status: {}",
                response.status_message
            );
        }
        host.set_demand(response.recent_demand);
    }
    Ok(())
}

/// The hardware type reported to Nodepool for a device class: `cpu`, `gpu`, or `npu`.
#[must_use]
pub fn hardware_label(class: DeviceClass) -> &'static str {
    if class == DeviceClass::Cpu {
        "cpu"
    } else if class.is_gpu() {
        "gpu"
    } else {
        "npu"
    }
}

pub(crate) fn nodepool_url(addr: &str) -> String {
    let addr = addr.trim();
    if addr.starts_with("http://") || addr.starts_with("https://") {
        addr.to_owned()
    } else {
        format!("http://{addr}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_reported_at_once_and_an_unchanged_state_only_each_interval() {
        let start = Instant::now();
        let last = (start, "a");
        assert!(report_due(None, start, &"a"));
        assert!(!report_due(Some(&last), start + CHANGE_POLL, &"a"));
        assert!(report_due(Some(&last), start + CHANGE_POLL, &"b"));
        assert!(report_due(
            Some(&last),
            start + STATUS_REPORT_INTERVAL,
            &"a"
        ));
    }

    #[test]
    fn nodepool_addresses_become_urls_once() {
        assert_eq!(nodepool_url("127.0.0.1:50051"), "http://127.0.0.1:50051");
        assert_eq!(
            nodepool_url("https://nodepool.example:50051"),
            "https://nodepool.example:50051"
        );
    }

    #[test]
    fn a_device_class_is_reported_as_cpu_gpu_or_npu() {
        assert_eq!(hardware_label(DeviceClass::Cpu), "cpu");
        assert_eq!(hardware_label(DeviceClass::NvidiaGpu), "gpu");
        assert_eq!(hardware_label(DeviceClass::IntelNpu), "npu");
        assert_eq!(hardware_label(DeviceClass::OtherAsic), "npu");
    }
}
