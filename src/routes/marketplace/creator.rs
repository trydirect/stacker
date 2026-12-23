use crate::configuration::Settings;
use crate::connectors::{MarketplaceWebhookSender, WebhookSenderConfig};
use crate::db;
use crate::helpers::JsonResponse;
use crate::models;
use crate::services;
use actix_web::{get, patch, post, put, web, HttpResponse, Responder, Result};
use sqlx::PgPool;
use std::sync::Arc;
use tracing::Instrument;
use uuid;

#[derive(Debug, serde::Deserialize)]
pub struct AnalyticsQuery {
    pub period: Option<String>,
    #[serde(rename = "startDate")]
    pub start_date: Option<String>,
    #[serde(rename = "endDate")]
    pub end_date: Option<String>,
    #[serde(rename = "templateId")]
    pub template_id: Option<String>,
}

fn build_vendor_profile_status_item(
    creator_user_id: &str,
    template_id: Option<uuid::Uuid>,
    vendor_profile: models::MarketplaceVendorProfile,
) -> serde_json::Value {
    let payout_ready = vendor_profile.verification_status == "verified"
        && vendor_profile.onboarding_status == "completed"
        && vendor_profile.payouts_enabled
        && vendor_profile.payout_provider.is_some();

    let mut item = serde_json::json!({
        "creator_user_id": creator_user_id,
        "payout_ready": payout_ready,
        "vendor_profile": {
            "creator_user_id": vendor_profile.creator_user_id,
            "verification_status": vendor_profile.verification_status,
            "onboarding_status": vendor_profile.onboarding_status,
            "payouts_enabled": vendor_profile.payouts_enabled,
            "payout_provider": vendor_profile.payout_provider,
            "public_slug": vendor_profile.public_slug,
            "display_name": vendor_profile.display_name,
            "bio": vendor_profile.bio,
            "avatar_url": vendor_profile.avatar_url,
            "website_url": vendor_profile.website_url,
            "metadata": vendor_profile.metadata,
            "created_at": vendor_profile.created_at,
            "updated_at": vendor_profile.updated_at
        }
    });

    if let Some(template_id) = template_id {
        item["template_id"] = serde_json::Value::String(template_id.to_string());
    }

    item
}

#[derive(Debug, serde::Deserialize)]
pub struct CreateTemplateRequest {
    pub name: String,
    pub slug: String,
    pub short_description: Option<String>,
    pub long_description: Option<String>,
    pub category_code: Option<String>,
    pub tags: Option<serde_json::Value>,
    pub tech_stack: Option<serde_json::Value>,
    pub version: Option<String>,
    pub stack_definition: Option<serde_json::Value>,
    pub definition_format: Option<String>,
    pub changelog: Option<String>,
    pub config_files: Option<serde_json::Value>,
    pub assets: Option<serde_json::Value>,
    pub seed_jobs: Option<serde_json::Value>,
    pub post_deploy_hooks: Option<serde_json::Value>,
    pub update_mode_capabilities: Option<serde_json::Value>,
    pub confirm_no_secrets: Option<bool>,
    /// Pricing: "free", "one_time", or "subscription"
    pub plan_type: Option<String>,
    // No `required_plan_name`: the subscription plan a buyer needs is set by
    // an admin (pricing / admin edit routes), never by the template author.
    /// Price amount (e.g. 9.99). Ignored when plan_type is "free"
    pub price: Option<f64>,
    /// ISO 4217 currency code, default "USD"
    pub currency: Option<String>,
    /// Daily rate for deployment_daily billing (USD)
    pub daily_rate: Option<f64>,
    /// Monthly cap for deployment_daily billing (USD)
    pub monthly_cap: Option<f64>,
    pub infrastructure_requirements: Option<serde_json::Value>,
    /// Public ports: [{"name": "web", "port": 8080}, ...]
    pub public_ports: Option<serde_json::Value>,
    /// Vendor's page URL
    pub vendor_url: Option<String>,
    /// Project this template was authored/tested against — required before
    /// submission (see `ensure_has_successful_deployment`).
    pub source_project_id: Option<i32>,
    /// Author-declared per-field policy (`config_contract` from stacker.yml,
    /// serialized as JSON) — which env vars are fixed/editable/generated.
    /// See `docs/MARKETPLACE_FIELD_POLICY.md`.
    pub config_contract: Option<serde_json::Value>,
    /// Git commit of the source checkout this version is being published from
    /// (BUGS.md #30 — a stale catalogue copy must be visible, not inferred).
    pub source_commit: Option<String>,
}

fn validate_config_contract(
    config_contract: Option<&serde_json::Value>,
) -> Result<(), actix_web::Error> {
    let Some(config_contract) = config_contract else {
        return Ok(());
    };

    if config_contract.is_null() {
        return Ok(());
    }

    serde_json::from_value::<crate::cli::config_parser::ConfigContract>(config_contract.clone())
        .map(|_| ())
        .map_err(|error| {
            JsonResponse::<serde_json::Value>::build().bad_request(format!(
                "Invalid config_contract: {}. Check field names and mutability values.",
                error
            ))
        })
}

/// Which pricing columns an *update* is allowed to write.
///
/// `None` means "leave the stored value alone" — the UPDATE statements
/// COALESCE these fields. Billing terms come from an admin
/// (`PATCH /marketplace/{id}/pricing` sets `deployment_daily` with a
/// `daily_rate`); an author resubmitting a new version does not send them, and
/// their absence must not be read as "make it free".
struct PricingUpdate {
    price: Option<f64>,
    billing_cycle: Option<String>,
    currency: Option<String>,
}

fn pricing_update(
    plan_type: Option<&str>,
    price: Option<f64>,
    currency: Option<&str>,
) -> PricingUpdate {
    PricingUpdate {
        price: match plan_type {
            // "free" is itself a statement about price, so it zeroes it.
            Some("free") => Some(0.0),
            Some(_) => price,
            None => None,
        },
        billing_cycle: plan_type.map(str::to_string),
        currency: currency.map(str::to_string),
    }
}

#[tracing::instrument(name = "Create draft template", skip_all)]
#[post("")]
pub async fn create_handler(
    user: web::ReqData<Arc<models::User>>,
    pg_pool: web::Data<PgPool>,
    body: web::Json<CreateTemplateRequest>,
) -> Result<impl Responder> {
    let req = body.into_inner();
    validate_config_contract(req.config_contract.as_ref())?;
    ensure_plain_text_short_description(req.short_description.as_deref())?;

    let tags = req.tags.unwrap_or(serde_json::json!([]));
    let tech_stack = req.tech_stack.unwrap_or(serde_json::json!({}));
    let infrastructure_requirements = req
        .infrastructure_requirements
        .unwrap_or(serde_json::json!({}));
    let config_files = req.config_files.clone().unwrap_or(serde_json::json!([]));
    let assets = req.assets.clone().unwrap_or(serde_json::json!([]));
    let seed_jobs = req.seed_jobs.clone().unwrap_or(serde_json::json!([]));
    let post_deploy_hooks = req
        .post_deploy_hooks
        .clone()
        .unwrap_or(serde_json::json!([]));
    let update_mode_capabilities = req.update_mode_capabilities.clone();

    let creator_name = format!("{} {}", user.first_name, user.last_name);

    // Normalize pricing: plan_type "free" forces price to 0.
    //
    // Defaulting only applies to a *new* template. On an update the absence of
    // a pricing field means "leave it alone", never "make it free": billing
    // terms are set by an admin (PATCH /marketplace/{id}/pricing sets
    // billing_cycle=deployment_daily with a daily_rate), and an author
    // resubmitting a new version does not send them. Folding None into "free"
    // here silently disarmed the charge — the clone path only authorizes when
    // billing_cycle is "deployment_daily" — so every resubmit turned a paid
    // stack into a free one while daily_rate and monthly_cap sat untouched in
    // the row, making the row look correctly configured.
    let requested_plan_type = req.plan_type.clone();
    let requested_price = req.price;
    let requested_currency = req.currency.clone();

    let billing_cycle = requested_plan_type
        .clone()
        .unwrap_or_else(|| "free".to_string());
    let price = if billing_cycle == "free" {
        0.0
    } else {
        requested_price.unwrap_or(0.0)
    };
    let currency = requested_currency
        .clone()
        .unwrap_or_else(|| "USD".to_string());

    let PricingUpdate {
        price: update_price,
        billing_cycle: update_billing_cycle,
        currency: update_currency,
    } = pricing_update(
        requested_plan_type.as_deref(),
        requested_price,
        requested_currency.as_deref(),
    );

    let existing = db::marketplace::get_by_slug_and_user(pg_pool.get_ref(), &req.slug, &user.id)
        .await
        .map_err(|err| JsonResponse::<models::StackTemplate>::build().internal_server_error(err))?;

    let template = if let Some(existing_template) = existing {
        // Update existing template
        tracing::info!("Updating existing template with slug: {}", req.slug);

        // A template in the review queue is frozen until an admin approves,
        // rejects or asks for changes; letting the author write here would
        // swap the stack definition under the reviewer.
        if matches!(
            existing_template.status.as_str(),
            "submitted" | "under_review"
        ) {
            return Err(JsonResponse::<models::StackTemplate>::build().conflict(
                "Template is under review and cannot be updated until the review is complete",
            ));
        }

        // Use the resubmit-aware update for approved templates —
        // `update_metadata` only allows draft/rejected/needs_changes.
        let updated = if existing_template.status == "approved" {
            db::marketplace::update_metadata_for_resubmit(
                pg_pool.get_ref(),
                &existing_template.id,
                Some(&req.name),
                req.short_description.as_deref(),
                req.long_description.as_deref(),
                req.category_code.as_deref(),
                Some(tags.clone()),
                Some(tech_stack.clone()),
                Some(infrastructure_requirements.clone()),
                update_price,
                update_billing_cycle.as_deref(),
                None, // required_plan_name: admin-only
                update_currency.as_deref(),
                req.public_ports.clone(),
                req.vendor_url.as_deref(),
            )
            .await
            .map_err(|err| {
                JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
            })?
        } else {
            db::marketplace::update_metadata(
                pg_pool.get_ref(),
                &existing_template.id,
                Some(&req.name),
                req.short_description.as_deref(),
                req.long_description.as_deref(),
                req.category_code.as_deref(),
                Some(tags.clone()),
                Some(tech_stack.clone()),
                Some(infrastructure_requirements.clone()),
                update_price,
                update_billing_cycle.as_deref(),
                None, // required_plan_name: admin-only
                update_currency.as_deref(),
                req.public_ports.clone(),
                req.vendor_url.as_deref(),
            )
            .await
            .map_err(|err| {
                JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
            })?
        };

        if !updated {
            return Err(JsonResponse::<models::StackTemplate>::build()
                .internal_server_error("Failed to update template"));
        }

        // Fetch updated template
        db::marketplace::get_by_id(pg_pool.get_ref(), existing_template.id)
            .await
            .map_err(|err| {
                JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
            })?
            .ok_or_else(|| {
                JsonResponse::<models::StackTemplate>::build()
                    .not_found("Template not found after update")
            })?
    } else {
        // Create new template
        db::marketplace::create_draft(
            pg_pool.get_ref(),
            &user.id,
            Some(&creator_name),
            &req.name,
            &req.slug,
            req.short_description.as_deref(),
            req.long_description.as_deref(),
            req.category_code.as_deref(),
            tags,
            tech_stack,
            infrastructure_requirements,
            price,
            &billing_cycle,
            None, // required_plan_name: admin-only
            &currency,
            req.public_ports.clone(),
            req.vendor_url.as_deref(),
        )
        .await
        .map_err(|err| match err {
            db::marketplace::CreateDraftError::DuplicateSlug { slug } => {
                JsonResponse::<models::StackTemplate>::build().conflict(format!(
                    "Template slug '{}' is already in use. Please choose a different slug.",
                    slug
                ))
            }
            db::marketplace::CreateDraftError::Internal => {
                JsonResponse::<models::StackTemplate>::build()
                    .internal_server_error("Internal Server Error")
            }
        })?
    };

    // Optional initial version
    if let Some(def) = req.stack_definition {
        let version = req.version.unwrap_or("1.0.0".to_string());
        // P2: never persist author secret values for generated fields.
        let def = match req.config_contract.as_ref() {
            Some(cc) => strip_generated_field_values(&def, req.definition_format.as_deref(), cc),
            None => def,
        };
        db::marketplace::upsert_latest_version(
            pg_pool.get_ref(),
            &template.id,
            &version,
            def,
            req.definition_format.as_deref(),
            req.changelog.as_deref(),
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
        )
        .await
        .map_err(|err| JsonResponse::<models::StackTemplate>::build().bad_request(err))?;

        if let Some(source_project_id) = req.source_project_id {
            db::marketplace::set_source_project_id(
                pg_pool.get_ref(),
                &template.id,
                source_project_id,
            )
            .await
            .map_err(|err| {
                JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
            })?;
        }

        if let Some(source_commit) = req
            .source_commit
            .as_deref()
            .map(str::trim)
            .filter(|commit| !commit.is_empty())
        {
            db::marketplace::set_source_commit(pg_pool.get_ref(), &template.id, source_commit)
                .await
                .map_err(|err| {
                    JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
                })?;
        }

        if let Some(config_contract) = req.config_contract.clone() {
            db::marketplace::set_config_contract(pg_pool.get_ref(), &template.id, config_contract)
                .await
                .map_err(|err| {
                    JsonResponse::<models::StackTemplate>::build().internal_server_error(err)
                })?;
        }
    }

    Ok(JsonResponse::build()
        .set_item(Some(template))
        .created("Created"))
}

#[derive(Debug, serde::Deserialize)]
pub struct UpdateTemplateRequest {
    pub name: Option<String>,
    pub short_description: Option<String>,
    pub long_description: Option<String>,
    pub category_code: Option<String>,
    pub tags: Option<serde_json::Value>,
    pub tech_stack: Option<serde_json::Value>,
    pub version: Option<String>,
    pub stack_definition: Option<serde_json::Value>,
    pub definition_format: Option<String>,
    pub changelog: Option<String>,
    pub config_files: Option<serde_json::Value>,
    pub assets: Option<serde_json::Value>,
    pub seed_jobs: Option<serde_json::Value>,
    pub post_deploy_hooks: Option<serde_json::Value>,
    pub update_mode_capabilities: Option<serde_json::Value>,
    pub confirm_no_secrets: Option<bool>,
    pub infrastructure_requirements: Option<serde_json::Value>,
    pub plan_type: Option<String>,
    /// Honoured only on the admin edit route; ignored for the author.
    pub required_plan_name: Option<String>,
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub public_ports: Option<serde_json::Value>,
    pub vendor_url: Option<String>,
    pub source_project_id: Option<i32>,
    /// Author-declared per-field policy (`config_contract` from stacker.yml,
    /// serialized as JSON) — which env vars are fixed/editable/generated.
    /// See `docs/MARKETPLACE_FIELD_POLICY.md`.
    pub config_contract: Option<serde_json::Value>,
    /// Git commit of the source checkout this version is being published from
    /// (BUGS.md #30 — a stale catalogue copy must be visible, not inferred).
    pub source_commit: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
pub struct PresignAssetUploadRequest {
    pub filename: String,
    pub sha256: String,
    pub size: i64,
    pub content_type: Option<String>,
    pub mount_path: Option<String>,
    pub fetch_target: Option<String>,
    pub decompress: Option<bool>,
    pub executable: Option<bool>,
    pub immutable: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
pub struct FinalizeAssetRequest {
    pub storage_provider: Option<String>,
    pub bucket: String,
    pub key: String,
    pub filename: String,
    pub sha256: String,
    pub size: i64,
    pub content_type: Option<String>,
    pub mount_path: Option<String>,
    pub fetch_target: Option<String>,
    pub decompress: Option<bool>,
    pub executable: Option<bool>,
    pub immutable: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
pub struct PresignAssetDownloadRequest {
    pub key: String,
}

#[derive(Debug, serde::Deserialize)]
pub struct SubmitTemplateRequest {
    pub confirm_no_secrets: Option<bool>,
}

fn ensure_no_secrets_confirmation(confirmed: Option<bool>) -> Result<(), actix_web::Error> {
    if confirmed.unwrap_or(false) {
        Ok(())
    } else {
        Err(JsonResponse::<serde_json::Value>::build().bad_request(
            "Confirm that the template contains no secrets or API keys before submitting",
        ))
    }
}

/// Listing descriptions are a marketplace review requirement
/// (`docs/MARKETPLACE_PUBLISH.md` "Required metadata"): review rejects
/// templates whose descriptions are missing or too short, so submissions are
/// refused here before they burn a review cycle. Drafts stay editable — the
/// gate runs at submit/resubmit time on the *effective* (merged) values.
fn ensure_listing_descriptions(
    short_description: Option<&str>,
    long_description: Option<&str>,
) -> Result<(), actix_web::Error> {
    models::validate_listing_descriptions(short_description, long_description).map_err(
        |violation| JsonResponse::<serde_json::Value>::build().bad_request(violation.message),
    )?;
    ensure_plain_text_short_description(short_description)
}

/// `short_description` is stored and served as plain text; refuse markup on
/// every write (create, author update, admin edit) and at submit/resubmit.
fn ensure_plain_text_short_description(
    short_description: Option<&str>,
) -> Result<(), actix_web::Error> {
    models::validate_plain_text_short_description(short_description).map_err(|violation| {
        JsonResponse::<serde_json::Value>::build().bad_request(violation.message)
    })
}

/// Deployment statuses that count as "this project has actually run" for the
/// publish gate below. Mirrors the vocabulary set elsewhere in the deploy
/// pipeline (e.g. `force_complete.rs` sets `"completed"`; agents report
/// `"running"` as their steady-state heartbeat status).
const DEPLOYED_SUCCESS_STATUSES: &[&str] = &["completed", "running"];

fn is_successful_deployment_status(status: &str) -> bool {
    DEPLOYED_SUCCESS_STATUSES.contains(&status)
}

/// A template can only be published to the marketplace once its source
/// project has been deployed and run successfully at least once — this is
/// what lets us trust the declared `config_contract` field policy was
/// actually exercised, not just hand-typed. See `docs/MARKETPLACE_FIELD_POLICY.md`.
async fn ensure_has_successful_deployment(
    pool: &PgPool,
    source_project_id: Option<i32>,
) -> Result<(), actix_web::Error> {
    let project_id = source_project_id.ok_or_else(|| {
        JsonResponse::<serde_json::Value>::build().bad_request(
            "Template has no linked source project. Set source_project_id (via create/update) before submitting.",
        )
    })?;

    let deployments = db::deployment::fetch_by_project(pool, project_id, 20)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;

    let has_successful_deployment = deployments
        .iter()
        .any(|deployment| is_successful_deployment_status(&deployment.status));

    if has_successful_deployment {
        Ok(())
    } else {
        Err(JsonResponse::<serde_json::Value>::build().bad_request(
            "Template must be deployed and running at least once before it can be published",
        ))
    }
}

/// Collect env-var-looking key names out of a template's `stack_definition`,
/// dispatching on `definition_format` the same way `helpers::redact` does
/// (`"yaml"` -> raw compose text; anything else -> ProjectForm-style JSON
/// with `{key, value}` pairs). Best-effort/heuristic: this feeds the publish
/// gate below, not a security boundary on its own.
fn collect_env_key_names(
    stack_definition: &serde_json::Value,
    definition_format: Option<&str>,
) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();

    if definition_format == Some("yaml") {
        if let Some(yaml_text) = stack_definition.as_str() {
            if let Ok(parsed) = serde_yaml::from_str::<serde_yaml::Value>(yaml_text) {
                collect_yaml_env_keys(&parsed, &mut keys);
            }
        }
    } else {
        collect_json_env_keys(stack_definition, &mut keys);
    }

    keys
}

fn collect_yaml_env_keys(value: &serde_yaml::Value, keys: &mut std::collections::BTreeSet<String>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, val) in map {
                if let serde_yaml::Value::String(key_str) = key {
                    if key_str == "environment" {
                        collect_yaml_environment_block(val, keys);
                        continue;
                    }
                }
                collect_yaml_env_keys(val, keys);
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                collect_yaml_env_keys(item, keys);
            }
        }
        _ => {}
    }
}

fn collect_yaml_environment_block(
    value: &serde_yaml::Value,
    keys: &mut std::collections::BTreeSet<String>,
) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, _) in map {
                if let serde_yaml::Value::String(key_str) = key {
                    keys.insert(key_str.clone());
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                if let serde_yaml::Value::String(entry) = item {
                    if let Some(eq) = entry.find('=') {
                        keys.insert(entry[..eq].to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_json_env_keys(value: &serde_json::Value, keys: &mut std::collections::BTreeSet<String>) {
    match value {
        serde_json::Value::Object(map) => {
            // ProjectForm's `deploy.stack.vars` entries: {"key": "NAME", "value": "..."}.
            if let Some(serde_json::Value::String(key_name)) = map.get("key") {
                if map.contains_key("value") {
                    keys.insert(key_name.clone());
                    return;
                }
            }
            for (key, val) in map {
                if key == "environment" || key == "env" {
                    collect_json_environment_block(val, keys);
                } else {
                    collect_json_env_keys(val, keys);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_env_keys(item, keys);
            }
        }
        _ => {}
    }
}

fn collect_json_environment_block(
    value: &serde_json::Value,
    keys: &mut std::collections::BTreeSet<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for key in map.keys() {
                keys.insert(key.clone());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                match item {
                    serde_json::Value::String(entry) => {
                        if let Some(eq) = entry.find('=') {
                            keys.insert(entry[..eq].to_string());
                        }
                    }
                    serde_json::Value::Object(_) => collect_json_env_keys(item, keys),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// A template can only be published once every secret-shaped field in its
/// `stack_definition` (per the existing `is_secret_env_key` heuristic) has a
/// `mutability: generated` or `provided` policy declared in `config_contract` —
/// otherwise the author's literal value would be copied verbatim to every installer.
/// See `docs/MARKETPLACE_FIELD_POLICY.md`.
/// Secret-shaped fields (per `is_secret_env_key`) in `stack_definition` that
/// have no protected (`generated` or `provided`) policy in `config_contract`. Empty means
/// the contract is complete. Shared by the publish-time gate below and the
/// admin re-scan endpoint (`admin.rs`'s `detect_secrets_handler`), which
/// reports the same list for already-approved legacy templates instead of
/// blocking on it.
pub(crate) fn missing_generated_secret_fields(
    stack_definition: &serde_json::Value,
    definition_format: Option<&str>,
    config_contract: &serde_json::Value,
) -> Vec<String> {
    let contract: crate::cli::config_parser::ConfigContract =
        serde_json::from_value(config_contract.clone()).unwrap_or_default();

    let declared_generated: std::collections::BTreeSet<String> = contract
        .services
        .values()
        .flat_map(|target| target.protected_keys())
        .collect();

    collect_env_key_names(stack_definition, definition_format)
        .into_iter()
        .filter(|key| crate::console::commands::cli::init::is_secret_env_key(key))
        .filter(|key| !declared_generated.contains(key))
        .collect()
}

/// Defense-in-depth (P2): blank the values of every `mutability: generated` field
/// in `stack_definition` before it is persisted, so the stored/federated template
/// never carries the author's secret values. The installer regenerates these per
/// buyer; if regeneration ever fails, the field is empty (fail-closed) rather than
/// leaking the author's secret. `fixed`/`editable`/undeclared fields are untouched;
/// with no generated fields this returns the input unchanged.
pub(crate) fn strip_generated_field_values(
    stack_definition: &serde_json::Value,
    definition_format: Option<&str>,
    config_contract: &serde_json::Value,
) -> serde_json::Value {
    let contract: crate::cli::config_parser::ConfigContract =
        serde_json::from_value(config_contract.clone()).unwrap_or_default();
    let generated: std::collections::BTreeSet<String> = contract
        .services
        .values()
        .flat_map(|target| target.protected_keys())
        .collect();
    if generated.is_empty() {
        return stack_definition.clone();
    }

    if definition_format == Some("yaml") {
        if let Some(yaml_text) = stack_definition.as_str() {
            let stripped =
                crate::helpers::redact::strip_yaml_string_for_keys(yaml_text, &generated, "");
            return serde_json::Value::String(stripped);
        }
        return stack_definition.clone();
    }

    let mut value = stack_definition.clone();
    crate::helpers::redact::strip_json_values_for_keys(&mut value, &generated, "");
    value
}

fn ensure_contract_declares_generated_secrets(
    stack_definition: &serde_json::Value,
    definition_format: Option<&str>,
    config_contract: &serde_json::Value,
) -> Result<(), actix_web::Error> {
    let missing =
        missing_generated_secret_fields(stack_definition, definition_format, config_contract);

    if missing.is_empty() {
        Ok(())
    } else {
        let message = format!(
            "config_contract is missing a `mutability: generated` or `provided` policy for secret-shaped field(s): {}. \
             Declare a generator or buyer-provided field for each in config_contract before publishing.",
            missing.join(", ")
        );
        Err(JsonResponse::<serde_json::Value>::build()
            .set_meta(serde_json::json!({
                "code": "MARKETPLACE_CONFIG_CONTRACT_SECRET_POLICY_REQUIRED",
                "fields": missing,
            }))
            .bad_request(message))
    }
}

/// The answer for a template the caller is not allowed to see.
///
/// Deliberately identical to the answer for a template that does not exist. A
/// different status or wording tells a caller holding a guessed id that the
/// template is real and belongs to someone else. Template ids are random
/// UUIDs, so knowing one is the hard part and the leak was thin, but keeping
/// the two answers identical costs nothing and removes the question.
///
/// Use this for every ownership refusal on a template, and for the
/// template-missing case too, so the two cannot drift apart again.
fn template_not_visible() -> actix_web::Error {
    JsonResponse::<serde_json::Value>::build().not_found("Template not found")
}

fn ensure_template_owner(
    template: &models::StackTemplate,
    user_id: &str,
) -> Result<(), actix_web::Error> {
    if template.creator_user_id == user_id {
        Ok(())
    } else {
        Err(template_not_visible())
    }
}

fn ensure_template_assets_editable(
    template: &models::StackTemplate,
) -> Result<(), actix_web::Error> {
    if matches!(
        template.status.as_str(),
        "draft" | "rejected" | "needs_changes"
    ) {
        Ok(())
    } else {
        Err(JsonResponse::<serde_json::Value>::build()
            .bad_request("Template assets are read-only in the current status"))
    }
}

fn map_storage_error(error: services::MarketplaceAssetStorageError) -> actix_web::Error {
    match error {
        services::MarketplaceAssetStorageError::NotConfigured => {
            JsonResponse::<serde_json::Value>::build()
                .internal_server_error("Marketplace asset storage is not configured")
        }
        other => JsonResponse::<serde_json::Value>::build().bad_request(other.to_string()),
    }
}

fn normalize_optional_text(value: Option<String>) -> Option<String> {
    value.and_then(|entry| {
        let trimmed = entry.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

fn build_marketplace_asset(
    request: FinalizeAssetRequest,
) -> Result<models::MarketplaceAsset, actix_web::Error> {
    if request.size <= 0 {
        return Err(JsonResponse::<serde_json::Value>::build()
            .bad_request("Asset size must be a positive integer"));
    }

    let bucket = request.bucket.trim().to_string();
    let key = request.key.trim().to_string();
    let filename = request.filename.trim().to_string();
    let sha256 = request.sha256.trim().to_string();

    if bucket.is_empty() || key.is_empty() || filename.is_empty() || sha256.is_empty() {
        return Err(JsonResponse::<serde_json::Value>::build()
            .bad_request("bucket, key, filename, and sha256 are required"));
    }

    Ok(models::MarketplaceAsset {
        storage_provider: request
            .storage_provider
            .unwrap_or_else(|| services::MARKETPLACE_ASSET_STORAGE_PROVIDER.to_string()),
        bucket,
        key,
        filename,
        sha256,
        size: request.size,
        content_type: normalize_optional_text(request.content_type)
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        mount_path: normalize_optional_text(request.mount_path),
        fetch_target: normalize_optional_text(request.fetch_target),
        decompress: request.decompress.unwrap_or(false),
        executable: request.executable.unwrap_or(false),
        immutable: request.immutable.unwrap_or(true),
    })
}

#[tracing::instrument(name = "Update template metadata", skip_all)]
#[put("/{id}")]
pub async fn update_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    body: web::Json<UpdateTemplateRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    // Ownership check
    let owner_id: String = sqlx::query_scalar!(
        r#"SELECT creator_user_id FROM stack_template WHERE id = $1"#,
        id
    )
    .fetch_one(pg_pool.get_ref())
    .await
    .map_err(|_| template_not_visible())?;

    if owner_id != user.id {
        return Err(template_not_visible());
    }

    apply_template_update(
        pg_pool.get_ref(),
        id,
        body.into_inner(),
        UpdateAuthority::Author,
    )
    .await
}

/// Apply an `UpdateTemplateRequest` to a template the caller is already
/// authorised for.
///
/// The creator route authorises by ownership, the admin route by role. The
/// write itself lives here so the two cannot drift: an admin edit runs the
/// same contract validation, the same generated-secret stripping and the same
/// version upsert as the author's own edit.
/// Who is editing, which decides whether the review-workflow status gate
/// applies to the metadata write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateAuthority {
    /// The template's author: editable only in draft/rejected/needs_changes.
    Author,
    /// An administrator correcting a listing: any status.
    Admin,
}

pub(crate) async fn apply_template_update(
    pg_pool: &PgPool,
    id: uuid::Uuid,
    req: UpdateTemplateRequest,
    authority: UpdateAuthority,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    validate_config_contract(req.config_contract.as_ref())?;
    ensure_plain_text_short_description(req.short_description.as_deref())?;
    let infrastructure_requirements = req.infrastructure_requirements.clone();

    // Normalize pricing: plan_type "free" forces price to 0
    let price = match req.plan_type.as_deref() {
        Some("free") => Some(0.0),
        _ => req.price,
    };

    let updated = match authority {
        UpdateAuthority::Author => {
            db::marketplace::update_metadata(
                pg_pool,
                &id,
                req.name.as_deref(),
                req.short_description.as_deref(),
                req.long_description.as_deref(),
                req.category_code.as_deref(),
                req.tags,
                req.tech_stack,
                infrastructure_requirements,
                price,
                req.plan_type.as_deref(),
                None, // required_plan_name: admin-only
                req.currency.as_deref(),
                req.public_ports.clone(),
                req.vendor_url.as_deref(),
            )
            .await
        }
        UpdateAuthority::Admin => {
            db::marketplace::admin_update_metadata(
                pg_pool,
                &id,
                req.name.as_deref(),
                req.short_description.as_deref(),
                req.long_description.as_deref(),
                req.category_code.as_deref(),
                req.tags,
                req.tech_stack,
                infrastructure_requirements,
                price,
                req.plan_type.as_deref(),
                req.required_plan_name.as_deref(),
                req.currency.as_deref(),
                req.public_ports.clone(),
                req.vendor_url.as_deref(),
            )
            .await
        }
    }
    .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err))?;

    if req.stack_definition.is_some()
        || req.version.is_some()
        || req.changelog.is_some()
        || req.config_files.is_some()
        || req.assets.is_some()
        || req.seed_jobs.is_some()
        || req.post_deploy_hooks.is_some()
        || req.update_mode_capabilities.is_some()
    {
        let latest_version = db::marketplace::get_latest_version_by_template(pg_pool, id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err))?;
        let current_version = latest_version.unwrap_or_default();
        let version = req
            .version
            .clone()
            .unwrap_or_else(|| current_version.version.clone());
        let stack_definition = req
            .stack_definition
            .clone()
            .unwrap_or_else(|| current_version.stack_definition.clone());
        let config_files = req
            .config_files
            .clone()
            .unwrap_or_else(|| current_version.config_files.clone());
        let assets = req
            .assets
            .clone()
            .unwrap_or_else(|| current_version.assets.clone());
        let seed_jobs = req
            .seed_jobs
            .clone()
            .unwrap_or_else(|| current_version.seed_jobs.clone());
        let post_deploy_hooks = req
            .post_deploy_hooks
            .clone()
            .unwrap_or_else(|| current_version.post_deploy_hooks.clone());
        let definition_format = req
            .definition_format
            .as_deref()
            .or(current_version.definition_format.as_deref());
        let changelog = req
            .changelog
            .as_deref()
            .or(current_version.changelog.as_deref());
        let update_mode_capabilities = req
            .update_mode_capabilities
            .clone()
            .or(current_version.update_mode_capabilities.clone());

        // P2: strip author secret values for generated fields before persisting,
        // against the effective contract (this request's, else the stored one).
        let effective_contract = match req.config_contract.clone() {
            Some(cc) => cc,
            None => db::marketplace::get_config_contract(pg_pool, id)
                .await
                .unwrap_or(serde_json::Value::Null),
        };
        let stack_definition =
            strip_generated_field_values(&stack_definition, definition_format, &effective_contract);

        db::marketplace::upsert_latest_version(
            pg_pool,
            &id,
            if version.is_empty() {
                "1.0.0"
            } else {
                version.as_str()
            },
            stack_definition,
            definition_format,
            changelog,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
        )
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err))?;
    }

    if let Some(source_project_id) = req.source_project_id {
        db::marketplace::set_source_project_id(pg_pool, &id, source_project_id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    if let Some(source_commit) = req
        .source_commit
        .as_deref()
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
    {
        db::marketplace::set_source_commit(pg_pool, &id, source_commit)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    if let Some(config_contract) = req.config_contract.clone() {
        db::marketplace::set_config_contract(pg_pool, &id, config_contract)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    if updated {
        Ok(JsonResponse::<serde_json::Value>::build().ok("Updated"))
    } else {
        Err(JsonResponse::<serde_json::Value>::build().not_found("Not Found"))
    }
}

#[tracing::instrument(name = "Presign marketplace asset upload", skip_all)]
#[post("/{id}/assets/presign")]
pub async fn presign_asset_upload_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    settings: web::Data<Settings>,
    body: web::Json<PresignAssetUploadRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    ensure_template_owner(&template, &user.id)?;
    ensure_template_assets_editable(&template)?;

    let latest_version = db::marketplace::get_latest_version_by_template(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(|| {
            JsonResponse::<serde_json::Value>::build()
                .bad_request("Create a template version before uploading assets")
        })?;

    let presigned = services::presign_asset_upload(
        &settings.marketplace_assets,
        &id,
        &latest_version.version,
        services::MarketplaceAssetUploadRequest {
            filename: body.filename.clone(),
            sha256: body.sha256.clone(),
            size: body.size,
            content_type: body.content_type.clone(),
            mount_path: body.mount_path.clone(),
            fetch_target: body.fetch_target.clone(),
            decompress: body.decompress.unwrap_or(false),
            executable: body.executable.unwrap_or(false),
            immutable: body.immutable.unwrap_or(true),
        },
    )
    .map_err(map_storage_error)?;

    let payload = serde_json::to_value(presigned).map_err(|err| {
        JsonResponse::<serde_json::Value>::build().internal_server_error(err.to_string())
    })?;

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(payload)
        .ok("OK"))
}

#[tracing::instrument(name = "Finalize marketplace asset upload", skip_all)]
#[post("/{id}/assets/finalize")]
pub async fn finalize_asset_upload_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    settings: web::Data<Settings>,
    body: web::Json<FinalizeAssetRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    ensure_template_owner(&template, &user.id)?;
    ensure_template_assets_editable(&template)?;

    let latest_version = db::marketplace::get_latest_version_by_template(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(|| {
            JsonResponse::<serde_json::Value>::build()
                .bad_request("Create a template version before finalizing assets")
        })?;

    let asset = build_marketplace_asset(body.into_inner())?;
    let expected_bucket = settings.marketplace_assets.active_bucket().to_string();
    let expected_key = services::marketplace_assets::build_asset_key(
        &id,
        &latest_version.version,
        &asset.sha256,
        &asset.filename,
    );
    if asset.bucket != expected_bucket || asset.key != expected_key {
        return Err(JsonResponse::<serde_json::Value>::build()
            .bad_request("Asset key does not match the server-issued upload descriptor"));
    }
    services::marketplace_assets::verify_asset_upload(&settings.marketplace_assets, &asset)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err.to_string()))?;

    let persisted = db::marketplace::upsert_latest_version_asset(
        pg_pool.get_ref(),
        id,
        &serde_json::to_value(&asset).map_err(|err| {
            JsonResponse::<serde_json::Value>::build().internal_server_error(err.to_string())
        })?,
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(persisted)
        .ok("OK"))
}

#[tracing::instrument(name = "Presign marketplace asset download", skip_all)]
#[post("/{id}/assets/presign-download")]
pub async fn presign_asset_download_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    settings: web::Data<Settings>,
    body: web::Json<PresignAssetDownloadRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    ensure_template_owner(&template, &user.id)?;

    let asset_value =
        db::marketplace::get_latest_version_asset_by_key(pg_pool.get_ref(), id, body.key.trim())
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
            .ok_or_else(|| {
                JsonResponse::<serde_json::Value>::build()
                    .not_found("Asset not found for latest version")
            })?;

    let asset: models::MarketplaceAsset = serde_json::from_value(asset_value).map_err(|err| {
        JsonResponse::<serde_json::Value>::build().internal_server_error(err.to_string())
    })?;
    let presigned = services::presign_asset_download(&settings.marketplace_assets, &asset)
        .map_err(map_storage_error)?;
    let payload = serde_json::to_value(presigned).map_err(|err| {
        JsonResponse::<serde_json::Value>::build().internal_server_error(err.to_string())
    })?;

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(payload)
        .ok("OK"))
}

#[tracing::instrument(name = "Submit template for review", skip_all)]
#[post("/{id}/submit")]
pub async fn submit_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    body: web::Json<SubmitTemplateRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    // Ownership check
    let owner_id: String = sqlx::query_scalar!(
        r#"SELECT creator_user_id FROM stack_template WHERE id = $1"#,
        id
    )
    .fetch_one(pg_pool.get_ref())
    .await
    .map_err(|_| template_not_visible())?;

    if owner_id != user.id {
        return Err(template_not_visible());
    }

    ensure_no_secrets_confirmation(body.into_inner().confirm_no_secrets)?;

    let stored_template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;
    ensure_listing_descriptions(
        stored_template.short_description.as_deref(),
        stored_template.long_description.as_deref(),
    )?;

    let source_project_id = db::marketplace::get_source_project_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    ensure_has_successful_deployment(pg_pool.get_ref(), source_project_id).await?;

    let latest_version = db::marketplace::get_latest_version_by_template(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    let has_empty_stack_definition = latest_version
        .as_ref()
        .map(|version| {
            version.stack_definition.is_null()
                || version
                    .stack_definition
                    .as_object()
                    .map(|definition| definition.is_empty())
                    .unwrap_or(false)
        })
        .unwrap_or(false);
    if has_empty_stack_definition {
        return Err(JsonResponse::<serde_json::Value>::build()
            .bad_request("Template must include a deployable stack definition before submission"));
    }

    if let Some(version) = latest_version.as_ref() {
        let config_contract = db::marketplace::get_config_contract(pg_pool.get_ref(), id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
        ensure_contract_declares_generated_secrets(
            &version.stack_definition,
            version.definition_format.as_deref(),
            &config_contract,
        )?;
    }

    let submitted = db::marketplace::submit_for_review(pg_pool.get_ref(), &id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;

    if submitted {
        let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
            .ok_or_else(|| {
                JsonResponse::<serde_json::Value>::build().not_found("Template not found")
            })?;

        let template_clone = template.clone();
        tokio::spawn(async move {
            match WebhookSenderConfig::from_env() {
                Ok(config) => {
                    let sender = MarketplaceWebhookSender::new(config);
                    let span = tracing::info_span!(
                        "send_submit_webhook",
                        template_id = %template_clone.id
                    );

                    if let Err(e) = sender
                        .send_template_submitted(
                            &template_clone,
                            &template_clone.creator_user_id,
                            template_clone.category_code.clone(),
                        )
                        .instrument(span)
                        .await
                    {
                        tracing::warn!("Failed to send template submitted webhook: {:?}", e);
                    }
                }
                Err(e) => {
                    tracing::warn!("Webhook sender config not available: {}", e);
                }
            }
        });

        Ok(JsonResponse::<serde_json::Value>::build().ok("Submitted"))
    } else {
        Err(JsonResponse::<serde_json::Value>::build().bad_request("Invalid status"))
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ResubmitRequest {
    pub name: Option<String>,
    pub short_description: Option<String>,
    pub long_description: Option<String>,
    pub category_code: Option<String>,
    pub tags: Option<serde_json::Value>,
    pub tech_stack: Option<serde_json::Value>,
    pub version: String,
    pub stack_definition: Option<serde_json::Value>,
    pub definition_format: Option<String>,
    pub changelog: Option<String>,
    pub infrastructure_requirements: Option<serde_json::Value>,
    pub plan_type: Option<String>,
    // No `required_plan_name`: admin-only, see `CreateTemplateRequest`.
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub public_ports: Option<serde_json::Value>,
    pub vendor_url: Option<String>,
    pub config_files: Option<serde_json::Value>,
    pub assets: Option<serde_json::Value>,
    pub seed_jobs: Option<serde_json::Value>,
    pub post_deploy_hooks: Option<serde_json::Value>,
    pub update_mode_capabilities: Option<serde_json::Value>,
    pub confirm_no_secrets: Option<bool>,
    pub source_project_id: Option<i32>,
    /// Author-declared per-field policy (`config_contract` from stacker.yml,
    /// serialized as JSON) — which env vars are fixed/editable/generated.
    /// See `docs/MARKETPLACE_FIELD_POLICY.md`.
    pub config_contract: Option<serde_json::Value>,
    /// Git commit of the source checkout this version is being published from
    /// (BUGS.md #30 — a stale catalogue copy must be visible, not inferred).
    pub source_commit: Option<String>,
}

#[tracing::instrument(name = "Resubmit template with new version", skip_all)]
#[post("/{id}/resubmit")]
pub async fn resubmit_handler(
    user: web::ReqData<Arc<models::User>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
    body: web::Json<ResubmitRequest>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    // Ownership check
    let owner_id: String = sqlx::query_scalar!(
        r#"SELECT creator_user_id FROM stack_template WHERE id = $1"#,
        id
    )
    .fetch_one(pg_pool.get_ref())
    .await
    .map_err(|_| template_not_visible())?;

    if owner_id != user.id {
        return Err(template_not_visible());
    }

    let req = body.into_inner();
    validate_config_contract(req.config_contract.as_ref())?;
    ensure_no_secrets_confirmation(req.confirm_no_secrets)?;

    let stored_template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;
    // `resubmit_with_new_version` COALESCEs the request values over the stored
    // ones, so the listing check must see that merged result.
    ensure_listing_descriptions(
        req.short_description
            .as_deref()
            .or(stored_template.short_description.as_deref()),
        req.long_description
            .as_deref()
            .or(stored_template.long_description.as_deref()),
    )?;

    let existing_source_project_id = db::marketplace::get_source_project_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    let source_project_id = req.source_project_id.or(existing_source_project_id);
    ensure_has_successful_deployment(pg_pool.get_ref(), source_project_id).await?;

    let current_version = db::marketplace::get_latest_version_by_template(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(|| {
            JsonResponse::<serde_json::Value>::build().bad_request("Template has no latest version")
        })?;
    let price = match req.plan_type.as_deref() {
        Some("free") => Some(0.0),
        _ => req.price,
    };
    let stack_definition = req
        .stack_definition
        .clone()
        .unwrap_or_else(|| current_version.stack_definition.clone());
    let config_files = req
        .config_files
        .clone()
        .unwrap_or_else(|| current_version.config_files.clone());
    let assets = req
        .assets
        .clone()
        .unwrap_or_else(|| current_version.assets.clone());
    let seed_jobs = req
        .seed_jobs
        .clone()
        .unwrap_or_else(|| current_version.seed_jobs.clone());
    let post_deploy_hooks = req
        .post_deploy_hooks
        .clone()
        .unwrap_or_else(|| current_version.post_deploy_hooks.clone());
    let update_mode_capabilities = req
        .update_mode_capabilities
        .clone()
        .or(current_version.update_mode_capabilities.clone());

    let definition_format = req
        .definition_format
        .clone()
        .or(current_version.definition_format.clone());
    let existing_config_contract = db::marketplace::get_config_contract(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    let resolved_config_contract = req
        .config_contract
        .clone()
        .unwrap_or(existing_config_contract);
    ensure_contract_declares_generated_secrets(
        &stack_definition,
        definition_format.as_deref(),
        &resolved_config_contract,
    )?;

    // P2: strip author secret values for generated fields before persisting.
    let stack_definition = strip_generated_field_values(
        &stack_definition,
        definition_format.as_deref(),
        &resolved_config_contract,
    );

    let version = db::marketplace::resubmit_with_new_version(
        pg_pool.get_ref(),
        &id,
        req.name.as_deref(),
        req.short_description.as_deref(),
        req.long_description.as_deref(),
        req.category_code.as_deref(),
        req.tags.clone(),
        req.tech_stack.clone(),
        req.infrastructure_requirements.clone(),
        price,
        req.plan_type.as_deref(),
        None, // required_plan_name: admin-only
        req.currency.as_deref(),
        req.public_ports.clone(),
        req.vendor_url.as_deref(),
        &req.version,
        stack_definition,
        req.definition_format.as_deref(),
        req.changelog.as_deref(),
        config_files,
        assets,
        seed_jobs,
        post_deploy_hooks,
        update_mode_capabilities,
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err))?;

    if let Some(source_project_id) = source_project_id {
        db::marketplace::set_source_project_id(pg_pool.get_ref(), &id, source_project_id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    if let Some(source_commit) = req
        .source_commit
        .as_deref()
        .map(str::trim)
        .filter(|commit| !commit.is_empty())
    {
        db::marketplace::set_source_commit(pg_pool.get_ref(), &id, source_commit)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    // `resubmit_with_new_version` created a fresh version row (config_contract
    // starts NULL there), so carry the resolved value forward even when the
    // request itself didn't include a new one.
    if !resolved_config_contract.is_null() {
        db::marketplace::set_config_contract(pg_pool.get_ref(), &id, resolved_config_contract)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    }

    let result = serde_json::json!({
        "template_id": id,
        "version": version,
        "status": "submitted"
    });

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    let template_clone = template.clone();
    tokio::spawn(async move {
        match WebhookSenderConfig::from_env() {
            Ok(config) => {
                let sender = MarketplaceWebhookSender::new(config);
                let span =
                    tracing::info_span!("send_resubmit_webhook", template_id = %template_clone.id);

                if let Err(e) = sender
                    .send_template_submitted(
                        &template_clone,
                        &template_clone.creator_user_id,
                        template_clone.category_code.clone(),
                    )
                    .instrument(span)
                    .await
                {
                    tracing::warn!("Failed to send template resubmitted webhook: {:?}", e);
                }
            }
            Err(e) => {
                tracing::warn!("Webhook sender config not available: {}", e);
            }
        }
    });

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(result)
        .ok("Resubmitted for review"))
}

#[tracing::instrument(name = "List my templates", skip_all)]
#[get("/mine")]
pub async fn mine_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;
    db::marketplace::list_mine(pg_pool.get_ref(), &user.id)
        .await
        .map_err(|err| {
            JsonResponse::<Vec<models::StackTemplate>>::build().internal_server_error(err)
        })
        .map(|templates| JsonResponse::build().set_list(templates).ok("OK"))
}

#[tracing::instrument(name = "Get my marketplace analytics", skip_all)]
#[get("/mine/analytics")]
pub async fn analytics_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    query: web::Query<AnalyticsQuery>,
    pg_pool: web::Data<PgPool>,
) -> Result<web::Json<models::VendorAnalytics>> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;
    let start_date = parse_optional_analytics_date(query.start_date.as_deref())?;
    let end_date = parse_optional_analytics_date(query.end_date.as_deref())?;
    validate_optional_template_scope(pg_pool.get_ref(), &user.id, query.template_id.as_deref())
        .await?;

    db::marketplace::get_vendor_analytics_for_period(
        pg_pool.get_ref(),
        &user.id,
        query.period.as_deref().unwrap_or("30d"),
        start_date,
        end_date,
    )
    .await
    .map(web::Json)
    .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))
}

async fn validate_optional_template_scope(
    pool: &PgPool,
    user_id: &str,
    template_id: Option<&str>,
) -> Result<()> {
    let Some(template_id) = template_id else {
        return Ok(());
    };
    let template_id = uuid::Uuid::parse_str(template_id).map_err(|_| {
        JsonResponse::<serde_json::Value>::build().bad_request("Invalid templateId")
    })?;
    let template = db::marketplace::get_by_id(pool, template_id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    if template.creator_user_id != user_id {
        return Err(template_not_visible());
    }

    Ok(())
}

fn parse_optional_analytics_date(
    value: Option<&str>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    value
        .map(|raw| {
            chrono::DateTime::parse_from_rfc3339(raw)
                .map(|date| date.with_timezone(&chrono::Utc))
                .map_err(|_| {
                    JsonResponse::<serde_json::Value>::build()
                        .bad_request("Invalid analytics date format")
                })
        })
        .transpose()
}

#[tracing::instrument(name = "List reviews for my template", skip_all)]
#[get("/{id}/reviews")]
pub async fn my_reviews_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
) -> Result<impl Responder> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    if template.creator_user_id != user.id {
        return Err(template_not_visible());
    }

    db::marketplace::list_reviews_by_template(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))
        .map(|reviews| JsonResponse::build().set_list(reviews).ok("OK"))
}

#[tracing::instrument(name = "Get my vendor profile status", skip_all)]
#[get("/{id}/vendor-profile-status")]
pub async fn vendor_profile_status_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    path: web::Path<(String,)>,
    pg_pool: web::Data<PgPool>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;
    let id = uuid::Uuid::parse_str(&path.into_inner().0)
        .map_err(|_| actix_web::error::ErrorBadRequest("Invalid UUID"))?;

    let template = db::marketplace::get_by_id(pg_pool.get_ref(), id)
        .await
        .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
        .ok_or_else(template_not_visible)?;

    if template.creator_user_id != user.id {
        return Err(template_not_visible());
    }

    let vendor_profile = db::marketplace::get_vendor_profile_by_creator(
        pg_pool.get_ref(),
        &template.creator_user_id,
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
    .unwrap_or_else(|| {
        models::MarketplaceVendorProfile::default_for_creator(&template.creator_user_id)
    });

    let result = build_vendor_profile_status_item(
        &template.creator_user_id,
        Some(template.id),
        vendor_profile,
    );

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(result)
        .ok("OK"))
}

#[derive(Debug, serde::Deserialize)]
pub struct UpdateVendorPublicProfileRequest {
    /// URL-safe slug for the vendor's public page, e.g. "acme-cloud"
    pub public_slug: Option<String>,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub website_url: Option<String>,
}

#[tracing::instrument(name = "Update my vendor public profile", skip_all)]
#[patch("/mine/vendor-profile")]
pub async fn update_vendor_public_profile_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    pg_pool: web::Data<PgPool>,
    body: web::Json<UpdateVendorPublicProfileRequest>,
) -> Result<impl Responder> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;
    let req = body.into_inner();

    if let Some(ref slug) = req.public_slug {
        let valid = !slug.is_empty()
            && slug.len() <= 100
            && slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !slug.starts_with('-')
            && !slug.ends_with('-');
        if !valid {
            return Err(JsonResponse::<serde_json::Value>::build().bad_request(
                "public_slug must be 1–100 characters, lowercase alphanumeric and hyphens only, no leading/trailing hyphens",
            ));
        }
    }

    if let Some(ref website_url) = req.website_url {
        if !website_url.is_empty() && !crate::helpers::gravatar::is_http_url(website_url) {
            return Err(JsonResponse::<serde_json::Value>::build()
                .bad_request("website_url must be an http(s) URL"));
        }
    }

    // Avatar is always derived from the account email via Gravatar; the
    // client cannot supply an arbitrary external image URL.
    let avatar_url = crate::helpers::gravatar::gravatar_url(&user.email);

    db::marketplace::update_vendor_public_profile(
        pg_pool.get_ref(),
        &user.id,
        req.public_slug.as_deref(),
        req.display_name.as_deref(),
        req.bio.as_deref(),
        Some(&avatar_url),
        req.website_url.as_deref(),
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().bad_request(err))?;

    Ok(JsonResponse::<serde_json::Value>::build().ok("Vendor public profile updated"))
}

#[tracing::instrument(name = "Get my vendor profile", skip_all)]
#[get("/mine/vendor-profile")]
pub async fn self_vendor_profile_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    pg_pool: web::Data<PgPool>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;

    let vendor_profile =
        db::marketplace::get_vendor_profile_by_creator(pg_pool.get_ref(), &user.id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
            .unwrap_or_else(|| models::MarketplaceVendorProfile::default_for_creator(&user.id));

    let result = build_vendor_profile_status_item(&user.id, None, vendor_profile);

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(result)
        .ok("OK"))
}

#[tracing::instrument(name = "Create my vendor onboarding link", skip_all)]
#[post("/mine/vendor-profile/onboarding-link")]
pub async fn create_onboarding_link_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    pg_pool: web::Data<PgPool>,
    payout_provider: web::Data<Arc<dyn services::PayoutProvider>>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;

    let existing_profile =
        db::marketplace::get_vendor_profile_by_creator(pg_pool.get_ref(), &user.id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;
    let existing_account_ref = existing_profile.as_ref().and_then(|profile| {
        (profile.payout_provider.as_deref() == Some(payout_provider.provider_code()))
            .then(|| profile.payout_account_ref.as_deref())
            .flatten()
    });

    let onboarding_link = payout_provider
        .create_onboarding_link(&user, existing_account_ref)
        .await
        .map_err(|err| {
            let user_msg = err.user_message();
            let is_platform = err.is_platform_setup_error();
            tracing::error!(
                platform_setup = is_platform,
                raw_error = %err,
                "Payout provider onboarding-link failed"
            );
            // 503 for platform-setup issues (vendor cannot act); 422 for vendor issues.
            let http_status = if is_platform { 503u16 } else { 422 };
            let body = serde_json::json!({
                "message": user_msg,
                "code": if is_platform { "platform_setup_required" } else { "vendor_action_required" },
            });
            let status_code = actix_web::http::StatusCode::from_u16(http_status)
                .unwrap_or(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR);
            let response = HttpResponse::build(status_code).json(body);
            actix_web::Error::from(
                actix_web::error::InternalError::from_response(err, response)
            )
        })?;

    let (vendor_profile, linkage_created) = db::marketplace::ensure_vendor_onboarding_link(
        pg_pool.get_ref(),
        &user.id,
        &onboarding_link.provider,
        &onboarding_link.account_ref,
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;

    let mut result = build_vendor_profile_status_item(&user.id, None, vendor_profile);
    result["linkage_created"] = serde_json::Value::Bool(linkage_created);
    result["onboarding_url"] = onboarding_link
        .onboarding_url
        .map(serde_json::Value::String)
        .unwrap_or(serde_json::Value::Null);
    result["onboarding_expires_at"] = onboarding_link
        .expires_at
        .map(|expires_at| serde_json::Value::Number(expires_at.into()))
        .unwrap_or(serde_json::Value::Null);

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(result)
        .ok("OK"))
}

#[tracing::instrument(name = "Complete my vendor onboarding", skip_all)]
#[post("/mine/vendor-profile/onboarding-complete")]
pub async fn complete_onboarding_handler(
    user: Option<web::ReqData<Arc<models::User>>>,
    pg_pool: web::Data<PgPool>,
    payout_provider: web::Data<Arc<dyn services::PayoutProvider>>,
) -> Result<web::Json<crate::helpers::json::JsonResponse<serde_json::Value>>> {
    let user = user.ok_or_else(|| JsonResponse::<String>::forbidden("Authentication required"))?;

    let existing_profile =
        db::marketplace::get_vendor_profile_by_creator(pg_pool.get_ref(), &user.id)
            .await
            .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?
            .ok_or_else(|| {
                JsonResponse::<serde_json::Value>::build()
                    .conflict("Onboarding link must exist before completion")
            })?;

    let account_ref = existing_profile
        .payout_account_ref
        .as_deref()
        .ok_or_else(|| {
            JsonResponse::<serde_json::Value>::build()
                .conflict("Onboarding link must exist before completion")
        })?;
    let linked_provider = existing_profile
        .payout_provider
        .as_deref()
        .unwrap_or("unknown")
        .to_string();
    if linked_provider != payout_provider.provider_code() {
        return Err(JsonResponse::<serde_json::Value>::build().conflict(format!(
            "Vendor profile is linked to payout provider '{}', but active provider is '{}'",
            linked_provider,
            payout_provider.provider_code()
        )));
    }

    let provider_completion = payout_provider
        .complete_onboarding(account_ref)
        .await
        .map_err(|err| {
            JsonResponse::<serde_json::Value>::build().internal_server_error(err.to_string())
        })?;
    if !provider_completion.completed {
        return Err(JsonResponse::<serde_json::Value>::build()
            .conflict("Payout provider onboarding is not complete"));
    }

    let completion = db::marketplace::complete_vendor_onboarding(
        pg_pool.get_ref(),
        &user.id,
        "creator_api",
        provider_completion.payouts_enabled,
    )
    .await
    .map_err(|err| JsonResponse::<serde_json::Value>::build().internal_server_error(err))?;

    let (vendor_profile, completion_recorded) = match completion {
        Some(result) => result,
        None => {
            return Err(JsonResponse::<serde_json::Value>::build()
                .conflict("Onboarding link must exist before completion"))
        }
    };

    let mut result = build_vendor_profile_status_item(&user.id, None, vendor_profile);
    result["completion_recorded"] = serde_json::Value::Bool(completion_recorded);

    Ok(JsonResponse::<serde_json::Value>::build()
        .set_item(result)
        .ok("OK"))
}

#[cfg(test)]
mod field_policy_gate_tests {

    /// An author resubmitting a new version sends no pricing fields. Folding
    /// that absence into "free" disarmed the deployment_daily charge for every
    /// hero stack: daily_rate and monthly_cap stayed in the row, so it looked
    /// configured, while billing_cycle said free and the clone path skipped
    /// authorization entirely.
    #[test]
    fn an_update_without_pricing_fields_changes_no_pricing() {
        let update = super::pricing_update(None, None, None);
        assert_eq!(update.price, None);
        assert_eq!(update.billing_cycle, None);
        assert_eq!(update.currency, None);
    }

    /// A price alone is not a plan: without plan_type nothing says the stored
    /// billing terms should change.
    #[test]
    fn a_price_without_a_plan_type_is_not_written() {
        let update = super::pricing_update(None, Some(19.0), Some("EUR"));
        assert_eq!(update.price, None);
        assert_eq!(update.billing_cycle, None);
        assert_eq!(update.currency.as_deref(), Some("EUR"));
    }

    #[test]
    fn declaring_free_still_zeroes_the_price() {
        let update = super::pricing_update(Some("free"), Some(19.0), None);
        assert_eq!(update.price, Some(0.0));
        assert_eq!(update.billing_cycle.as_deref(), Some("free"));
    }

    #[test]
    fn a_paid_plan_writes_the_price_it_was_given() {
        let update = super::pricing_update(Some("one_time"), Some(19.0), Some("USD"));
        assert_eq!(update.price, Some(19.0));
        assert_eq!(update.billing_cycle.as_deref(), Some("one_time"));
        assert_eq!(update.currency.as_deref(), Some("USD"));
    }

    /// The admin's own cycle survives when the author sends it back unchanged.
    #[test]
    fn deployment_daily_is_written_when_explicitly_given() {
        let update = super::pricing_update(Some("deployment_daily"), None, None);
        assert_eq!(update.billing_cycle.as_deref(), Some("deployment_daily"));
        assert_eq!(update.price, None);
    }

    use super::*;

    fn generated_contract() -> serde_json::Value {
        serde_json::json!({
            "services": {
                "auth": {
                    "fields": {
                        "JWT_SECRET": { "mutability": "generated", "type": "hex", "length": 32 },
                        "LOG_LEVEL": { "mutability": "editable" },
                        "POSTGRES_HOST": { "mutability": "fixed" }
                    }
                }
            }
        })
    }

    #[test]
    fn strip_blanks_generated_values_in_json_definition() {
        let def = serde_json::json!({
            "services": {
                "auth": {
                    "environment": {
                        "JWT_SECRET": "author-secret-DO-NOT-SHIP",
                        "LOG_LEVEL": "warning",
                        "POSTGRES_HOST": "db.internal"
                    }
                }
            }
        });
        let out = strip_generated_field_values(&def, None, &generated_contract());
        let env = &out["services"]["auth"]["environment"];
        assert_eq!(env["JWT_SECRET"], "", "generated value must be blanked");
        assert_eq!(env["LOG_LEVEL"], "warning", "editable value must survive");
        assert_eq!(
            env["POSTGRES_HOST"], "db.internal",
            "fixed value must survive"
        );
    }

    #[test]
    fn strip_blanks_generated_values_in_yaml_definition() {
        let yaml = "services:\n  auth:\n    environment:\n      JWT_SECRET: author-secret-DO-NOT-SHIP\n      LOG_LEVEL: warning\n";
        let def = serde_json::Value::String(yaml.to_string());
        let out = strip_generated_field_values(&def, Some("yaml"), &generated_contract());
        let text = out.as_str().expect("yaml stays a string");
        assert!(
            !text.contains("author-secret-DO-NOT-SHIP"),
            "generated value gone"
        );
        assert!(text.contains("warning"), "editable value survives");
    }

    #[test]
    fn strip_blanks_projectform_key_value_pairs() {
        let def = serde_json::json!([
            { "key": "JWT_SECRET", "value": "author-secret-DO-NOT-SHIP" },
            { "key": "POSTGRES_HOST", "value": "db.internal" }
        ]);
        let out = strip_generated_field_values(&def, None, &generated_contract());
        assert_eq!(out[0]["value"], "", "generated pair blanked");
        assert_eq!(out[1]["value"], "db.internal", "fixed pair survives");
    }

    #[test]
    fn strip_is_noop_without_generated_fields() {
        let def = serde_json::json!({
            "services": { "auth": { "environment": { "JWT_SECRET": "x" } } }
        });
        let empty = serde_json::json!({ "services": {} });
        let out = strip_generated_field_values(&def, None, &empty);
        assert_eq!(out, def, "no generated fields → unchanged");
    }

    #[test]
    fn deployment_status_completed_and_running_count_as_successful() {
        assert!(is_successful_deployment_status("completed"));
        assert!(is_successful_deployment_status("running"));
    }

    #[test]
    fn deployment_status_other_values_do_not_count_as_successful() {
        assert!(!is_successful_deployment_status("pending"));
        assert!(!is_successful_deployment_status("failed"));
        assert!(!is_successful_deployment_status("offline"));
        assert!(!is_successful_deployment_status(""));
    }

    #[test]
    fn collect_env_key_names_finds_json_key_value_pairs() {
        let stack_definition = serde_json::json!({
            "deploy": {
                "stack": {
                    "vars": [
                        { "key": "JWT_SECRET", "value": "abc" },
                        { "key": "POSTGRES_HOST", "value": "db" }
                    ]
                }
            }
        });
        let keys = collect_env_key_names(&stack_definition, Some("json"));
        assert!(keys.contains("JWT_SECRET"));
        assert!(keys.contains("POSTGRES_HOST"));
    }

    #[test]
    fn collect_env_key_names_finds_json_environment_object() {
        let stack_definition = serde_json::json!({
            "services": {
                "auth": {
                    "environment": {
                        "JWT_SECRET": "abc",
                        "LOG_LEVEL": "warn"
                    }
                }
            }
        });
        let keys = collect_env_key_names(&stack_definition, None);
        assert!(keys.contains("JWT_SECRET"));
        assert!(keys.contains("LOG_LEVEL"));
    }

    #[test]
    fn collect_env_key_names_finds_yaml_environment_mapping_and_list() {
        let yaml = r#"
services:
  auth:
    environment:
      JWT_SECRET: abc
  db:
    environment:
      - POSTGRES_PASSWORD=hunter2
      - POSTGRES_USER=postgres
"#;
        let stack_definition = serde_json::Value::String(yaml.to_string());
        let keys = collect_env_key_names(&stack_definition, Some("yaml"));
        assert!(keys.contains("JWT_SECRET"));
        assert!(keys.contains("POSTGRES_PASSWORD"));
        assert!(keys.contains("POSTGRES_USER"));
    }

    #[test]
    fn contract_gate_rejects_undeclared_secret_shaped_field() {
        let stack_definition = serde_json::json!({
            "services": { "auth": { "environment": { "JWT_SECRET": "abc" } } }
        });
        let config_contract = serde_json::json!({ "services": {} });
        let err =
            ensure_contract_declares_generated_secrets(&stack_definition, None, &config_contract);
        assert!(err.is_err());
    }

    #[test]
    fn contract_gate_accepts_when_field_declared_generated() {
        let stack_definition = serde_json::json!({
            "services": { "auth": { "environment": { "JWT_SECRET": "abc" } } }
        });
        let config_contract = serde_json::json!({
            "services": {
                "auth": {
                    "fields": {
                        "JWT_SECRET": { "mutability": "generated", "type": "hex", "length": 32 }
                    }
                }
            }
        });
        let result =
            ensure_contract_declares_generated_secrets(&stack_definition, None, &config_contract);
        assert!(result.is_ok());
    }

    #[test]
    fn missing_generated_secret_fields_reports_undeclared_field_name() {
        let stack_definition = serde_json::json!({
            "services": { "auth": { "environment": { "JWT_SECRET": "abc" } } }
        });
        let config_contract = serde_json::json!({ "services": {} });
        let missing = missing_generated_secret_fields(&stack_definition, None, &config_contract);
        assert_eq!(missing, vec!["JWT_SECRET".to_string()]);
    }

    #[test]
    fn missing_generated_secret_fields_empty_when_fully_declared() {
        let stack_definition = serde_json::json!({
            "services": { "auth": { "environment": { "JWT_SECRET": "abc" } } }
        });
        let config_contract = serde_json::json!({
            "services": {
                "auth": {
                    "fields": {
                        "JWT_SECRET": { "mutability": "generated", "type": "hex", "length": 32 }
                    }
                }
            }
        });
        let missing = missing_generated_secret_fields(&stack_definition, None, &config_contract);
        assert!(missing.is_empty());
    }

    #[test]
    fn contract_gate_ignores_non_secret_shaped_fields() {
        let stack_definition = serde_json::json!({
            "services": { "auth": { "environment": { "LOG_LEVEL": "warn" } } }
        });
        let config_contract = serde_json::json!({ "services": {} });
        let result =
            ensure_contract_declares_generated_secrets(&stack_definition, None, &config_contract);
        assert!(result.is_ok());
    }
}
