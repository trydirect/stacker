use crate::models::{
    AnalyticsPeriod, AnalyticsSummary, CloudBreakdown, MarketplaceVendorProfile,
    PublicVendorProfile, PublicVendorTemplate, SeriesBucket, StackCategory, StackTemplate,
    StackTemplateReview, StackTemplateVersion, TemplateAnalytics, TemplatePerformance,
    VendorAnalytics,
};
use chrono::{Duration, Utc};
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool, Row};
use tracing::Instrument;

pub const SLUG_UNIQUE_CONSTRAINT: &str = "stack_template_slug_key";

#[derive(Debug)]
pub enum CreateDraftError {
    DuplicateSlug { slug: String },
    Internal,
}

pub async fn get_public_vendor_profile(
    pool: &PgPool,
    identifier: &str,
) -> Result<Option<PublicVendorProfile>, String> {
    let query_span =
        tracing::info_span!("marketplace_get_public_vendor_profile", identifier = %identifier);
    let vendor_rating_sql =
        crate::db::rating::visible_average_subquery_for_creator("mvp.creator_user_id");
    let vendor_rating_count_sql =
        crate::db::rating::visible_count_subquery_for_creator("mvp.creator_user_id");
    let query = format!(
        r#"SELECT
            mvp.creator_user_id,
            mvp.public_slug AS slug,
            mvp.display_name,
            mvp.bio,
            mvp.avatar_url,
            mvp.website_url,
            mvp.verification_status = 'verified' AS verified,
            {vendor_rating_sql} AS rating,
            {vendor_rating_count_sql} AS rating_count,
            5 AS rating_scale,
            jsonb_strip_nulls(jsonb_build_object(
                'country', mvp.metadata->'country',
                'support_email', mvp.metadata->'support_email',
                'socials', mvp.metadata->'socials'
            )) AS metadata,
            mvp.created_at
        FROM marketplace_vendor_profile mvp
        WHERE LOWER(TRIM(mvp.public_slug)) = LOWER(TRIM($1)) OR LOWER(TRIM(mvp.creator_user_id)) = LOWER(TRIM($1))
        LIMIT 1"#
    );

    sqlx::query_as::<_, PublicVendorProfile>(&query)
        .bind(identifier)
        .fetch_optional(pool)
        .instrument(query_span)
        .await
        .map_err(|e| {
            tracing::error!("get_public_vendor_profile error: {:?}", e);
            "Internal Server Error".to_string()
        })
}

pub async fn list_approved_by_creator(
    pool: &PgPool,
    creator_user_id: &str,
    sort: Option<&str>,
) -> Result<Vec<PublicVendorTemplate>, String> {
    let template_rating_sql =
        crate::db::rating::visible_average_subquery_for_obj_id("t.product_id");
    let template_rating_count_sql =
        crate::db::rating::visible_count_subquery_for_obj_id("t.product_id");
    let mut base = format!(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            mvp.public_slug AS vendor_slug,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS category_code,
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url,
            {template_rating_sql} AS rating,
            {template_rating_count_sql} AS rating_count,
            5 AS rating_scale
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        LEFT JOIN marketplace_vendor_profile mvp ON LOWER(TRIM(mvp.creator_user_id)) = LOWER(TRIM(t.creator_user_id))
        WHERE t.status = 'approved' AND t.creator_user_id = $1"#,
    );

    match sort.unwrap_or("recent") {
        "popular" => base.push_str(
            " ORDER BY (t.verifications @> '{\"hardened_images\":true}') DESC, deploy_count DESC, t.view_count DESC",
        ),
        "rating" => base.push_str(&format!(
            " ORDER BY (t.verifications @> '{{\"hardened_images\":true}}') DESC, {} DESC NULLS LAST",
            template_rating_sql
        )),
        _ => base.push_str(
            " ORDER BY (t.verifications @> '{\"hardened_images\":true}') DESC, t.approved_at DESC NULLS LAST, t.created_at DESC",
        ),
    }

    let query_span = tracing::info_span!("marketplace_list_approved_by_creator", creator_user_id = %creator_user_id);

    sqlx::query_as::<_, PublicVendorTemplate>(&base)
        .bind(creator_user_id)
        .fetch_all(pool)
        .instrument(query_span)
        .await
        .map_err(|e| {
            tracing::error!("list_approved_by_creator error: {:?}", e);
            "Internal Server Error".to_string()
        })
}

pub async fn list_approved(
    pool: &PgPool,
    category: Option<&str>,
    tag: Option<&str>,
    query: Option<&str>,
    sort: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<StackTemplate>, String> {
    let template_rating_sql =
        crate::db::rating::visible_average_subquery_for_obj_id("t.product_id");
    let mut base = String::from(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS category_code,
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.status = 'approved'"#,
    );

    let mut bind_index = 1;
    if category.is_some() {
        base.push_str(&format!(" AND c.name = ${}", bind_index));
        bind_index += 1;
    }
    if tag.is_some() {
        base.push_str(&format!(" AND t.tags ? ${}", bind_index));
        bind_index += 1;
    }
    if query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some()
    {
        base.push_str(&format!(
            " AND (t.slug ILIKE ${0} OR t.name ILIKE ${0} OR COALESCE(t.short_description, '') ILIKE ${0} OR COALESCE(t.long_description, '') ILIKE ${0} OR t.tags::text ILIKE ${0})",
            bind_index
        ));
        bind_index += 1;
    }

    match sort.unwrap_or("recent") {
        // Hardened images always float to the top of each sort bucket
        "popular" => base.push_str(
            " ORDER BY (t.verifications @> '{\"hardened_images\":true}') DESC, deploy_count DESC, t.view_count DESC",
        ),
        "rating" => base.push_str(&format!(
            " ORDER BY (t.verifications @> '{{\"hardened_images\":true}}') DESC, {} DESC NULLS LAST",
            template_rating_sql
        )),
        _ => base.push_str(
            " ORDER BY (t.verifications @> '{\"hardened_images\":true}') DESC, t.approved_at DESC NULLS LAST, t.created_at DESC",
        ),
    }

    if limit.is_some() {
        base.push_str(&format!(" LIMIT ${}", bind_index));
    }

    let query_span = tracing::info_span!("marketplace_list_approved");

    let mut sql_query = sqlx::query_as::<_, StackTemplate>(&base);
    if let Some(category) = category {
        sql_query = sql_query.bind(category);
    }
    if let Some(tag) = tag {
        sql_query = sql_query.bind(tag);
    }
    if let Some(query) = query.map(str::trim).filter(|value| !value.is_empty()) {
        sql_query = sql_query.bind(format!("%{}%", query));
    }
    if let Some(limit) = limit {
        sql_query = sql_query.bind(limit.clamp(1, 100));
    }

    let res = sql_query.fetch_all(pool).instrument(query_span).await;

    res.map_err(|e| {
        tracing::error!("list_approved error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn get_by_slug_and_user(
    pool: &PgPool,
    slug: &str,
    user_id: &str,
) -> Result<Option<StackTemplate>, String> {
    let query_span =
        tracing::info_span!("marketplace_get_by_slug_and_user", slug = %slug, user_id = %user_id);

    sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS category_code,
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.slug = $1 AND t.creator_user_id = $2"#,
    )
    .bind(slug)
    .bind(user_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_by_slug_and_user error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

#[derive(Debug)]
pub enum SlugLookupError {
    NotFound,
    Internal,
}

pub async fn get_by_slug_with_latest(
    pool: &PgPool,
    slug: &str,
) -> Result<(StackTemplate, Option<StackTemplateVersion>), SlugLookupError> {
    let query_span = tracing::info_span!("marketplace_get_by_slug_with_latest", slug = %slug);

    let template = sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS "category_code",
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url,
            mvp.public_slug AS vendor_slug
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        LEFT JOIN marketplace_vendor_profile mvp ON LOWER(TRIM(mvp.creator_user_id)) = LOWER(TRIM(t.creator_user_id))
        WHERE t.slug = $1 AND t.status = 'approved'"#,
    )
    .bind(slug)
    .fetch_one(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("get_by_slug template error: {:?}", e);
        match e {
            sqlx::Error::RowNotFound => SlugLookupError::NotFound,
            _ => SlugLookupError::Internal,
        }
    })?;

    let version = sqlx::query_as::<_, StackTemplateVersion>(
        r#"SELECT
            id,
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest,
            config_contract,
            source_commit,
            created_at
        FROM stack_template_version WHERE template_id = $1 AND is_latest = true LIMIT 1"#,
    )
    .bind(template.id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_by_slug version error: {:?}", e);
        SlugLookupError::Internal
    })?;

    Ok((template, version))
}

/// Fetch the latest version row for a template by its id. Used to federate the
/// `stack_definition` (compose) to the User Service on approval/publish.
pub async fn get_latest_version(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Option<StackTemplateVersion>, String> {
    let query_span =
        tracing::info_span!("marketplace_get_latest_version", template_id = %template_id);

    sqlx::query_as::<_, StackTemplateVersion>(
        r#"SELECT
            id,
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest,
            config_contract,
            source_commit,
            created_at
        FROM stack_template_version WHERE template_id = $1 AND is_latest = true LIMIT 1"#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_latest_version error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn get_by_id(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Option<StackTemplate>, String> {
    let query_span = tracing::info_span!("marketplace_get_by_id", id = %template_id);

    let template = sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS "category_code",
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.id = $1"#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_by_id error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(template)
}

pub async fn create_draft(
    pool: &PgPool,
    creator_user_id: &str,
    creator_name: Option<&str>,
    name: &str,
    slug: &str,
    short_description: Option<&str>,
    long_description: Option<&str>,
    category_code: Option<&str>,
    tags: serde_json::Value,
    tech_stack: serde_json::Value,
    infrastructure_requirements: serde_json::Value,
    price: f64,
    billing_cycle: &str,
    required_plan_name: Option<&str>,
    currency: &str,
    public_ports: Option<serde_json::Value>,
    vendor_url: Option<&str>,
) -> Result<StackTemplate, CreateDraftError> {
    let query_span = tracing::info_span!("marketplace_create_draft", slug = %slug);

    let price_f64 = price;

    if let Some(category_code) = category_code {
        sqlx::query(r#"INSERT INTO stack_category (name) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(category_code)
            .execute(pool)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("create_draft category upsert error: {:?}", e);
                CreateDraftError::Internal
            })?;
    }

    let rec = sqlx::query_as::<_, StackTemplate>(
        r#"INSERT INTO stack_template (
            creator_user_id, creator_name, name, slug,
            short_description, long_description, category_id,
            tags, tech_stack, infrastructure_requirements, status, price, billing_cycle, required_plan_name, currency,
            public_ports, vendor_url
        ) VALUES ($1,$2,$3,$4,$5,$6,(SELECT id FROM stack_category WHERE name = $7),$8,$9,$10,'draft',$11,$12,$13,$14,$15,$16)
        RETURNING
            id,
            creator_user_id,
            creator_name,
            name,
            slug,
            short_description,
            long_description,
            (SELECT name FROM stack_category WHERE id = category_id) AS "category_code",
            product_id,
            tags,
            tech_stack,
            status,
            is_configurable,
            view_count,
            deploy_count,
            required_plan_name,
            price,
            billing_cycle,
            currency,
            created_at,
            updated_at,
            approved_at,
            verifications,
            infrastructure_requirements,
            public_ports,
            vendor_url
        "#,
    )
    .bind(creator_user_id)
    .bind(creator_name)
    .bind(name)
    .bind(slug)
    .bind(short_description)
    .bind(long_description)
    .bind(category_code)
    .bind(tags)
    .bind(tech_stack)
    .bind(infrastructure_requirements)
    .bind(price_f64)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(public_ports)
    .bind(vendor_url)
    .fetch_one(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("create_draft error: {:?}", e);

        if let sqlx::Error::Database(db_err) = &e {
            if db_err.code().as_deref() == Some("23505")
                && db_err.constraint() == Some(SLUG_UNIQUE_CONSTRAINT)
            {
                return CreateDraftError::DuplicateSlug {
                    slug: slug.to_string(),
                };
            }
        }

        CreateDraftError::Internal
    })?;

    Ok(rec)
}

pub async fn set_latest_version(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    version: &str,
    stack_definition: serde_json::Value,
    definition_format: Option<&str>,
    changelog: Option<&str>,
    config_files: serde_json::Value,
    assets: serde_json::Value,
    seed_jobs: serde_json::Value,
    post_deploy_hooks: serde_json::Value,
    update_mode_capabilities: Option<serde_json::Value>,
) -> Result<StackTemplateVersion, String> {
    let query_span =
        tracing::info_span!("marketplace_set_latest_version", template_id = %template_id);

    // Clear previous latest
    sqlx::query!(
        r#"UPDATE stack_template_version SET is_latest = false WHERE template_id = $1 AND is_latest = true"#,
        template_id
    )
    .execute(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("clear_latest error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let rec = sqlx::query_as::<_, StackTemplateVersion>(
        r#"INSERT INTO stack_template_version (
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,true)
        RETURNING
            id,
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest,
            created_at"#,
    )
    .bind(template_id)
    .bind(version)
    .bind(stack_definition)
    .bind(config_files)
    .bind(assets)
    .bind(seed_jobs)
    .bind(post_deploy_hooks)
    .bind(update_mode_capabilities)
    .bind(definition_format)
    .bind(changelog)
    .fetch_one(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("set_latest_version error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(rec)
}

/// Link the latest `stack_template_version` row to the project it was
/// authored/tested against. Not part of the `StackTemplateVersion` struct
/// (which is fetched by many read paths via column-name-based `FromRow`) —
/// kept as a narrow, dedicated accessor so only the publish-gate call sites
/// that actually need it touch this column.
pub async fn set_source_project_id(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    source_project_id: i32,
) -> Result<(), String> {
    let query_span =
        tracing::info_span!("marketplace_set_source_project_id", template_id = %template_id);

    sqlx::query(
        r#"UPDATE stack_template_version
           SET source_project_id = $2
           WHERE template_id = $1 AND is_latest = true"#,
    )
    .bind(template_id)
    .bind(source_project_id)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("set_source_project_id error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(())
}

/// Read back the source project linked via [`set_source_project_id`].
/// Checks the latest version first, then falls back to any version —
/// `source_project_id` is semantically tied to the template, not a
/// specific version, and `resubmit_with_new_version` may create a new
/// latest row before the caller has a chance to re-set it.
pub async fn get_source_project_id(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Option<i32>, String> {
    let query_span =
        tracing::info_span!("marketplace_get_source_project_id", template_id = %template_id);

    sqlx::query_scalar::<_, Option<i32>>(
        r#"SELECT source_project_id
           FROM stack_template_version
           WHERE template_id = $1
             AND source_project_id IS NOT NULL
           ORDER BY is_latest DESC, created_at DESC
           LIMIT 1"#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map(|row| row.flatten())
    .map_err(|e| {
        tracing::error!("get_source_project_id error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

/// Persist the author-declared `config_contract` (field policy: which env
/// vars are fixed/editable/generated) alongside the latest version. Kept as
/// a dedicated accessor for the same reason as [`set_source_project_id`] —
/// it isn't part of the shared `StackTemplateVersion` struct fetched by
/// every version-listing query.
pub async fn set_config_contract(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    config_contract: serde_json::Value,
) -> Result<(), String> {
    let query_span =
        tracing::info_span!("marketplace_set_config_contract", template_id = %template_id);

    sqlx::query(
        r#"UPDATE stack_template_version
           SET config_contract = $2
           WHERE template_id = $1 AND is_latest = true"#,
    )
    .bind(template_id)
    .bind(config_contract)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("set_config_contract error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(())
}

/// Read back the field policy set via [`set_config_contract`]. Returns
/// `Value::Null` when nothing has been declared (legacy templates, or a
/// version that never set one) — callers should treat that as "no fields
/// declared", not an error.
pub async fn get_config_contract(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<serde_json::Value, String> {
    let query_span =
        tracing::info_span!("marketplace_get_config_contract", template_id = %template_id);

    sqlx::query_scalar::<_, Option<serde_json::Value>>(
        r#"SELECT config_contract
           FROM stack_template_version
           WHERE template_id = $1 AND is_latest = true
           LIMIT 1"#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map(|row| row.flatten().unwrap_or(serde_json::Value::Null))
    .map_err(|e| {
        tracing::error!("get_config_contract error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

/// Persist the git commit of the source checkout a version was published
/// from (BUGS.md #30). Kept as a dedicated accessor like
/// [`set_config_contract`] — the shared version fetches don't list every
/// column. Recorded on the latest version so a stale catalogue copy is
/// visible in the API instead of inferred.
pub async fn set_source_commit(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    source_commit: &str,
) -> Result<(), String> {
    let query_span =
        tracing::info_span!("marketplace_set_source_commit", template_id = %template_id);

    sqlx::query(
        r#"UPDATE stack_template_version
           SET source_commit = $2
           WHERE template_id = $1 AND is_latest = true"#,
    )
    .bind(template_id)
    .bind(source_commit)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("set_source_commit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(())
}

/// Read back the source commit set via [`set_source_commit`]. `None` for
/// versions published before it existed, or from a checkout that is not a
/// git repository.
pub async fn get_source_commit(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Option<String>, String> {
    let query_span =
        tracing::info_span!("marketplace_get_source_commit", template_id = %template_id);

    sqlx::query_scalar::<_, Option<String>>(
        r#"SELECT source_commit
           FROM stack_template_version
           WHERE template_id = $1 AND is_latest = true
           LIMIT 1"#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map(|row| row.flatten())
    .map_err(|e| {
        tracing::error!("get_source_commit error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn upsert_latest_version(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    version: &str,
    stack_definition: serde_json::Value,
    definition_format: Option<&str>,
    changelog: Option<&str>,
    config_files: serde_json::Value,
    assets: serde_json::Value,
    seed_jobs: serde_json::Value,
    post_deploy_hooks: serde_json::Value,
    update_mode_capabilities: Option<serde_json::Value>,
) -> Result<StackTemplateVersion, String> {
    let query_span =
        tracing::info_span!("marketplace_upsert_latest_version", template_id = %template_id);

    let updated = sqlx::query_as::<_, StackTemplateVersion>(
        r#"UPDATE stack_template_version
           SET version = $2,
               stack_definition = $3,
               config_files = $4,
               assets = $5,
               seed_jobs = $6,
               post_deploy_hooks = $7,
               update_mode_capabilities = $8,
               definition_format = $9,
               changelog = $10
           WHERE template_id = $1 AND is_latest = true
           RETURNING
               id,
               template_id,
               version,
               stack_definition,
               config_files,
               assets,
               seed_jobs,
               post_deploy_hooks,
               update_mode_capabilities,
               definition_format,
               changelog,
               is_latest,
               created_at"#,
    )
    .bind(template_id)
    .bind(version)
    .bind(stack_definition.clone())
    .bind(config_files.clone())
    .bind(assets.clone())
    .bind(seed_jobs.clone())
    .bind(post_deploy_hooks.clone())
    .bind(update_mode_capabilities.clone())
    .bind(definition_format)
    .bind(changelog)
    .fetch_optional(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("upsert_latest_version update error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    if let Some(version_row) = updated {
        return Ok(version_row);
    }

    set_latest_version(
        pool,
        template_id,
        version,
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
}

pub async fn update_metadata(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    name: Option<&str>,
    short_description: Option<&str>,
    long_description: Option<&str>,
    category_code: Option<&str>,
    tags: Option<serde_json::Value>,
    tech_stack: Option<serde_json::Value>,
    infrastructure_requirements: Option<serde_json::Value>,
    price: Option<f64>,
    billing_cycle: Option<&str>,
    required_plan_name: Option<&str>,
    currency: Option<&str>,
    public_ports: Option<serde_json::Value>,
    vendor_url: Option<&str>,
) -> Result<bool, String> {
    let query_span = tracing::info_span!("marketplace_update_metadata", template_id = %template_id);

    // Update only allowed statuses
    let status = sqlx::query_scalar!(
        r#"SELECT status FROM stack_template WHERE id = $1::uuid"#,
        template_id
    )
    .fetch_one(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("get status error: {:?}", e);
        "Not Found".to_string()
    })?;

    if status != "draft" && status != "rejected" && status != "needs_changes" {
        return Err("Template not editable in current status".to_string());
    }

    if let Some(category_code) = category_code {
        sqlx::query(r#"INSERT INTO stack_category (name) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(category_code)
            .execute(pool)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("update_metadata category upsert error: {:?}", e);
                "Internal Server Error".to_string()
            })?;
    }

    let res = sqlx::query(
        r#"UPDATE stack_template SET
            name = COALESCE($2, name),
            short_description = COALESCE($3, short_description),
            long_description = COALESCE($4, long_description),
            category_id = COALESCE((SELECT id FROM stack_category WHERE name = $5), category_id),
            tags = COALESCE($6, tags),
            tech_stack = COALESCE($7, tech_stack),
            infrastructure_requirements = COALESCE($8, infrastructure_requirements),
            price = COALESCE($9, price),
            billing_cycle = COALESCE($10, billing_cycle),
            required_plan_name = COALESCE($11, required_plan_name),
            currency = COALESCE($12, currency),
            public_ports = COALESCE($13, public_ports),
            vendor_url = COALESCE($14, vendor_url)
        WHERE id = $1::uuid"#,
    )
    .bind(template_id)
    .bind(name)
    .bind(short_description)
    .bind(long_description)
    .bind(category_code)
    .bind(tags)
    .bind(tech_stack)
    .bind(infrastructure_requirements)
    .bind(price)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(public_ports)
    .bind(vendor_url)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("update_metadata error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

/// Update a template's metadata as an administrator, whatever its status.
///
/// `update_metadata` refuses anything outside draft/rejected/needs_changes and
/// `update_metadata_for_resubmit` refuses draft/submitted/under_review, because
/// both model an *author* editing their own listing through the review
/// workflow. An admin correcting a published listing is not in that workflow,
/// so the status gate does not apply - same reasoning as `admin_update_pricing`
/// just below. Status itself still moves only through approve/reject/unapprove.
#[allow(clippy::too_many_arguments)]
pub async fn admin_update_metadata(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    name: Option<&str>,
    short_description: Option<&str>,
    long_description: Option<&str>,
    category_code: Option<&str>,
    tags: Option<serde_json::Value>,
    tech_stack: Option<serde_json::Value>,
    infrastructure_requirements: Option<serde_json::Value>,
    price: Option<f64>,
    billing_cycle: Option<&str>,
    required_plan_name: Option<&str>,
    currency: Option<&str>,
    public_ports: Option<serde_json::Value>,
    vendor_url: Option<&str>,
) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_admin_update_metadata", template_id = %template_id);

    if let Some(category_code) = category_code {
        sqlx::query(r#"INSERT INTO stack_category (name) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(category_code)
            .execute(pool)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("admin_update_metadata category upsert error: {:?}", e);
                "Internal Server Error".to_string()
            })?;
    }

    let res = sqlx::query(
        r#"UPDATE stack_template SET
            name = COALESCE($2, name),
            short_description = COALESCE($3, short_description),
            long_description = COALESCE($4, long_description),
            category_id = COALESCE((SELECT id FROM stack_category WHERE name = $5), category_id),
            tags = COALESCE($6, tags),
            tech_stack = COALESCE($7, tech_stack),
            infrastructure_requirements = COALESCE($8, infrastructure_requirements),
            price = COALESCE($9, price),
            billing_cycle = COALESCE($10, billing_cycle),
            required_plan_name = COALESCE($11, required_plan_name),
            currency = COALESCE($12, currency),
            public_ports = COALESCE($13, public_ports),
            vendor_url = COALESCE($14, vendor_url),
            updated_at = now()
        WHERE id = $1::uuid"#,
    )
    .bind(template_id)
    .bind(name)
    .bind(short_description)
    .bind(long_description)
    .bind(category_code)
    .bind(tags)
    .bind(tech_stack)
    .bind(infrastructure_requirements)
    .bind(price)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(public_ports)
    .bind(vendor_url)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("admin_update_metadata error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

pub async fn update_metadata_for_resubmit(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    name: Option<&str>,
    short_description: Option<&str>,
    long_description: Option<&str>,
    category_code: Option<&str>,
    tags: Option<serde_json::Value>,
    tech_stack: Option<serde_json::Value>,
    infrastructure_requirements: Option<serde_json::Value>,
    price: Option<f64>,
    billing_cycle: Option<&str>,
    required_plan_name: Option<&str>,
    currency: Option<&str>,
    public_ports: Option<serde_json::Value>,
    vendor_url: Option<&str>,
) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_update_metadata_for_resubmit", template_id = %template_id);

    let status = sqlx::query_scalar!(
        r#"SELECT status FROM stack_template WHERE id = $1::uuid"#,
        template_id
    )
    .fetch_one(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("get status for resubmit error: {:?}", e);
        "Not Found".to_string()
    })?;

    if status != "rejected" && status != "needs_changes" && status != "approved" {
        return Err("Template metadata is not editable in current status".to_string());
    }

    if let Some(category_code) = category_code {
        sqlx::query(r#"INSERT INTO stack_category (name) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(category_code)
            .execute(pool)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!(
                    "update_metadata_for_resubmit category upsert error: {:?}",
                    e
                );
                "Internal Server Error".to_string()
            })?;
    }

    let res = sqlx::query(
        r#"UPDATE stack_template SET
            name = COALESCE($2, name),
            short_description = COALESCE($3, short_description),
            long_description = COALESCE($4, long_description),
            category_id = COALESCE((SELECT id FROM stack_category WHERE name = $5), category_id),
            tags = COALESCE($6, tags),
            tech_stack = COALESCE($7, tech_stack),
            infrastructure_requirements = COALESCE($8, infrastructure_requirements),
            price = COALESCE($9, price),
            billing_cycle = COALESCE($10, billing_cycle),
            required_plan_name = COALESCE($11, required_plan_name),
            currency = COALESCE($12, currency),
            public_ports = COALESCE($13, public_ports),
            vendor_url = COALESCE($14, vendor_url)
        WHERE id = $1::uuid"#,
    )
    .bind(template_id)
    .bind(name)
    .bind(short_description)
    .bind(long_description)
    .bind(category_code)
    .bind(tags)
    .bind(tech_stack)
    .bind(infrastructure_requirements)
    .bind(price)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(public_ports)
    .bind(vendor_url)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("update_metadata_for_resubmit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

pub async fn submit_for_review(pool: &PgPool, template_id: &uuid::Uuid) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_submit_for_review", template_id = %template_id);

    let res = sqlx::query!(
        r#"UPDATE stack_template SET status = 'submitted' WHERE id = $1::uuid AND status IN ('draft','rejected','needs_changes')"#,
        template_id
    )
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("submit_for_review error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

/// Resubmit a template for review with a new version.
/// Allowed from statuses: rejected, needs_changes, approved (for version updates).
/// Creates a new version, resets status to 'submitted'.
pub async fn resubmit_with_new_version(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    name: Option<&str>,
    short_description: Option<&str>,
    long_description: Option<&str>,
    category_code: Option<&str>,
    tags: Option<serde_json::Value>,
    tech_stack: Option<serde_json::Value>,
    infrastructure_requirements: Option<serde_json::Value>,
    price: Option<f64>,
    billing_cycle: Option<&str>,
    required_plan_name: Option<&str>,
    currency: Option<&str>,
    public_ports: Option<serde_json::Value>,
    vendor_url: Option<&str>,
    version: &str,
    stack_definition: serde_json::Value,
    definition_format: Option<&str>,
    changelog: Option<&str>,
    config_files: serde_json::Value,
    assets: serde_json::Value,
    seed_jobs: serde_json::Value,
    post_deploy_hooks: serde_json::Value,
    update_mode_capabilities: Option<serde_json::Value>,
) -> Result<StackTemplateVersion, String> {
    let query_span =
        tracing::info_span!("marketplace_resubmit_with_new_version", template_id = %template_id);

    let mut tx = pool.begin().await.map_err(|e| {
        tracing::error!("tx begin error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    // Update status to submitted (allowed from rejected, needs_changes, approved)
    let res = sqlx::query!(
        r#"UPDATE stack_template SET status = 'submitted', updated_at = now()
           WHERE id = $1::uuid AND status IN ('rejected', 'needs_changes', 'approved')"#,
        template_id
    )
    .execute(&mut *tx)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("resubmit status update error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    if res.rows_affected() == 0 {
        return Err("Template cannot be resubmitted from its current status".to_string());
    }

    if let Some(category_code) = category_code {
        sqlx::query(r#"INSERT INTO stack_category (name) VALUES ($1) ON CONFLICT DO NOTHING"#)
            .bind(category_code)
            .execute(&mut *tx)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("resubmit category upsert error: {:?}", e);
                "Internal Server Error".to_string()
            })?;
    }

    sqlx::query(
        r#"UPDATE stack_template SET
            name = COALESCE($2, name),
            short_description = COALESCE($3, short_description),
            long_description = COALESCE($4, long_description),
            category_id = COALESCE((SELECT id FROM stack_category WHERE name = $5), category_id),
            tags = COALESCE($6, tags),
            tech_stack = COALESCE($7, tech_stack),
            infrastructure_requirements = COALESCE($8, infrastructure_requirements),
            price = COALESCE($9, price),
            billing_cycle = COALESCE($10, billing_cycle),
            required_plan_name = COALESCE($11, required_plan_name),
            currency = COALESCE($12, currency),
            public_ports = COALESCE($13, public_ports),
            vendor_url = COALESCE($14, vendor_url)
         WHERE id = $1::uuid"#,
    )
    .bind(template_id)
    .bind(name)
    .bind(short_description)
    .bind(long_description)
    .bind(category_code)
    .bind(tags.clone())
    .bind(tech_stack.clone())
    .bind(infrastructure_requirements.clone())
    .bind(price)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(public_ports.clone())
    .bind(vendor_url)
    .execute(&mut *tx)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("resubmit metadata update error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let current_latest = sqlx::query_as::<_, StackTemplateVersion>(
        r#"SELECT
                id,
                template_id,
                version,
                stack_definition,
                config_files,
                assets,
                seed_jobs,
                post_deploy_hooks,
                update_mode_capabilities,
                definition_format,
                changelog,
                is_latest,
                created_at
           FROM stack_template_version
           WHERE template_id = $1 AND is_latest = true
           LIMIT 1"#,
    )
    .bind(template_id)
    .fetch_optional(&mut *tx)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("load current latest version error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    if let Some(current_latest) = current_latest {
        if current_latest.version == version {
            let ver = sqlx::query_as::<_, StackTemplateVersion>(
                r#"UPDATE stack_template_version
                   SET stack_definition = $2,
                       config_files = $3,
                       assets = $4,
                       seed_jobs = $5,
                       post_deploy_hooks = $6,
                       update_mode_capabilities = $7,
                       definition_format = $8,
                       changelog = $9,
                       is_latest = true
                   WHERE id = $1
                   RETURNING
                       id,
                       template_id,
                       version,
                       stack_definition,
                       config_files,
                       assets,
                       seed_jobs,
                       post_deploy_hooks,
                       update_mode_capabilities,
                       definition_format,
                       changelog,
                       is_latest,
                       created_at"#,
            )
            .bind(current_latest.id)
            .bind(stack_definition.clone())
            .bind(config_files.clone())
            .bind(assets.clone())
            .bind(seed_jobs.clone())
            .bind(post_deploy_hooks.clone())
            .bind(update_mode_capabilities.clone())
            .bind(definition_format)
            .bind(changelog)
            .fetch_one(&mut *tx)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("update same-version resubmit error: {:?}", e);
                "Internal Server Error".to_string()
            })?;

            tx.commit().await.map_err(|e| {
                tracing::error!("tx commit error: {:?}", e);
                "Internal Server Error".to_string()
            })?;

            return Ok(ver);
        }
    }

    // Clear previous latest version
    sqlx::query!(
        r#"UPDATE stack_template_version SET is_latest = false WHERE template_id = $1 AND is_latest = true"#,
        template_id
    )
    .execute(&mut *tx)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("clear latest version error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    // Insert new version
    let ver = sqlx::query_as::<_, StackTemplateVersion>(
        r#"INSERT INTO stack_template_version (
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,true)
        RETURNING
            id,
            template_id,
            version,
            stack_definition,
            config_files,
            assets,
            seed_jobs,
            post_deploy_hooks,
            update_mode_capabilities,
            definition_format,
            changelog,
            is_latest,
            created_at"#,
    )
    .bind(template_id)
    .bind(version)
    .bind(stack_definition)
    .bind(config_files)
    .bind(assets)
    .bind(seed_jobs)
    .bind(post_deploy_hooks)
    .bind(update_mode_capabilities)
    .bind(definition_format)
    .bind(changelog)
    .fetch_one(&mut *tx)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("insert new version error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    tx.commit().await.map_err(|e| {
        tracing::error!("tx commit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(ver)
}

pub async fn list_mine(pool: &PgPool, user_id: &str) -> Result<Vec<StackTemplate>, String> {
    let query_span = tracing::info_span!("marketplace_list_mine", user = %user_id);

    sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS "category_code",
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url,
            v.version,
            v.changelog,
            COALESCE(v.config_files, '[]'::jsonb) AS config_files,
            COALESCE(v.assets, '[]'::jsonb) AS assets,
            COALESCE(v.seed_jobs, '[]'::jsonb) AS seed_jobs,
            COALESCE(v.post_deploy_hooks, '[]'::jsonb) AS post_deploy_hooks,
            v.update_mode_capabilities,
            (SELECT sv.source_project_id
               FROM stack_template_version sv
              WHERE sv.template_id = t.id
                AND sv.source_project_id IS NOT NULL
              ORDER BY sv.is_latest DESC, sv.created_at DESC
              LIMIT 1) AS source_project_id
        FROM stack_template t
        LEFT JOIN stack_template_version v ON v.template_id = t.id AND v.is_latest = true
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.creator_user_id = $1
        ORDER BY t.created_at DESC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("list_mine error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

/// Return every marketplace_vendor_profile row ordered newest-first.
/// Used by the admin vendor list to surface all vendors regardless of whether
/// they have entries in the PostgREST products table.
pub async fn admin_list_vendor_profiles(
    pool: &PgPool,
) -> Result<Vec<crate::models::MarketplaceVendorProfile>, String> {
    let query_span = tracing::info_span!("marketplace_admin_list_vendor_profiles");
    sqlx::query_as::<_, crate::models::MarketplaceVendorProfile>(
        r#"SELECT
            creator_user_id,
            COALESCE(verification_status, 'unverified') AS verification_status,
            COALESCE(onboarding_status, 'not_started')  AS onboarding_status,
            COALESCE(payouts_enabled, false)             AS payouts_enabled,
            payout_provider,
            payout_account_ref,
            COALESCE(metadata, '{}'::jsonb)              AS metadata,
            created_at,
            updated_at,
            public_slug,
            display_name,
            bio,
            avatar_url,
            website_url
        FROM marketplace_vendor_profile
        ORDER BY created_at DESC NULLS LAST"#,
    )
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("admin_list_vendor_profiles error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn admin_list_submitted(pool: &PgPool) -> Result<Vec<StackTemplate>, String> {
    let query_span = tracing::info_span!("marketplace_admin_list_submitted");

    sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS "category_code",
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.status IN ('submitted', 'approved')
        ORDER BY
            CASE t.status
                WHEN 'submitted' THEN 0
                WHEN 'approved' THEN 1
            END,
            t.created_at ASC"#,
    )
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("admin_list_submitted error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn admin_decide(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    reviewer_user_id: &str,
    decision: &str,
    review_reason: Option<&str>,
    verifications: Option<&serde_json::Value>,
) -> Result<bool, String> {
    let _query_span = tracing::info_span!("marketplace_admin_decide", template_id = %template_id, decision = %decision);

    let valid = ["approved", "rejected", "needs_changes"];
    if !valid.contains(&decision) {
        return Err("Invalid decision".to_string());
    }

    let mut tx = pool.begin().await.map_err(|e| {
        tracing::error!("tx begin error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    sqlx::query!(
        r#"INSERT INTO stack_template_review (template_id, reviewer_user_id, decision, review_reason, reviewed_at) VALUES ($1::uuid, $2, $3, $4, now())"#,
        template_id,
        reviewer_user_id,
        decision,
        review_reason
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        tracing::error!("insert review error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let status_sql = if decision == "approved" {
        "approved"
    } else if decision == "rejected" {
        "rejected"
    } else {
        "needs_changes"
    };
    let should_set_approved = decision == "approved";

    sqlx::query!(
        r#"UPDATE stack_template SET status = $2, approved_at = CASE WHEN $3 THEN now() ELSE approved_at END WHERE id = $1::uuid"#,
        template_id,
        status_sql,
        should_set_approved
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        tracing::error!("update template status error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    // Merge admin verifications into template.verifications if provided
    if let Some(v) = verifications {
        sqlx::query(
            r#"UPDATE stack_template SET verifications = verifications || $2::jsonb WHERE id = $1::uuid"#,
        )
        .bind(template_id)
        .bind(v)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            tracing::error!("update verifications error: {:?}", e);
            "Internal Server Error".to_string()
        })?;
    }

    tx.commit().await.map_err(|e| {
        tracing::error!("tx commit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(true)
}

/// Unapprove a template: set status back to 'submitted' and clear approved_at.
/// This hides the template from the marketplace until re-approved.
pub async fn admin_unapprove(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    reviewer_user_id: &str,
    reason: Option<&str>,
) -> Result<bool, String> {
    let _query_span =
        tracing::info_span!("marketplace_admin_unapprove", template_id = %template_id);

    let mut tx = pool.begin().await.map_err(|e| {
        tracing::error!("tx begin error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    // Insert a review record documenting the unapproval
    sqlx::query!(
        r#"INSERT INTO stack_template_review (template_id, reviewer_user_id, decision, review_reason, reviewed_at) VALUES ($1::uuid, $2, 'rejected', $3, now())"#,
        template_id,
        reviewer_user_id,
        reason
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        tracing::error!("insert unapproval review error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    // Set status back to 'submitted' and clear approved_at
    let result = sqlx::query!(
        r#"UPDATE stack_template SET status = 'submitted', approved_at = NULL WHERE id = $1::uuid AND status = 'approved'"#,
        template_id,
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        tracing::error!("unapprove template error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    tx.commit().await.map_err(|e| {
        tracing::error!("tx commit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(result.rows_affected() > 0)
}

/// Sync categories from User Service to local mirror
/// Upserts category data (id, name, title, metadata)
pub async fn sync_categories(
    pool: &PgPool,
    categories: Vec<crate::connectors::CategoryInfo>,
) -> Result<usize, String> {
    let query_span = tracing::info_span!("sync_categories", count = categories.len());
    let _enter = query_span.enter();

    if categories.is_empty() {
        tracing::info!("No categories to sync");
        return Ok(0);
    }

    let mut synced_count = 0;
    let mut error_count = 0;

    for category in categories {
        // Use INSERT ... ON CONFLICT DO UPDATE to upsert
        // Handle conflicts on both id and name (both have unique constraints)
        let result = sqlx::query(
            r#"
            INSERT INTO stack_category (id, name, title, metadata)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (id) DO UPDATE
            SET name = EXCLUDED.name,
                title = EXCLUDED.title,
                metadata = EXCLUDED.metadata
            "#,
        )
        .bind(category.id)
        .bind(&category.name)
        .bind(&category.title)
        .bind(serde_json::json!({"priority": category.priority}))
        .execute(pool)
        .await;

        // If conflict on id fails, try conflict on name
        let result = match result {
            Ok(r) => Ok(r),
            Err(e) if e.to_string().contains("stack_category_name_key") => {
                sqlx::query(
                    r#"
                    INSERT INTO stack_category (id, name, title, metadata)
                    VALUES ($1, $2, $3, $4)
                    ON CONFLICT (name) DO UPDATE
                    SET id = EXCLUDED.id,
                        title = EXCLUDED.title,
                        metadata = EXCLUDED.metadata
                    "#,
                )
                .bind(category.id)
                .bind(&category.name)
                .bind(&category.title)
                .bind(serde_json::json!({"priority": category.priority}))
                .execute(pool)
                .await
            }
            Err(e) => Err(e),
        };

        match result {
            Ok(res) if res.rows_affected() > 0 => {
                synced_count += 1;
            }
            Ok(_) => {
                tracing::debug!("Category {} already up to date", category.name);
            }
            Err(e) => {
                tracing::error!("Failed to sync category {}: {:?}", category.name, e);
                error_count += 1;
            }
        }
    }

    if error_count > 0 {
        tracing::warn!(
            "Synced {} categories with {} errors",
            synced_count,
            error_count
        );
    } else {
        tracing::info!("Synced {} categories from User Service", synced_count);
    }

    Ok(synced_count)
}

/// Get all categories from local mirror
pub async fn get_categories(pool: &PgPool) -> Result<Vec<StackCategory>, String> {
    let query_span = tracing::info_span!("get_categories");

    sqlx::query_as::<_, StackCategory>(
        r#"
        SELECT id, name, title, metadata
        FROM stack_category
        ORDER BY id
        "#,
    )
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("Failed to fetch categories: {:?}", e);
        "Internal Server Error".to_string()
    })
}

/// List all versions for a template, ordered by creation date descending
pub async fn list_versions_by_template(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Vec<StackTemplateVersion>, String> {
    let query_span = tracing::info_span!("list_versions_by_template", template_id = %template_id);

    sqlx::query_as::<_, StackTemplateVersion>(
        r#"
        SELECT id, template_id, version, stack_definition, config_files, assets, seed_jobs,
               post_deploy_hooks, update_mode_capabilities, definition_format, changelog,
               is_latest, config_contract, created_at
        FROM stack_template_version
        WHERE template_id = $1
        ORDER BY created_at DESC
        "#,
    )
    .bind(template_id)
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("list_versions_by_template error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn get_latest_version_by_template(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Option<StackTemplateVersion>, String> {
    let query_span =
        tracing::info_span!("get_latest_version_by_template", template_id = %template_id);

    sqlx::query_as::<_, StackTemplateVersion>(
        r#"
        SELECT id, template_id, version, stack_definition, config_files, assets, seed_jobs,
               post_deploy_hooks, update_mode_capabilities, definition_format, changelog,
               is_latest, config_contract, created_at
        FROM stack_template_version
        WHERE template_id = $1 AND is_latest = true
        LIMIT 1
        "#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_latest_version_by_template error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn upsert_latest_version_asset(
    pool: &PgPool,
    template_id: uuid::Uuid,
    asset: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let query_span = tracing::info_span!("upsert_latest_version_asset", template_id = %template_id);

    let existing_assets: serde_json::Value = sqlx::query_scalar(
        r#"
        SELECT assets
        FROM stack_template_version
        WHERE template_id = $1 AND is_latest = true
        LIMIT 1
        "#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("load_latest_version_assets error: {:?}", e);
        "Internal Server Error".to_string()
    })?
    .ok_or_else(|| "Latest template version not found".to_string())?;

    let asset_key = asset
        .get("key")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "Asset key is required".to_string())?;

    let mut assets = existing_assets.as_array().cloned().unwrap_or_default();
    if let Some(index) = assets.iter().position(|item| {
        item.get("key")
            .and_then(|value| value.as_str())
            .map(|key| key == asset_key)
            .unwrap_or(false)
    }) {
        assets[index] = asset.clone();
    } else {
        assets.push(asset.clone());
    }

    let updated_assets = serde_json::Value::Array(assets);

    sqlx::query(
        r#"
        UPDATE stack_template_version
        SET assets = $2
        WHERE template_id = $1 AND is_latest = true
        "#,
    )
    .bind(template_id)
    .bind(&updated_assets)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("upsert_latest_version_asset error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(updated_assets)
}

pub async fn get_latest_version_asset_by_key(
    pool: &PgPool,
    template_id: uuid::Uuid,
    asset_key: &str,
) -> Result<Option<serde_json::Value>, String> {
    let query_span = tracing::info_span!(
        "get_latest_version_asset_by_key",
        template_id = %template_id,
        asset_key = %asset_key
    );

    let assets: serde_json::Value = sqlx::query_scalar(
        r#"
        SELECT assets
        FROM stack_template_version
        WHERE template_id = $1 AND is_latest = true
        LIMIT 1
        "#,
    )
    .bind(template_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_latest_version_asset_by_key error: {:?}", e);
        "Internal Server Error".to_string()
    })?
    .unwrap_or_else(|| serde_json::Value::Array(vec![]));

    Ok(assets.as_array().and_then(|items| {
        items
            .iter()
            .find(|item| {
                item.get("key")
                    .and_then(|value| value.as_str())
                    .map(|key| key == asset_key)
                    .unwrap_or(false)
            })
            .cloned()
    }))
}

/// List all reviews for a template, ordered by submission date descending
pub async fn list_reviews_by_template(
    pool: &PgPool,
    template_id: uuid::Uuid,
) -> Result<Vec<StackTemplateReview>, String> {
    let query_span = tracing::info_span!("list_reviews_by_template", template_id = %template_id);

    sqlx::query_as::<_, StackTemplateReview>(
        r#"
        SELECT id, template_id, reviewer_user_id, decision, review_reason,
               security_checklist, submitted_at, reviewed_at
        FROM stack_template_review
        WHERE template_id = $1
        ORDER BY submitted_at DESC
        "#,
    )
    .bind(template_id)
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("list_reviews_by_template error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn get_vendor_profile_by_creator(
    pool: &PgPool,
    creator_user_id: &str,
) -> Result<Option<MarketplaceVendorProfile>, String> {
    let query_span =
        tracing::info_span!("get_vendor_profile_by_creator", creator_user_id = %creator_user_id);

    sqlx::query_as::<_, MarketplaceVendorProfile>(
        r#"SELECT
            creator_user_id,
            verification_status,
            onboarding_status,
            payouts_enabled,
            payout_provider,
            payout_account_ref,
            metadata,
            created_at,
            updated_at,
            public_slug,
            display_name,
            bio,
            avatar_url,
            website_url
        FROM marketplace_vendor_profile
        WHERE creator_user_id = $1"#,
    )
    .bind(creator_user_id)
    .fetch_optional(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_vendor_profile_by_creator error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn upsert_vendor_profile(
    pool: &PgPool,
    creator_user_id: &str,
    verification_status: Option<&str>,
    onboarding_status: Option<&str>,
    payouts_enabled: Option<bool>,
    payout_provider: Option<&str>,
    payout_account_ref: Option<&str>,
    metadata: Option<serde_json::Value>,
) -> Result<MarketplaceVendorProfile, String> {
    let query_span =
        tracing::info_span!("upsert_vendor_profile", creator_user_id = %creator_user_id);

    sqlx::query_as::<_, MarketplaceVendorProfile>(
        r#"INSERT INTO marketplace_vendor_profile (
            creator_user_id,
            verification_status,
            onboarding_status,
            payouts_enabled,
            payout_provider,
            payout_account_ref,
            metadata
        )
        VALUES (
            $1,
            COALESCE($2, 'unverified'),
            COALESCE($3, 'not_started'),
            COALESCE($4, false),
            $5,
            $6,
            COALESCE($7, '{}'::jsonb)
        )
        ON CONFLICT (creator_user_id) DO UPDATE SET
            verification_status = COALESCE($2, marketplace_vendor_profile.verification_status),
            onboarding_status = COALESCE($3, marketplace_vendor_profile.onboarding_status),
            payouts_enabled = COALESCE($4, marketplace_vendor_profile.payouts_enabled),
            payout_provider = COALESCE($5, marketplace_vendor_profile.payout_provider),
            payout_account_ref = COALESCE($6, marketplace_vendor_profile.payout_account_ref),
            metadata = COALESCE($7, marketplace_vendor_profile.metadata),
            updated_at = NOW()
        RETURNING
            creator_user_id,
            verification_status,
            onboarding_status,
            payouts_enabled,
            payout_provider,
            payout_account_ref,
            metadata,
            created_at,
            updated_at,
            public_slug,
            display_name,
            bio,
            avatar_url,
            website_url"#,
    )
    .bind(creator_user_id)
    .bind(verification_status)
    .bind(onboarding_status)
    .bind(payouts_enabled)
    .bind(payout_provider)
    .bind(payout_account_ref)
    .bind(metadata)
    .fetch_one(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("upsert_vendor_profile error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

pub async fn update_vendor_public_profile(
    pool: &PgPool,
    creator_user_id: &str,
    public_slug: Option<&str>,
    display_name: Option<&str>,
    bio: Option<&str>,
    avatar_url: Option<&str>,
    website_url: Option<&str>,
) -> Result<(), String> {
    let query_span =
        tracing::info_span!("update_vendor_public_profile", creator_user_id = %creator_user_id);

    sqlx::query(
        r#"INSERT INTO marketplace_vendor_profile (creator_user_id, public_slug, display_name, bio, avatar_url, website_url)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (creator_user_id) DO UPDATE SET
            public_slug   = COALESCE($2, marketplace_vendor_profile.public_slug),
            display_name  = COALESCE($3, marketplace_vendor_profile.display_name),
            bio           = COALESCE($4, marketplace_vendor_profile.bio),
            avatar_url    = COALESCE($5, marketplace_vendor_profile.avatar_url),
            website_url   = COALESCE($6, marketplace_vendor_profile.website_url),
            updated_at    = NOW()"#,
    )
    .bind(creator_user_id)
    .bind(public_slug)
    .bind(display_name)
    .bind(bio)
    .bind(avatar_url)
    .bind(website_url)
    .execute(pool)
    .instrument(query_span)
    .await
    .map(|_| ())
    .map_err(|e| {
        tracing::error!("update_vendor_public_profile error: {:?}", e);
        if e.to_string().contains("public_slug") {
            "Slug is already taken — choose a different one".to_string()
        } else {
            "Internal Server Error".to_string()
        }
    })
}

fn metadata_object(metadata: &Value) -> Map<String, Value> {
    match metadata {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    }
}

fn onboarding_object(metadata: &Value) -> Map<String, Value> {
    metadata
        .get("onboarding")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn merge_onboarding_link_metadata(metadata: &Value) -> Value {
    let now = Utc::now().to_rfc3339();
    let mut root = metadata_object(metadata);
    let mut onboarding = onboarding_object(metadata);

    if !onboarding.contains_key("started_at") {
        onboarding.insert("started_at".to_string(), Value::String(now.clone()));
    }

    let request_count = onboarding
        .get("link_request_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;

    onboarding.insert(
        "last_link_requested_at".to_string(),
        Value::String(now.clone()),
    );
    onboarding.insert(
        "link_request_count".to_string(),
        Value::Number(request_count.into()),
    );

    root.insert("onboarding".to_string(), Value::Object(onboarding));
    Value::Object(root)
}

fn merge_onboarding_completion_metadata(metadata: &Value, source: &str) -> Value {
    let now = Utc::now().to_rfc3339();
    let mut root = metadata_object(metadata);
    let mut onboarding = onboarding_object(metadata);

    onboarding.insert("completed_at".to_string(), Value::String(now));
    onboarding.insert(
        "completion_source".to_string(),
        Value::String(source.to_string()),
    );

    root.insert("onboarding".to_string(), Value::Object(onboarding));
    Value::Object(root)
}

pub async fn ensure_vendor_onboarding_link(
    pool: &PgPool,
    creator_user_id: &str,
    payout_provider: &str,
    generated_account_ref: &str,
) -> Result<(MarketplaceVendorProfile, bool), String> {
    let existing = get_vendor_profile_by_creator(pool, creator_user_id).await?;
    let reusable_existing_linkage = existing
        .as_ref()
        .map(|profile| {
            profile.payout_provider.as_deref() == Some(payout_provider)
                && profile.payout_account_ref.is_some()
        })
        .unwrap_or(false);
    let linkage_created = !reusable_existing_linkage;

    let verification_status = existing
        .as_ref()
        .map(|profile| profile.verification_status.as_str())
        .unwrap_or("unverified");
    let onboarding_status = match existing
        .as_ref()
        .map(|profile| profile.onboarding_status.as_str())
    {
        Some("not_started") | None => "in_progress",
        Some(status) => status,
    };
    let payouts_enabled = if reusable_existing_linkage {
        existing
            .as_ref()
            .map(|profile| profile.payouts_enabled)
            .unwrap_or(false)
    } else {
        false
    };
    let payout_provider = if reusable_existing_linkage {
        existing
            .as_ref()
            .and_then(|profile| profile.payout_provider.as_deref())
            .unwrap_or(payout_provider)
    } else {
        payout_provider
    };
    let payout_account_ref = if reusable_existing_linkage {
        existing
            .as_ref()
            .and_then(|profile| profile.payout_account_ref.as_deref())
            .unwrap_or(generated_account_ref)
    } else {
        generated_account_ref
    };
    let existing_metadata = existing
        .as_ref()
        .map(|profile| profile.metadata.clone())
        .unwrap_or_else(|| Value::Object(Map::new()));
    let metadata = merge_onboarding_link_metadata(&existing_metadata);

    let profile = upsert_vendor_profile(
        pool,
        creator_user_id,
        Some(verification_status),
        Some(onboarding_status),
        Some(payouts_enabled),
        Some(payout_provider),
        Some(payout_account_ref),
        Some(metadata),
    )
    .await?;

    Ok((profile, linkage_created))
}

pub async fn complete_vendor_onboarding(
    pool: &PgPool,
    creator_user_id: &str,
    source: &str,
    payouts_enabled: bool,
) -> Result<Option<(MarketplaceVendorProfile, bool)>, String> {
    let existing = match get_vendor_profile_by_creator(pool, creator_user_id).await? {
        Some(profile) => profile,
        None => return Ok(None),
    };

    if existing.payout_provider.is_none() || existing.payout_account_ref.is_none() {
        return Ok(None);
    }

    if existing.onboarding_status == "not_started" {
        return Ok(None);
    }

    if existing.onboarding_status == "completed" {
        if existing.payouts_enabled == payouts_enabled {
            return Ok(Some((existing, false)));
        }

        let profile = upsert_vendor_profile(
            pool,
            creator_user_id,
            Some(&existing.verification_status),
            Some("completed"),
            Some(payouts_enabled),
            existing.payout_provider.as_deref(),
            existing.payout_account_ref.as_deref(),
            Some(existing.metadata.clone()),
        )
        .await?;
        return Ok(Some((profile, false)));
    }

    let metadata = merge_onboarding_completion_metadata(&existing.metadata, source);
    let profile = upsert_vendor_profile(
        pool,
        creator_user_id,
        Some(&existing.verification_status),
        Some("completed"),
        Some(payouts_enabled),
        existing.payout_provider.as_deref(),
        existing.payout_account_ref.as_deref(),
        Some(metadata),
    )
    .await?;

    Ok(Some((profile, true)))
}

pub async fn complete_vendor_onboarding_by_payout_account_ref(
    pool: &PgPool,
    payout_provider: &str,
    payout_account_ref: &str,
    source: &str,
    payouts_enabled: bool,
) -> Result<Option<(MarketplaceVendorProfile, bool)>, String> {
    let profile = sqlx::query_as::<_, MarketplaceVendorProfile>(
        r#"SELECT
            creator_user_id,
            verification_status,
            onboarding_status,
            payouts_enabled,
            payout_provider,
            payout_account_ref,
            metadata,
            created_at,
            updated_at,
            public_slug,
            display_name,
            bio,
            avatar_url,
            website_url
        FROM marketplace_vendor_profile
        WHERE payout_provider = $1 AND payout_account_ref = $2
        LIMIT 1"#,
    )
    .bind(payout_provider)
    .bind(payout_account_ref)
    .fetch_optional(pool)
    .await
    .map_err(|err| {
        tracing::error!(
            "complete_vendor_onboarding_by_payout_account_ref lookup error: {:?}",
            err
        );
        "Internal Server Error".to_string()
    })?;

    let Some(profile) = profile else {
        return Ok(None);
    };

    complete_vendor_onboarding(pool, &profile.creator_user_id, source, payouts_enabled).await
}

/// Save a security scan result as a review record with security_checklist populated
pub async fn save_security_scan(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    reviewer_user_id: &str,
    security_checklist: serde_json::Value,
) -> Result<StackTemplateReview, String> {
    let query_span = tracing::info_span!("save_security_scan", template_id = %template_id);

    sqlx::query_as::<_, StackTemplateReview>(
        r#"
        INSERT INTO stack_template_review
            (template_id, reviewer_user_id, decision, review_reason, security_checklist, submitted_at, reviewed_at)
        VALUES ($1, $2, 'pending', 'Automated security scan', $3, now(), now())
        RETURNING id, template_id, reviewer_user_id, decision, review_reason, security_checklist, submitted_at, reviewed_at
        "#,
    )
    .bind(template_id)
    .bind(reviewer_user_id)
    .bind(&security_checklist)
    .fetch_one(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("save_security_scan error: {:?}", e);
        "Internal Server Error".to_string()
    })
}

/// Admin: update pricing fields on any template regardless of status.
/// Normalizes price to 0 when billing_cycle is "free".
pub async fn admin_update_pricing(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    price: Option<f64>,
    billing_cycle: Option<&str>,
    required_plan_name: Option<&str>,
    currency: Option<&str>,
    daily_rate: Option<f64>,
    monthly_cap: Option<f64>,
) -> Result<bool, String> {
    let query_span = tracing::info_span!(
        "marketplace_admin_update_pricing",
        template_id = %template_id
    );

    // Normalize price=0 when billing_cycle is "free"
    let normalized_price = match billing_cycle {
        Some("free") => Some(0.0_f64),
        _ => price,
    };

    let res = sqlx::query(
        r#"UPDATE stack_template SET
            price = COALESCE($2, price),
            billing_cycle = COALESCE($3, billing_cycle),
            required_plan_name = COALESCE($4, required_plan_name),
            currency = COALESCE($5, currency),
            daily_rate = COALESCE($6, daily_rate),
            monthly_cap = COALESCE($7, monthly_cap)
        WHERE id = $1"#,
    )
    .bind(*template_id)
    .bind(normalized_price)
    .bind(billing_cycle)
    .bind(required_plan_name)
    .bind(currency)
    .bind(daily_rate)
    .bind(monthly_cap)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("admin_update_pricing error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

/// Merge `updates` into the `verifications` JSONB column on a template.
/// Uses the PostgreSQL `||` operator so only the provided keys are overwritten.
pub async fn update_verifications(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    updates: serde_json::Value,
) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_update_verifications", template_id = %template_id);

    let res = sqlx::query(
        r#"UPDATE stack_template
           SET verifications = verifications || $2
           WHERE id = $1"#,
    )
    .bind(*template_id)
    .bind(&updates)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("update_verifications error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

/// Writes one view/deploy event to both event tables: `marketplace_template_event`
/// feeds creator analytics, `marketplace_event` is the raw event log.
async fn insert_event_rows(
    conn: &mut PgConnection,
    template_id: &uuid::Uuid,
    event_type: &str,
    viewer_user_id: Option<&str>,
    deployer_user_id: Option<&str>,
    cloud_provider: Option<&str>,
    metadata: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO marketplace_template_event
            (template_id, event_type, user_id, viewer_user_id, deployer_user_id, cloud_provider, metadata)
           VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(*template_id)
    .bind(event_type)
    .bind(viewer_user_id.or(deployer_user_id))
    .bind(viewer_user_id)
    .bind(deployer_user_id)
    .bind(cloud_provider)
    .bind(metadata)
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        r#"INSERT INTO marketplace_event
            (template_id, event_type, viewer_user_id, deployer_user_id, cloud_provider, metadata)
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(*template_id)
    .bind(event_type)
    .bind(viewer_user_id)
    .bind(deployer_user_id)
    .bind(cloud_provider)
    .bind(metadata)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Increment view_count for a marketplace template and record a view event
pub async fn increment_view_count(pool: &PgPool, template_id: &uuid::Uuid) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_increment_view_count", template_id = %template_id);

    let internal = |e: sqlx::Error| {
        tracing::error!("increment_view_count error: {:?}", e);
        "Internal Server Error".to_string()
    };
    let mut tx = pool.begin().await.map_err(internal)?;
    let res = sqlx::query(
        r#"UPDATE stack_template SET view_count = COALESCE(view_count, 0) + 1 WHERE id = $1"#,
    )
    .bind(*template_id)
    .execute(&mut *tx)
    .instrument(query_span)
    .await
    .map_err(internal)?;

    let found = res.rows_affected() > 0;
    if found {
        insert_event_rows(
            &mut tx,
            template_id,
            "view",
            None,
            None,
            None,
            &serde_json::json!({}),
        )
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(found)
}

/// Increment deploy_count for a marketplace template.
/// No event is recorded: this counter is unauthenticated; verified deploy events come from `record_deploy_complete_once`.
pub async fn increment_deploy_count(
    pool: &PgPool,
    template_id: &uuid::Uuid,
) -> Result<bool, String> {
    let query_span =
        tracing::info_span!("marketplace_increment_deploy_count", template_id = %template_id);

    let res = sqlx::query(
        r#"UPDATE stack_template SET deploy_count = COALESCE(deploy_count, 0) + 1 WHERE id = $1"#,
    )
    .bind(*template_id)
    .execute(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("increment_deploy_count error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(res.rows_affected() > 0)
}

/// Record a successful marketplace deployment and increment deploy_count only once.
///
/// Returns:
/// - Ok(None) when the template does not exist
/// - Ok(Some(true)) when a new deployment_hash was recorded and deploy_count incremented
/// - Ok(Some(false)) when deployment_hash was already recorded
pub async fn record_deploy_complete_once(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    deployment_hash: &str,
    server_ip: Option<&str>,
) -> Result<Option<bool>, String> {
    let query_span = tracing::info_span!(
        "marketplace_record_deploy_complete_once",
        template_id = %template_id,
        deployment_hash = %deployment_hash
    );

    let mut tx = pool.begin().await.map_err(|e| {
        tracing::error!("record_deploy_complete_once begin error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let template_exists: Option<i32> =
        sqlx::query_scalar(r#"SELECT 1 FROM stack_template WHERE id = $1"#)
            .bind(*template_id)
            .fetch_optional(&mut *tx)
            .instrument(query_span.clone())
            .await
            .map_err(|e| {
                tracing::error!("record_deploy_complete_once template lookup error: {:?}", e);
                "Internal Server Error".to_string()
            })?;

    if template_exists.is_none() {
        tx.rollback().await.map_err(|e| {
            tracing::error!("record_deploy_complete_once rollback error: {:?}", e);
            "Internal Server Error".to_string()
        })?;
        return Ok(None);
    }

    let insert_res = sqlx::query(
        r#"INSERT INTO stack_template_deployment (template_id, deployment_hash, server_ip)
           VALUES ($1, $2, $3)
           ON CONFLICT (deployment_hash) DO NOTHING"#,
    )
    .bind(*template_id)
    .bind(deployment_hash)
    .bind(server_ip)
    .execute(&mut *tx)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("record_deploy_complete_once insert error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    if insert_res.rows_affected() == 0 {
        tx.commit().await.map_err(|e| {
            tracing::error!(
                "record_deploy_complete_once duplicate commit error: {:?}",
                e
            );
            "Internal Server Error".to_string()
        })?;
        return Ok(Some(false));
    }

    sqlx::query(
        r#"UPDATE stack_template
           SET deploy_count = COALESCE(deploy_count, 0) + 1
           WHERE id = $1"#,
    )
    .bind(*template_id)
    .execute(&mut *tx)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("record_deploy_complete_once increment error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    insert_event_rows(
        &mut tx,
        template_id,
        "deploy",
        None,
        None,
        None,
        &serde_json::json!({ "source": "deploy-complete" }),
    )
    .await
    .map_err(|e| {
        tracing::error!("record_deploy_complete_once event error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    tx.commit().await.map_err(|e| {
        tracing::error!("record_deploy_complete_once commit error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    Ok(Some(true))
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Metrics/Analytics
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Insert a view event (both event tables) in one transaction
pub async fn insert_view_event(
    pool: &PgPool,
    template_id: uuid::Uuid,
    viewer_user_id: &str,
    metadata: serde_json::Value,
) -> Result<(), String> {
    insert_event_tx(
        pool,
        &template_id,
        "view",
        Some(viewer_user_id),
        None,
        None,
        &metadata,
    )
    .await
}

/// Insert a deploy event (both event tables) in one transaction
pub async fn insert_deploy_event(
    pool: &PgPool,
    template_id: uuid::Uuid,
    deployer_user_id: &str,
    cloud_provider: &str,
    metadata: serde_json::Value,
) -> Result<(), String> {
    insert_event_tx(
        pool,
        &template_id,
        "deploy",
        None,
        Some(deployer_user_id),
        Some(cloud_provider),
        &metadata,
    )
    .await
}

async fn insert_event_tx(
    pool: &PgPool,
    template_id: &uuid::Uuid,
    event_type: &str,
    viewer: Option<&str>,
    deployer: Option<&str>,
    cloud: Option<&str>,
    metadata: &serde_json::Value,
) -> Result<(), String> {
    let internal = |e: sqlx::Error| {
        tracing::error!("insert {} event error: {:?}", event_type, e);
        "Internal Server Error".to_string()
    };
    let mut tx = pool.begin().await.map_err(internal)?;
    insert_event_rows(
        &mut tx,
        template_id,
        event_type,
        viewer,
        deployer,
        cloud,
        metadata,
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)
}

/// Get vendor analytics for all templates owned by creator_user_id
///
/// TDD stub - unimplemented. Requires:
/// - Query logic to aggregate events by template.creator_user_id
/// - Owner-scoped filtering (only templates where creator_user_id matches)
/// - Fallback to stack_template.view_count/deploy_count when no events exist
/// - Cloud breakdown with percentages
/// - Time series buckets
pub async fn get_vendor_analytics(
    pool: &PgPool,
    creator_user_id: &str,
    period: Option<&str>,
) -> Result<VendorAnalytics, String> {
    get_vendor_analytics_for_period(pool, creator_user_id, period.unwrap_or("30d"), None, None)
        .await
}

/// Get vendor analytics for a specific period with start/end dates
///
/// TDD stub - unimplemented. Requires:
/// - Period filtering logic (7d, 30d, 90d, all, custom)
/// - Date range filtering with start_date/end_date for custom period
/// - Zero-filled time series buckets for missing data
/// - Bucket granularity calculation (day/week/month based on period)
pub async fn get_vendor_analytics_for_period(
    pool: &PgPool,
    creator_user_id: &str,
    period_key: &str,
    start_date: Option<chrono::DateTime<chrono::Utc>>,
    end_date: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<VendorAnalytics, String> {
    let now = Utc::now();
    let (normalized_period, default_start, bucket) = match period_key {
        "7d" => ("7d", Some(now - Duration::days(7)), "day"),
        "30d" => ("30d", Some(now - Duration::days(30)), "day"),
        "90d" => ("90d", Some(now - Duration::days(90)), "week"),
        "all" => ("all", None, "all"),
        "custom" => ("custom", start_date, "day"),
        _ => ("30d", Some(now - Duration::days(30)), "day"),
    };
    let start = start_date.or(default_start);
    let end = end_date.or(Some(now));

    let query_span = tracing::info_span!(
        "marketplace_vendor_analytics",
        creator_user_id = %creator_user_id,
        period = %normalized_period
    );

    let templates = sqlx::query(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.slug,
            t.name,
            t.status,
            COALESCE(COUNT(e.id) FILTER (WHERE e.event_type = 'view'), 0)::bigint AS views,
            COALESCE(COUNT(e.id) FILTER (WHERE e.event_type = 'deploy'), 0)::bigint AS deployments
        FROM stack_template t
        LEFT JOIN marketplace_template_event e
            ON e.template_id = t.id
           AND ($2::timestamptz IS NULL OR e.occurred_at >= $2)
           AND ($3::timestamptz IS NULL OR e.occurred_at <= $3)
        WHERE t.creator_user_id = $1
        GROUP BY t.id, t.creator_user_id, t.slug, t.name, t.status, t.created_at
        ORDER BY deployments DESC, views DESC, t.created_at DESC"#,
    )
    .bind(creator_user_id)
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("get_vendor_analytics templates error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let mut total_views = 0_i64;
    let mut total_deployments = 0_i64;
    let mut top_template_id = None;
    let mut template_items = Vec::with_capacity(templates.len());
    let mut top_templates = Vec::with_capacity(templates.len());

    for row in templates {
        let template_id: uuid::Uuid = row.get("id");
        let views: i64 = row.get("views");
        let deployments: i64 = row.get("deployments");
        let conversion_rate = conversion_rate(views, deployments);

        total_views += views;
        total_deployments += deployments;
        if top_template_id.is_none() && (views > 0 || deployments > 0) {
            top_template_id = Some(template_id);
        }

        let slug: String = row.get("slug");
        let name: String = row.get("name");
        let creator_user_id_row: String = row.get("creator_user_id");
        let status: String = row.get("status");

        template_items.push(TemplateAnalytics {
            template_id,
            creator_user_id: creator_user_id_row,
            slug: slug.clone(),
            name: name.clone(),
            status,
            views,
            deployments,
            conversion_rate,
        });
        top_templates.push(TemplatePerformance {
            template_id,
            slug,
            name,
            views,
            deployments,
            conversion_rate,
        });
    }

    let published_templates: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*)::bigint
           FROM stack_template
           WHERE creator_user_id = $1 AND status = 'approved'"#,
    )
    .bind(creator_user_id)
    .fetch_one(pool)
    .instrument(query_span.clone())
    .await
    .map_err(|e| {
        tracing::error!("get_vendor_analytics published count error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let cloud_rows = sqlx::query(
        r#"SELECT
            COALESCE(e.cloud_provider, 'unknown') AS cloud_provider,
            COUNT(*)::bigint AS deployments
        FROM marketplace_template_event e
        INNER JOIN stack_template t ON t.id = e.template_id
        WHERE t.creator_user_id = $1
          AND e.event_type = 'deploy'
          AND ($2::timestamptz IS NULL OR e.occurred_at >= $2)
          AND ($3::timestamptz IS NULL OR e.occurred_at <= $3)
        GROUP BY COALESCE(e.cloud_provider, 'unknown')
        ORDER BY deployments DESC, cloud_provider ASC"#,
    )
    .bind(creator_user_id)
    .bind(start)
    .bind(end)
    .fetch_all(pool)
    .instrument(query_span)
    .await
    .map_err(|e| {
        tracing::error!("get_vendor_analytics cloud breakdown error: {:?}", e);
        "Internal Server Error".to_string()
    })?;

    let mut top_cloud = None;
    let cloud_breakdown = cloud_rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let cloud_provider: String = row.get("cloud_provider");
            let deployments: i64 = row.get("deployments");
            if index == 0 {
                top_cloud = Some(cloud_provider.clone());
            }
            CloudBreakdown {
                cloud_provider,
                deployments,
                percentage: percentage(deployments, total_deployments),
            }
        })
        .collect();

    let bucket_start = start.unwrap_or(now);
    let bucket_end = end.unwrap_or(now);

    Ok(VendorAnalytics {
        creator_id: creator_user_id.to_string(),
        period: AnalyticsPeriod {
            key: normalized_period.to_string(),
            start_date: start,
            end_date: end,
            bucket: bucket.to_string(),
        },
        summary: AnalyticsSummary {
            total_views,
            total_deployments,
            conversion_rate: conversion_rate(total_views, total_deployments),
            published_templates: published_templates.try_into().unwrap_or(i32::MAX),
            top_cloud,
            top_template_id,
        },
        views_series: vec![SeriesBucket {
            bucket_start,
            bucket_end,
            count: total_views,
        }],
        deployments_series: vec![SeriesBucket {
            bucket_start,
            bucket_end,
            count: total_deployments,
        }],
        cloud_breakdown,
        top_templates,
        templates: template_items,
    })
}

fn conversion_rate(views: i64, deployments: i64) -> f64 {
    if views == 0 {
        0.0
    } else {
        ((deployments as f64 / views as f64) * 10000.0).round() / 100.0
    }
}

fn percentage(part: i64, total: i64) -> f64 {
    if total == 0 {
        0.0
    } else {
        ((part as f64 / total as f64) * 10000.0).round() / 100.0
    }
}

/// Get template events filtered by creator_user_id (owner-scoped)
///
/// TDD stub - unimplemented. Requires:
/// - JOIN marketplace_event with stack_template on template_id
/// - Filter WHERE stack_template.creator_user_id = $creator_user_id
/// - Optional date range filtering
pub async fn get_template_events_by_creator(
    _pool: &PgPool,
    _creator_user_id: &str,
    _start_date: Option<chrono::DateTime<chrono::Utc>>,
    _end_date: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Vec<crate::models::marketplace::MarketplaceEvent>, String> {
    Err("get_template_events_by_creator not implemented - requires owner-scoped query".to_string())
}

/// Fetch an approved template by slug. Used by the one-click clone endpoint
/// to look up billing_cycle and pricing fields.
pub async fn get_approved_by_slug(
    pool: &PgPool,
    slug: &str,
) -> Result<Option<StackTemplate>, String> {
    sqlx::query_as::<_, StackTemplate>(
        r#"SELECT
            t.id,
            t.creator_user_id,
            t.creator_name,
            t.name,
            t.slug,
            t.short_description,
            t.long_description,
            c.name AS category_code,
            t.product_id,
            t.tags,
            t.tech_stack,
            t.status,
            t.is_configurable,
            t.view_count,
            GREATEST(
                t.deploy_count,
                (SELECT COUNT(*) FROM project p WHERE p.source_template_id = t.id)::int,
                (SELECT COUNT(*) FROM stack_template_deployment d WHERE d.template_id = t.id)::int
            ) AS deploy_count,
            t.required_plan_name,
            t.price,
            t.billing_cycle,
            t.currency,
            t.daily_rate::float8,
            t.monthly_cap::float8,
            t.created_at,
            t.updated_at,
            t.approved_at,
            t.verifications,
            t.infrastructure_requirements,
            t.public_ports,
            t.vendor_url
        FROM stack_template t
        LEFT JOIN stack_category c ON t.category_id = c.id
        WHERE t.slug = $1 AND t.status = 'approved'"#,
    )
    .bind(slug)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("get_approved_by_slug: {}", e))
}
