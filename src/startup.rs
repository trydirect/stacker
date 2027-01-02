use crate::configuration::Settings;
use crate::connectors;
use crate::health::{HealthChecker, HealthMetrics};
use crate::helpers;
use crate::helpers::AgentPgPool;
use crate::mcp;
use crate::middleware;
use crate::routes;
use crate::services::InMemoryHandoffStore;
use actix_web::middleware::Compress;
use actix_web::{dev::Server, error, http, web, App, HttpServer};
use sqlx::{Pool, Postgres};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;
use tracing_actix_web::TracingLogger;

fn project_scope(path: &str) -> actix_web::Scope {
    web::scope(path)
        .service(crate::routes::project::deploy::item)
        .service(crate::routes::project::deploy::saved_item)
        .service(crate::routes::project::deploy::rollback)
        .service(crate::routes::project::member::add)
        .service(crate::routes::project::member::list)
        .service(crate::routes::project::member::delete)
        // Literal /invitations/... paths before the /{id} routes below.
        .service(crate::routes::project::invitation::pending)
        .service(crate::routes::project::invitation::show)
        .service(crate::routes::project::invitation::accept)
        .service(crate::routes::project::invitation::create)
        .service(crate::routes::project::invitation::list)
        .service(crate::routes::project::invitation::revoke)
        .service(crate::routes::project::invitation::seats)
        .service(crate::routes::project::clouds::list)
        .service(crate::routes::project::compose::add)
        .service(crate::routes::project::get::list)
        .service(crate::routes::project::get::shared_list)
        .service(crate::routes::project::get::item)
        .service(crate::routes::project::add::item)
        .service(crate::routes::project::update::item)
        .service(crate::routes::project::sync::item)
        .service(crate::routes::project::delete::item)
        .service(crate::routes::project::protection::toggle)
        .service(crate::routes::project::member::set_server_access)
        .service(crate::routes::project::app::list_apps)
        .service(crate::routes::project::app::create_app)
        .service(crate::routes::project::app::get_app)
        .service(crate::routes::project::app::delete_app)
        .service(crate::routes::project::app::get_app_config)
        .service(crate::routes::project::app::get_env_vars)
        .service(crate::routes::project::app::update_env_vars)
        .service(crate::routes::project::app::delete_env_var)
        .service(crate::routes::project::secret::list)
        .service(crate::routes::project::secret::item)
        .service(crate::routes::project::secret::upsert)
        .service(crate::routes::project::secret::delete)
        .service(crate::routes::project::app::update_ports)
        .service(crate::routes::project::app::update_domain)
        .service(crate::routes::project::discover::discover_containers)
        .service(crate::routes::project::discover::import_containers)
}

fn build_oauth_http_client(settings: &Settings) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .pool_idle_timeout(Duration::from_secs(90))
        .timeout(Duration::from_secs(settings.auth_request_timeout_secs))
        .connect_timeout(Duration::from_secs(settings.auth_connect_timeout_secs))
        .build()
}

pub async fn run(
    listener: TcpListener,
    api_pool: Pool<Postgres>,
    agent_pool: AgentPgPool,
    settings: Settings,
) -> Result<Server, std::io::Error> {
    let settings_arc = Arc::new(settings.clone());
    let api_pool_arc = Arc::new(api_pool.clone());

    // Initialize Prometheus metrics (registers all counters/gauges/histograms)
    crate::metrics::init();

    let settings = web::Data::new(settings);
    let api_pool = web::Data::new(api_pool);
    let agent_pool = web::Data::new(agent_pool);

    let mq_manager = helpers::MqManager::try_new(settings.amqp.connection_string())?;
    let mq_manager = web::Data::new(mq_manager);

    let vault_client = helpers::VaultClient::new(&settings.vault);
    let vault_client = web::Data::new(vault_client);

    let oauth_http_client = build_oauth_http_client(&settings).map_err(std::io::Error::other)?;
    let oauth_http_client = web::Data::new(oauth_http_client);

    let oauth_cache = web::Data::new(middleware::authentication::OAuthCache::new(
        Duration::from_secs(60),
    ));

    // Initialize MCP tool registry
    let mcp_registry = Arc::new(mcp::ToolRegistry::new());
    let mcp_registry = web::Data::new(mcp_registry);

    // Initialize health checker and metrics
    let health_checker = Arc::new(HealthChecker::new(
        api_pool_arc.clone(),
        settings_arc.clone(),
    ));
    let health_checker = web::Data::new(health_checker);

    let health_metrics = Arc::new(HealthMetrics::new(1000));
    let health_metrics = web::Data::new(health_metrics);
    let handoff_store = web::Data::new(Arc::new(InMemoryHandoffStore::new()));

    // Initialize external service connectors (plugin pattern)
    // Connector handles category sync on startup
    let user_service_connector =
        connectors::init_user_service(&settings.connectors, api_pool.clone());
    let dockerhub_connector = connectors::init_dockerhub(&settings.connectors).await;
    let install_service_connector = connectors::init_install_service(&settings.connectors);

    // Start the per-install billing sweeper. No-ops when the feature flag
    // is off; when on, ticks every 60s to void expired-but-uncaptured
    // authorizations so stacker's ledger reconciles with user_service.
    crate::services::install_authorization_sweeper::spawn(
        api_pool.get_ref().clone(),
        user_service_connector.get_ref().clone(),
        settings.per_install_billing_enabled,
    );
    // Reports each running day of a Quick Deploy Managed server to the
    // Stripe meter through the User Service, and hands servers unpaid for 3
    // days of suspension to the admins. Without it the servers are not billed.
    crate::services::managed_usage_sweeper::spawn(
        api_pool.get_ref().clone(),
        user_service_connector.get_ref().clone(),
    );
    // Deletes container rows retired more than a month ago. Housekeeping only:
    // it touches nothing the dashboard shows, and skipping it costs a slowly
    // growing table rather than correctness.
    crate::services::deployment_container_sweeper::spawn(api_pool.get_ref().clone());
    // Removes dead agent rows (no live deployment, no recent activity) and
    // rows with structurally invalid deployment_hash. Runs daily; skipping it
    // means the agents table slowly accumulates noise that obscures real
    // problems.
    crate::services::agent_sweeper::spawn(api_pool.get_ref().clone());

    // WS-1 1.4: periodically enqueue due backup runs and apply retention.
    crate::services::backup_scheduler::spawn(api_pool.get_ref().clone());

    // WS-S S1: reap sandboxes past their lifetime / inactivity timeout.
    crate::services::sandbox_lifecycle::spawn(api_pool.get_ref().clone());

    // Fails release commands (build_release, deploy_app) the agent never
    // answered and removes the secrets they carry from the stored command.
    crate::services::command_sweeper::spawn(api_pool.get_ref().clone());

    let payout_provider = crate::services::init_payout_provider(&settings.payouts)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string()))?;
    let payout_provider = web::Data::new(payout_provider);

    let authorization =
        middleware::authorization::try_new(settings.database.connection_string()).await?;
    let json_config = web::JsonConfig::default().error_handler(|err, _req| {
        //todo
        let msg: String = match err {
            error::JsonPayloadError::Deserialize(err) => format!(
                "{{\"kind\":\"deserialize\",\"line\":{}, \"column\":{}, \"msg\":\"{}\"}}",
                err.line(),
                err.column(),
                err
            ),
            _ => format!("{{\"kind\":\"other\",\"msg\":\"{}\"}}", err),
        };
        error::InternalError::new(msg, http::StatusCode::BAD_REQUEST).into()
    });

    // Shared Redis connection for the public /api/audit/* rate limiter.
    // Fail-soft: if Redis is unavailable at boot, the endpoints still run
    // (protected by the body-size cap) without the shared limiter.
    let audit_rl_cfg = crate::helpers::rate_limit::AuditRateLimitConfig::from_env();
    let audit_redis: Option<redis::aio::ConnectionManager> = {
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1/0".to_string());
        match redis::Client::open(redis_url.as_str()) {
            Ok(client) => {
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    redis::aio::ConnectionManager::new(client),
                )
                .await
                {
                    Ok(Ok(cm)) => Some(cm),
                    Ok(Err(err)) => {
                        tracing::warn!("audit rate limiter: Redis unavailable at startup ({err}); running without the shared limiter");
                        None
                    }
                    Err(_) => {
                        tracing::warn!("audit rate limiter: Redis connection timed out; running without the shared limiter");
                        None
                    }
                }
            }
            Err(err) => {
                tracing::warn!("audit rate limiter: invalid REDIS_URL ({err})");
                None
            }
        }
    };

    let cors_allowed_origins = crate::helpers::cors::allowed_origins_from_env();
    if !cors_allowed_origins.is_empty() {
        tracing::info!("CORS restricted to: {}", cors_allowed_origins.join(", "));
    }

    let server = HttpServer::new(move || {
        App::new()
            .wrap(crate::helpers::cors::cors(&cors_allowed_origins))
            .wrap(TracingLogger::default())
            .wrap(authorization.clone())
            .wrap(middleware::authentication::Manager::new())
            .wrap(Compress::default())
            .wrap(middleware::prometheus::PrometheusMetrics)
            .app_data(health_checker.clone())
            .app_data(health_metrics.clone())
            .app_data(handoff_store.clone())
            .app_data(oauth_http_client.clone())
            .app_data(oauth_cache.clone())
            .app_data(payout_provider.clone())
            .configure({
                let redis = audit_redis.clone();
                let cfg = audit_rl_cfg.clone();
                move |c| crate::routes::audit::configure(c, redis.clone(), cfg.clone())
            })
            .configure(crate::routes::oneclick_deploy::configure)
            .service(
                web::scope("/health_check")
                    .service(routes::health_check)
                    .service(routes::health_metrics),
            )
            .service(
                web::scope("/metrics")
                    .service(routes::prometheus_metrics),
            )
            .service(
                web::scope("/client")
                    .service(routes::client::add_handler)
                    .service(routes::client::update_handler)
                    .service(routes::client::enable_handler)
                    .service(routes::client::disable_handler),
            )
            .service(
                web::scope("/test")
                    .service(routes::test::deploy::handler)
                    .service(routes::test::stack_view::test_stack_view),
            )
            .service(
                web::scope("/rating")
                    .service(routes::rating::anonymous_get_handler)
                    .service(routes::rating::anonymous_list_handler)
                    .service(routes::rating::user_add_handler)
                    .service(routes::rating::user_delete_handler)
                    .service(routes::rating::user_edit_handler),
            )
            .service(project_scope("/project"))
            .service(project_scope("/api/v1/project"))
            .service(
                web::scope("/api/v1/github")
                    .service(crate::routes::github::webhook_handler)
                    .service(crate::routes::github::repos::create_handler)
                    .service(crate::routes::github::repos::list_handler)
                    .service(crate::routes::github::repos::update_handler)
                    .service(crate::routes::github::repos::delete_handler),
            )
            .service(
                web::scope("/api/v1/notifications")
                    .service(crate::routes::notification::create_handler)
                    .service(crate::routes::notification::list_handler)
                    .service(crate::routes::notification::update_handler)
                    .service(crate::routes::notification::delete_handler)
                    .service(crate::routes::notification::test_handler)
                    .service(crate::routes::notification::dispatch_list_handler),
            )
            .service(
                web::scope("/api/v1/backups")
                    .service(crate::routes::backup::create_destination)
                    .service(crate::routes::backup::list_destinations)
                    .service(crate::routes::backup::delete_destination)
                    .service(crate::routes::backup::create_job)
                    .service(crate::routes::backup::list_jobs)
                    .service(crate::routes::backup::get_job)
                    .service(crate::routes::backup::update_job)
                    .service(crate::routes::backup::delete_job)
                    .service(crate::routes::backup::list_runs)
                    .service(crate::routes::backup::trigger_run)
                    .service(crate::routes::backup::trigger_restore)
                    .service(crate::routes::backup::project_backup::create_project_backup)
                    .service(crate::routes::backup::project_backup::list_project_backups)
                    .service(crate::routes::backup::project_backup::get_project_backup)
                    .service(crate::routes::backup::project_backup::delete_project_backup)
                    .service(crate::routes::backup::project_backup::list_project_backup_runs)
                    .service(crate::routes::backup::project_backup::trigger_project_backup_run),
            )
            .service(
                web::scope("/api/v1/sandboxes")
                    .service(crate::routes::sandbox::create_handler)
                    .service(crate::routes::sandbox::list_handler)
                    .service(crate::routes::sandbox::get_handler)
                    .service(crate::routes::sandbox::kill_handler)
                    .service(crate::routes::sandbox::exec_handler)
                    .service(crate::routes::sandbox::write_file_handler)
                    .service(crate::routes::sandbox::read_file_handler)
                    .service(crate::routes::sandbox::list_files_handler),
            )
            .service(
                web::scope("/dockerhub")
                    .service(crate::routes::dockerhub::search_namespaces)
                    .service(crate::routes::dockerhub::list_repositories)
                    .service(crate::routes::dockerhub::list_tags)
                    .service(crate::routes::dockerhub::log_event),
            )
            .service(
                web::scope("/admin")
                    .service(
                        web::scope("/rating")
                            .service(routes::rating::admin_get_handler)
                            .service(routes::rating::admin_list_handler)
                            .service(routes::rating::admin_edit_handler)
                            .service(routes::rating::admin_delete_handler),
                    )
                    .service(
                        web::scope("/project")
                            .service(crate::routes::project::get::admin_list)
                            .service(crate::routes::project::compose::admin),
                    )
                    .service(
                        web::scope("/client")
                            .service(routes::client::admin_enable_handler)
                            .service(routes::client::admin_update_handler)
                            .service(routes::client::admin_disable_handler),
                    )
                    .service(
                        web::scope("/agreement")
                            .service(routes::agreement::admin_add_handler)
                            .service(routes::agreement::admin_update_handler)
                            .service(routes::agreement::get_handler),
                    ),
            )
            .service(
                web::scope("/api")
                    .service(
                        web::scope("/internal/managed-usage")
                            .service(crate::routes::managed_usage::suspend)
                            .service(crate::routes::managed_usage::start)
                            .service(crate::routes::managed_usage::fail)
                            .service(crate::routes::managed_usage::stop),
                    )
                    .service(
                        web::scope("/internal/projects")
                            .service(crate::routes::internal_projects::by_git_repo),
                    )
                    .service(
                        web::scope("/internal/build-release")
                            .service(crate::routes::internal_build_release::enqueue)
                            .service(crate::routes::internal_build_release::state),
                    )
                    .service(
                        web::scope("/internal/deploy-app")
                            .service(crate::routes::internal_deploy::enqueue)
                            .service(crate::routes::internal_deploy::state),
                    )
                    .service(
                        web::scope("/agreement")
                            .service(crate::routes::agreement::user_add_handler)
                            .service(crate::routes::agreement::get_by_name_handler)
                            .service(crate::routes::agreement::get_handler)
                            .service(crate::routes::agreement::accept_handler),
                    )
                    .service(crate::routes::marketplace::categories::list_handler)
                    .service(
                        web::scope("/vendors")
                            .service(crate::routes::marketplace::public::vendor_detail_handler),
                    )
                    .service(
                        web::scope("/templates")
                            .service(crate::routes::marketplace::public::list_handler)
                            .service(crate::routes::marketplace::creator::mine_handler)
                            .service(crate::routes::marketplace::creator::analytics_handler)
                            .service(
                                crate::routes::marketplace::creator::self_vendor_profile_handler,
                            )
                            .service(
                                crate::routes::marketplace::creator::update_vendor_public_profile_handler,
                            )
                            .service(
                                crate::routes::marketplace::creator::create_onboarding_link_handler,
                            )
                            .service(
                                crate::routes::marketplace::creator::complete_onboarding_handler,
                            )
                            .service(crate::routes::marketplace::creator::my_reviews_handler)
                            .service(
                                crate::routes::marketplace::creator::vendor_profile_status_handler,
                            )
                            .service(crate::routes::marketplace::template_rating::summary_handler)
                            .service(crate::routes::marketplace::template_rating::my_rating_handler)
                            .service(crate::routes::marketplace::template_rating::upsert_handler)
                            .service(crate::routes::marketplace::template_rating::delete_handler)
                            .service(crate::routes::marketplace::creator::create_handler)
                            .service(crate::routes::marketplace::creator::update_handler)
                            .service(
                                crate::routes::marketplace::creator::presign_asset_upload_handler,
                            )
                            .service(
                                crate::routes::marketplace::creator::finalize_asset_upload_handler,
                            )
                            .service(
                                crate::routes::marketplace::creator::presign_asset_download_handler,
                            )
                            .service(crate::routes::marketplace::creator::submit_handler)
                            .service(crate::routes::marketplace::creator::resubmit_handler)
                            .service(crate::routes::marketplace::public::detail_handler)
                            .service(crate::routes::marketplace::install::install_handler)
                            .service(
                                crate::routes::marketplace::public::increment_view_count_handler,
                            )
                            .service(
                                crate::routes::marketplace::public::increment_deploy_count_handler,
                            ),
                    )
                    .service(
                        web::scope("/v1/agent")
                            .service(routes::agent::register_handler)
                            .service(routes::agent::rotate_token_handler)
                            .service(routes::agent::panel_password_handler)
                            .service(routes::agent::enqueue_handler)
                            .service(routes::agent::wait_handler)
                            .service(routes::agent::report_handler)
                            .service(routes::agent::notifications_handler)
                            .service(routes::agent::snapshot_handler)
                            .service(routes::agent::project_snapshot_handler)
                            .service(routes::agent::login_handler)
                            .service(routes::agent::link_handler)
                            .service(routes::agent::agent_audit_ingest_handler)
                            .service(routes::agent::agent_audit_query_handler),
                    )
                    .service(
                        web::scope("/v1/templates")
                            .service(crate::routes::marketplace::creator::presign_asset_upload_handler)
                            .service(crate::routes::marketplace::creator::finalize_asset_upload_handler)
                            .service(
                                crate::routes::marketplace::creator::presign_asset_download_handler,
                            )
                           .service(crate::routes::marketplace::public::detail_handler)
                           .service(crate::routes::marketplace::install::install_handler),
                    )
                    .service(
                        web::scope("/v1/marketplace")
                            .service(crate::routes::marketplace::search::applications_search_handler)
                            .service(crate::routes::marketplace::public::install_script_handler)
                            .service(crate::routes::marketplace::public::download_stack_handler)
                            .service(crate::routes::marketplace::public::deploy_complete_handler)
                            .service(crate::routes::marketplace::payout_webhook::webhook_handler)
                            // Answers 501; see routes::marketplace::agent.
                            .service(web::scope("/agents").service(
                                crate::routes::marketplace::agent::register_marketplace_agent_handler,
                            )),
                    )
                    .service(
                        web::scope("/v1/deployments")
                            .service(routes::deployment::capabilities_handler)
                            .service(routes::deployment::member_access_handler)
                            .service(routes::deployment::events_handler)
                            .service(routes::deployment::list_handler)
                            .service(routes::deployment::plan_handler)
                            .service(routes::deployment::state_handler)
                            .service(routes::deployment::status_by_hash_handler)
                            .service(routes::deployment::status_handler)
                            .service(routes::deployment::status_by_project_handler)
                            .service(routes::deployment::force_complete_handler),
                    )
                    .service(
                        web::scope("/v1/handoff")
                            .service(routes::handoff::mint_handler)
                            .service(routes::handoff::mint_account_handler)
                            .service(routes::handoff::resolve_handler),
                    )
                    .service(
                        web::scope("/v1/commands")
                            .service(routes::command::create_handler)
                            .service(routes::command::list_handler)
                            .service(routes::command::get_handler)
                            .service(routes::command::cancel_handler),
                    )
                    .service(
                        web::scope("/v1/registry-auth")
                            .service(routes::user_registry_auth::upsert)
                            .service(routes::user_registry_auth::item)
                            .service(routes::user_registry_auth::image),
                    )
                    .service(
                        web::scope("/v1/pipes")
                            .service(routes::pipe::create_template_handler)
                            .service(routes::pipe::create_instance_handler)
                            .service(routes::pipe::list_templates_handler)
                            .service(routes::pipe::list_local_instances_handler)
                            .service(routes::pipe::list_instances_handler)
                            .service(routes::pipe::get_template_handler)
                            .service(routes::pipe::get_instance_handler)
                            .service(routes::pipe::delete_template_handler)
                            .service(routes::pipe::delete_instance_handler)
                            .service(routes::pipe::update_instance_status_handler)
                            .service(routes::pipe::deploy_pipe_handler)
                            .service(routes::pipe::list_executions_handler)
                            .service(routes::pipe::get_execution_handler)
                            .service(routes::pipe::replay_execution_handler)
                            .service(routes::pipe::dag::add_step_handler)
                            .service(routes::pipe::dag::list_steps_handler)
                            .service(routes::pipe::dag::get_step_handler)
                            .service(routes::pipe::dag::update_step_handler)
                            .service(routes::pipe::dag::delete_step_handler)
                            .service(routes::pipe::dag::add_edge_handler)
                            .service(routes::pipe::dag::list_edges_handler)
                            .service(routes::pipe::dag::delete_edge_handler)
                            .service(routes::pipe::dag::validate_dag_handler)
                            .service(routes::pipe::dag::execute_dag_handler)
                            .service(routes::pipe::dag::list_step_executions_handler)
                            // Streaming: SSE execution stream
                            .service(routes::pipe::stream::execution_stream_handler)
                            // Field matching
                            .service(routes::pipe::field_match_handler)
                            // Resilience: DLQ + Circuit Breaker
                            .service(routes::pipe::resilience::list_dlq_handler)
                            .service(routes::pipe::resilience::create_dlq_handler)
                            .service(routes::pipe::resilience::get_dlq_handler)
                            .service(routes::pipe::resilience::retry_dlq_handler)
                            .service(routes::pipe::resilience::discard_dlq_handler)
                            .service(routes::pipe::resilience::get_circuit_breaker_handler)
                            .service(routes::pipe::resilience::update_circuit_breaker_handler)
                            .service(routes::pipe::resilience::record_failure_handler)
                            .service(routes::pipe::resilience::record_success_handler)
                            .service(routes::pipe::resilience::reset_circuit_breaker_handler),
                    )
                    .service(
                        web::scope("/admin")
                            .service(
                                web::scope("/bake")
                                    .service(crate::routes::admin_bake::start_handler)
                                    .service(crate::routes::admin_bake::status_handler)
                                    .service(crate::routes::admin_bake::promote_handler),
                            )
                            .service(
                                web::scope("/templates")
                                    .service(
                                        crate::routes::marketplace::admin::list_submitted_handler,
                                    )
                                     .service(crate::routes::marketplace::admin::detail_handler)
                                     .service(crate::routes::marketplace::admin::approve_handler)
                                     .service(crate::routes::marketplace::admin::reject_handler)
                                     .service(
                                         crate::routes::marketplace::admin::needs_changes_handler,
                                     )
                                     .service(crate::routes::marketplace::admin::unapprove_handler)
                                     .service(crate::routes::marketplace::admin::security_scan_handler)
                                     .service(crate::routes::marketplace::admin::detect_secrets_handler)
                                     .service(crate::routes::marketplace::admin::pricing_handler)
                                     .service(crate::routes::marketplace::admin::update_template_handler)
                                     .service(crate::routes::marketplace::admin::update_verifications_handler)
                                     .service(crate::routes::marketplace::admin::update_vendor_profile_handler),
                             )
                             .service(
                                 web::scope("/vendors")
                                     .service(crate::routes::marketplace::admin::list_vendor_profiles_handler)
                                     .service(crate::routes::marketplace::admin::update_vendor_profile_by_creator_handler),
                             )
                             .service(
                                 web::scope("/marketplace")
                                     .service(crate::routes::marketplace::admin::list_plans_handler),
                             )
                             .service(
                                 web::scope("/notifications")
                                     .service(crate::routes::admin_notifications::list_handler)
                                     .service(
                                         crate::routes::admin_notifications::unread_count_handler,
                                     )
                                     // literal paths before /{id}, which would
                                     // otherwise match them as an id first
                                     .service(
                                         crate::routes::admin_notifications::mark_all_read_handler,
                                     )
                                     .service(crate::routes::admin_notifications::update_handler),
                             )
                             .service(
                                 web::scope("/chat")
                                     .service(crate::routes::chat::admin::recent),
                             ),
                    )
                    .service(
                        web::scope("/chat")
                            .service(crate::routes::chat::get::item)
                            .service(crate::routes::chat::upsert::item)
                            .service(crate::routes::chat::delete::item)
                            // Multi-session (dialog) endpoints for the Stack Builder page.
                            // Register the more specific /sessions/... routes before the
                            // legacy /history routes; all are user-scoped.
                            .service(crate::routes::chat::sessions::list::item)
                            .service(crate::routes::chat::sessions::create::item)
                            .service(crate::routes::chat::sessions::messages::item)
                            .service(crate::routes::chat::sessions::append::item)
                            .service(crate::routes::chat::sessions::replace::item)
                            .service(crate::routes::chat::sessions::rename::item)
                            .service(crate::routes::chat::sessions::archive::archive)
                            .service(crate::routes::chat::sessions::archive::unarchive)
                            .service(crate::routes::chat::sessions::delete::item),
                    )
                    ,
            )
            .service(
                web::scope("/cloud")
                    .service(crate::routes::cloud::get::item)
                    .service(crate::routes::cloud::get::list)
                    .service(crate::routes::cloud::add::add)
                    .service(crate::routes::cloud::update::item)
                    .service(crate::routes::cloud::delete::item),
            )
            .service(
                web::scope("/server")
                    .service(crate::routes::server::get::item)
                    .service(crate::routes::server::get::list)
                    .service(crate::routes::server::get::list_by_project)
                    .service(crate::routes::server::update::item)
                    .service(crate::routes::server::delete::delete_preview)
                    .service(crate::routes::server::delete::item)
                    .service(crate::routes::server::secret::list)
                    .service(crate::routes::server::secret::item)
                    .service(crate::routes::server::secret::upsert)
                    .service(crate::routes::server::secret::delete)
                    .service(crate::routes::server::cloud_firewall::configure)
                    .service(crate::routes::server::ssh_key::generate_key)
                    .service(crate::routes::server::ssh_key::upload_key)
                    .service(crate::routes::server::ssh_key::get_public_key)
                    .service(crate::routes::server::ssh_key::authorize_public_key)
                    .service(crate::routes::server::ssh_key::validate_key)
                    .service(crate::routes::server::ssh_key::validate_all)
                    .service(crate::routes::server::ssh_key::delete_key),
            )
            .service(
                web::scope("/agreement")
                    .service(crate::routes::agreement::user_add_handler)
                    .service(crate::routes::agreement::get_handler)
                    .service(crate::routes::agreement::accept_handler),
            )
            .service(web::resource("/mcp").route(web::get().to(mcp::mcp_websocket)))
            .service(
                actix_files::Files::new("/editor", "./web/dist")
                    .index_file("index.html"),
            )
            .app_data(json_config.clone())
            .app_data(api_pool.clone())
            .app_data(agent_pool.clone())
            .app_data(mq_manager.clone())
            .app_data(vault_client.clone())
            .app_data(mcp_registry.clone())
            .app_data(web::Data::new(authorization.clone()))
            .app_data(user_service_connector.clone())
            .app_data(install_service_connector.clone())
            .app_data(dockerhub_connector.clone())
            .app_data(settings.clone())
    })
    .listen(listener)?
    .run();

    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{web, App, HttpResponse, HttpServer};
    use std::net::TcpListener;

    async fn slow_ok() -> HttpResponse {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        HttpResponse::Ok().finish()
    }

    #[tokio::test]
    async fn oauth_http_client_respects_configured_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind port");
        let port = listener.local_addr().unwrap().port();
        let address = format!("http://127.0.0.1:{port}/slow");

        let server = HttpServer::new(|| App::new().route("/slow", web::get().to(slow_ok)))
            .listen(listener)
            .unwrap()
            .run();

        let _server = tokio::spawn(server);

        let settings = Settings {
            auth_url: address.clone(),
            auth_request_timeout_secs: 1,
            auth_connect_timeout_secs: 1,
            ..Settings::default()
        };

        let client = build_oauth_http_client(&settings).expect("build oauth client");
        let started_at = std::time::Instant::now();
        let err = client
            .get(&address)
            .send()
            .await
            .expect_err("request should time out");

        assert!(err.is_timeout(), "expected timeout, got: {err}");
        assert!(
            started_at.elapsed() < Duration::from_millis(1400),
            "client timeout should fail before upstream responds"
        );
    }
}
