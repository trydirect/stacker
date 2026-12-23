//! G12: a user edit of a server must not erase its provider identity.
//!
//! `PUT /server/{id}` rebuilds the row from the form, which carries no
//! provider field. The route must preserve `provider_server_id` (not
//! user-settable, like `key_status`): losing it drops provider matching back
//! to name — exactly what G12 removes.

mod common;

use serde_json::json;

#[tokio::test]
async fn put_server_keeps_provider_server_id_on_name_change() {
    let app = common::spawn_app().await.expect("failed to start test app");
    let pool = &app.db_pool;

    let project_id = common::create_test_project(pool, common::USER_A_ID).await;
    let server_id =
        common::create_test_server(pool, common::USER_A_ID, project_id, "none", None).await;
    stacker::db::server::update_provider_server_id(pool, server_id, 424_242)
        .await
        .expect("store the provider id");

    let response = reqwest::Client::new()
        .put(format!("{}/server/{}", app.address, server_id))
        .bearer_auth("test-bearer-token")
        .json(&json!({ "name": "renamed-by-user" }))
        .send()
        .await
        .expect("PUT /server/{id} failed");

    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "the rename should be accepted"
    );

    let row = stacker::db::server::fetch(pool, server_id)
        .await
        .expect("fetch server")
        .expect("server row exists");

    assert_eq!(
        row.provider_server_id,
        Some(424_242),
        "a rename must not erase the provider identity"
    );
    assert_eq!(row.name.as_deref(), Some("renamed-by-user"));
}
