//! `GET /api/v1/registry-auth/image?repository=&tag=`: the Stack Builder
//! checks that the user's CI pushed an image, with the user's own stored
//! registry credential. The registry host comes only from the stored
//! credential, never from the request.

mod common;

use serde_json::json;
use tokio::sync::OnceCell;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "image-check-registry-marker";
const PUSHED: &str = "a7c15c565fc4314344bd7056550a5b50d08e2d34";
const NOT_PUSHED: &str = "b305cf5abc4bc857f6c36948c7f4fd528c5b3340";

#[allow(dead_code)]
static APP: OnceCell<common::TestAppWithVault> = OnceCell::const_new();

async fn app() -> Option<&'static common::TestAppWithVault> {
    let app = common::get_or_init_vault_app(&APP).await?;
    static WIRING: OnceCell<()> = OnceCell::const_new();
    WIRING
        .get_or_init(|| async {
            common::mount_vault_kv_mock(&app.vault_server).await;
        })
        .await;
    Some(app)
}

/// A Bearer registry holding `acme/shop:PUSHED` only.
async fn registry() -> MockServer {
    let registry = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/"))
        .respond_with(
            ResponseTemplate::new(401).insert_header(
                "WWW-Authenticate",
                format!(
                    "Bearer realm=\"{}/token\",service=\"test-registry\"",
                    registry.uri()
                )
                .as_str(),
            ),
        )
        .mount(&registry)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "t" })))
        .mount(&registry)
        .await;
    Mock::given(method("GET"))
        .and(path("/token"))
        .and(query_param("scope", "repository:acme/shop:pull"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "token": "pull" })))
        .mount(&registry)
        .await;
    Mock::given(method("HEAD"))
        .and(path(format!("/v2/acme/shop/manifests/{PUSHED}")))
        .respond_with(ResponseTemplate::new(200))
        .mount(&registry)
        .await;
    Mock::given(method("HEAD"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&registry)
        .await;
    registry
}

async fn save_credential(address: &str, registry: &str) {
    let response = reqwest::Client::new()
        .put(format!("{address}/api/v1/registry-auth"))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({ "registry": registry, "username": "acme", "password": PASSWORD }))
        .send()
        .await
        .expect("put registry auth");
    assert_eq!(response.status().as_u16(), 200);
}

async fn check(address: &str, repository: &str, tag: &str) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .get(format!("{address}/api/v1/registry-auth/image"))
        .query(&[("repository", repository), ("tag", tag)])
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .send()
        .await
        .expect("get image");
    let status = response.status().as_u16();
    (
        status,
        response.json().await.unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn a_pushed_tag_is_present_and_a_missing_one_is_missing() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let registry = registry().await;
    let host = format!("http://{}", registry.address());
    save_credential(&app.address, &host).await;

    let (status, body) = check(&app.address, "acme/shop", PUSHED).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["item"]["tag"], "present", "{body}");
    assert_eq!(body["item"]["image"], format!("{host}/acme/shop:{PUSHED}"));

    let (status, body) = check(&app.address, "acme/shop", NOT_PUSHED).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["item"]["tag"], "missing", "{body}");
    assert!(!body.to_string().contains(PASSWORD), "{body}");
}

#[tokio::test]
async fn a_bad_repository_or_tag_is_refused_before_any_registry_call() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let registry = registry().await;
    save_credential(&app.address, &format!("http://{}", registry.address())).await;
    let calls_before = registry.received_requests().await.unwrap_or_default().len();

    for (repository, tag) in [
        ("http://evil.example/x", PUSHED),
        ("../etc", PUSHED),
        ("Acme/Shop", PUSHED),
        ("acme/shop", "a/b"),
        ("acme/shop", ""),
    ] {
        let (status, body) = check(&app.address, repository, tag).await;
        assert_eq!(status, 400, "{repository}:{tag} {body}");
    }
    assert_eq!(
        registry.received_requests().await.unwrap_or_default().len(),
        calls_before,
        "a refused request must not reach the registry"
    );
}

#[tokio::test]
async fn without_a_login_the_check_is_refused() {
    let _vault = common::lock_vault_mock().await;
    let Some(app) = app().await else {
        return;
    };
    let status = reqwest::Client::new()
        .get(format!("{}/api/v1/registry-auth/image", app.address))
        .query(&[("repository", "acme/shop"), ("tag", PUSHED)])
        .send()
        .await
        .expect("get image")
        .status()
        .as_u16();
    assert!(status == 401 || status == 403, "{status}");
}
