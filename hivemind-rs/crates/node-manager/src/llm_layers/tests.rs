use super::*;

const GIB: u64 = 1 << 30;

/// 32 layers of 1 GiB, with 1 KiB of cache per token and layer.
fn layout() -> LlmLayerLayout {
    LlmLayerLayout {
        layers: 32,
        layer_bytes: GIB,
        head_bytes: GIB / 2,
        tail_bytes: GIB / 2,
        cache_bytes: 1024,
        context_length: 32_768,
    }
}

fn worker(name: &str, free_gib: u64) -> LayerWorker {
    LayerWorker {
        worker_id: name.to_owned(),
        free_bytes: free_gib * GIB,
        max_concurrent: 2,
        assigned: None,
        ready: false,
    }
}

/// Applies a plan, as if every Worker loaded what it was told to.
fn settle(workers: &mut [LayerWorker]) {
    let plans = plan(&layout(), workers);
    for (worker, assignment) in workers.iter_mut().zip(plans) {
        worker.ready = assignment.is_some();
        worker.assigned = assignment;
    }
}

fn ranges(workers: &[LayerWorker]) -> Vec<Option<Range<u32>>> {
    workers
        .iter()
        .map(|w| w.assigned.as_ref().map(|a| a.layers.clone()))
        .collect()
}

fn is_complete(workers: &[LayerWorker]) -> bool {
    let held: Vec<_> = ranges(workers).into_iter().flatten().collect();
    complete_path(&held, 32).is_some()
}

#[test]
fn a_model_is_cut_over_few_workers_and_every_part_fits() {
    let mut workers = vec![worker("a", 8), worker("b", 24), worker("c", 16)];
    settle(&mut workers);
    assert!(is_complete(&workers), "{:?}", ranges(&workers));
    // The largest Worker comes first, and the smallest is not needed for the path.
    assert_eq!(
        workers[1].assigned.as_ref().map(|a| a.layers.start),
        Some(0)
    );
    for worker in &workers {
        if let Some(a) = &worker.assigned {
            let need = needed_bytes(&layout(), &a.layers, a.context_size, a.sequences);
            assert!(
                need <= worker.free_bytes,
                "{} is overfull",
                worker.worker_id
            );
            assert!(a.context_size >= WANTED_CONTEXT);
        }
    }
}

#[test]
fn too_little_memory_gives_no_one_layers_and_a_tight_fit_shrinks_the_context() {
    let mut few = vec![worker("a", 8), worker("b", 8)];
    settle(&mut few);
    assert_eq!(ranges(&few), vec![None, None]);

    // Weights and working memory take most of it, so the wanted context does not fit.
    let heavy = LlmLayerLayout {
        cache_bytes: 1 << 19,
        ..layout()
    };
    let workers = vec![worker("a", 28), worker("b", 28)];
    let plans = plan(&heavy, &workers);
    let context = plans[0].as_ref().expect("fits").context_size;
    assert!((SMALLEST_CONTEXT..WANTED_CONTEXT).contains(&context));
}

#[test]
fn an_extra_worker_becomes_a_backup_and_moves_nobody() {
    let mut workers = vec![worker("a", 20), worker("b", 20)];
    settle(&mut workers);
    let before = ranges(&workers);
    workers.push(worker("c", 20));
    // Free memory moves a little all the time.
    workers[0].free_bytes -= GIB;
    settle(&mut workers);
    assert_eq!(ranges(&workers)[..2], before[..]);
    assert!(before.contains(&ranges(&workers)[2]), "a backup of a range");
}

#[test]
fn a_lost_workers_range_goes_to_the_backup_of_another_range() {
    let mut workers = vec![worker("a", 20), worker("b", 20), worker("c", 20)];
    settle(&mut workers);
    let backup = ranges(&workers)[2].clone();
    // The Worker that is lost is the one without a backup.
    let lost = (0..2)
        .find(|index| ranges(&workers)[*index] != backup)
        .expect("one range has no backup");
    let gap = ranges(&workers)[lost].clone();
    let kept = ranges(&workers)[1 - lost].clone();
    workers.remove(lost);
    settle(&mut workers);
    assert!(is_complete(&workers));
    let now = ranges(&workers);
    assert!(now.contains(&gap) && now.contains(&kept));
}

#[test]
fn layers_stay_loaded_while_the_rest_of_the_model_is_missing() {
    let mut workers = vec![worker("a", 20), worker("b", 20)];
    settle(&mut workers);
    let before = ranges(&workers);
    let gone = workers.pop().expect("b");
    settle(&mut workers);
    assert_eq!(ranges(&workers)[0], before[0], "waiting for the other one");
    workers.push(gone);
    settle(&mut workers);
    assert_eq!(ranges(&workers), before);
}

#[test]
fn a_worker_whose_memory_went_away_before_loading_is_replaced() {
    let mut workers = vec![worker("a", 20), worker("b", 20), worker("c", 20)];
    settle(&mut workers);
    workers[0].ready = false;
    workers[0].free_bytes = GIB;
    settle(&mut workers);
    assert!(workers[0].assigned.is_none());
    assert!(is_complete(&workers));
}

#[test]
fn coverage_needs_the_last_layer_and_counts_the_weakest_one() {
    let ready = |name: &str, layers: Range<u32>| ReadyLayers {
        worker_id: name.to_owned(),
        endpoint: String::new(),
        layers,
        total: 32,
        context_size: 4096,
        sequences: 1,
        tags: Vec::new(),
    };
    let mut workers = vec![ready("a", 0..16), ready("b", 0..16)];
    assert_eq!(coverage(&workers), (false, 0));
    workers.push(ready("c", 16..32));
    assert_eq!(coverage(&workers), (true, 1));
    workers.push(ready("d", 16..32));
    assert_eq!(coverage(&workers), (true, 2));
}

#[tokio::test]
async fn workers_of_one_account_get_layers_and_serve_once_all_are_loaded() {
    let config = hivemind_config::HivemindConfig::for_test();
    let Ok(fixture) =
        hivemind_database::postgres::create_isolated_test_pool_with_config(&config, "llm_layers")
            .await
    else {
        return;
    };
    let pool = fixture.pool.clone();
    hivemind_database::postgres::run_migrations(&pool)
        .await
        .expect("migrations");
    let id = uuid::Uuid::new_v4().simple().to_string();
    let (owner, model) = (format!("owner-{id}"), format!("model-{id}"));
    let names = [format!("w1-{id}"), format!("w2-{id}")];
    let report = |index: usize, ready: Range<u32>, context: u32| {
        let (owner, model, name) = (owner.clone(), model.clone(), names[index].clone());
        let pool = pool.clone();
        async move {
            sync(
                &pool,
                &LayerReport {
                    worker_id: &name,
                    owner: &owner,
                    model_id: &model,
                    layout: layout(),
                    free_bytes: 20 * GIB,
                    endpoint: "100.64.0.9:50055",
                    max_concurrent: 2,
                    ready,
                    ready_context: context,
                },
            )
            .await
            .expect("sync")
        }
    };
    let alone = report(0, 0..0, 0).await;
    assert_eq!((alone.start_layer, alone.end_layer), (0, 0));
    assert!(alone.status_message.contains("1 Workers"));
    let second = report(1, 0..0, 0).await;
    let first = report(0, 0..0, 0).await;
    assert_eq!(first.end_layer.max(second.end_layer), 32);
    assert_eq!(first.start_layer.min(second.start_layer), 0);

    report(0, first.start_layer..first.end_layer, first.context_size).await;
    let half = ready(&pool, &owner, &model).await.expect("ready");
    assert!(!coverage(&half).0, "only one half is loaded");
    report(1, second.start_layer..second.end_layer, second.context_size).await;
    let both = ready(&pool, &owner, &model).await.expect("ready");
    assert_eq!(coverage(&both), (true, 1));
    assert!(ready(&pool, "someone-else", &model)
        .await
        .expect("ready")
        .is_empty());

    // One that said it is leaving is not asked, although its report is fresh.
    sqlx::query("INSERT INTO worker_nodes (worker_id, username, ip, status) VALUES ($1, $2, '10.0.0.1', 'OFFLINE')")
        .bind(&names[1])
        .bind(&owner)
        .execute(&pool)
        .await
        .expect("register the Worker");
    let staying = ready(&pool, &owner, &model).await.expect("ready");
    assert!(!coverage(&staying).0);
    sqlx::query("DELETE FROM worker_nodes WHERE worker_id = $1")
        .bind(&names[1])
        .execute(&pool)
        .await
        .expect("remove the Worker");

    forget(&pool, &names[1]).await.expect("forget");
    let left = ready(&pool, &owner, &model).await.expect("ready");
    assert!(!coverage(&left).0);
    forget(&pool, &names[0]).await.expect("forget");
}
