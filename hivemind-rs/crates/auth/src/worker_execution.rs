use anyhow::{Context, Result};
use hivemind_models::Claims;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

/// Sample/dev platform public key embedded in official worker packages so end
/// users can verify nodepool-issued execution tokens without pasting a secret.
///
/// Production platforms should replace the matching private key via
/// `WORKER_EXECUTION_PRIVATE_KEY_PEM`. Self-hosted platforms can override the
/// public key on workers with `WORKER_EXECUTION_PUBLIC_KEY_PEM`.
pub const DEFAULT_WORKER_EXECUTION_PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MCowBQYDK2VwAyEAfG12U4EBcWCj7yKaZUhlUmPvRtLEAZshKvN2WyL7EPs=\n\
-----END PUBLIC KEY-----\n";

/// JWT expiry grace period used by Worker execution-token validation.
/// Attempt stop fences must remain active for this full interval as well.
pub const WORKER_EXECUTION_TOKEN_LEEWAY_SECONDS: u64 = 60;

/// Signs worker-execution JWTs with the platform Ed25519 private key.
#[derive(Clone)]
pub struct WorkerExecutionSigner {
    encoding_key: EncodingKey,
}

/// Immutable general-compute identity carried by a Nodepool-issued Worker
/// execution token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerExecutionIdentity {
    pub execution_id: String,
    pub attempt_id: String,
    pub idempotency_key: String,
    pub request_digest: String,
    pub transfer_generation: i64,
}

impl WorkerExecutionIdentity {
    pub fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("execution_id", self.execution_id.as_str()),
            ("attempt_id", self.attempt_id.as_str()),
            ("idempotency_key", self.idempotency_key.as_str()),
            ("request_digest", self.request_digest.as_str()),
        ] {
            if value.trim().is_empty() {
                anyhow::bail!("worker execution {name} must not be empty");
            }
        }
        if self.transfer_generation <= 0 {
            anyhow::bail!("worker execution transfer generation must be positive");
        }
        Ok(())
    }
}

/// Role claim carried by every Nodepool-issued worker-execution token.
pub const WORKER_EXECUTION_ROLE: &str = "worker-execution";

/// Task-id prefix for LLM inference calls. A token with this prefix is valid for
/// exactly one request and cannot authorize a task.
pub const LLM_INFER_TASK_ID_PREFIX: &str = "llm-infer:";

/// Task id that binds a worker-execution token to one LLM inference request.
#[must_use]
pub fn llm_infer_task_id(request_id: &str) -> String {
    format!("{LLM_INFER_TASK_ID_PREFIX}{request_id}")
}

/// Task id that binds a worker-execution token to scoring one answer. An inference token does not allow it.
#[must_use]
pub fn llm_score_task_id(check_id: &str) -> String {
    format!("llm-score:{check_id}")
}

/// Task id that binds a worker-execution token to one Worker's part in a request whose layers are shared. Naming the
/// endpoint lets the Worker before it check where it is about to connect.
#[must_use]
pub fn llm_layer_task_id(
    request_id: &str,
    model_id: &str,
    start_layer: u32,
    end_layer: u32,
    endpoint: &str,
) -> String {
    format!("llm-layer:{request_id}:{start_layer}-{end_layer}:{endpoint}:{model_id}")
}

/// Extended claims remain backward-compatible with legacy execution tokens;
/// general-compute consumers must require every optional identity field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerExecutionClaims {
    #[serde(flatten)]
    pub claims: Claims,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub attempt_id: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub request_digest: Option<String>,
    #[serde(default)]
    pub transfer_generation: Option<i64>,
    #[serde(default)]
    pub consensus_round_id: Option<String>,
    #[serde(default)]
    pub replica_id: Option<String>,
    #[serde(default)]
    pub consensus_protocol_version: Option<u16>,
}

impl WorkerExecutionSigner {
    pub fn from_pem(private_key_pem: &str) -> Result<Self> {
        let pem = normalize_pem(private_key_pem);
        let encoding_key = EncodingKey::from_ed_pem(pem.as_bytes())
            .context("WORKER_EXECUTION_PRIVATE_KEY_PEM is not a valid Ed25519 private key PEM")?;
        Ok(Self { encoding_key })
    }

    pub fn encode_claims(&self, claims: &Claims) -> Result<String> {
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some("JWT".into());
        encode(&header, claims, &self.encoding_key)
            .context("Failed to encode worker execution token")
    }

    /// Bind a legacy task execution token to an attempt without adding the
    /// general-compute transfer lease fields required by the extended path.
    pub fn encode_attempt_claims(&self, claims: &Claims, attempt_id: &str) -> Result<String> {
        if attempt_id.trim().is_empty() {
            anyhow::bail!("worker execution attempt id must not be empty");
        }
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some("JWT".into());
        encode(
            &header,
            &WorkerExecutionClaims {
                claims: claims.clone(),
                execution_id: None,
                attempt_id: Some(attempt_id.to_owned()),
                idempotency_key: None,
                request_digest: None,
                transfer_generation: None,
                consensus_round_id: None,
                replica_id: None,
                consensus_protocol_version: None,
            },
            &self.encoding_key,
        )
        .context("Failed to encode worker execution token")
    }

    pub fn encode_execution_claims(
        &self,
        claims: &Claims,
        identity: &WorkerExecutionIdentity,
    ) -> Result<String> {
        identity.validate()?;
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some("JWT".into());
        encode(
            &header,
            &WorkerExecutionClaims {
                claims: claims.clone(),
                execution_id: Some(identity.execution_id.clone()),
                attempt_id: Some(identity.attempt_id.clone()),
                idempotency_key: Some(identity.idempotency_key.clone()),
                request_digest: Some(identity.request_digest.clone()),
                transfer_generation: Some(identity.transfer_generation),
                consensus_round_id: None,
                replica_id: None,
                consensus_protocol_version: None,
            },
            &self.encoding_key,
        )
        .context("Failed to encode worker execution token")
    }

    pub fn encode_consensus_claims(
        &self,
        claims: &Claims,
        identity: &WorkerExecutionIdentity,
        consensus_round_id: &str,
        replica_id: &str,
        consensus_protocol_version: u16,
    ) -> Result<String> {
        identity.validate()?;
        if consensus_round_id.trim().is_empty() || replica_id.trim().is_empty() {
            anyhow::bail!("managed consensus round and replica identities must not be empty");
        }
        if consensus_protocol_version == 0 {
            anyhow::bail!("managed consensus protocol version must be positive");
        }
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some("JWT".into());
        encode(
            &header,
            &WorkerExecutionClaims {
                claims: claims.clone(),
                execution_id: Some(identity.execution_id.clone()),
                attempt_id: Some(identity.attempt_id.clone()),
                idempotency_key: Some(identity.idempotency_key.clone()),
                request_digest: Some(identity.request_digest.clone()),
                transfer_generation: Some(identity.transfer_generation),
                consensus_round_id: Some(consensus_round_id.to_owned()),
                replica_id: Some(replica_id.to_owned()),
                consensus_protocol_version: Some(consensus_protocol_version),
            },
            &self.encoding_key,
        )
        .context("Failed to encode managed consensus worker execution token")
    }
}

fn worker_execution_validation() -> Validation {
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.validate_exp = true;
    validation.leeway = WORKER_EXECUTION_TOKEN_LEEWAY_SECONDS;
    validation
}

/// Verifies worker-execution JWTs with the platform Ed25519 public key.
#[derive(Clone)]
pub struct WorkerExecutionVerifier {
    decoding_key: DecodingKey,
}

impl WorkerExecutionVerifier {
    pub fn from_pem(public_key_pem: &str) -> Result<Self> {
        let pem = normalize_pem(public_key_pem);
        let decoding_key = DecodingKey::from_ed_pem(pem.as_bytes())
            .context("WORKER_EXECUTION_PUBLIC_KEY_PEM is not a valid Ed25519 public key PEM")?;
        Ok(Self { decoding_key })
    }

    pub fn default_platform() -> Result<Self> {
        Self::from_pem(DEFAULT_WORKER_EXECUTION_PUBLIC_KEY_PEM)
    }

    pub fn decode(&self, token: &str) -> Result<Claims> {
        let validation = worker_execution_validation();
        let token_data = decode::<Claims>(token, &self.decoding_key, &validation)
            .context("Failed to decode worker execution token")?;
        Ok(token_data.claims)
    }

    pub fn decode_execution_claims(&self, token: &str) -> Result<WorkerExecutionClaims> {
        let validation = worker_execution_validation();
        let token_data = decode::<WorkerExecutionClaims>(token, &self.decoding_key, &validation)
            .context("Failed to decode worker execution token")?;
        Ok(token_data.claims)
    }
}

/// Accept either real newlines or `\n`-escaped PEM blobs from env files.
pub fn normalize_pem(value: &str) -> String {
    value.trim().replace("\\n", "\n")
}

pub fn validate_private_key_pem(private_key_pem: &str) -> Result<()> {
    let pem = private_key_pem.trim();
    if pem.is_empty() {
        anyhow::bail!("WORKER_EXECUTION_PRIVATE_KEY_PEM must be set to a non-default value");
    }
    WorkerExecutionSigner::from_pem(pem).map(|_| ())
}

pub fn validate_public_key_pem(public_key_pem: &str) -> Result<()> {
    let pem = public_key_pem.trim();
    if pem.is_empty() {
        anyhow::bail!("WORKER_EXECUTION_PUBLIC_KEY_PEM must be set to a non-default value");
    }
    WorkerExecutionVerifier::from_pem(pem).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn sample_claims() -> Claims {
        let now = Utc::now().timestamp() as usize;
        Claims {
            sub: "task-owner".into(),
            user_id: "task-owner".into(),
            role: Some("worker-execution".into()),
            task_id: Some("task-1".into()),
            worker_id: Some("worker-7".into()),
            exp: now + 300,
            iat: now,
        }
    }

    #[test]
    fn worker_execution_validation_uses_the_stop_fence_grace_period() {
        let validation = worker_execution_validation();

        assert!(validation.validate_exp);
        assert_eq!(validation.leeway, WORKER_EXECUTION_TOKEN_LEEWAY_SECONDS);
    }

    #[test]
    fn ed25519_roundtrip_binds_task_and_worker() {
        let (private_key, public_key) = hivemind_config::generate_worker_execution_test_key_pair();
        let signer = WorkerExecutionSigner::from_pem(&private_key).unwrap();
        let verifier = WorkerExecutionVerifier::from_pem(&public_key).unwrap();
        let token = signer.encode_claims(&sample_claims()).unwrap();
        let claims = verifier.decode(&token).unwrap();
        assert_eq!(claims.role.as_deref(), Some("worker-execution"));
        assert_eq!(claims.task_id.as_deref(), Some("task-1"));
        assert_eq!(claims.worker_id.as_deref(), Some("worker-7"));
    }

    #[test]
    fn execution_token_roundtrip_binds_attempt_and_transfer_generation() {
        let (private_key, public_key) = hivemind_config::generate_worker_execution_test_key_pair();
        let signer = WorkerExecutionSigner::from_pem(&private_key).unwrap();
        let verifier = WorkerExecutionVerifier::from_pem(&public_key).unwrap();
        let identity = WorkerExecutionIdentity {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            idempotency_key: "idempotency-3".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transfer_generation: 7,
        };

        let token = signer
            .encode_execution_claims(&sample_claims(), &identity)
            .unwrap();
        let legacy_view = verifier.decode(&token).unwrap();
        let decoded = verifier.decode_execution_claims(&token).unwrap();

        assert_eq!(legacy_view.task_id.as_deref(), Some("task-1"));
        assert_eq!(legacy_view.worker_id.as_deref(), Some("worker-7"));
        assert_eq!(decoded.claims.task_id.as_deref(), Some("task-1"));
        assert_eq!(decoded.claims.worker_id.as_deref(), Some("worker-7"));
        assert_eq!(decoded.execution_id.as_deref(), Some("execution-1"));
        assert_eq!(decoded.attempt_id.as_deref(), Some("attempt-2"));
        assert_eq!(decoded.idempotency_key.as_deref(), Some("idempotency-3"));
        assert_eq!(decoded.request_digest, Some(identity.request_digest));
        assert_eq!(decoded.transfer_generation, Some(7));
    }

    #[test]
    fn consensus_execution_token_roundtrip_binds_round_and_replica() {
        let (private_key, public_key) = hivemind_config::generate_worker_execution_test_key_pair();
        let signer = WorkerExecutionSigner::from_pem(&private_key).unwrap();
        let verifier = WorkerExecutionVerifier::from_pem(&public_key).unwrap();
        let identity = WorkerExecutionIdentity {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            idempotency_key: "idempotency-3".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transfer_generation: 1,
        };
        let token = signer
            .encode_consensus_claims(&sample_claims(), &identity, "round-4", "replica-2", 1)
            .unwrap();
        let decoded = verifier.decode_execution_claims(&token).unwrap();

        assert_eq!(decoded.consensus_round_id.as_deref(), Some("round-4"));
        assert_eq!(decoded.replica_id.as_deref(), Some("replica-2"));
        assert_eq!(decoded.consensus_protocol_version, Some(1));
        assert_eq!(decoded.execution_id.as_deref(), Some("execution-1"));
        assert_eq!(decoded.attempt_id.as_deref(), Some("attempt-2"));
        assert_eq!(decoded.idempotency_key.as_deref(), Some("idempotency-3"));
        assert_eq!(
            decoded.request_digest.as_deref(),
            Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn execution_token_signing_rejects_incomplete_or_nonpositive_identity() {
        let (private_key, _) = hivemind_config::generate_worker_execution_test_key_pair();
        let signer = WorkerExecutionSigner::from_pem(&private_key).unwrap();
        let valid = WorkerExecutionIdentity {
            execution_id: "execution-1".into(),
            attempt_id: "attempt-2".into(),
            idempotency_key: "idempotency-3".into(),
            request_digest:
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            transfer_generation: 1,
        };
        let invalid = [
            WorkerExecutionIdentity {
                execution_id: " ".into(),
                ..valid.clone()
            },
            WorkerExecutionIdentity {
                attempt_id: String::new(),
                ..valid.clone()
            },
            WorkerExecutionIdentity {
                idempotency_key: String::new(),
                ..valid.clone()
            },
            WorkerExecutionIdentity {
                request_digest: String::new(),
                ..valid.clone()
            },
            WorkerExecutionIdentity {
                transfer_generation: 0,
                ..valid.clone()
            },
            WorkerExecutionIdentity {
                transfer_generation: -1,
                ..valid
            },
        ];

        for identity in invalid {
            assert!(
                signer
                    .encode_execution_claims(&sample_claims(), &identity)
                    .is_err(),
                "Nodepool must not sign an invalid execution identity: {identity:?}"
            );
        }
    }

    #[test]
    fn hmac_token_is_rejected_by_public_key_verifier() {
        let claims = sample_claims();
        let hmac_token = jsonwebtoken::encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"unit-test-worker-execution-secret-32-bytes"),
        )
        .unwrap();
        let verifier = WorkerExecutionVerifier::default_platform().unwrap();
        assert!(verifier.decode(&hmac_token).is_err());
    }
}
