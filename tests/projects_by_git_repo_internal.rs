//! Internal "find or create the project for this repository" endpoint, called
//! by other services with the shared service key (`x-internal-key`).

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;

const REPO_QUERY: &str = "Acme/example-co";
const REPO_URL: &str = "https://github.com/Acme/example-co";
const MISSING_PROJECT_ID: i32 = 2_147_480_000;

/// Insert a project whose form metadata carries the given `project_git_url`
/// (`None` = the field is absent) and return its id.
async fn insert_project(pool: &PgPool, user_id: &str, git_url: Option<&str>) -> i32 {
    let metadata = match git_url {
        Some(url) => json!({ "custom": { "project_git_url": url } }),
        None => json!({ "custom": {} }),
    };
    sqlx::query(
        r#"INSERT INTO project (stack_id, user_id, name, metadata, request_json, is_protected, created_at, updated_at)
        VALUES (gen_random_uuid(), $1, 'Test Project', $2, '{}'::jsonb, false, NOW(), NOW())
        RETURNING id"#,
    )
    .bind(user_id)
    .bind(metadata)
    .fetch_one(pool)
    .await
    .map(|row| {
        use sqlx::Row;
        row.get::<i32, _>("id")
    })
    .expect("Failed to insert test project")
}

async fn project_count(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM project WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn post(address: &str, body: Value, key: Option<&str>) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{}/api/internal/projects/by-git-repo", address))
        .json(&body);
    if let Some(key) = key {
        req = req.header("x-internal-key", key);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status().as_u16();
    let body = resp.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// The body must carry exactly the documented keys.
fn assert_keys(body: &Value, expected: &[&str]) {
    let object = body.as_object().expect("a JSON object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(keys, expected, "unexpected body: {body}");
}

/// A candidate must carry id and name, never anything from the row.
fn assert_candidates(body: &Value, expected: &[(i32, &str)]) {
    let candidates = body["candidates"].as_array().expect("an array");
    assert_eq!(candidates.len(), expected.len(), "{body}");
    for (candidate, (id, name)) in candidates.iter().zip(expected) {
        assert_keys(candidate, &["id", "name"]);
        assert_eq!(candidate["id"], *id, "{body}");
        assert_eq!(candidate["name"], *name, "{body}");
    }
}

const ENSURE_KEYS: &[&str] = &["candidates", "created", "project_id"];
const ENSURE_KEYS_WITH_CHECK: &[&str] = &["candidates", "checked_exists", "created", "project_id"];

/// Auth is checked before any database work: the internal-key gate alone
/// answers (its error body) and nothing is created.
#[tokio::test]
async fn a_request_without_the_internal_key_header_gets_401() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    // A body that would create a project if it reached the ensure logic.
    let resp = reqwest::Client::new()
        .post(format!("{}/api/internal/projects/by-git-repo", app.address))
        .json(&json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": true}))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 401);
    assert_eq!(resp.text().await.expect("body"), "invalid internal key");
    assert_eq!(project_count(&app.db_pool, "alice").await, 0);
}

/// Same for a wrong key: the gate answers alone, no state is touched.
#[tokio::test]
async fn a_request_with_a_wrong_internal_key_gets_401() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let resp = reqwest::Client::new()
        .post(format!("{}/api/internal/projects/by-git-repo", app.address))
        .header("x-internal-key", "wrong")
        .json(&json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": true}))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 401);
    assert_eq!(resp.text().await.expect("body"), "invalid internal key");
    assert_eq!(project_count(&app.db_pool, "alice").await, 0);
}

/// The route is reachable only for the internal key: a real user session is
/// refused with 401 (observed behaviour: require_internal_key answers first).
#[tokio::test]
async fn a_valid_user_session_without_the_internal_key_gets_401() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();
    let resp = reqwest::Client::new()
        .post(format!("{}/api/internal/projects/by-git-repo", app.address))
        .header("Authorization", format!("Bearer {}", common::USER_A_TOKEN))
        .json(&json!({"user_id": common::USER_A_ID, "repo": REPO_QUERY, "create_if_missing": true}))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 401);
    assert_eq!(resp.text().await.expect("body"), "invalid internal key");
    assert_eq!(project_count(&app.db_pool, common::USER_A_ID).await, 0);
}

#[tokio::test]
async fn a_project_of_every_accepted_git_form_is_matched() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    for (i, git_url) in [
        "https://github.com/Acme/example-co",
        "https://github.com/Acme/example-co.git",
        "https://github.com/Acme/example-co/",
        "https://github.com/Acme/example-co.git/",
        "http://www.github.com/Acme/example-co",
        "https://www.github.com/Acme/example-co",
        "https://WWW.GitHub.COM/Acme/example-co",
        "git@github.com:Acme/example-co.git",
        "git@github.com:Acme/example-co",
        "git@github.com:Acme/example-co.git/",
        "https://github.com/acme/Example-Co",
    ]
    .into_iter()
    .enumerate()
    {
        let user_id = format!("form-{i}");
        let id = insert_project(&app.db_pool, &user_id, Some(git_url)).await;
        let (status, body) = post(
            &app.address,
            json!({"user_id": user_id, "repo": REPO_QUERY, "create_if_missing": false}),
            Some(common::TEST_INTERNAL_KEY),
        )
        .await;
        assert_eq!(status, 200, "{git_url}: {body}");
        assert_keys(&body, ENSURE_KEYS);
        assert_eq!(body["project_id"], id, "{git_url}: {body}");
        assert_eq!(body["created"], false, "{git_url}: {body}");
        assert_candidates(&body, &[(id, "Test Project")]);
    }
}

#[tokio::test]
async fn another_users_project_is_never_used() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let theirs = insert_project(&app.db_pool, "alice", Some(REPO_URL)).await;

    // As the other user the project does not match...
    let (status, body) = post(
        &app.address,
        json!({"user_id": "bob", "repo": REPO_QUERY, "create_if_missing": false}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, ENSURE_KEYS);
    assert_eq!(body["project_id"], Value::Null, "{body}");
    assert_eq!(body["created"], false, "{body}");
    assert_candidates(&body, &[]);

    // ...and a created project belongs to the caller, not to the owner of
    // the matching repository.
    let (status, body) = post(
        &app.address,
        json!({"user_id": "bob", "repo": REPO_QUERY, "create_if_missing": true}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["created"], true, "{body}");
    let created = body["project_id"].as_i64().expect("an integer id");
    assert_ne!(created, i64::from(theirs), "{body}");
    let owner: String = sqlx::query_scalar("SELECT user_id FROM project WHERE id = $1")
        .bind(created as i32)
        .fetch_one(&app.db_pool)
        .await
        .expect("owner");
    assert_eq!(owner, "bob");
}

#[tokio::test]
async fn a_non_github_git_url_is_never_matched() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    for (i, git_url) in [
        Some("https://gitlab.com/acme/example-co"),
        Some("https://bitbucket.org/acme/example-co"),
        Some("https://github.com/acme"),
        Some("https://github.com/acme/example-co/tree/main"),
        Some("https://github.com/acme/example-co?tab=readme"),
        Some("github.com/acme/example-co"),
        Some("acme/example-co"),
        Some("info@example.com"),
        Some(""),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let user_id = format!("mismatch-{i}");
        insert_project(&app.db_pool, &user_id, git_url).await;
        let (status, body) = post(
            &app.address,
            json!({"user_id": user_id, "repo": REPO_QUERY, "create_if_missing": false}),
            Some(common::TEST_INTERNAL_KEY),
        )
        .await;
        assert_eq!(status, 200, "{git_url:?}: {body}");
        assert_keys(&body, ENSURE_KEYS);
        assert_eq!(body["project_id"], Value::Null, "{git_url:?}: {body}");
        assert_eq!(body["created"], false, "{git_url:?}: {body}");
        assert_candidates(&body, &[]);
    }
}

#[tokio::test]
async fn no_match_without_create_makes_no_project() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let (status, body) = post(
        &app.address,
        json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": false}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, ENSURE_KEYS);
    assert_eq!(body["project_id"], Value::Null, "{body}");
    assert_eq!(body["created"], false, "{body}");
    assert_candidates(&body, &[]);
    assert_eq!(project_count(&app.db_pool, "alice").await, 0);
}

#[tokio::test]
async fn no_match_with_create_makes_an_empty_project() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let (status, body) = post(
        &app.address,
        json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": true}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, ENSURE_KEYS);
    assert_eq!(body["created"], true, "{body}");
    assert_candidates(&body, &[]);
    let id = body["project_id"].as_i64().expect("an integer id") as i32;

    let row: (String, String, Option<String>) = sqlx::query_as(
        "SELECT user_id, name, metadata->'custom'->>'project_git_url' FROM project WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&app.db_pool)
    .await
    .expect("created row");
    assert_eq!(row.0, "alice");
    assert_eq!(row.1, "example-co");
    assert_eq!(row.2.as_deref(), Some(REPO_URL));
}

#[tokio::test]
async fn several_matches_are_ambiguous_and_never_create() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let ids = [
        insert_project(&app.db_pool, "carol", Some(REPO_URL)).await,
        insert_project(
            &app.db_pool,
            "carol",
            Some("git@github.com:Acme/example-co"),
        )
        .await,
    ];

    let (status, body) = post(
        &app.address,
        json!({"user_id": "carol", "repo": REPO_QUERY, "create_if_missing": true}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, ENSURE_KEYS);
    assert_eq!(body["project_id"], Value::Null, "{body}");
    assert_eq!(body["created"], false, "{body}");
    assert_candidates(&body, &[(ids[0], "Test Project"), (ids[1], "Test Project")]);
    assert_eq!(project_count(&app.db_pool, "carol").await, 2, "no create");
}

/// The lock serialises match and create: concurrent callers cannot both
/// create, so the ambiguity that would break auto-linking forever cannot
/// appear.
#[tokio::test]
async fn concurrent_ensure_creates_exactly_one_project() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let body = json!({"user_id": "dave", "repo": REPO_QUERY, "create_if_missing": true});
    let (first, second) = tokio::join!(
        post(&app.address, body.clone(), Some(common::TEST_INTERNAL_KEY)),
        post(&app.address, body.clone(), Some(common::TEST_INTERNAL_KEY)),
    );
    let responses = [first, second];
    for (status, body) in &responses {
        assert_eq!(*status, 200, "{body}");
        assert_keys(body, ENSURE_KEYS);
    }
    let created: Vec<&Value> = responses
        .iter()
        .filter(|(_, body)| body["created"] == true)
        .map(|(_, body)| body)
        .collect();
    assert_eq!(
        created.len(),
        1,
        "exactly one caller creates: {responses:?}"
    );
    let ids: Vec<Option<i64>> = responses
        .iter()
        .map(|(_, body)| body["project_id"].as_i64())
        .collect();
    assert_eq!(
        ids[0], ids[1],
        "both callers link the same project: {responses:?}"
    );
    assert!(ids[0].is_some(), "{responses:?}");
    assert_candidates(created[0], &[]);
    assert_eq!(project_count(&app.db_pool, "dave").await, 1);
}

#[tokio::test]
async fn check_project_id_answers_true_only_for_an_owned_project() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    let own = insert_project(&app.db_pool, "alice", Some(REPO_URL)).await;
    let foreign = insert_project(&app.db_pool, "bob", Some(REPO_URL)).await;

    for (check, expected, why) in [
        (own, true, "the caller's own project"),
        (foreign, false, "somebody else's project"),
        (MISSING_PROJECT_ID, false, "a deleted project"),
    ] {
        let (status, body) = post(
            &app.address,
            json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": false, "check_project_id": check}),
            Some(common::TEST_INTERNAL_KEY),
        )
        .await;
        assert_eq!(status, 200, "{why}: {body}");
        assert_keys(&body, ENSURE_KEYS_WITH_CHECK);
        assert_eq!(body["checked_exists"], expected, "{why}: {body}");
    }

    // Not asked at all: the key is absent ("nothing was checked"), never a
    // false that would read as "checked and missing".
    let (status, body) = post(
        &app.address,
        json!({"user_id": "alice", "repo": REPO_QUERY, "create_if_missing": false}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_keys(&body, ENSURE_KEYS);
    assert!(body.get("checked_exists").is_none(), "{body}");
}

/// The created empty project is a first-class project: it loads in the get
/// and list routes, and its payload is what the builder hydrates from.
#[tokio::test]
async fn the_created_project_is_a_first_class_project() {
    let Some(app) = common::spawn_app_two_users().await else {
        return;
    };
    common::set_test_internal_key();

    let (status, body) = post(
        &app.address,
        json!({"user_id": common::USER_A_ID, "repo": REPO_QUERY, "create_if_missing": true}),
        Some(common::TEST_INTERNAL_KEY),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["created"], true, "{body}");
    let id = body["project_id"].as_i64().expect("an integer id") as i32;

    // GET /project/{id}: the owner sees the created project.
    let client = reqwest::Client::new();
    let auth = format!("Bearer {}", common::USER_A_TOKEN);
    let resp = client
        .get(format!("{}/project/{}", app.address, id))
        .header("Authorization", &auth)
        .send()
        .await
        .expect("get by id");
    assert_eq!(resp.status().as_u16(), 200);
    let got: Value = resp.json().await.expect("json");
    assert_eq!(got["item"]["id"], id, "{got}");

    // GET /project: it is in the owner's list.
    let resp = client
        .get(format!("{}/project", app.address))
        .header("Authorization", &auth)
        .send()
        .await
        .expect("get list");
    assert_eq!(resp.status().as_u16(), 200);
    let listed: Value = resp.json().await.expect("json");
    let list = listed["list"].as_array().expect("a list");
    assert!(
        list.iter().any(|item| item["id"] == id),
        "created project missing from the list: {listed}"
    );

    // The payload: request_json.custom carries what the builder hydrates
    // from, metadata is the re-serialised form the project creation route
    // stores.
    let (request_json, metadata): (Value, Value) =
        sqlx::query_as("SELECT request_json, metadata FROM project WHERE id = $1")
            .bind(id)
            .fetch_one(&app.db_pool)
            .await
            .expect("row");
    assert_eq!(request_json["custom"]["project_name"], "example-co");
    assert_eq!(request_json["custom"]["custom_stack_code"], "example-co");
    assert_eq!(request_json["custom"]["project_git_url"], REPO_URL);
    assert_eq!(request_json["custom"]["web"], json!([]));
    assert_eq!(request_json["custom"]["service"], json!([]));
    assert_eq!(request_json["custom"]["feature"], json!([]));

    let expected_metadata = serde_json::to_value(stacker::forms::project::ProjectForm {
        custom: stacker::forms::project::Custom {
            web: Vec::new(),
            custom_stack_code: "example-co".to_string(),
            project_git_url: Some(REPO_URL.to_string()),
            project_name: Some("example-co".to_string()),
            ..Default::default()
        },
    })
    .expect("serialise");
    assert_eq!(metadata, expected_metadata);
}

#[tokio::test]
async fn missing_or_unparsable_parameters_are_rejected() {
    let Some(app) = common::spawn_app().await else {
        return;
    };
    common::set_test_internal_key();
    for body in [
        json!({"repo": REPO_QUERY}),
        json!({"repo": REPO_QUERY, "user_id": ""}),
        json!({"user_id": "alice"}),
        json!({"user_id": "alice", "repo": ""}),
        json!({"user_id": "alice", "repo": "info@example.com"}),
        json!({"user_id": "alice", "repo": "https://gitlab.com/acme/example-co"}),
        json!({"user_id": "alice", "repo": "acme/example-co/tree/main"}),
    ] {
        let (status, resp) =
            post(&app.address, body.clone(), Some(common::TEST_INTERNAL_KEY)).await;
        assert_eq!(status, 400, "{body}: {resp}");
        assert_keys(&resp, &["error"]);
        assert!(resp["error"].is_string(), "{body}: {resp}");
    }
    assert_eq!(project_count(&app.db_pool, "alice").await, 0);
}
