//! Whole-stack backup (S2b): the stack db layer, the project backup run status
//! roll-up (an empty volume is a warning, not a failure), retention per stack
//! run, and the REST API with its owner guard.

mod common;

use serde_json::{json, Value};
use stacker::db;
use stacker::forms::backup::ProjectBackupItemRequest;

fn item(id: &str, source: &str, target: &str) -> ProjectBackupItemRequest {
    ProjectBackupItemRequest {
        id: id.to_string(),
        source: source.to_string(),
        target: target.to_string(),
        database: None,
        service: None,
    }
}

async fn dest(pool: &sqlx::PgPool, user: &str) -> i32 {
    // Destination names are unique per user; a test may need several.
    let name = format!("primary-{}", uuid::Uuid::new_v4());
    db::backup::insert_destination(pool, user, &name, "https://backup.example", "backup/p")
        .await
        .expect("insert destination")
        .id
}

/// A stack with three items and one project backup run whose item runs are pending.
async fn project_backup_with_run(pool: &sqlx::PgPool) -> (i32, i32, Vec<i32>) {
    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    let dest_id = dest(pool, common::USER_A_ID).await;
    let stack = db::backup::insert_project_backup_with_jobs(
        pool,
        common::USER_A_ID,
        project_id,
        dest_id,
        "nightly",
        "0 3 * * *",
        7,
        4,
        &[
            item("db:db", "postgres", "shop-db-1"),
            item("volume:shop_uploads", "volume", "shop_uploads"),
            item("files", "project_files", "/home/trydirect/shop"),
        ],
    )
    .await
    .expect("insert stack");
    let project_backup_run =
        db::backup::insert_project_backup_run(pool, stack.id, project_id, &json!({}))
            .await
            .expect("insert project backup run");
    let mut runs = Vec::new();
    for job in db::backup::list_project_backup_jobs(pool, stack.id)
        .await
        .unwrap()
    {
        runs.push(
            db::backup::insert_run_in_project_backup(
                pool,
                job.id,
                project_id,
                project_backup_run.id,
            )
            .await
            .unwrap()
            .id,
        );
    }
    (stack.id, project_backup_run.id, runs)
}

async fn project_backup_run_status(pool: &sqlx::PgPool, id: i32) -> String {
    db::backup::refresh_project_backup_run_status(pool, id)
        .await
        .unwrap();
    db::backup::fetch_project_backup_run(pool, id)
        .await
        .unwrap()
        .unwrap()
        .status
}

#[tokio::test]
async fn project_backup_item_jobs_are_created_disabled_with_their_layout_ids() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let (project_backup_id, _, _) = project_backup_with_run(pool).await;

    let jobs = db::backup::list_project_backup_jobs(pool, project_backup_id)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 3);
    assert!(
        jobs.iter().all(|j| !j.enabled),
        "item jobs must never be scheduled on their own"
    );
    let items = db::backup::list_project_backup_item_jobs(pool, project_backup_id)
        .await
        .unwrap();
    let ids: Vec<_> = items.iter().filter_map(|i| i.item.clone()).collect();
    assert_eq!(ids, vec!["db:db", "volume:shop_uploads", "files"]);
    assert_eq!(
        db::backup::job_project_backup_id(pool, jobs[0].id)
            .await
            .unwrap(),
        Some(project_backup_id)
    );

    // The scheduler's job list never sees them.
    let enabled = db::backup::list_enabled_jobs(pool).await.unwrap();
    assert!(enabled.iter().all(|j| jobs.iter().all(|s| s.id != j.id)));

    // Deleting the stack takes its item jobs with it.
    db::backup::delete_project_backup(pool, project_backup_id)
        .await
        .unwrap();
    assert!(
        db::backup::list_project_backup_jobs(pool, project_backup_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_empty_volume_is_a_warning_and_the_project_backup_run_still_completes() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let (_, project_backup_run, runs) = project_backup_with_run(pool).await;

    assert_eq!(
        project_backup_run_status(pool, project_backup_run).await,
        "running"
    );
    db::backup::mark_run_uploaded(pool, runs[0], 10, "c0", "f0")
        .await
        .unwrap();
    db::backup::mark_run_empty(
        pool,
        runs[1],
        "dump process exited with exit status: 3: backup: the volume is empty or does not exist",
    )
    .await
    .unwrap();
    assert_eq!(
        project_backup_run_status(pool, project_backup_run).await,
        "running",
        "one item is still pending"
    );
    db::backup::mark_run_uploaded(pool, runs[2], 20, "c2", "f2")
        .await
        .unwrap();
    assert_eq!(
        project_backup_run_status(pool, project_backup_run).await,
        "completed"
    );
    let run = db::backup::fetch_project_backup_run(pool, project_backup_run)
        .await
        .unwrap()
        .unwrap();
    assert!(run.finished_at.is_some());
    let empty = db::backup::fetch_run(pool, runs[1]).await.unwrap().unwrap();
    assert_eq!(empty.status, "empty");
}

#[tokio::test]
async fn a_failed_item_makes_the_project_backup_run_partial_and_all_failed_makes_it_failed() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;

    let (_, partial, runs) = project_backup_with_run(pool).await;
    db::backup::mark_run_uploaded(pool, runs[0], 10, "c0", "f0")
        .await
        .unwrap();
    db::backup::mark_run_failed(pool, runs[1], "tar: short read")
        .await
        .unwrap();
    db::backup::mark_run_empty(pool, runs[2], "empty")
        .await
        .unwrap();
    assert_eq!(project_backup_run_status(pool, partial).await, "partial");

    let (_, failed, runs) = project_backup_with_run(pool).await;
    for run in &runs {
        db::backup::mark_run_failed(pool, *run, "agent offline")
            .await
            .unwrap();
    }
    assert_eq!(project_backup_run_status(pool, failed).await, "failed");
}

#[tokio::test]
async fn pruning_a_project_backup_run_prunes_its_item_runs_and_keeps_it_pruned() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let (project_backup_id, project_backup_run, runs) = project_backup_with_run(pool).await;
    db::backup::mark_run_uploaded(pool, runs[0], 10, "c0", "f0")
        .await
        .unwrap();
    db::backup::mark_run_empty(pool, runs[1], "empty")
        .await
        .unwrap();
    db::backup::mark_run_failed(pool, runs[2], "x")
        .await
        .unwrap();
    assert_eq!(
        project_backup_run_status(pool, project_backup_run).await,
        "partial"
    );
    assert_eq!(
        db::backup::list_finished_project_backup_runs(pool, project_backup_id)
            .await
            .unwrap()
            .len(),
        1
    );

    db::backup::mark_project_backup_runs_pruned(pool, &[project_backup_run])
        .await
        .unwrap();
    assert_eq!(
        project_backup_run_status(pool, project_backup_run).await,
        "pruned"
    );
    let items = db::backup::list_runs_of_project_backup_run(pool, project_backup_run)
        .await
        .unwrap();
    let statuses: Vec<_> = items.iter().map(|r| r.status.as_str()).collect();
    // The failed item has no archive and keeps its status.
    assert_eq!(statuses, vec!["pruned", "pruned", "failed"]);
    assert!(
        db::backup::list_finished_project_backup_runs(pool, project_backup_id)
            .await
            .unwrap()
            .is_empty()
    );
}

fn auth(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn project_backup_rest_create_list_get_and_the_owner_guard() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    let address = &app.address;
    let pool = &app.db_pool;
    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    let dest_id = dest(pool, common::USER_A_ID).await;
    let client = reqwest::Client::new();

    let body = |items: Value| {
        json!({
            "projectId": project_id,
            "destinationId": dest_id,
            "name": "nightly",
            "items": items,
        })
    };
    let post = |token: &'static str, payload: Value| {
        let client = client.clone();
        let address = address.clone();
        async move {
            client
                .post(format!("{address}/api/v1/backups/projects"))
                .header("Authorization", auth(token))
                .json(&payload)
                .send()
                .await
                .expect("create stack")
        }
    };

    // No items, duplicate ids and an invalid target are refused.
    assert_eq!(
        post(common::USER_A_TOKEN, body(json!([])))
            .await
            .status()
            .as_u16(),
        400
    );
    let dup = json!([
        {"id": "files", "source": "project_files", "target": "/home/a"},
        {"id": "files", "source": "project_files", "target": "/home/b"},
    ]);
    assert_eq!(
        post(common::USER_A_TOKEN, body(dup))
            .await
            .status()
            .as_u16(),
        400
    );
    let bad = json!([{"id": "volume:x", "source": "volume", "target": "-x"}]);
    assert_eq!(
        post(common::USER_A_TOKEN, body(bad))
            .await
            .status()
            .as_u16(),
        400
    );

    // Another user cannot create a stack on A's project.
    let good = json!([
        {"id": "db:db", "source": "postgres", "target": "shop-db-1", "database": "shop"},
        {"id": "files", "source": "project_files", "target": "/home/trydirect/shop"},
    ]);
    assert_eq!(
        post(common::USER_B_TOKEN, body(good.clone()))
            .await
            .status()
            .as_u16(),
        404
    );

    let resp = post(common::USER_A_TOKEN, body(good)).await;
    assert_eq!(resp.status().as_u16(), 201);
    let created: Value = resp.json().await.unwrap();
    let project_backup_id = created["item"]["id"].as_i64().unwrap();
    assert_eq!(created["item"]["items"][0]["id"], "db:db");
    assert_eq!(created["item"]["items"][1]["source"], "project_files");
    let item_job = created["item"]["items"][0]["jobId"].as_i64().unwrap();

    let list: Value = client
        .get(format!("{address}/api/v1/backups/projects"))
        .header("Authorization", auth(common::USER_A_TOKEN))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["list"].as_array().unwrap().len(), 1);
    let list_b: Value = client
        .get(format!("{address}/api/v1/backups/projects"))
        .header("Authorization", auth(common::USER_B_TOKEN))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list_b["list"]
        .as_array()
        .map(|l| l.is_empty())
        .unwrap_or(true));

    for (token, code) in [(common::USER_A_TOKEN, 200), (common::USER_B_TOKEN, 404)] {
        let status = client
            .get(format!(
                "{address}/api/v1/backups/projects/{project_backup_id}"
            ))
            .header("Authorization", auth(token))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        assert_eq!(status, code);
    }
    let runs: Value = client
        .get(format!(
            "{address}/api/v1/backups/projects/{project_backup_id}/runs"
        ))
        .header("Authorization", auth(common::USER_A_TOKEN))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(runs["list"]
        .as_array()
        .map(|l| l.is_empty())
        .unwrap_or(true));

    // An item job is changed through its stack, not on its own.
    let patch = client
        .patch(format!("{address}/api/v1/backups/jobs/{item_job}"))
        .header("Authorization", auth(common::USER_A_TOKEN))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(patch.status().as_u16(), 400);
    let del = client
        .delete(format!("{address}/api/v1/backups/jobs/{item_job}"))
        .header("Authorization", auth(common::USER_A_TOKEN))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status().as_u16(), 400);

    // B cannot delete A's stack; A can.
    for (token, code) in [(common::USER_B_TOKEN, 404), (common::USER_A_TOKEN, 200)] {
        let status = client
            .delete(format!(
                "{address}/api/v1/backups/projects/{project_backup_id}"
            ))
            .header("Authorization", auth(token))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16();
        assert_eq!(status, code);
    }
}

#[tokio::test]
async fn a_finished_run_waits_for_its_manifest_file_until_it_is_recorded() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    let pool = &app.db_pool;
    let (backup_id, run, runs) = project_backup_with_run(pool).await;
    // Running: not yet.
    assert!(
        db::backup::list_project_backup_runs_without_manifest_file(pool, backup_id)
            .await
            .unwrap()
            .is_empty()
    );
    for item in &runs {
        db::backup::mark_run_uploaded(pool, *item, 1, "c", "f")
            .await
            .unwrap();
    }
    assert_eq!(project_backup_run_status(pool, run).await, "completed");
    let pending = db::backup::list_project_backup_runs_without_manifest_file(pool, backup_id)
        .await
        .unwrap();
    assert_eq!(pending.iter().map(|r| r.id).collect::<Vec<_>>(), vec![run]);

    db::backup::set_project_backup_run_manifest_file(pool, run, &json!({"format": 1}), "m-1")
        .await
        .unwrap();
    assert!(
        db::backup::list_project_backup_runs_without_manifest_file(pool, backup_id)
            .await
            .unwrap()
            .is_empty()
    );
    let stored = db::backup::fetch_project_backup_run(pool, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.manifest_file_id.as_deref(), Some("m-1"));
    assert_eq!(stored.manifest["format"], 1);
}
