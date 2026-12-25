//! Shares a model between the Workers of one account when none of them can hold it alone.
//!
//! Each Worker says what the model's layers weigh and how much memory it has free, and is told which layers to
//! hold. What is already in place stays in place while it still makes up the whole model, because moving layers
//! means loading them again: a lost Worker only has its own range given to someone else.

use hivemind_proto::{LlmLayerLayout, SyncLlmLayersResponse};
use sqlx::{PgConnection, PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// A Worker syncs every 30 seconds. One that missed two rounds is gone.
pub const LAYER_FRESHNESS_SECONDS: i32 = 90;
/// The context a shared model gets when memory allows, before anything asks for more Workers.
const WANTED_CONTEXT: u32 = 4096;
const SMALLEST_CONTEXT: u32 = 512;
/// The engine takes at most this many tokens over all its sequences.
const LARGEST_CONTEXT: u32 = 131_072;
const MAX_SEQUENCES: u32 = 8;
const MAX_LAYERS: u32 = 1024;
/// More Workers than this in one path would cost more time than it is worth.
const MAX_PATH: usize = 32;

/// Memory the engine needs besides weights and cache, as `hivemind_llm_runtime::working_bytes` counts it.
fn working_bytes(weights: u64) -> u64 {
    (weights / 8).max(64 << 20)
}

/// What a Worker was told to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub layers: Range<u32>,
    pub context_size: u32,
    pub sequences: u32,
}

/// One Worker that offers memory for a model.
#[derive(Debug, Clone)]
pub struct LayerWorker {
    pub worker_id: String,
    pub free_bytes: u64,
    pub max_concurrent: u32,
    pub assigned: Option<Assignment>,
    /// It has loaded what it was assigned.
    pub ready: bool,
}

/// How many bytes `range` takes with this context.
fn needed_bytes(layout: &LlmLayerLayout, range: &Range<u32>, context: u32, sequences: u32) -> u64 {
    let count = u64::from(range.end - range.start);
    let head = if range.start == 0 {
        layout.head_bytes
    } else {
        0
    };
    let tail = if range.end == layout.layers {
        layout.tail_bytes
    } else {
        0
    };
    let weights = layout
        .layer_bytes
        .saturating_mul(count)
        .saturating_add(head)
        .saturating_add(tail);
    let cache = layout
        .cache_bytes
        .saturating_mul(count)
        .saturating_mul(u64::from(context) * u64::from(sequences));
    weights
        .saturating_add(working_bytes(weights))
        .saturating_add(cache)
}

/// The most layers from `start` that fit in `free`.
fn layers_that_fit(
    layout: &LlmLayerLayout,
    start: u32,
    context: u32,
    sequences: u32,
    free: u64,
) -> u32 {
    (1..=layout.layers - start)
        .take_while(|count| {
            needed_bytes(layout, &(start..start + count), context, sequences) <= free
        })
        .last()
        .unwrap_or(0)
}

/// The ranges among `held` that make up the whole model, shortest path first, or nothing.
fn complete_path(held: &[Range<u32>], total: u32) -> Option<Vec<Range<u32>>> {
    let mut best: HashMap<u32, Vec<Range<u32>>> = HashMap::from([(0, Vec::new())]);
    let mut frontier = vec![0];
    while let Some(at) = (!frontier.is_empty()).then(|| frontier.remove(0)) {
        if at == total {
            return best.remove(&total);
        }
        for range in held {
            if range.start == at && range.end > at && !best.contains_key(&range.end) {
                let mut path = best[&at].clone();
                path.push(range.clone());
                best.insert(range.end, path);
                frontier.push(range.end);
            }
        }
    }
    None
}

/// Which Worker, by its place in the list, holds which layers.
type Cuts = Vec<(usize, Range<u32>)>;

/// Cuts the model for these Workers, largest memory first, so that a request passes through few of them.
fn cut(
    layout: &LlmLayerLayout,
    workers: &[LayerWorker],
    context: u32,
    sequences: u32,
) -> Option<Cuts> {
    let mut order: Vec<usize> = (0..workers.len()).collect();
    order.sort_by(|a, b| {
        let (a, b) = (&workers[*a], &workers[*b]);
        b.free_bytes
            .cmp(&a.free_bytes)
            .then_with(|| a.worker_id.cmp(&b.worker_id))
    });
    let mut parts = Vec::new();
    let mut start = 0;
    for index in order.into_iter().take(MAX_PATH) {
        let count = layers_that_fit(layout, start, context, sequences, workers[index].free_bytes);
        if count == 0 {
            continue;
        }
        parts.push((index, start..start + count));
        start += count;
        if start == layout.layers {
            return Some(parts);
        }
    }
    None
}

/// Cuts from nothing: the wanted context if it fits, a smaller one if it must, a larger one if it costs no hop.
fn cut_fresh(
    layout: &LlmLayerLayout,
    workers: &[LayerWorker],
    sequences: u32,
) -> Option<(Cuts, u32)> {
    let ceiling = layout
        .context_length
        .min(LARGEST_CONTEXT / sequences)
        .max(1);
    let mut context = WANTED_CONTEXT.min(ceiling);
    let mut parts = loop {
        if let Some(parts) = cut(layout, workers, context, sequences) {
            break parts;
        }
        if context <= SMALLEST_CONTEXT {
            return None;
        }
        context = (context / 2).max(SMALLEST_CONTEXT);
    };
    while context < ceiling {
        let larger = context.saturating_mul(2).min(ceiling);
        match cut(layout, workers, larger, sequences) {
            Some(next) if next.len() <= parts.len() => {
                parts = next;
                context = larger;
            }
            _ => break,
        }
    }
    Some((parts, context))
}

/// Decides what every Worker holds. `workers` are the ones that are there now; the result follows their order.
#[must_use]
pub fn plan(layout: &LlmLayerLayout, workers: &[LayerWorker]) -> Vec<Option<Assignment>> {
    let fits = |worker: &LayerWorker, assignment: &Assignment| {
        needed_bytes(
            layout,
            &assignment.layers,
            assignment.context_size,
            assignment.sequences,
        ) <= worker.free_bytes
    };
    // An assignment whose memory went away before it was loaded is given up.
    let mut kept: Vec<Option<Assignment>> = workers
        .iter()
        .map(|worker| {
            worker
                .assigned
                .clone()
                .filter(|a| a.layers.end <= layout.layers && a.layers.start < a.layers.end)
                .filter(|a| worker.ready || fits(worker, a))
        })
        .collect();

    // The layers in place, by the context they were loaded with. Mixed contexts do not work together.
    let mut shapes: Vec<(u32, u32)> = kept
        .iter()
        .flatten()
        .map(|a| (a.context_size, a.sequences))
        .collect();
    shapes.sort_unstable();
    shapes.dedup();
    shapes.reverse();
    let mut chosen = shapes
        .into_iter()
        .find_map(|shape| repair(layout, workers, &kept, shape, &fits).map(|path| (path, shape)));

    if chosen.is_none() {
        let sequences = workers
            .iter()
            .map(|worker| worker.max_concurrent)
            .min()
            .unwrap_or(1)
            .clamp(1, MAX_SEQUENCES);
        let Some((parts, context)) = cut_fresh(layout, workers, sequences) else {
            // Not enough memory in all. What is loaded stays, so that a Worker coming back completes it again.
            return kept;
        };
        kept = vec![None; workers.len()];
        let mut path = Vec::new();
        for (index, layers) in parts {
            path.push(layers.clone());
            kept[index] = Some(Assignment {
                layers,
                context_size: context,
                sequences,
            });
        }
        chosen = Some((
            Repair {
                path,
                fills: Vec::new(),
            },
            (context, sequences),
        ));
    }

    let Some((Repair { path, fills }, (context_size, sequences))) = chosen else {
        return kept;
    };
    for (index, layers) in fills {
        kept[index] = Some(Assignment {
            layers,
            context_size,
            sequences,
        });
    }
    // Everyone else backs up the range with the fewest holders.
    for (index, worker) in workers.iter().enumerate() {
        let useful = kept[index].as_ref().is_some_and(|a| {
            path.contains(&a.layers) && (a.context_size, a.sequences) == (context_size, sequences)
        });
        if useful {
            continue;
        }
        kept[index] = path
            .iter()
            .map(|layers| Assignment {
                layers: layers.clone(),
                context_size,
                sequences,
            })
            .filter(|assignment| fits(worker, assignment))
            .min_by_key(|assignment| {
                kept.iter()
                    .flatten()
                    .filter(|other| other.layers == assignment.layers)
                    .count()
            });
    }
    kept
}

/// The path of a plan, and the Workers that newly take a part of it.
struct Repair {
    path: Vec<Range<u32>>,
    fills: Cuts,
}

/// Completes the ranges already loaded in one shape: as they are, or with the missing ranges given to Workers that
/// hold nothing the model would miss.
fn repair(
    layout: &LlmLayerLayout,
    workers: &[LayerWorker],
    kept: &[Option<Assignment>],
    shape: (u32, u32),
    fits: &dyn Fn(&LayerWorker, &Assignment) -> bool,
) -> Option<Repair> {
    let mut held: Vec<Range<u32>> = kept
        .iter()
        .flatten()
        .filter(|a| (a.context_size, a.sequences) == shape)
        .map(|a| a.layers.clone())
        .collect();
    held.sort_unstable_by_key(|range| (range.start, range.end));
    held.dedup();
    if let Some(path) = complete_path(&held, layout.layers) {
        return Some(Repair {
            path,
            fills: Vec::new(),
        });
    }
    // The held ranges that do not overlap, and the gaps between them.
    let mut path: Vec<Range<u32>> = Vec::new();
    let mut gaps = Vec::new();
    let mut at = 0;
    for range in held {
        if range.start < at {
            continue;
        }
        if range.start > at {
            gaps.push(at..range.start);
            path.push(at..range.start);
        }
        at = range.end;
        path.push(range);
    }
    if at < layout.layers {
        gaps.push(at..layout.layers);
        path.push(at..layout.layers);
    }
    let mut taken = HashSet::new();
    let mut fills = Vec::new();
    for gap in gaps {
        let assignment = Assignment {
            layers: gap.clone(),
            context_size: shape.0,
            sequences: shape.1,
        };
        let index = (0..workers.len())
            .filter(|index| !taken.contains(index) && fits(&workers[*index], &assignment))
            .find(|index| match &kept[*index] {
                None => true,
                Some(own) => {
                    let same = |other: &Assignment| {
                        other.layers == own.layers && (other.context_size, other.sequences) == shape
                    };
                    !same(own)
                        || kept.iter().enumerate().any(|(other, assigned)| {
                            other != *index
                                && !taken.contains(&other)
                                && assigned.as_ref().is_some_and(same)
                        })
                }
            })?;
        taken.insert(index);
        fills.push((index, gap));
    }
    Some(Repair { path, fills })
}

/// What a Worker sends each round, after its identity and endpoint were checked.
pub struct LayerReport<'a> {
    pub worker_id: &'a str,
    pub owner: &'a str,
    pub model_id: &'a str,
    pub layout: LlmLayerLayout,
    pub free_bytes: u64,
    pub endpoint: &'a str,
    pub max_concurrent: u32,
    pub ready: Range<u32>,
    pub ready_context: u32,
}

/// Whether the sizes a Worker reports can be planned with.
#[must_use]
pub fn layout_is_sane(layout: &LlmLayerLayout) -> bool {
    const LIMIT: u64 = 1 << 44;
    (2..=MAX_LAYERS).contains(&layout.layers)
        && (1..LIMIT).contains(&layout.layer_bytes)
        && (1..1 << 32).contains(&layout.cache_bytes)
        && layout.head_bytes < LIMIT
        && layout.tail_bytes < LIMIT
        && layout.context_length > 0
}

fn stored(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn stored_small(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn loaded(value: i32) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

/// Forgets a Worker that no longer needs help with any model.
pub async fn forget(pool: &PgPool, worker_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM llm_layer_workers WHERE worker_id = $1")
        .bind(worker_id)
        .execute(pool)
        .await
        .map(drop)
}

/// Records a Worker's report and answers with the layers it should hold.
pub async fn sync(
    pool: &PgPool,
    report: &LayerReport<'_>,
) -> Result<SyncLlmLayersResponse, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Two Workers planning at once would each overwrite the other's plan.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 550114))")
        .bind(format!("{}\n{}", report.owner, report.model_id))
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM llm_layer_workers WHERE updated_at < NOW() - INTERVAL '1 day'")
        .execute(&mut *tx)
        .await?;
    // A Worker that changed the model or the account starts without an assignment.
    sqlx::query(
        "INSERT INTO llm_layer_workers (worker_id, owner, model_id, free_bytes, endpoint, max_concurrent,
             ready_start, ready_end, ready_context, total_layers, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW())
         ON CONFLICT (worker_id) DO UPDATE SET
             assigned_start = CASE WHEN llm_layer_workers.model_id = EXCLUDED.model_id
                 AND llm_layer_workers.owner = EXCLUDED.owner THEN llm_layer_workers.assigned_start ELSE 0 END,
             assigned_end = CASE WHEN llm_layer_workers.model_id = EXCLUDED.model_id
                 AND llm_layer_workers.owner = EXCLUDED.owner THEN llm_layer_workers.assigned_end ELSE 0 END,
             owner = EXCLUDED.owner, model_id = EXCLUDED.model_id, free_bytes = EXCLUDED.free_bytes,
             endpoint = EXCLUDED.endpoint, max_concurrent = EXCLUDED.max_concurrent,
             ready_start = EXCLUDED.ready_start, ready_end = EXCLUDED.ready_end,
             ready_context = EXCLUDED.ready_context, total_layers = EXCLUDED.total_layers,
             updated_at = NOW()",
    )
    .bind(report.worker_id)
    .bind(report.owner)
    .bind(report.model_id)
    .bind(stored(report.free_bytes))
    .bind(report.endpoint)
    .bind(stored_small(report.max_concurrent.max(1)))
    .bind(stored_small(report.ready.start))
    .bind(stored_small(report.ready.end))
    .bind(stored_small(report.ready_context))
    .bind(stored_small(report.layout.layers))
    .execute(&mut *tx)
    .await?;

    let workers = load_workers(&mut tx, report.owner, report.model_id).await?;
    let assignments = plan(&report.layout, &workers);
    let mut own = None;
    for (worker, assignment) in workers.iter().zip(assignments) {
        if worker.assigned != assignment {
            let (layers, context, sequences) = match &assignment {
                Some(a) => (a.layers.clone(), a.context_size, a.sequences),
                None => (0..0, 0, 0),
            };
            sqlx::query(
                "UPDATE llm_layer_workers SET assigned_start = $2, assigned_end = $3,
                     assigned_context = $4, assigned_sequences = $5
                 WHERE worker_id = $1",
            )
            .bind(&worker.worker_id)
            .bind(stored_small(layers.start))
            .bind(stored_small(layers.end))
            .bind(stored_small(context))
            .bind(stored_small(sequences))
            .execute(&mut *tx)
            .await?;
        }
        if worker.worker_id == report.worker_id {
            own = assignment;
        }
    }
    tx.commit().await?;
    Ok(match own {
        Some(assignment) => SyncLlmLayersResponse {
            success: true,
            status_message: String::new(),
            start_layer: assignment.layers.start,
            end_layer: assignment.layers.end,
            context_size: assignment.context_size,
            max_concurrent: assignment.sequences,
        },
        None => SyncLlmLayersResponse {
            success: true,
            status_message: format!(
                "the {} Workers of this account that chose this model do not have enough memory for it together",
                workers.len()
            ),
            ..Default::default()
        },
    })
}

async fn load_workers(
    connection: &mut PgConnection,
    owner: &str,
    model_id: &str,
) -> Result<Vec<LayerWorker>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT worker_id, free_bytes, max_concurrent, assigned_start, assigned_end, assigned_context,
                assigned_sequences, ready_start, ready_end, ready_context
         FROM llm_layer_workers
         WHERE owner = $1 AND model_id = $2
           AND updated_at > NOW() - ($3::int * INTERVAL '1 second')
         ORDER BY worker_id",
    )
    .bind(owner)
    .bind(model_id)
    .bind(LAYER_FRESHNESS_SECONDS)
    .fetch_all(connection)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let layers = loaded(row.get("assigned_start"))..loaded(row.get("assigned_end"));
            let context_size = loaded(row.get("assigned_context"));
            let ready = loaded(row.get("ready_start"))..loaded(row.get("ready_end"));
            LayerWorker {
                worker_id: row.get("worker_id"),
                free_bytes: u64::try_from(row.get::<i64, _>("free_bytes")).unwrap_or(0),
                max_concurrent: loaded(row.get("max_concurrent")),
                ready: ready == layers && loaded(row.get("ready_context")) == context_size,
                assigned: (layers.start < layers.end).then(|| Assignment {
                    layers,
                    context_size,
                    sequences: loaded(row.get("assigned_sequences")),
                }),
            }
        })
        .collect())
}

/// A Worker that has its layers loaded and can take requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyLayers {
    pub worker_id: String,
    pub endpoint: String,
    pub layers: Range<u32>,
    /// Layers of the whole model.
    pub total: u32,
    pub context_size: u32,
    pub sequences: u32,
    pub tags: Vec<String>,
}

/// The account's Workers that hold layers of a model now, without the paused ones.
pub async fn ready(
    pool: &PgPool,
    owner: &str,
    model_id: &str,
) -> Result<Vec<ReadyLayers>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT lw.worker_id, lw.endpoint, lw.ready_start, lw.ready_end, lw.ready_context,
                lw.total_layers, lw.assigned_sequences, COALESCE(dm.tags_json, '[]') AS tags_json
         FROM llm_layer_workers lw
         LEFT JOIN worker_device_metadata dm ON dm.worker_id = lw.worker_id
         WHERE lw.owner = $1 AND lw.model_id = $2 AND NOT COALESCE(dm.paused, FALSE)
           AND NOT EXISTS (SELECT 1 FROM worker_nodes n
                           WHERE n.worker_id = lw.worker_id AND n.status = 'OFFLINE')
           AND lw.ready_end > lw.ready_start
           AND lw.ready_start = lw.assigned_start AND lw.ready_end = lw.assigned_end
           AND lw.ready_context = lw.assigned_context
           AND lw.updated_at > NOW() - ($3::int * INTERVAL '1 second')
         ORDER BY lw.worker_id",
    )
    .bind(owner)
    .bind(model_id)
    .bind(LAYER_FRESHNESS_SECONDS)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| ReadyLayers {
            worker_id: row.get("worker_id"),
            endpoint: row.get("endpoint"),
            layers: loaded(row.get("ready_start"))..loaded(row.get("ready_end")),
            total: loaded(row.get("total_layers")),
            context_size: loaded(row.get("ready_context")),
            sequences: loaded(row.get("assigned_sequences")).max(1),
            tags: serde_json::from_str(&row.get::<String, _>("tags_json")).unwrap_or_default(),
        })
        .collect())
}

/// Whether these Workers together hold the whole model, and how many could be lost at the weakest layer.
#[must_use]
pub fn coverage(workers: &[ReadyLayers]) -> (bool, u32) {
    let total = workers.iter().map(|w| w.total).max().unwrap_or(0);
    let ranges: Vec<Range<u32>> = workers.iter().map(|w| w.layers.clone()).collect();
    if total == 0 || complete_path(&ranges, total).is_none() {
        return (false, 0);
    }
    let weakest = (0..total)
        .map(|layer| ranges.iter().filter(|range| range.contains(&layer)).count())
        .min()
        .unwrap_or(0);
    (true, u32::try_from(weakest).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests;
