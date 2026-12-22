//! O2 (previews OPEN-TASKS, PR previews#153): are the plan's NUMERIC limits
//! enforced at deploy time?
//!
//! The User Service advertises numeric plan limits — the MCP tool description
//! names them "max deployments, apps per deployment, storage, bandwidth"
//! (src/mcp/tools/user_service/mcp.rs:81) — and the `/me` payload carries a
//! `deployments_left` counter (src/forms/user.rs:59-60). These tests pin the
//! current behaviour: nothing at deploy time compares those numbers against
//! what the user already has.
//!
//! Every test runs a user on the free plan whose mocked limits are ALREADY
//! EXHAUSTED (`deployments_left: 0`, `max_deployments: 1`,
//! `apps_per_deployment: 1`, `supported_stacks: 1`). If any limit were
//! enforced, each request below would be refused. Instead everything proceeds
//! until an unrelated check — or succeeds outright.
//!
//! The last test is the control: the very same mocked plan IS consulted and
//! enforced on the team-sharing path (src/routes/project/invitation.rs:53-65),
//! which proves the mock is wired correctly and the plan data is reachable —
//! it is simply never consulted at deploy.

mod common;

use serde_json::{json, Value};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// A free-plan user whose numeric limits are already used up.
const FREE_TOKEN: &str = "tok-free-exhausted";
const FREE_ID: &str = "free_exhausted_user_id";
const FREE_EMAIL: &str = "free.exhausted@try.direct";

/// The numeric limits the User Service reports for this user. Everything the
/// tests do exceeds them.
const PLAN_INCLUDES: &str = r#"[{"name": "Max deployments: 1", "code": "max-deployments-1"},
                               {"name": "Apps per deployment: 1", "code": "apps-per-deployment-1"},
                               {"name": "Storage: 1GB", "code": "storage-1gb"}]"#;

fn free_user() -> stacker::forms::user::User {
    stacker::forms::user::User {
        id: FREE_ID.to_string(),
        email: FREE_EMAIL.to_string(),
        role: "group_user".to_string(),
        email_confirmed: true,
        // The `/me` counter the User Service computes for the plan. Zero.
        deployments_left: json!(0),
        // The plan object itself: a free plan whose numbers are tiny.
        plan: Some(stacker::forms::user::Plan {
            name: "Free".to_string(),
            code: "plan-free-periodically".to_string(),
            includes: serde_json::from_str(PLAN_INCLUDES).unwrap(),
            supported_stacks: stacker::forms::user::SupportedStacks {
                monthly: Some(1),
                annually: Some(1),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Mock OAuth `/me`: maps the bearer token to the exhausted free user.
struct AuthResponder;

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
        ResponseTemplate::new(200)
            .set_body_json(stacker::forms::user::UserForm { user: free_user() })
    }
}

/// Mock User Service `/oauth_server/api/me`: the plan as the User Service
/// reports it — a free plan with exhausted numeric limits.
struct PlanResponder;

impl Respond for PlanResponder {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "user": {
                "email": FREE_EMAIL,
                "deployments_left": 0,
                "plan": {
                    "name": "Free",
                    "code": "plan-free-periodically",
                    "includes": serde_json::from_str::<Value>(PLAN_INCLUDES).unwrap(),
                    "supported_stacks": { "monthly": 1, "annually": 1 },
                    "active": true
                }
            }
        }))
    }
}

struct App {
    address: String,
    pool: sqlx::PgPool,
    client: reqwest::Client,
    _auth: MockServer,
    user_service: MockServer,
    _vault: MockServer,
    _provider: MockServer,
}

impl App {
    async fn spawn() -> Option<App> {
        let auth = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/me"))
            .respond_with(AuthResponder)
            .mount(&auth)
            .await;

        let user_service = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/oauth_server/api/me"))
            .respond_with(PlanResponder)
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
        // asks for, so the deploy fails at the post-insert server-type
        // validation (src/routes/project/deploy.rs:426) — long after any plan
        // gate would have had to reject it.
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
            _auth: auth,
            user_service,
            _vault: vault,
            _provider: provider,
        })
    }

    async fn project(&self) -> i32 {
        common::create_test_project(&self.pool, FREE_ID).await
    }

    /// Count the requests the plan endpoint received. The deploy path must
    /// not even FETCH the plan, let alone enforce its numbers.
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

/// `apps_per_deployment: 1` in the plan — and the user adds three apps to one
/// project. `POST /{project_id}/apps` (src/routes/project/app.rs:243) never
/// counts existing apps against a plan number: every request succeeds and
/// every row lands.
#[tokio::test]
async fn free_plan_user_adds_more_apps_than_the_plan_allows() {
    let Some(app) = App::spawn().await else {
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
            "app {} must be created: the plan's apps_per_deployment=1 is not enforced",
            code
        );
    }

    assert_eq!(
        app.app_count(project_id).await,
        3,
        "three apps in one project with apps_per_deployment=1: the limit is not enforced"
    );
}

/// `deployments_left: 0` — and the user deploys three times. Each
/// `POST /{id}/deploy` (src/routes/project/deploy.rs:1924) gets past every
/// gate a plan limit could live behind and deep into provisioning: it only
/// stops at the provider's server-type validation ("cx99-inexistent",
/// deploy.rs:426) — an error that is NOT a plan rejection (no 402/403).
#[tokio::test]
async fn free_plan_user_deploys_with_zero_deployments_left() {
    let Some(app) = App::spawn().await else {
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

        assert!(
            status != reqwest::StatusCode::PAYMENT_REQUIRED
                && status != reqwest::StatusCode::FORBIDDEN,
            "deploy attempt {attempt} must not be refused for plan/limit reasons, got {status}: {message}"
        );
        assert!(
            message.contains("cx99-inexistent"),
            "deploy attempt {attempt} must reach the provider server-type validation (proving the \
             deploy ran with zero plan enforcement), got {status}: {message}"
        );
    }

    assert_eq!(
        app.plan_endpoint_calls().await,
        0,
        "the deploy path must not even fetch the plan: nothing reads its numeric limits"
    );
}

/// `max_deployments: 1`, `deployments_left: 0` — and three `deploy_app`
/// commands with fresh deployment hashes mint three projects AND three
/// deployment records through the auto-create path of
/// `POST /api/v1/commands` (src/routes/command/create.rs:137-201). No
/// counter is consulted anywhere.
#[tokio::test]
async fn free_plan_user_mints_unlimited_projects_and_deployments_via_deploy_app() {
    let Some(app) = App::spawn().await else {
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
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::CREATED,
            "deploy_app attempt {attempt} must be accepted: no limit gates the auto-create of \
             project + deployment records"
        );
    }

    assert_eq!(
        app.project_count().await,
        3,
        "three projects minted for one free user: max_deployments=1 is not enforced"
    );
    assert_eq!(
        app.deployment_count().await,
        3,
        "three deployment records for one free user with deployments_left=0: not enforced"
    );
}

/// Control: the SAME exhausted plan mock IS consulted and enforced on the
/// team-sharing path. `require_team_plan` (src/routes/project/invitation.rs:53)
/// refuses the invite with `plan_required` because the free plan cannot share
/// projects. So the mock works and the plan is reachable — deploy paths simply
/// never ask for it.
#[tokio::test]
async fn the_same_exhausted_plan_is_enforced_for_team_sharing() {
    let Some(app) = App::spawn().await else {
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
