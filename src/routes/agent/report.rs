use crate::{
    db, forms::status_panel, helpers, helpers::AgentPgPool, helpers::MqManager, models,
    models::pipe::PipeExecution,
};
use actix_web::{post, web, HttpRequest, Responder, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

/// Store the agent-reported stack compose location under the agent's
/// `system_info` (only when it changed). Failures are logged, never returned:
/// the report itself is already stored.
async fn record_stack_compose(
    pool: &sqlx::PgPool,
    deployment_hash: &str,
    location: &status_panel::StackComposeLocation,
) {
    let agent = match db::agent::fetch_by_deployment_hash(pool, deployment_hash).await {
        Ok(Some(agent)) => agent,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%deployment_hash, %error, "Could not load agent to record stack compose location");
            return;
        }
    };
    let Some(system_info) = crate::services::stack_compose::merge_into_system_info(
        agent.system_info.as_ref(),
        location,
        chrono::Utc::now(),
    ) else {
        return;
    };
    let mut agent = agent;
    agent.system_info = Some(system_info);
    if let Err(error) = db::agent::update(pool, agent).await {
        tracing::warn!(%deployment_hash, %error, "Could not record stack compose location");
    }
}

/// Event published to RabbitMQ when a command result is reported
#[derive(Debug, Serialize)]
pub struct CommandCompletedEvent {
    pub command_id: String,
    pub deployment_hash: String,
    pub command_type: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_by: Option<String>,
    pub has_result: bool,
    pub has_error: bool,
    pub agent_id: uuid::Uuid,
    pub completed_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Deserialize)]
pub struct CommandReportRequest {
    pub command_id: String,
    pub deployment_hash: String,
    pub status: String, // domain-level status (e.g., ok|unhealthy|failed)
    #[serde(default)]
    pub command_status: Option<String>, // explicitly force completed/failed
    pub result: Option<serde_json::Value>,
    pub error: Option<serde_json::Value>,
    #[serde(default)]
    pub errors: Option<Vec<serde_json::Value>>, // preferred multi-error payload
    #[allow(dead_code)]
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub completed_at: chrono::DateTime<chrono::Utc>,
    #[serde(default)]
    pub executed_by: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct CommandReportResponse {
    pub accepted: bool,
    pub message: String,
}

#[tracing::instrument(name = "Agent report command result", skip_all)]
#[post("/commands/report")]
pub async fn report_handler(
    agent: helpers::AuthenticatedAgent,
    payload: web::Json<CommandReportRequest>,
    agent_pool: web::Data<AgentPgPool>,
    mq_manager: web::Data<MqManager>,
    _req: HttpRequest,
) -> Result<impl Responder> {
    // Verify agent is authorized for this deployment_hash
    if agent.deployment_hash != payload.deployment_hash {
        return Err(helpers::JsonResponse::forbidden(
            "Not authorized for this deployment",
        ));
    }

    // Update agent heartbeat
    let _ = db::agent::update_heartbeat(agent_pool.as_ref(), agent.id, "online").await;

    // A report is the agent's last word on a command: whatever happens to the
    // report below (accepted, or refused as invalid), the command's secrets
    // are no longer needed. Scoped to the agent's own deployment.
    if let Err(err) = db::command::scrub_secret_parameters(
        agent_pool.get_ref().inner(),
        &payload.command_id,
        &agent.deployment_hash,
    )
    .await
    {
        tracing::error!(command_id = %payload.command_id, error = %err, "failed to scrub command secrets");
    }

    // Parse status to CommandStatus enum
    let has_errors = payload
        .errors
        .as_ref()
        .map(|errs| !errs.is_empty())
        .unwrap_or(false);

    let status = match payload.command_status.as_deref() {
        Some(value) => match value.to_lowercase().as_str() {
            "completed" => models::CommandStatus::Completed,
            "failed" => models::CommandStatus::Failed,
            _ => {
                return Err(helpers::JsonResponse::bad_request(
                    "Invalid command_status. Must be 'completed' or 'failed'",
                ));
            }
        },
        None => {
            if payload.status.eq_ignore_ascii_case("failed") || has_errors {
                models::CommandStatus::Failed
            } else {
                models::CommandStatus::Completed
            }
        }
    };

    let command = db::command::fetch_by_command_id(agent_pool.as_ref(), &payload.command_id)
        .await
        .map_err(|err| {
            tracing::error!("Failed to fetch command {}: {}", payload.command_id, err);
            helpers::JsonResponse::internal_server_error(err)
        })?;

    let command = match command {
        Some(cmd) => cmd,
        None => {
            tracing::warn!("Command not found for report: {}", payload.command_id);
            return Err(helpers::JsonResponse::not_found("Command not found"));
        }
    };

    if command.deployment_hash != payload.deployment_hash {
        tracing::warn!(
            "Deployment hash mismatch for command {}: expected {}, got {}",
            payload.command_id,
            command.deployment_hash,
            payload.deployment_hash
        );
        return Err(helpers::JsonResponse::not_found(
            "Command not found for this deployment",
        ));
    }

    let error_payload = if let Some(errors) = payload.errors.as_ref() {
        if errors.is_empty() {
            None
        } else {
            Some(json!({ "errors": errors }))
        }
    } else {
        payload.error.clone()
    };

    let mut result_payload = status_panel::validate_command_result(
        &command.r#type,
        &payload.deployment_hash,
        &payload.result,
    )
    .map_err(|err| {
        tracing::warn!(
            command_type = %command.r#type,
            command_id = %payload.command_id,
            "Invalid command result payload: {}",
            err
        );
        helpers::JsonResponse::<()>::build().bad_request(err)
    })?;

    if result_payload.is_none() && !payload.status.is_empty() {
        result_payload = Some(json!({ "status": payload.status.clone() }));
    }

    let metadata_patch = payload
        .executed_by
        .as_ref()
        .map(|executed_by| json!({ "executed_by": executed_by }));

    // Update command in database with result
    match db::command::update_result_with_metadata(
        agent_pool.as_ref(),
        &payload.command_id,
        &status,
        result_payload.clone(),
        error_payload.clone(),
        metadata_patch.clone(),
    )
    .await
    {
        Ok(_) => {
            tracing::info!(
                "Command {} updated to status '{}' by agent {}",
                payload.command_id,
                status,
                agent.id
            );

            // Remove from queue if still there (shouldn't be, but cleanup)
            let _ = db::command::remove_from_queue(agent_pool.as_ref(), &payload.command_id).await;

            // Record where the stack's compose actually lives, as the agent
            // found it, so deployment state stops guessing the path.
            // Best-effort, like the bookkeeping below.
            if status == models::CommandStatus::Completed
                && matches!(command.r#type.as_str(), "health" | "deploy_app")
            {
                if let Some(location) = result_payload
                    .as_ref()
                    .and_then(crate::services::stack_compose::from_report)
                {
                    record_stack_compose(agent_pool.as_ref(), &payload.deployment_hash, &location)
                        .await;
                }
            }

            // Record what the deployment is running. Membership of the
            // dashboard's container list comes from this table rather than from
            // whichever report happened to be newest, which is what stopped the
            // list changing by itself; see the migration for the history.
            //
            // Only aggregate health reports qualify — a per-app one describes a
            // single container and cannot speak for the deployment.
            if command.r#type == "health" && status == models::CommandStatus::Completed {
                if let Some(result) = result_payload.as_ref() {
                    let observed = crate::routes::agent::observed_containers_from_report(result);
                    if !observed.is_empty() {
                        // WS-N N4: capture the previous state before the
                        // upsert so a running -> exited/dead transition can be
                        // reported as `container.down`.
                        let previous = db::deployment_container::fetch_by_deployment(
                            agent_pool.as_ref(),
                            &payload.deployment_hash,
                        )
                        .await
                        .unwrap_or_default();

                        // Best-effort: the report itself is already stored, and
                        // failing the agent's request because bookkeeping fell
                        // over would turn a display problem into a lost report.
                        if let Err(err) = db::deployment_container::record_observed(
                            agent_pool.as_ref(),
                            &payload.deployment_hash,
                            &observed,
                        )
                        .await
                        {
                            tracing::warn!(
                                deployment_hash = %payload.deployment_hash,
                                error = %err,
                                "Failed to record observed containers"
                            );
                        } else {
                            crate::services::notification::notify_container_down_transitions(
                                agent_pool.as_ref(),
                                &payload.deployment_hash,
                                &previous,
                                &observed,
                            )
                            .await;
                        }
                    }
                }
            }

            // Cleanup project_app record when remove_app command completes successfully
            if command.r#type == "remove_app" && status == models::CommandStatus::Completed {
                if let Some(ref params) = command.parameters {
                    if let Some(app_code) = params.get("app_code").and_then(|v| v.as_str()) {
                        // The only thing that takes a container off the list.
                        // Independent of the project_app cleanup below: a
                        // container can run without ever having been imported
                        // as an app, and it still has to disappear when the
                        // user removes it.
                        match db::deployment_container::mark_removed_by_app_code(
                            agent_pool.as_ref(),
                            &payload.deployment_hash,
                            app_code,
                        )
                        .await
                        {
                            Ok(count) => tracing::info!(
                                deployment_hash = %payload.deployment_hash,
                                app_code = %app_code,
                                count,
                                "Retired container rows after successful remove_app"
                            ),
                            Err(err) => tracing::warn!(
                                deployment_hash = %payload.deployment_hash,
                                app_code = %app_code,
                                error = %err,
                                "Failed to retire container rows after remove_app"
                            ),
                        }

                        match db::deployment::fetch_by_deployment_hash(
                            agent_pool.as_ref(),
                            &payload.deployment_hash,
                        )
                        .await
                        {
                            Ok(Some(deployment)) => {
                                match db::project_app::delete_by_project_and_code(
                                    agent_pool.as_ref(),
                                    deployment.project_id,
                                    app_code,
                                )
                                .await
                                {
                                    Ok(true) => {
                                        tracing::info!(
                                            deployment_hash = %payload.deployment_hash,
                                            app_code = %app_code,
                                            "Deleted project_app record after successful remove_app"
                                        );
                                    }
                                    Ok(false) => {
                                        tracing::debug!(
                                            deployment_hash = %payload.deployment_hash,
                                            app_code = %app_code,
                                            "No project_app record found to delete (may have been removed already)"
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            deployment_hash = %payload.deployment_hash,
                                            app_code = %app_code,
                                            error = %e,
                                            "Failed to delete project_app record after remove_app"
                                        );
                                    }
                                }
                            }
                            Ok(None) => {
                                tracing::warn!(
                                    deployment_hash = %payload.deployment_hash,
                                    "Deployment not found; cannot clean up project_app"
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    deployment_hash = %payload.deployment_hash,
                                    error = %e,
                                    "Failed to fetch deployment for project_app cleanup"
                                );
                            }
                        }
                    }
                }
            }

            // Backup run lifecycle (WS-1 1.5): mark the run and emit an event.
            if command.r#type == "backup" {
                use crate::services::backup::{backup_report, BackupReport};
                let success = status == models::CommandStatus::Completed;
                if let Some(report) = backup_report(
                    command.parameters.as_ref(),
                    success,
                    result_payload.as_ref(),
                ) {
                    let pool = agent_pool.as_ref();
                    let (run_id, detail) = match &report {
                        BackupReport::Dumped {
                            run_id,
                            size_bytes,
                            checksum,
                            remote_file_id,
                        } => {
                            if let Err(e) = db::backup::mark_run_uploaded(
                                pool,
                                *run_id,
                                *size_bytes,
                                checksum,
                                remote_file_id,
                            )
                            .await
                            {
                                tracing::warn!(run_id, error = %e, "failed to mark backup run uploaded");
                            }
                            (*run_id, "completed".to_string())
                        }
                        BackupReport::DumpFailed { run_id, error }
                            if crate::services::project_backup::is_empty_volume_error(error) =>
                        {
                            // An empty (or missing) volume: a warning, not a
                            // failure (decision 2027-01-01).
                            if let Err(e) = db::backup::mark_run_empty(pool, *run_id, error).await {
                                tracing::warn!(run_id, error = %e, "failed to mark backup run empty");
                            }
                            (*run_id, "empty: nothing to archive".to_string())
                        }
                        BackupReport::DumpFailed { run_id, error } => {
                            if let Err(e) = db::backup::mark_run_failed(pool, *run_id, error).await
                            {
                                tracing::warn!(run_id, error = %e, "failed to mark backup run failed");
                            }
                            (*run_id, "see run error".to_string())
                        }
                        BackupReport::Restored { run_id } => {
                            if let Err(e) = db::backup::mark_run_restored(pool, *run_id).await {
                                tracing::warn!(run_id, error = %e, "failed to mark backup run restored");
                            }
                            (*run_id, "restored".to_string())
                        }
                        BackupReport::RestoreFailed { run_id, error } => {
                            // The archive is still valid: keep the run as it is.
                            tracing::warn!(run_id, error = %error, "backup restore failed");
                            (*run_id, format!("restore failed: {}", error))
                        }
                    };
                    // An empty volume is reported as a warning, not a failure.
                    let success = match &report {
                        BackupReport::Dumped { .. } | BackupReport::Restored { .. } => true,
                        BackupReport::DumpFailed { error, .. } => {
                            crate::services::project_backup::is_empty_volume_error(error)
                        }
                        BackupReport::RestoreFailed { .. } => false,
                    };
                    // An item of a whole-project backup run: refresh the project backup run.
                    crate::services::project_backup::on_item_run_final(pool, run_id).await;
                    // Emit backup.succeeded / backup.failed to the project's channels.
                    if let Ok(Some(run)) = db::backup::fetch_run(pool, run_id).await {
                        if let Ok(Some(job)) = db::backup::fetch_job(pool, run.job_id).await {
                            crate::services::notification::notify_backup_result(
                                pool,
                                run.project_id,
                                &job.name,
                                success,
                                &detail,
                            )
                            .await;
                        }
                    }
                }
            }

            // Persist trigger_pipe results as pipe execution history
            if command.r#type == "trigger_pipe" {
                if let Some(ref result) = result_payload {
                    if let Ok(report) = serde_json::from_value::<
                        status_panel::TriggerPipeCommandReport,
                    >(result.clone())
                    {
                        if let Ok(instance_id) = uuid::Uuid::parse_str(&report.pipe_instance_id) {
                            let created_by = payload
                                .executed_by
                                .clone()
                                .unwrap_or_else(|| agent.id.to_string());

                            let normalized_status =
                                if report.success { "success" } else { "failed" };
                            let source_data = report.source_data.as_ref();
                            let mapped_data = report.mapped_data.as_ref();
                            let target_response = report.target_response.as_ref();
                            let error = report.error.as_deref().or(Some("Unknown error"));

                            let persisted = if report.trigger_type == "replay" {
                                match db::pipe::find_pending_replay_execution(
                                    agent_pool.as_ref(),
                                    &instance_id,
                                    &payload.deployment_hash,
                                )
                                .await
                                {
                                    Ok(Some(existing)) => {
                                        db::pipe::update_execution_result(
                                            agent_pool.as_ref(),
                                            &existing.id,
                                            normalized_status,
                                            source_data,
                                            mapped_data,
                                            target_response,
                                            if report.success { None } else { error },
                                            None,
                                        )
                                        .await
                                    }
                                    Ok(None) => {
                                        let execution = PipeExecution::new(
                                            instance_id,
                                            Some(payload.deployment_hash.clone()),
                                            report.trigger_type.clone(),
                                            created_by.clone(),
                                        );
                                        let execution = if report.success {
                                            execution.complete_success(
                                                report.source_data.clone().unwrap_or(json!(null)),
                                                report.mapped_data.clone().unwrap_or(json!(null)),
                                                report
                                                    .target_response
                                                    .clone()
                                                    .unwrap_or(json!(null)),
                                            )
                                        } else {
                                            execution.complete_failure(
                                                report
                                                    .error
                                                    .clone()
                                                    .unwrap_or_else(|| "Unknown error".to_string()),
                                            )
                                        };
                                        db::pipe::insert_execution(agent_pool.as_ref(), &execution)
                                            .await
                                    }
                                    Err(e) => Err(e),
                                }
                            } else {
                                let execution = PipeExecution::new(
                                    instance_id,
                                    Some(payload.deployment_hash.clone()),
                                    report.trigger_type.clone(),
                                    created_by,
                                );
                                let execution = if report.success {
                                    execution.complete_success(
                                        report.source_data.clone().unwrap_or(json!(null)),
                                        report.mapped_data.clone().unwrap_or(json!(null)),
                                        report.target_response.clone().unwrap_or(json!(null)),
                                    )
                                } else {
                                    execution.complete_failure(
                                        report
                                            .error
                                            .clone()
                                            .unwrap_or_else(|| "Unknown error".to_string()),
                                    )
                                };
                                db::pipe::insert_execution(agent_pool.as_ref(), &execution).await
                            };

                            if let Err(e) = persisted {
                                tracing::warn!(
                                    pipe_instance_id = %report.pipe_instance_id,
                                    trigger_type = %report.trigger_type,
                                    "Failed to persist pipe execution: {}",
                                    e
                                );
                            }

                            let _ = db::pipe::increment_trigger_count(
                                agent_pool.as_ref(),
                                &instance_id,
                                report.success,
                            )
                            .await;
                        }
                    }
                }
            }

            // Log audit event
            let audit_log = models::AuditLog::new(
                Some(agent.id),
                Some(payload.deployment_hash.clone()),
                "agent.command_reported".to_string(),
                Some(status.to_string()),
            )
            .with_details(serde_json::json!({
                "command_id": payload.command_id,
                "status": status.to_string(),
                "has_result": result_payload.is_some(),
                "has_error": error_payload.is_some(),
                "reported_status": payload.status,
                "executed_by": payload.executed_by,
            }));

            let _ = db::agent::log_audit(agent_pool.as_ref(), audit_log).await;

            // Publish command completed event to RabbitMQ for dashboard/notifications
            let event = CommandCompletedEvent {
                command_id: payload.command_id.clone(),
                deployment_hash: payload.deployment_hash.clone(),
                command_type: command.r#type.clone(),
                status: status.to_string(),
                executed_by: payload.executed_by.clone(),
                has_result: result_payload.is_some(),
                has_error: error_payload.is_some(),
                agent_id: agent.id,
                completed_at: payload.completed_at,
            };

            let routing_key = format!(
                "workflow.command.{}.{}",
                status.to_string().to_lowercase(),
                payload.deployment_hash
            );

            if let Err(e) = mq_manager
                .publish("workflow".to_string(), routing_key.clone(), &event)
                .await
            {
                tracing::warn!(
                    "Failed to publish command completed event for {}: {}",
                    payload.command_id,
                    e
                );
                // Don't fail the request if event publishing fails
            } else {
                tracing::debug!(
                    "Published command completed event for {} to {}",
                    payload.command_id,
                    routing_key
                );
            }

            let response = CommandReportResponse {
                accepted: true,
                message: format!("Command result accepted, status: {}", status),
            };

            Ok(helpers::JsonResponse::build()
                .set_item(Some(response))
                .ok("Result accepted"))
        }
        Err(err) => {
            tracing::error!(
                "Failed to update command {} result: {}",
                payload.command_id,
                err
            );

            // Log failure in audit log
            let audit_log = models::AuditLog::new(
                Some(agent.id),
                Some(payload.deployment_hash.clone()),
                "agent.command_report_failed".to_string(),
                Some("error".to_string()),
            )
            .with_details(serde_json::json!({
                "command_id": payload.command_id,
                "error": err,
            }));

            let _ = db::agent::log_audit(agent_pool.as_ref(), audit_log).await;

            Err(helpers::JsonResponse::internal_server_error(err))
        }
    }
}
