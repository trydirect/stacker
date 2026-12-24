use crate::configuration::Settings;
use crate::db;
use crate::forms::project::{DockerImageReadResult, ProjectForm};
use crate::helpers::redact::redact_dockerhub_password_values;
use crate::helpers::JsonResponse;
use crate::models;
use crate::project_app;
use crate::routes::project::access::{self, Need};
use crate::services;
use actix_web::{put, web, Responder, Result};
use serde_json::Value;
use serde_valid::Validate;
use sqlx::PgPool;
use std::sync::Arc;

#[tracing::instrument(name = "Update project.", skip_all)]
#[put("/{id}")]
pub async fn item(
    path: web::Path<(i32,)>,
    web::Json(request_json): web::Json<serde_json::Value>,
    user: web::ReqData<Arc<models::User>>,
    pg_pool: web::Data<PgPool>,
    settings: web::Data<Settings>,
) -> Result<impl Responder> {
    let id = path.0;
    let mut project = db::project::fetch(pg_pool.get_ref(), id)
        .await
        .map_err(JsonResponse::internal_server_error)
        .and_then(|project| match project {
            Some(project) => Ok(project),
            None => Err(JsonResponse::not_found("Project not found")),
        })?;
    access::check(
        pg_pool.get_ref(),
        &project,
        &user.id,
        Need::Manage,
        "Project not found",
    )
    .await?;

    // @todo ACL
    let form: ProjectForm = serde_json::from_value(request_json.clone())
        .map_err(|err| JsonResponse::bad_request(err.to_string()))?;

    if !form.validate().is_ok() {
        let errors = form.validate().unwrap_err();
        return Err(JsonResponse::bad_request(errors.to_string()));
    }

    let project_name = form.custom.custom_stack_code.clone();

    // R6: a `[REDACTED]` placeholder is not a password - the stored user
    // registry credential goes back behind it for the image check only.
    let mut form_for_check = form.clone();
    services::registry_auth::restore_marker_credentials(
        settings.get_ref(),
        &user.id,
        &mut form_for_check,
    )
    .await;

    match form_for_check.is_readable_docker_image().await {
        Ok(result) => {
            if false == result.readable {
                return Err(JsonResponse::<DockerImageReadResult>::build()
                    .set_item(result)
                    .bad_request("Can not access docker image"));
            }
        }
        Err(e) => {
            return Err(JsonResponse::<DockerImageReadResult>::build().bad_request(e));
        }
    }

    // R6: the same fields feed the user-level registry credential (R2); a
    // credential the registry rejects refuses the save.
    services::registry_auth::feed_dockerhub_credentials(settings.get_ref(), &user.id, &form)
        .await?;

    let mut metadata: Value = serde_json::to_value::<ProjectForm>(form.clone())
        .or(serde_json::to_value::<ProjectForm>(ProjectForm::default()))
        .unwrap();
    let mut request_json = request_json;
    redact_dockerhub_password_values(&mut metadata);
    redact_dockerhub_password_values(&mut request_json);

    project.name = project_name;
    project.metadata = metadata;
    project.request_json = request_json;

    let project = db::project::update(pg_pool.get_ref(), project)
        .await
        .map_err(|err| {
            tracing::error!("Failed to execute query: {:?}", err);
            JsonResponse::internal_server_error("")
        })?;

    project_app::sync_project_level_apps_from_form(pg_pool.get_ref(), project.id, &form)
        .await
        .map_err(|err| {
            tracing::error!("Failed to execute query: {:?}", err);
            tracing::error!(
                "Failed to sync project-level apps for project {} after update: {}",
                project.id,
                err
            );
            JsonResponse::internal_server_error("")
        })?;

    Ok(JsonResponse::<models::Project>::build()
        .set_item(project)
        .ok("success"))
}
