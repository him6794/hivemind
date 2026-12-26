//! Hands the tensors a pipeline node saved to the nodes that depend on it.
//!
//! The Workers that ran the node hold the bytes, and its consensus certificate names their digests. When a
//! dependent is due, one of those Workers sends the bytes here, they become input files of the dependent's task,
//! and they are deleted as soon as every dependent has them.

use std::collections::BTreeMap;

use anyhow::Result;
use general_compute_runtime::hcode_artifacts::CHUNK_BYTES;
use general_compute_runtime::{sha256_digest, ArtifactChunk, ArtifactManifest, ArtifactRole};
use hivemind_task_scheduler::task_repository::TaskRepository;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// How long the Workers holding a file have to send it. Long enough for one to restart.
const HANDOVER_LIMIT_SECS: f64 = 1_800.0;
/// Files offered to one Worker per poll.
const FILES_PER_POLL: i64 = 4;

/// A dependency that completed.
pub struct Dependency {
    pub index: i32,
    pub node_id: String,
    pub task_id: String,
}

/// Where the files of a node's dependencies are.
pub enum Files {
    Ready(Vec<ArtifactManifest>),
    Waiting,
    /// Why the node can never run.
    Lost(String),
}

fn file_id(node_id: &str, name: &str) -> String {
    format!("{node_id}.{name}")
}

fn manifest(artifact_id: String, bytes: &[u8]) -> ArtifactManifest {
    let mut offset = 0;
    let chunks = bytes
        .chunks(CHUNK_BYTES)
        .map(|chunk| {
            let at = offset;
            offset += chunk.len() as u64;
            ArtifactChunk {
                offset: at,
                size_bytes: chunk.len() as u64,
                sha256: sha256_digest(chunk),
            }
        })
        .collect();
    ArtifactManifest {
        artifact_id,
        role: ArtifactRole::Input,
        size_bytes: bytes.len() as u64,
        mime_type: "application/x-safetensors".into(),
        sha256: sha256_digest(bytes),
        chunks,
        inline_bytes: None,
    }
}

/// Asks for the files the dependencies saved, and describes them once all are here.
pub async fn collect(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    job_id: Uuid,
    dependencies: &[Dependency],
) -> Result<Files> {
    let repository = TaskRepository::new(pool.clone());
    let mut files = Vec::new();
    let mut waiting = false;
    for dependency in dependencies {
        for file in repository
            .task_output_artifacts(&dependency.task_id)
            .await?
        {
            let id = file_id(&dependency.node_id, &file.name);
            if let Err(message) = general_compute_runtime::validate_artifact_id(&id) {
                return Ok(Files::Lost(format!("cannot name the file {id}: {message}")));
            }
            sqlx::query(
                "INSERT INTO pipeline_files (job_id, item_index, name, sha256, size_bytes, holders)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (job_id, item_index, name) DO NOTHING",
            )
            .bind(job_id)
            .bind(dependency.index)
            .bind(&file.name)
            .bind(&file.sha256)
            .bind(i64::try_from(file.size_bytes)?)
            .bind(&file.holder_worker_ids)
            .execute(&mut **tx)
            .await?;
            let (bytes, late): (Option<Vec<u8>>, bool) = sqlx::query_as(
                "SELECT bytes, created_at < NOW() - make_interval(secs => $4) FROM pipeline_files
                 WHERE job_id = $1 AND item_index = $2 AND name = $3",
            )
            .bind(job_id)
            .bind(dependency.index)
            .bind(&file.name)
            .bind(HANDOVER_LIMIT_SECS)
            .fetch_one(&mut **tx)
            .await?;
            match bytes {
                Some(bytes) => files.push(manifest(id, &bytes)),
                None if late => {
                    return Ok(Files::Lost(format!(
                        "needs the file {id}, and no Worker that holds it answered"
                    )))
                }
                None => waiting = true,
            }
        }
    }
    Ok(if waiting {
        Files::Waiting
    } else {
        Files::Ready(files)
    })
}

/// Gives a created task the files its manifest names. Repeating it changes nothing.
pub async fn stage(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    job_id: Uuid,
    item_index: i32,
    task_id: &str,
) -> Result<()> {
    let files: Vec<(String, String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT up.node_id, f.name, f.bytes FROM job_items i
         JOIN pipeline_files f ON f.job_id = i.job_id AND f.item_index = ANY(i.depends_on)
         JOIN job_items up ON up.job_id = f.job_id AND up.item_index = f.item_index
         WHERE i.job_id = $1 AND i.item_index = $2 AND i.takes_files",
    )
    .bind(job_id)
    .bind(item_index)
    .fetch_all(&mut **tx)
    .await?;
    let repository = TaskRepository::new(pool.clone());
    for (node_id, name, bytes) in files {
        let id = file_id(&node_id, &name);
        let bytes = bytes.ok_or_else(|| anyhow::anyhow!("the file {id} is not here"))?;
        for chunk in &manifest(id.clone(), &bytes).chunks {
            let start = usize::try_from(chunk.offset)?;
            let content = &bytes[start..start + usize::try_from(chunk.size_bytes)?];
            repository
                .put_general_compute_artifact_chunk(
                    task_id,
                    &id,
                    chunk.offset,
                    chunk.size_bytes,
                    &chunk.sha256,
                    content,
                )
                .await?;
        }
    }
    Ok(())
}

/// Deletes the files no unsubmitted node still needs.
pub async fn drop_unneeded(tx: &mut Transaction<'_, Postgres>, job_id: Uuid) -> Result<()> {
    sqlx::query(
        "DELETE FROM pipeline_files f WHERE f.job_id = $1 AND NOT EXISTS (
             SELECT 1 FROM job_items i
             WHERE i.job_id = f.job_id AND f.item_index = ANY(i.depends_on)
               AND i.state IN ('waiting', 'pending'))",
    )
    .bind(job_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A file this Worker holds and should send.
#[derive(Debug, sqlx::FromRow)]
pub struct Wanted {
    pub id: Uuid,
    pub sha256: String,
    pub size_bytes: i64,
}

pub async fn wanted_from(pool: &PgPool, worker_id: &str) -> Result<Vec<Wanted>> {
    Ok(sqlx::query_as(
        "SELECT id, sha256, size_bytes FROM pipeline_files
         WHERE bytes IS NULL AND $1 = ANY(holders) ORDER BY created_at LIMIT $2",
    )
    .bind(worker_id)
    .bind(FILES_PER_POLL)
    .fetch_all(pool)
    .await?)
}

/// Takes a file from a Worker that holds it. `None` means `id` is not a pipeline file.
pub async fn receive(
    pool: &PgPool,
    worker_id: &str,
    id: Uuid,
    bytes: &[u8],
) -> Result<Option<bool>> {
    let expected: Option<(String, bool)> =
        sqlx::query_as("SELECT sha256, $2 = ANY(holders) FROM pipeline_files WHERE id = $1")
            .bind(id)
            .bind(worker_id)
            .fetch_optional(pool)
            .await?;
    let Some((sha256, holds)) = expected else {
        return Ok(None);
    };
    if !holds || sha256_digest(bytes) != sha256 {
        return Ok(Some(false));
    }
    sqlx::query("UPDATE pipeline_files SET bytes = $2 WHERE id = $1 AND bytes IS NULL")
        .bind(id)
        .bind(bytes)
        .execute(pool)
        .await?;
    Ok(Some(true))
}

/// The input of an `hcode` node: ordinary JSON, or the tensor envelope when there are files.
pub fn json_input(
    input: serde_json::Value,
    files: Vec<ArtifactManifest>,
) -> std::result::Result<String, String> {
    if files.is_empty() {
        return Ok(input.to_string());
    }
    let unique: BTreeMap<_, _> = files.iter().map(|file| (&file.artifact_id, ())).collect();
    if unique.len() != files.len() {
        return Err("two dependencies saved a file under the same name".into());
    }
    general_compute_runtime::hcode_artifacts::TensorInputEnvelope {
        protocol: 1,
        input,
        artifacts: files,
    }
    .to_input_json()
}
