//! O2 (previews OPEN-TASKS, PR previews#153): the plan's NUMERIC deploy
//! limits are enforced at deploy time.
//!
//! The contract is pinned in tests/contracts/plan-numeric-limits.contract.json:
//! `user.deployments_left` (the User Service's ready counter) and
//! `entitlements.deployment_limit` from `/plans/info`, which Stacker compares
//! against its own count of the user's `deployment` rows. A deploy that would
//! mint deployment/server rows is refused with `limit_exceeded: <code>` before
//! any row is created (src/services/plan_limits.rs).
//!
//! Apps per deployment and storage stay out of scope: the plan payload carries
//! no numeric source for them (see the contract's `out_of_scope`) - one test
//! pins that apps are not gated yet.
//!
//! The control at the bottom is unchanged from when these tests pinned the
//! hole: the same exhausted plan IS consulted on the team-sharing path
//! (src/routes/project/invitation.rs:53-65).

mod common;

use serde_json::{json, Value};
use std::sync::Arc;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const FREE_TOKEN: &str = "tok-free-exhausted";
const FREE_ID: &str = "free_exhausted_user_id";
const FREE_EMAIL: &str = "free.exhausted@try.direct";

/// The plan as the User Service reports it - the real payload shape: the
/// `plan.includes` entries are display copy with codes like `deploys-20`;
/// the numbers the gate enforces come from `deployments_left` and the
/// `/plans/info` catalog (see the contract).
const FREE_INCLUDES: &str = r#"[{"name": "20 deploys per month", "code": "deploys-20"},
                               {"name": "1 provider", "code": "provider-1"},
                               {"name": "Community support", "code": "support-community"}]"#;

const PRO_INCLUDES: &str = r#"[{"name": "Unlimited deploys", "code": "deploys-unlimited"},
                               {"name": "All providers", "code": "providers-all"},
                               {"name": "Email support", "code": "support-email"}]"#;

/// The mocked budget of the user under test.
struct PlanFixture {
    /// `user.deployments_left`: a number, or null for a plan with no counter.
    deployments_left: Value,
    /// `user.plan.code`.
    plan_code: &'static str,
    /// `entitlements.deployment_limit` for `plan_code` in the catalog.
    deployment_limit: Option<i64>,
}

impl PlanFixture {
    fn includes(&self) -> &'static str {
        if self.plan_code.starts_with("plan-free-") {
            FREE_INCLUDES
        } else {
            PRO_INCLUDES
        }
    }
}

/// A free-plan user whose counter is used up and whose local limit is 1.
fn exhausted_free_plan() -> PlanFixture {
    PlanFixture {
        deployments_left: json!(0),
        plan_code: "plan-free-periodically",
        deployment_limit: Some(1),
    }
}

/// Counter has room, but the local limit allows one deployment record.
fn local_limit_of_one() -> PlanFixture {
    PlanFixture {
        deployments_left: json!(5),
        plan_code: "plan-free-periodically",
        deployment_limit: Some(1),
    }
}

/// A plan with no deployment budget at all (null counter, null limit).
fn unlimited_plan() -> PlanFixture {
    PlanFixture {
        deployments_left: Value::Null,
        plan_code: "plan-plus-monthly",
        deployment_limit: None,
    }
}

fn plan_name(fixture: &PlanFixture) -> &'static str {
    if fixture.plan_code.starts_with("plan-free-") {
        "Free"
    } else {
        "Pro"
    }
}

fn includes_value(fixture: &PlanFixture) -> Value {
    serde_json::from_str(fixture.includes()).unwrap()
}

/// The auth `/me` payload: the full `forms::user::User` wire struct, with the
/// plan and the counter the contract reads.
fn auth_user(fixture: &PlanFixture) -> stacker::forms::user::User {
    stacker::forms::user::User {
        id: FREE_ID.to_string(),
        email: FREE_EMAIL.to_string(),
        role: "group_user".to_string(),
        email_confirmed: true,
        deployments_left: fixture.deployments_left.clone(),
        plan: Some(stacker::forms::user::Plan {
            name: plan_name(fixture).to_string(),
            code: fixture.plan_code.to_string(),
            includes: serde_json::from_str(fixture.includes()).unwrap(),
            supported_stacks: stacker::forms::user::SupportedStacks {
                monthly: Some(1),
                annually: Some(1),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The `/oauth_server/api/me` payload: exactly the fields the contract reads.
fn plan_me_payload(fixture: &PlanFixture) -> Value {
    json!({
        "user": {
            "email": FREE_EMAIL,
            "deployments_left": fixture.deployments_left,
            "plan": {
                "name": plan_name(fixture),
                "code": fixture.plan_code,
                "includes": includes_value(fixture),
                "supported_stacks": { "monthly": 1, "annually": 1 },
                "active": true
            }
        }
    })
}

/// Mock OAuth `/me`: maps the bearer token to the user under test.
struct AuthResponder {
    fixture: Arc<PlanFixture>,
}

impl Respond for AuthResponder {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let header = req
            .headers
            .iter()
            .find(|(name, _)| name.as_str().eq_ignore_ascii_case("authorization"))
            .map(|(_, values)| values.last().as_str().to_string());
        if header.as_deref() != Some("Bearer tok-free-exhausted") {
            return ResponseTemplate::new(401);
        }
        ResponseTemplate::new(200).set_body_json(stacker::forms::user::UserForm {
            user: auth_user(&self.fixture),
        })
    }
}

/// Mock `/oauth_server/api/me`: the plan endpoint the limit gate consults.
struct PlanResponder {
    fixture: Arc<PlanFixture>,
}

impl Respond for PlanResponder {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(plan_me_payload(&self.fixture))
    }
}

/// Mock `/plans/info`: the plan catalog with the `deployment_limit` entitlement.
struct LimitsResponder {
    fixture: Arc<PlanFixture>,
}

impl Respond for LimitsResponder {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "plans": {
                "month": [],
                "year": [],
                "free": [{
                    "code": self.fixture.plan_code,
                    "name": "Test plan",
                    "entitlements": {
                        "stack_builder_access": true,
                        "ai_assistant_access": true,
                        "max_cloud_providers": 1,
                        "deployment_limit": self.fixture.deployment_limit
                    }
                }]
            }
        }))
    }
}

struct App {
    address: String,
    pool: sqlx::PgPool,
    client: reqwest::Client,
    user_service_url: String,
    _auth: MockServer,
    user_service: MockServer,
    _vault: MockServer,
    _provider: MockServer,
}

impl App {
    async fn spawn(fixture: PlanFixture) -> Option<App> {
        Self::spawn_with_enforcement(fixture, true).await
    }

    async fn spawn_with_enforcement(fixture: PlanFixture, enforce: bool) -> Option<App> {
        let fixture = Arc::new(fixture);

        let auth = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me"))
            .respond_with(AuthResponder {
                fixture: fixture.clone(),
            })
            .mount(&auth)
            .await;

        let user_service = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/oauth_server/api/me"))
            .respond_with(PlanResponder {
                fixture: fixture.clone(),
            })
            .mount(&user_service)
            .await;
        Mock::given(method("GET"))
            .and(path("/plans/info"))
            .respond_with(LimitsResponder {
                fixture: fixture.clone(),
            })
            .mount(&user_service)
            .await;
        // The legacy-installation lookup that resolves an unknown
        // deployment_hash for `POST /api/v1/commands` (see
        // src/routes/legacy_installations.rs:80-124). Any hash is "known".
        Mock::given(method("GET"))
            .and(path_regex(r"^/install/by-deployment-hash/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 9001,
                "status": "active",
                "stack_code": "free-stack"
            })))
            .mount(&user_service)
            .await;

        // Cloud provider mock: a server-type list WITHOUT the type the deploy
        // asks for, so a deploy that gets past the plan gate stops at the
        // provider's server-type validation (src/routes/project/deploy.rs:426).
        let provider = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/server_types"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "server_types": [
                    {
                        "id": 1,
                        "name": "cx22",
                        "description": "small",
                        "cores": 2,
                        "memory": 4.0,
                        "disk": 40,
                        "cpu_type": "shared",
                        "storage_type": "local",
                        "architecture": "x86",
                        "included_traffic": 20000000000u64,
                        "prices": [],
                        "deprecation": null
                    }
                ]
            })))
            .mount(&provider)
            .await;
        Mock::given(method("GET"))
            .and(path("/servers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "servers": [] })))
            .mount(&provider)
            .await;
        std::env::set_var("STACKER_HETZNER_API_URL", provider.uri());

        let vault = MockServer::start().await;

        let mut configuration =
            stacker::configuration::get_configuration().expect("Failed to get configuration");
        if let Some(ref mut cfg) = configuration.connectors.dockerhub_service {
            cfg.enabled = false;
        }
        configuration.auth_url = format!("{}/me", auth.uri());
        configuration.user_service_url = user_service.uri();
        configuration.plan_limits_enforce = enforce;
        configuration.vault.address = vault.uri();
        configuration.vault.token = "test-vault-token".to_string();
        configuration.vault.api_prefix = "v1".to_string();
        configuration.vault.ssh_key_path_prefix = Some("users".to_string());
        configuration.connectors.install_service =
            Some(stacker::connectors::InstallServiceConfig { enabled: false });
        configuration.database.database_name = uuid::Uuid::new_v4().to_string();

        let pool = match common::configure_database(&configuration.database).await {
            Ok(pool) => pool,
            Err(err) => {
                eprintln!("Skipping tests: failed to connect to postgres: {}", err);
                return None;
            }
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("Failed to bind port");
        let address = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let agent_pool = stacker::helpers::AgentPgPool::new(pool.clone());
        let server = stacker::startup::run(listener, pool.clone(), agent_pool, configuration)
            .await
            .expect("Failed to start app");
        tokio::spawn(server);

        Some(App {
            address,
            pool,
            client: reqwest::Client::builder()
                .pool_max_idle_per_host(0)
                .build()
                .unwrap(),
            user_service_url: user_service.uri(),
            _auth: auth,
            user_service,
            _vault: vault,
            _provider: provider,
        })
    }

    async fn project(&self) -> i32 {
        common::create_test_project(&self.pool, FREE_ID).await
    }

    /// Count the requests the plan endpoint received: every gated mint must
    /// consult the plan to decide.
    async fn plan_endpoint_calls(&self) -> usize {
        self.user_service
            .received_requests()
            .await
            .map(|requests| {
                requests
                    .iter()
                    .filter(|req| req.url.path() == "/oauth_server/api/me")
                    .count()
            })
            .unwrap_or(0)
    }

    async fn app_count(&self, project_id: i32) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM project_app WHERE project_id = $1")
            .bind(project_id)
            .fetch_one(&self.pool)
            .await
            .expect("failed to count apps")
    }

    async fn deployment_count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM deployment WHERE user_id = $1")
            .bind(FREE_ID)
            .fetch_one(&self.pool)
            .await
            .expect("failed to count deployments")
    }

    async fn server_count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM server WHERE user_id = $1")
            .bind(FREE_ID)
            .fetch_one(&self.pool)
            .await
            .expect("failed to count servers")
    }

    async fn project_count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM project WHERE user_id = $1")
            .bind(FREE_ID)
            .fetch_one(&self.pool)
            .await
            .expect("failed to count projects")
    }
}

fn deploy_body() -> Value {
    json!({
        "stack": {
            "vars": [],
            "integrated_features": [],
            "extended_features": [],
            "subscriptions": [],
            "form_app": []
        },
        "cloud": {
            "provider": "htz",
            "cloud_token": "test-cloud-token",
            "save_token": false
        },
        "server": {
            "region": "fsn1",
            "server": "cx99-inexistent",
            "os": "ubuntu-24.04",
            "disk_type": "local"
        }
    })
}

/// `deployments_left: 0` - and the user tries to deploy three times. Every
/// `POST /{id}/deploy` (src/routes/project/deploy.rs:1924) must be refused
/// for plan reasons BEFORE any row is created and before the provider's
/// server-type validation is ever reached.
#[tokio::test]
async fn free_plan_user_with_zero_deployments_left_is_refused_at_deploy() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    for attempt in 1..=3 {
        let resp = app
            .client
            .post(format!("{}/project/{}/deploy", app.address, project_id))
            .bearer_auth(FREE_TOKEN)
            .json(&deploy_body())
            .send()
            .await
            .expect("deploy request failed");

        let status = resp.status();
        let body: Value = resp.json().await.expect("response body should be json");
        let message = body["message"].as_str().unwrap_or_default();

        assert_eq!(
            status,
            reqwest::StatusCode::FORBIDDEN,
            "deploy attempt {attempt} must be refused for plan reasons, got {status}: {message}"
        );
        assert!(
            message.contains("limit_exceeded") && message.contains("deployments_left"),
            "deploy attempt {attempt} must name the exceeded limit code, got {status}: {message}"
        );
        assert!(
            !message.contains("cx99-inexistent"),
            "deploy attempt {attempt} must be refused before the provider validation, got {status}: {message}"
        );
    }

    assert_eq!(
        app.plan_endpoint_calls().await,
        3,
        "every refused deploy must consult the plan to decide"
    );
    assert_eq!(
        app.deployment_count().await,
        0,
        "a refused deploy must leave no deployment row"
    );
    assert_eq!(
        app.server_count().await,
        0,
        "a refused deploy must leave no server row"
    );
}

/// Log-only rollout mode reports an exceeded plan limit but lets the deploy
/// continue through its normal validation path.
#[tokio::test]
async fn zero_deployments_left_is_allowed_when_plan_limit_enforcement_is_off() {
    let Some(app) = App::spawn_with_enforcement(exhausted_free_plan(), false).await else {
        return;
    };
    let project_id = app.project().await;

    let response = app
        .client
        .post(format!("{}/project/{}/deploy", app.address, project_id))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "stack": {},
            "server": {"region": "fsn1", "server": "cx22", "os": "ubuntu-24.04"},
            "cloud": {"provider": "htz"},
        }))
        .send()
        .await
        .expect("deploy request");
    let body = response.text().await.expect("response body");

    assert!(
        !body.contains("limit_exceeded"),
        "log-only mode must not return a plan limit refusal, got: {body}"
    );
    assert!(
        body.contains("server type") || body.contains("server_type") || body.contains("provider"),
        "request must continue to later deploy validation, got: {body}"
    );
    assert_eq!(app.deployment_count().await, 0);
}

/// `deployments_left: 0` - and three `deploy_app` commands with fresh
/// deployment hashes try to mint projects AND deployment records through the
/// auto-create path of `POST /api/v1/commands`
/// (src/routes/command/create.rs:137-201). All refused, nothing minted.
#[tokio::test]
async fn deploy_app_minting_is_refused_with_zero_deployments_left() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };

    for attempt in 1..=3 {
        let hash = format!("free-exhausted-hash-{attempt}");
        let resp = app
            .client
            .post(format!("{}/api/v1/commands", app.address))
            .bearer_auth(FREE_TOKEN)
            .json(&json!({
                "deployment_hash": hash,
                "command_type": "deploy_app",
                "parameters": {
                    "app_code": format!("free-app-{attempt}"),
                    "image": "nginx:alpine",
                    "parameters": { "image": "nginx:alpine" }
                }
            }))
            .send()
            .await
            .expect("command create failed");
        let status = resp.status();
        let body: Value = resp.json().await.expect("response body should be json");
        let message = body["message"].as_str().unwrap_or_default();
        assert_eq!(
            status,
            reqwest::StatusCode::FORBIDDEN,
            "deploy_app attempt {attempt} must be refused for plan reasons, got {status}: {message}"
        );
        assert!(
            message.contains("limit_exceeded") && message.contains("deployments_left"),
            "deploy_app attempt {attempt} must name the exceeded limit code, got {status}: {message}"
        );
    }

    assert_eq!(
        app.project_count().await,
        0,
        "a refused deploy_app must not mint projects"
    );
    assert_eq!(
        app.deployment_count().await,
        0,
        "a refused deploy_app must not mint deployment records"
    );
}

/// The counter has room (`deployments_left: 5`) but the plan allows one
/// deployment record (`deployment_limit: 1`). The first `deploy_app` mints
/// one; the local count then has reached the limit and the second is refused.
#[tokio::test]
async fn deploy_app_minting_stops_at_the_local_deployment_limit() {
    let Some(app) = App::spawn(local_limit_of_one()).await else {
        return;
    };

    let first = app
        .client
        .post(format!("{}/api/v1/commands", app.address))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "deployment_hash": "local-limit-hash-1",
            "command_type": "deploy_app",
            "parameters": {
                "app_code": "local-limit-app-1",
                "image": "nginx:alpine",
                "parameters": { "image": "nginx:alpine" }
            }
        }))
        .send()
        .await
        .expect("command create failed");
    assert_eq!(
        first.status(),
        reqwest::StatusCode::CREATED,
        "the first mint is within the local limit"
    );

    let second = app
        .client
        .post(format!("{}/api/v1/commands", app.address))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "deployment_hash": "local-limit-hash-2",
            "command_type": "deploy_app",
            "parameters": {
                "app_code": "local-limit-app-2",
                "image": "nginx:alpine",
                "parameters": { "image": "nginx:alpine" }
            }
        }))
        .send()
        .await
        .expect("command create failed");
    let status = second.status();
    let body: Value = second.json().await.expect("response body should be json");
    let message = body["message"].as_str().unwrap_or_default();
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "the second mint must be refused at the local limit, got {status}: {message}"
    );
    assert!(
        message.contains("limit_exceeded") && message.contains("deployment_limit"),
        "the refusal must name the deployment_limit code, got {status}: {message}"
    );

    assert_eq!(
        app.project_count().await,
        1,
        "only the first mint created a project"
    );
    assert_eq!(
        app.deployment_count().await,
        1,
        "the local deployment count reached deployment_limit=1"
    );
}

/// A plan with no deployment budget (null counter, null limit) must never be
/// refused by the gate - deploys proceed to their normal failures.
#[tokio::test]
async fn plans_without_deployment_limits_are_not_refused() {
    let Some(app) = App::spawn(unlimited_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    let resp = app
        .client
        .post(format!("{}/project/{}/deploy", app.address, project_id))
        .bearer_auth(FREE_TOKEN)
        .json(&deploy_body())
        .send()
        .await
        .expect("deploy request failed");
    let status = resp.status();
    let body: Value = resp.json().await.expect("response body should be json");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        status != reqwest::StatusCode::FORBIDDEN && status != reqwest::StatusCode::PAYMENT_REQUIRED,
        "an unlimited plan must not be refused for plan reasons, got {status}: {message}"
    );
    assert!(
        message.contains("cx99-inexistent"),
        "the deploy must reach the provider server-type validation, got {status}: {message}"
    );

    let cmd = app
        .client
        .post(format!("{}/api/v1/commands", app.address))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "deployment_hash": "unlimited-hash-1",
            "command_type": "deploy_app",
            "parameters": {
                "app_code": "unlimited-app-1",
                "image": "nginx:alpine",
                "parameters": { "image": "nginx:alpine" }
            }
        }))
        .send()
        .await
        .expect("command create failed");
    assert_eq!(
        cmd.status(),
        reqwest::StatusCode::CREATED,
        "deploy_app minting works on an unlimited plan"
    );
}

/// OUT OF SCOPE (contract TODO): the plan payload has no numeric source for
/// "apps per deployment", so adding apps is not gated yet - even for a plan
/// whose deployment budget is used up. This pins the known gap so that
/// covering it later is a deliberate change.
#[tokio::test]
async fn adding_apps_is_not_gated_by_plan_limits_yet() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    for code in ["free-app-1", "free-app-2", "free-app-3"] {
        let resp = app
            .client
            .post(format!("{}/project/{}/apps", app.address, project_id))
            .bearer_auth(FREE_TOKEN)
            .json(&json!({ "code": code, "image": "nginx:alpine" }))
            .send()
            .await
            .expect("app create failed");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::OK,
            "app {} must be created: apps per deployment has no numeric limit source (TODO)",
            code
        );
    }

    assert_eq!(
        app.app_count(project_id).await,
        3,
        "apps are not gated: the plan payload carries no apps-per-deployment limit (TODO)"
    );
}

/// Control (unchanged since these tests pinned the hole): the SAME exhausted
/// plan IS consulted and enforced on the team-sharing path.
/// `require_team_plan` (src/routes/project/invitation.rs:53) refuses the
/// invite with `plan_required` because the free plan cannot share projects.
#[tokio::test]
async fn the_same_exhausted_plan_is_enforced_for_team_sharing() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    let resp = app
        .client
        .post(format!(
            "{}/project/{}/invitations",
            app.address, project_id
        ))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({ "email": "colleague@try.direct", "role": "member" }))
        .send()
        .await
        .expect("invitation request failed");

    assert_eq!(
        resp.status(),
        reqwest::StatusCode::FORBIDDEN,
        "the team-sharing path must enforce the plan tier"
    );
    let body: Value = resp.json().await.expect("response body should be json");
    assert_eq!(
        body["message"].as_str().unwrap_or_default(),
        "plan_required",
        "expected plan_required, got: {body}"
    );
    assert!(
        app.plan_endpoint_calls().await > 0,
        "the plan must have been fetched to make this decision"
    );
}

/// The saved-cloud deploy path (`POST /{id}/deploy/{cloud_id}`,
/// src/routes/project/deploy.rs:2068) has its own server creation
/// (deploy.rs:2242) and must refuse the same way, before any row is created.
#[tokio::test]
async fn saved_deploy_path_is_refused_with_zero_deployments_left() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    let resp = app
        .client
        .post(format!("{}/project/{}/deploy/99", app.address, project_id))
        .bearer_auth(FREE_TOKEN)
        .json(&deploy_body())
        .send()
        .await
        .expect("saved deploy request failed");
    let status = resp.status();
    let body: Value = resp.json().await.expect("response body should be json");
    let message = body["message"].as_str().unwrap_or_default();
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "the saved deploy path must be refused for plan reasons, got {status}: {message}"
    );
    assert!(
        message.contains("limit_exceeded") && message.contains("deployments_left"),
        "the refusal must name the exceeded limit code, got {status}: {message}"
    );
    assert_eq!(
        app.server_count().await,
        0,
        "a refused saved deploy must leave no server row"
    );
    assert_eq!(
        app.deployment_count().await,
        0,
        "a refused saved deploy must leave no deployment row"
    );
}

/// The MCP `start_deployment` tool (src/mcp/tools/deployment.rs:770) mints a
/// deployment record: it must be refused the same way.
#[tokio::test]
async fn mcp_start_deployment_is_refused_with_zero_deployments_left() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };
    let project_id = app.project().await;

    let settings = stacker::configuration::Settings {
        user_service_url: app.user_service_url.clone(),
        // The tool must see the same enforcement as the spawned app
        // (App::spawn enforces; Settings::default() is log-only).
        plan_limits_enforce: true,
        ..Default::default()
    };
    let context = stacker::mcp::ToolContext {
        user: Arc::new(stacker::models::User {
            id: FREE_ID.to_string(),
            first_name: "Free".to_string(),
            last_name: "Exhausted".to_string(),
            email: FREE_EMAIL.to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            suspended: false,
            access_token: Some(FREE_TOKEN.to_string()),
        }),
        pg_pool: app.pool.clone(),
        settings: actix_web::web::Data::new(settings),
    };
    let registry = stacker::mcp::ToolRegistry::new();
    let handler = registry.get("start_deployment").expect("tool registered");

    let result = handler
        .execute(json!({ "project_id": project_id }), &context)
        .await;
    let err = result.expect_err("the mint must be refused for plan reasons");
    assert!(
        err.contains("limit_exceeded") && err.contains("deployments_left"),
        "the refusal must name the exceeded limit code, got: {err}"
    );
    assert_eq!(
        app.deployment_count().await,
        0,
        "a refused start_deployment must leave no deployment row"
    );
}

/// A customer-facing MCP start must not skip the plan check when the
/// authenticated user has no proxied user-service token.
#[tokio::test]
async fn mcp_start_deployment_without_user_token_is_refused() {
    let Some(app) = App::spawn(unlimited_plan()).await else {
        return;
    };
    let project_id = app.project().await;
    let settings = stacker::configuration::Settings {
        user_service_url: app.user_service_url.clone(),
        plan_limits_enforce: true,
        ..Default::default()
    };
    let context = stacker::mcp::ToolContext {
        user: Arc::new(stacker::models::User {
            id: FREE_ID.to_string(),
            first_name: "Customer".to_string(),
            last_name: "Without Token".to_string(),
            email: FREE_EMAIL.to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: true,
            suspended: false,
            access_token: None,
        }),
        pg_pool: app.pool.clone(),
        settings: actix_web::web::Data::new(settings),
    };
    let registry = stacker::mcp::ToolRegistry::new();
    let handler = registry.get("start_deployment").expect("tool registered");

    let result = handler
        .execute(json!({ "project_id": project_id }), &context)
        .await;
    let err = result.expect_err("missing user token must stop this customer action");
    assert!(
        err.contains("user token required"),
        "unexpected error: {err}"
    );
    assert_eq!(app.deployment_count().await, 0);
}

/// The marketplace install entry points
/// (src/routes/marketplace/install.rs:861,1167) create project + deployment
/// rows: the install must be refused before any of them.
#[tokio::test]
async fn marketplace_install_is_refused_with_zero_deployments_left() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };

    let slug = "plan-limits-install-slug";
    let created = app
        .client
        .post(format!("{}/api/templates", app.address))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "name": "Plan Limits Template",
            "slug": slug,
            "version": "1.0.0",
            "stack_definition": { "services": { "web": { "image": "nginx:1.28" } } },
        }))
        .send()
        .await
        .expect("template create request");
    assert_eq!(
        created.status(),
        reqwest::StatusCode::CREATED,
        "template creation should succeed"
    );
    sqlx::query("UPDATE stack_template SET status = 'approved' WHERE slug = $1")
        .bind(slug)
        .execute(&app.pool)
        .await
        .expect("approve template");

    let resp = app
        .client
        .post(format!("{}/api/templates/{}/install", app.address, slug))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({ "name": "Plan Limits Install" }))
        .send()
        .await
        .expect("install request failed");
    let status = resp.status();
    let body: Value = resp.json().await.expect("response body should be json");
    let message = body["message"].as_str().unwrap_or_default();
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "the install must be refused for plan reasons, got {status}: {message}"
    );
    assert!(
        message.contains("limit_exceeded") && message.contains("deployments_left"),
        "the refusal must name the exceeded limit code, got {status}: {message}"
    );
    assert_eq!(
        app.project_count().await,
        0,
        "a refused install must not create a project"
    );
    assert_eq!(
        app.deployment_count().await,
        0,
        "a refused install must not create a deployment row"
    );
}

/// The one-click clone (`POST /api/v1/deploy/clone`,
/// src/routes/oneclick_deploy/clone.rs) mints project + deployment + server
/// rows: it must be refused before any of them. A baked snapshot must exist
/// so the request gets past the route's local bake checks (which answer
/// before the gate) to the gate itself.
#[tokio::test]
async fn clone_is_refused_with_zero_deployments_left() {
    let Some(app) = App::spawn(exhausted_free_plan()).await else {
        return;
    };

    stacker::db::baked_snapshot::record(
        &app.pool,
        "wordpress",
        "1.0.0",
        "hetzner",
        444002406,
        true,
        None,
        None,
        None,
        Some("cpx11"),
    )
    .await
    .expect("record baked snapshot");

    let resp = app
        .client
        .post(format!("{}/api/v1/deploy/clone", app.address))
        .bearer_auth(FREE_TOKEN)
        .json(&json!({
            "stack": "wordpress",
            "provider": "hetzner",
            "region": "fsn1",
            "server_type": "cpx11",
            "domain": "example.com",
            "admin_email": "admin@example.com",
            "env": {}
        }))
        .send()
        .await
        .expect("clone request failed");
    let status = resp.status();
    let body: Value = resp.json().await.expect("response body should be json");
    let message = body["message"].as_str().unwrap_or_default();
    assert_eq!(
        status,
        reqwest::StatusCode::FORBIDDEN,
        "the clone must be refused for plan reasons, got {status}: {message}"
    );
    assert!(
        message.contains("limit_exceeded") && message.contains("deployments_left"),
        "the refusal must name the exceeded limit code, got {status}: {message}"
    );
    assert_eq!(
        app.project_count().await,
        0,
        "a refused clone must not create a project"
    );
    assert_eq!(
        app.server_count().await,
        0,
        "a refused clone must not create a server row"
    );
}
