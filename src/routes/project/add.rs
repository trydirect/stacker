use crate::configuration::Settings;
use crate::db;
use crate::forms::project::ProjectForm;
use crate::helpers::redact::redact_dockerhub_password_values;
use crate::helpers::JsonResponse;
use crate::models;
use crate::project_app;
use crate::services;
use actix_web::{post, web, web::Data, Responder, Result};
use serde_json::Value;
use serde_valid::Validate;
use sqlx::PgPool;
use std::sync::Arc;

#[tracing::instrument(name = "Add project.", skip_all)]
#[post("")]
pub async fn item(
    web::Json(request_json): web::Json<serde_json::Value>,
    user: web::ReqData<Arc<models::User>>,
    pg_pool: Data<PgPool>,
    settings: web::Data<Settings>,
) -> Result<impl Responder> {
    // @todo ACL
    let form: ProjectForm = serde_json::from_value(request_json.clone())
        .map_err(|err| JsonResponse::bad_request(err.to_string()))?;
    if !form.validate().is_ok() {
        let errors = form.validate().unwrap_err();
        return Err(JsonResponse::bad_request(errors.to_string()));
    }

    // R6: the Stack Builder's dockerhub_* fields also become the user-level
    // registry credential (R2). A credential the registry rejects refuses the
    // save; the values go to Vault only.
    services::registry_auth::feed_dockerhub_credentials(settings.get_ref(), &user.id, &form)
        .await?;

    let project_name = form.custom.custom_stack_code.clone();
    let mut metadata: Value = serde_json::to_value::<ProjectForm>(form.clone())
        .or(serde_json::to_value::<ProjectForm>(ProjectForm::default()))
        .unwrap();
    let mut request_json = request_json;
    redact_dockerhub_password_values(&mut metadata);
    redact_dockerhub_password_values(&mut request_json);

    let project = models::Project::new(user.id.clone(), project_name, metadata, request_json);

    let project = db::project::insert(pg_pool.get_ref(), project)
        .await
        .map_err(|_| JsonResponse::internal_server_error("Internal Server Error"))?;

    project_app::sync_project_level_apps_from_form(pg_pool.get_ref(), project.id, &form)
        .await
        .map_err(|err| {
            tracing::error!(
                "Failed to sync project-level apps for project {} after insert: {}",
                project.id,
                err
            );
            JsonResponse::internal_server_error("Internal Server Error")
        })?;

    Ok(JsonResponse::build().set_item(project).ok("Ok"))
}
