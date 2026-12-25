//! The plan's numeric deploy budget, as the User Service reports it. The
//! contract is pinned in
//! tests/contracts/plan-numeric-limits.contract.json: `user.deployments_left`
//! from `/oauth_server/api/me` is the ready counter, and
//! `entitlements.deployment_limit` from `/plans/info` is the limit value
//! Stacker compares its own deployment-row count against. Apps-per-deployment
//! and storage have no numeric source in the payload and stay out of scope
//! (TODO in the contract).

use serde_json::Value;
use stacker::connectors::user_service::plan::{
    deployments_left_count, plan_deployment_limit, UserServiceMePlanResponse,
};

fn contract() -> Value {
    serde_json::from_str(include_str!("contracts/plan-numeric-limits.contract.json"))
        .expect("contract JSON")
}

#[test]
fn the_me_counter_parses_to_a_number_or_no_counter() {
    let me = contract()["me_payload"].clone();
    let parsed: UserServiceMePlanResponse =
        serde_json::from_value(me).expect("me payload deserializes");
    assert_eq!(
        parsed.user.numeric_deployments_left(),
        Some(0),
        "an exhausted counter is 0"
    );

    // null is a plan without a deployment counter (unlimited) - not a zero.
    assert_eq!(deployments_left_count(None), None);
    assert_eq!(deployments_left_count(Some(&Value::Null)), None);
    assert_eq!(deployments_left_count(Some(&Value::from(3))), Some(3));
    assert_eq!(
        deployments_left_count(Some(&Value::from("3"))),
        Some(3),
        "a numeric string counts too"
    );
}

#[test]
fn the_catalog_limit_parses_per_plan_code() {
    let catalog = contract()["plans_info_payload"].clone();
    assert_eq!(
        plan_deployment_limit(&catalog, "plan-free-periodically").expect("catalog parses"),
        Some(3),
        "the free plan's entitlements carry the limit"
    );
    assert!(
        plan_deployment_limit(&catalog, "plan-plus-monthly").is_err(),
        "a plan code the catalog does not list is a contract error (fail closed), not 'unlimited'"
    );

    // An entry whose entitlements say null is unlimited, distinct from absent.
    let unlimited = serde_json::json!({
        "success": true,
        "plans": {
            "month": [{ "code": "plan-plus-monthly",
                        "entitlements": { "deployment_limit": null } }],
            "year": [],
            "free": []
        }
    });
    assert_eq!(
        plan_deployment_limit(&unlimited, "plan-plus-monthly").expect("catalog parses"),
        None
    );
}
