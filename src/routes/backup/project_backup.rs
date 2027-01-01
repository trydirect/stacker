//! Whole-stack backup REST API (S2b): `/api/v1/backups/stacks*`. Owner-gated
//! like jobs: a stack is reachable only by the owner of its project, and
//! another user's stack answers 404 like a missing one.

use super::{run_response, validate_job};
use crate::db;
use crate::forms::backup::CreateStackRequest;
use crate::helpers::JsonResponse;
use crate::models;
use crate::routes::project::access::{self, Need};
use actix_web::{delete, get, post, web, Responder, Result};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use std::sync::Arc;

fn stack_json(stack: &models::BackupStack, items: &[models::BackupStackItemJob]) -> Value {
    json!({
        "id": stack.id,
        "projectId": stack.project_id,
        "destinationId": stack.destination_id,
        "name": stack.name,
        "schedule": stack.schedule,
        "retentionDaily": stack.retention_daily,
        "retentionWeekly": stack.retention_weekly,
        "enabled": stack.enabled,
        "createdAt": stack.created_at,
        "updatedAt": stack.updated_at,
        "items": items.iter().map(|i| json!({
            "id": i.stack_item,
            "jobId": i.id,
            "source": i.source,
            "target": i.target,
            "database": i.database,
        })).collect::<Vec<_>>(),
    })
}

fn stack_run_json(run: &models::BackupStackRun, items: &[models::BackupRun]) -> Value {
    json!({
        "id": run.id,
        "stackId": run.stack_id,
        "projectId": run.project_id,
        "status": run.status,
        "manifest": run.manifest,
        "createdAt": run.created_at,
        "finishedAt": run.finished_at,
        "runs": items.iter().map(run_response).collect::<Vec<_>>(),
    })
}

async fn owned_project(
    pool: &PgPool,
    user: &models::User,
    project_id: i32,
    not_found: &str,
) -> Result<models::Project, actix_web::Error> {
    let project = db::project::fetch(pool, project_id)
        .await
        .map_err(JsonResponse::internal_server_error)?
        .ok_or_else(|| JsonResponse::not_found(not_found))?;
    access::check(pool, &project, &user.id, Need::Owner, not_found).await?;
    Ok(project)
}

async fn fetch_owned_stack(
    pool: &PgPool,
    user: &models::User,
    id: i32,
) -> Result<models::BackupStack, actix_web::Error> {
    let stack = db::backup::fetch_stack(pool, id)
        .await
        .map_err(JsonResponse::internal_server_error)?
        .ok_or_else(|| JsonResponse::not_found("Backup stack not found"))?;
    owned_project(pool, user, stack.project_id, "Backup stack not found").await?;
    Ok(stack)
}

#[post("/stacks")]
pub async fn create_stack(
    user: web::ReqData<Arc<models::User>>,
    body: web::Json<CreateStackRequest>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    if body.name.trim().is_empty() || body.name.contains('/') {
        return Err(JsonResponse::bad_request(
            "name must not be empty or contain '/'",
        ));
    }
    if body.items.is_empty() {
        return Err(JsonResponse::bad_request(
            "a backup stack needs at least one item (see `stacker backup stack plan`)",
        ));
    }
    let mut ids = HashSet::new();
    for item in &body.items {
        if item.id.trim().is_empty() || !ids.insert(item.id.as_str()) {
            return Err(JsonResponse::bad_request(format!(
                "item ids must be present and unique: '{}'",
                item.id
            )));
        }
        validate_job(&item.source, &item.target, &body.schedule)?;
    }
    owned_project(pool, &user, body.project_id, "Project not found").await?;
    let dest = db::backup::fetch_destination(pool, body.destination_id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    if dest.map(|d| d.user_id != user.id).unwrap_or(true) {
        return Err(JsonResponse::not_found("Backup destination not found"));
    }

    let stack = db::backup::insert_stack_with_jobs(
        pool,
        &user.id,
        body.project_id,
        body.destination_id,
        &body.name,
        &body.schedule,
        body.retention_daily,
        body.retention_weekly,
        &body.items,
    )
    .await
    .map_err(JsonResponse::internal_server_error)?;
    let items = db::backup::list_stack_item_jobs(pool, stack.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    Ok(JsonResponse::build()
        .set_item(stack_json(&stack, &items))
        .created("Backup stack created"))
}

#[get("/stacks")]
pub async fn list_stacks(
    user: web::ReqData<Arc<models::User>>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    let stacks = db::backup::list_stacks_by_user(pool, &user.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    let mut list = Vec::with_capacity(stacks.len());
    for stack in &stacks {
        let items = db::backup::list_stack_item_jobs(pool, stack.id)
            .await
            .map_err(JsonResponse::internal_server_error)?;
        list.push(stack_json(stack, &items));
    }
    Ok(JsonResponse::build().set_list(list).ok("Backup stacks"))
}

#[get("/stacks/{id}")]
pub async fn get_stack(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<i32>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    let stack = fetch_owned_stack(pool, &user, path.into_inner()).await?;
    let items = db::backup::list_stack_item_jobs(pool, stack.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    Ok(JsonResponse::build()
        .set_item(stack_json(&stack, &items))
        .ok("Backup stack"))
}

/// Delete a stack with its item jobs and runs (archives in storage are not
/// deleted here, as for a deleted job).
#[delete("/stacks/{id}")]
pub async fn delete_stack(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<i32>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    let stack = fetch_owned_stack(pool, &user, path.into_inner()).await?;
    db::backup::delete_stack(pool, stack.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    Ok(JsonResponse::build()
        .set_item(json!({ "deleted": true }))
        .ok("Backup stack deleted"))
}

#[get("/stacks/{id}/runs")]
pub async fn list_stack_runs(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<i32>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    let stack = fetch_owned_stack(pool, &user, path.into_inner()).await?;
    let runs = db::backup::list_stack_runs(pool, stack.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    let mut list = Vec::with_capacity(runs.len());
    for run in &runs {
        let items = db::backup::list_runs_of_stack_run(pool, run.id)
            .await
            .map_err(JsonResponse::internal_server_error)?;
        list.push(stack_run_json(run, &items));
    }
    Ok(JsonResponse::build().set_list(list).ok("Backup stack runs"))
}

/// Start a stack run now: one backup run per item, queued to the project's
/// agent.
#[post("/stacks/{id}/run")]
pub async fn trigger_stack_run(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<i32>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let pool = pg_pool.get_ref();
    let stack = fetch_owned_stack(pool, &user, path.into_inner()).await?;
    let dest = db::backup::fetch_destination(pool, stack.destination_id)
        .await
        .map_err(JsonResponse::internal_server_error)?
        .ok_or_else(|| JsonResponse::not_found("Backup destination not found"))?;
    let deployment = db::deployment::fetch_by_project_id(pool, stack.project_id)
        .await
        .map_err(JsonResponse::internal_server_error)?
        .into_iter()
        .next()
        .ok_or_else(|| JsonResponse::bad_request("Project has no deployment to back up"))?;
    let token = crate::services::backup::TokenEndpoint::from_env()
        .map_err(JsonResponse::internal_server_error)?;
    let mint = || crate::services::backup::mint_run_token(&dest, &token);

    let run = crate::services::backup_stack::start_stack_run(
        pool,
        &stack,
        deployment.id,
        &deployment.deployment_hash,
        &dest,
        mint,
    )
    .await
    .map_err(JsonResponse::internal_server_error)?;
    let items = db::backup::list_runs_of_stack_run(pool, run.id)
        .await
        .map_err(JsonResponse::internal_server_error)?;
    Ok(JsonResponse::build()
        .set_item(stack_run_json(&run, &items))
        .created("Backup stack run queued"))
}
