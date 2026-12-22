#![allow(dead_code, clippy::let_underscore_future)]

use actix_web::{get, web, App, HttpServer, Responder};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use stacker::configuration::{get_configuration, DatabaseSettings};
use stacker::forms;
use stacker::helpers::AgentPgPool;
use std::net::TcpListener;
use std::time::Duration;
use tokio::time::sleep;

/// Shared service key the BDD app is configured with; steps calling a
/// service-to-service endpoint must send it as `X-Internal-Key`.
pub const BDD_INTERNAL_KEY: &str = "bdd-internal-key";

/// Vault mock address of the spawned app, for steps that seed config values.
static BDD_VAULT_ADDR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The address of the spawned app's Vault mock (set by `spawn_bdd_app`).
pub fn bdd_vault_address() -> String {
    BDD_VAULT_ADDR
        .get()
        .expect("BDD app not spawned yet")
        .clone()
}

pub struct BddTestApp {
    pub address: String,
    pub db_pool: PgPool,
}

const POSTGRES_STARTUP_MAX_ATTEMPTS: u32 = 15;
const POSTGRES_STARTUP_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Spawn a test app instance for BDD tests.
/// Uses the same pattern as the existing integration tests.
pub async fn spawn_bdd_app() -> Option<BddTestApp> {
    let mut configuration = get_configuration().expect("Failed to get configuration");

    // Disable DockerHub connector in tests to skip Redis connection timeout
    if let Some(ref mut cfg) = configuration.connectors.dockerhub_service {
        cfg.enabled = false;
    }

    // Start mock auth server (token-aware: "user-b" → User B, anything else → User A)
    let auth_listener =
        TcpListener::bind("127.0.0.1:0").expect("Failed to bind port for BDD auth server");
    configuration.auth_url = format!(
        "http://127.0.0.1:{}/me",
        auth_listener.local_addr().unwrap().port()
    );
    // The same mock answers the User Service plan lookup: sharing a project
    // needs the owner on the Team plan. Every other User Service path is 404.
    configuration.user_service_url = format!(
        "http://127.0.0.1:{}",
        auth_listener.local_addr().unwrap().port()
    );
    let _ = tokio::spawn(mock_auth_server(auth_listener));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Apply CI env overrides (PGHOST, PGPORT, PGUSER, PGPASSWORD) so BDD tests
    // work with the dynamic postgres port allocated by GitHub Actions services.
    if let Ok(host) = std::env::var("PGHOST") {
        configuration.database.host = host;
    }
    if let Ok(port) = std::env::var("PGPORT") {
        if let Ok(parsed) = port.parse::<u16>() {
            configuration.database.port = parsed;
        }
    }
    if let Ok(username) = std::env::var("PGUSER") {
        configuration.database.username = username;
    }
    if let Ok(password) = std::env::var("PGPASSWORD") {
        configuration.database.password = password;
    }

    // A Vault that actually answers. Agent registration awaits its write to
    // Vault before returning the token, so pointing at the default dead
    // 127.0.0.1:8200 makes every registration scenario fail with a 500. It used
    // to pass only because the write was a detached `spawn` whose failure
    // nothing observed.
    // Leaked deliberately: dropping a `MockServer` stops it, and the app holds
    // its URI for the whole run. `spawn_bdd_app` is called once per process
    // (`APP_INIT_ASYNC`), so this is a singleton, not a growing leak.
    let vault_server: &'static wiremock::MockServer =
        Box::leak(Box::new(wiremock::MockServer::start().await));
    crate::vault_kv_mock::mount_vault_kv_mock(vault_server).await;
    configuration.vault.address = vault_server.uri();
    configuration.vault.token = "bdd-vault-token".to_string();
    configuration.vault.api_prefix = "v1".to_string();
    let _ = BDD_VAULT_ADDR.set(vault_server.uri());
    // `GetVaultConfigTool` builds its `VaultService::from_env()` - without
    // these it talks to a dead 127.0.0.1:8200 and refusal assertions pass
    // for the wrong reason.
    std::env::set_var("VAULT_ADDRESS", vault_server.uri());
    std::env::set_var("VAULT_TOKEN", "bdd-vault-token");
    std::env::set_var("VAULT_CONFIG_PATH_PREFIX", "agent");

    // Unique database per BDD run
    configuration.database.database_name = format!("bdd_{}", uuid::Uuid::new_v4());

    // Increase client limit for BDD tests (multiple scenarios create clients)
    configuration.max_clients_number = 100;

    // Shared key for the service-to-service endpoints (audit ingest, agent
    // registration). `require_internal_key` fails closed without it.
    std::env::set_var("INTERNAL_SERVICES_ACCESS_KEY", BDD_INTERNAL_KEY);

    let connection_pool = match configure_database_with_retry(&configuration.database).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("BDD: Skipping — failed to connect to postgres: {}", err);
            return None;
        }
    };

    let app_listener = TcpListener::bind("127.0.0.1:0").expect("Failed to bind port for BDD app");
    let port = app_listener.local_addr().unwrap().port();
    let address = format!("http://127.0.0.1:{}", port);

    let agent_pool = AgentPgPool::new(connection_pool.clone());
    let server = stacker::startup::run(
        app_listener,
        connection_pool.clone(),
        agent_pool,
        configuration,
    )
    .await
    .expect("Failed to start BDD app server.");
    let _ = tokio::spawn(server);

    Some(BddTestApp {
        address,
        db_pool: connection_pool,
    })
}

async fn configure_database(config: &DatabaseSettings) -> Result<PgPool, sqlx::Error> {
    let mut connection = PgConnection::connect(&config.connection_string_without_db()).await?;
    connection
        .execute(format!(r#"CREATE DATABASE "{}""#, config.database_name).as_str())
        .await?;
    crate::test_databases::drop_at_exit(
        &config.connection_string_without_db(),
        &config.database_name,
    );
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(32)
        .acquire_timeout(std::time::Duration::from_secs(120))
        .connect(&config.connection_string())
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

async fn configure_database_with_retry(config: &DatabaseSettings) -> Result<PgPool, sqlx::Error> {
    let mut last_err = None;

    for attempt in 1..=POSTGRES_STARTUP_MAX_ATTEMPTS {
        match configure_database(config).await {
            Ok(pool) => return Ok(pool),
            Err(err) => {
                if attempt == POSTGRES_STARTUP_MAX_ATTEMPTS
                    || !is_retryable_postgres_startup_error(&err)
                {
                    return Err(err);
                }

                eprintln!(
                    "BDD: Waiting for postgres startup (attempt {attempt}/{POSTGRES_STARTUP_MAX_ATTEMPTS}): {err}"
                );
                last_err = Some(err);
                sleep(POSTGRES_STARTUP_RETRY_DELAY).await;
            }
        }
    }

    Err(last_err.expect("BDD configure_database_with_retry exhausted without error"))
}

fn is_retryable_postgres_startup_error(err: &sqlx::Error) -> bool {
    if matches!(
        err,
        sqlx::Error::Io(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::Tls(_)
            | sqlx::Error::Protocol(_)
    ) {
        return true;
    }

    let message = err.to_string().to_ascii_lowercase();
    message.contains("connection refused")
        || message.contains("database system is starting up")
        || message.contains("the database system is starting up")
        || message.contains("could not connect")
        || message.contains("timeout")
        || message.contains("timed out")
        || message.contains("server closed the connection unexpectedly")
}

// Token-aware mock auth server: "user-b" token → User B, anything else → User A
pub const USER_A_ID: &str = "test_user_id";
pub const USER_A_EMAIL: &str = "test@example.com";
pub const USER_B_ID: &str = "other_user_id";
pub const USER_B_EMAIL: &str = "other@example.com";

#[get("")]
async fn mock_auth(req: actix_web::HttpRequest) -> actix_web::Result<impl Responder> {
    let auth_header = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let is_user_b = auth_header.contains("user-b");
    let is_admin = auth_header.contains("admin");

    let mut user = forms::user::User::default();
    if is_user_b {
        user.id = USER_B_ID.to_string();
        user.email = USER_B_EMAIL.to_string();
        user.role = "group_user".to_string();
    } else if is_admin {
        user.id = USER_A_ID.to_string();
        user.email = USER_A_EMAIL.to_string();
        user.role = "group_admin".to_string();
    } else {
        user.id = USER_A_ID.to_string();
        user.email = USER_A_EMAIL.to_string();
        user.role = "group_user".to_string();
    }
    user.email_confirmed = true;

    Ok(web::Json(forms::user::UserForm { user }))
}

/// User A is on the Team plan, User B on the free plan.
#[get("/oauth_server/api/me")]
async fn mock_plan(req: actix_web::HttpRequest) -> actix_web::Result<impl Responder> {
    let is_user_b = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("user-b");
    let code = if is_user_b {
        "plan-free-periodically"
    } else {
        "plan-individual-monthly"
    };
    Ok(web::Json(
        serde_json::json!({ "user": { "plan": { "code": code } } }),
    ))
}

async fn mock_auth_server(listener: TcpListener) {
    HttpServer::new(|| {
        App::new()
            .service(web::scope("/me").service(mock_auth))
            .service(mock_plan)
    })
    .listen(listener)
    .unwrap()
    .run()
    .await
    .unwrap();
}

// ─── Test data helpers ───────────────────────────────────────────

/// Insert a minimal project and return its id.
pub async fn create_test_project(pool: &PgPool, user_id: &str) -> i32 {
    sqlx::query_scalar(
        r#"INSERT INTO project (stack_id, user_id, name, metadata, request_json, created_at, updated_at)
        VALUES (gen_random_uuid(), $1, 'BDD Test Project', '{}'::jsonb, '{}'::jsonb, NOW(), NOW())
        RETURNING id"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("Failed to insert BDD test project")
}

/// Insert a test cloud credential and return its id.
pub async fn create_test_cloud(pool: &PgPool, user_id: &str, provider: &str) -> i32 {
    sqlx::query_scalar(
        r#"INSERT INTO cloud (user_id, name, provider, cloud_token, save_token, created_at, updated_at)
        VALUES ($1, 'BDD Cloud', $2, 'bdd-token', true, NOW(), NOW())
        RETURNING id"#,
    )
    .bind(user_id)
    .bind(provider)
    .fetch_one(pool)
    .await
    .expect("Failed to insert BDD test cloud")
}

/// Insert a test server and return its id.
pub async fn create_test_server(pool: &PgPool, user_id: &str, project_id: i32) -> i32 {
    sqlx::query_scalar(
        r#"INSERT INTO server (user_id, project_id, connection_mode, key_status, created_at, updated_at)
        VALUES ($1, $2, 'ssh', 'none', NOW(), NOW())
        RETURNING id"#,
    )
    .bind(user_id)
    .bind(project_id)
    .fetch_one(pool)
    .await
    .expect("Failed to insert BDD test server")
}
