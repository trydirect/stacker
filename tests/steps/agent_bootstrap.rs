//! Steps for `tests/features/agent_bootstrap.feature`.
//!
//! These exercise the pure policy that decides what the clone's agent identity
//! may change in the panel's `.env` — no SSH, no database. The SSH
//! orchestration around it (`services::agent_bootstrap::run`) needs a real
//! clone and is out of scope here; what is covered is the part where a mistake
//! writes the platform's Vault token onto a buyer's box or overwrites a value
//! the snapshot was baked with.

use cucumber::{given, then, when};
use std::collections::{BTreeMap, BTreeSet};

use super::StepWorld;
use stacker::services::agent_bootstrap::{panel_identity_env, PanelEnvPlan, PanelIdentity};

/// Scratch state for the agent-bootstrap scenarios.
#[derive(Debug, Default)]
pub struct BootstrapWorld {
    pub protected: BTreeSet<String>,
    pub env_content: String,
    pub provided: BTreeMap<String, String>,
    pub generated: BTreeMap<String, String>,
    pub plan: Option<PanelEnvPlan>,
    pub error: Option<String>,
}

// ─── Given ───────────────────────────────────────────────────────

#[given(regex = r#"^the panel contract declares "([^"]*)" as (provided|generated|editable)$"#)]
async fn given_contract_declares(world: &mut StepWorld, key: String, mutability: String) {
    if mutability != "editable" {
        world.agent_bootstrap.protected.insert(key);
    }
}

#[given(regex = r#"^the panel contract declares nothing$"#)]
async fn given_contract_empty(world: &mut StepWorld) {
    world.agent_bootstrap.protected.clear();
}

#[given(regex = r#"^the panel \.env contains:$"#)]
async fn given_env_contents(world: &mut StepWorld, step: &cucumber::gherkin::Step) {
    let body = step.docstring().cloned().unwrap_or_default();
    world.agent_bootstrap.env_content = format!("{}\n", body.trim_matches('\n'));
}

// ─── When ────────────────────────────────────────────────────────

#[when(regex = r#"^the clone's agent identity is applied with:$"#)]
async fn when_identity_applied(world: &mut StepWorld, step: &cucumber::gherkin::Step) {
    let table = step.table().expect("the step needs a data table");
    for row in table.rows.iter().skip(1) {
        world
            .agent_bootstrap
            .provided
            .insert(row[0].clone(), row[1].clone());
    }
    apply(world);
}

#[when(regex = r#"^the clone's agent identity is applied with no provided values$"#)]
async fn when_identity_applied_empty(world: &mut StepWorld) {
    apply(world);
}

fn apply(world: &mut StepWorld) {
    // A generated field the scenarios use gets the real generator shape: the
    // policy under test is "minted on the box", whatever the expression is.
    for key in ["STATUS_PANEL_PASSWORD"] {
        if world.agent_bootstrap.protected.contains(key) {
            world
                .agent_bootstrap
                .generated
                .entry(key.to_string())
                .or_insert_with(|| "openssl rand -hex 16".to_string());
        }
    }
    let scratch = &mut world.agent_bootstrap;
    match panel_identity_env(
        &scratch.env_content,
        &scratch.protected,
        &PanelIdentity {
            provided: &scratch.provided,
            generated: &scratch.generated,
        },
    ) {
        Ok(plan) => scratch.plan = Some(plan),
        Err(err) => scratch.error = Some(err),
    }
}

// ─── Then ────────────────────────────────────────────────────────

#[then(regex = r#"^the panel \.env has "([^"]*)" set to "([^"]*)"$"#)]
async fn then_env_has(world: &mut StepWorld, key: String, value: String) {
    let plan = world
        .agent_bootstrap
        .plan
        .as_ref()
        .expect("no plan was produced");
    assert!(
        plan.env_content
            .lines()
            .any(|line| line == &format!("{key}={value}")),
        "expected `{key}={value}` in:\n{}",
        plan.env_content
    );
}

#[then(regex = r#"^a fill command exists for "([^"]*)"$"#)]
async fn then_fill_exists(world: &mut StepWorld, key: String) {
    let plan = world
        .agent_bootstrap
        .plan
        .as_ref()
        .expect("no plan was produced");
    assert!(
        plan.fill_commands.iter().any(|cmd| cmd.contains(&key)),
        "no fill command for {key}: {:?}",
        plan.fill_commands
    );
}

#[then(regex = r#"^the fill command for "([^"]*)" fills only when empty$"#)]
async fn then_fill_only_when_empty(world: &mut StepWorld, key: String) {
    let plan = world
        .agent_bootstrap
        .plan
        .as_ref()
        .expect("no plan was produced");
    let command = plan
        .fill_commands
        .iter()
        .find(|cmd| cmd.contains(&key))
        .expect("no fill command for the key");
    assert!(
        command.contains(&format!("grep -q '^{key}=..*'")),
        "the fill command must skip a key that already has a value: {command}"
    );
}

#[then(regex = r#"^the write is refused$"#)]
async fn then_refused(world: &mut StepWorld) {
    assert!(
        world.agent_bootstrap.error.is_some(),
        "the write should have been refused, but a plan was produced: {:?}",
        world.agent_bootstrap.plan.as_ref().map(|p| &p.env_content)
    );
    assert!(world.agent_bootstrap.plan.is_none());
}

#[then(regex = r#"^the refusal names "([^"]*)" in its reason$"#)]
async fn then_refusal_names(world: &mut StepWorld, key: String) {
    let error = world
        .agent_bootstrap
        .error
        .as_ref()
        .expect("no refusal was recorded");
    assert!(
        error.contains(&key),
        "the refusal should name {key}: {error}"
    );
}
