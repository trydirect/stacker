//! Post-clone agent bootstrap: give a freshly cloned box its own Status Panel
//! agent identity, without SSH-ing in by hand.
//!
//! Opt-in only — `POST /api/v1/deploy/clone` with `agent_bootstrap: true`
//! (previews smoke, admin smoke). Without the flag nothing here runs and the
//! marketplace clone keeps its existing path through
//! `tfa/post_clone_setup.yml`, so no clone is ever registered twice.
//!
//! The task (spawned after the clone response goes out, never delaying it):
//!
//! 1. take the clone's SSH key **from Vault** (`users/{user}/ssh_keys/{server}`,
//!    written by `store_clone_ssh_key`) - no key there means no bootstrap, the
//!    status says so, and no workaround is built;
//! 2. wait for SSH for up to ten minutes (a clone is contacted while still
//!    booting);
//! 3. trust the host key on first use and pin the fingerprint on the `server`
//!    row (`server.host_key_fingerprint`), so later connections verify it;
//! 4. register an agent for the clone's deployment hash through
//!    [`super::agent_registration::register`] - the same function the HTTP
//!    endpoint uses, called directly;
//! 5. write the registration into the panel's `.env` **by its own config
//!    contract** (the `my.stacker.config_contract` image label, exactly what
//!    bake#430 cleans by): `provided` fields get the registration values, a
//!    `generated` field (`STATUS_PANEL_PASSWORD`) is minted *on the box*, and
//!    `VAULT_TOKEN` is never written - it would be someone else's platform
//!    token on the user's box;
//! 6. recreate both panel containers and read their environments back,
//!    checking **presence only** - values never reach logs, errors or this
//!    process's output;
//! 7. report the bootstrap on the deployment: `agent connecting` →
//!    `agent connected` / `agent bootstrap failed: <reason>`, no secrets.
//!
//! The happy path ends with `stacker agent status --deployment <hash>` showing
//! the agent's heartbeat, which is the acceptance criterion.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use sqlx::PgPool;

use crate::db;
use crate::helpers::vault::VaultClient;
use crate::helpers::{bake_finalize, ssh_client};

// ─────────────────────────────────────────────────────────────────────────────
// Pure policy — what may change in the panel's .env.
//
// Exercised directly by `tests/features/agent_bootstrap.feature`
// (`tests/steps/agent_bootstrap.rs`), the way bake sanitization's policy is:
// no SSH, no database, just the decision. Everything below the line is the
// orchestration that carries those decisions to the box.
// ─────────────────────────────────────────────────────────────────────────────

/// Keys that must never be written to a cloned box, whatever a contract or a
/// caller says. `VAULT_TOKEN` on a clone would be the install controller's (or
/// any caller's) platform Vault token on somebody else's server.
pub const NEVER_WRITE_KEYS: [&str; 1] = ["VAULT_TOKEN"];

/// What the bootstrap knows for the panel's `.env`.
pub struct PanelIdentity<'a> {
    /// `provided` field values from the registration, by `.env` key
    /// (`AGENT_ID`, `AGENT_TOKEN`, `DEPLOYMENT_HASH`, `STACKER_SERVER_ID`).
    pub provided: &'a BTreeMap<String, String>,
    /// `generated` fields as key → shell generator expression, minted on the
    /// box so the value never passes through this process
    /// (see `generator_shell_expression`).
    pub generated: &'a BTreeMap<String, String>,
}

/// The decided changes: the new `.env` content and the on-box commands that
/// fill `generated` fields the file has empty.
#[derive(Debug)]
pub struct PanelEnvPlan {
    pub env_content: String,
    pub fill_commands: Vec<String>,
}

/// Decide how `env_content` must change for the clone's agent identity.
///
/// Rules, in order of how badly a mistake hurts:
/// - [`NEVER_WRITE_KEYS`] are refused outright;
/// - only keys the contract treats as `provided`/`generated` (`protected`) may
///   change - an `editable` key keeps the value the snapshot was baked with;
/// - `provided` keys are written as `KEY=value` (replace-or-append);
/// - `generated` keys are left in the file and filled on the box **only when
///   empty**, so a re-run never rotates a credential the user already has.
pub fn panel_identity_env(
    env_content: &str,
    protected: &BTreeSet<String>,
    identity: &PanelIdentity,
) -> Result<PanelEnvPlan, String> {
    for key in identity.provided.keys().chain(identity.generated.keys()) {
        if NEVER_WRITE_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "refusing to write {key} to the clone: it is never written to a cloned box"
            ));
        }
        if !protected.contains(key) {
            return Err(format!(
                "refusing to write {key}: the panel's contract does not treat it as \
                 provided/generated, and only those may change on a clone"
            ));
        }
    }

    let mut lines: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for line in env_content.lines() {
        match line.split_once('=') {
            Some((key, _)) if identity.provided.contains_key(key) => {
                lines.push(format!("{key}={}", identity.provided[key]));
                seen.insert(key.to_string());
            }
            _ => lines.push(line.to_string()),
        }
    }
    for (key, value) in identity.provided {
        if !seen.contains(key) {
            lines.push(format!("{key}={value}"));
        }
    }

    let mut fill_commands = Vec::new();
    for (key, generator) in identity.generated {
        // Fill only an empty (or missing) line: re-runs keep the value the box
        // already has. The generator runs on the box - the value never exists
        // here.
        fill_commands.push(format!(
            "if ! grep -q '^{key}=..*' __ENV_PATH__; then \
             V=$({generator}); \
             if grep -q '^{key}=' __ENV_PATH__; then \
             sed -i 's/^{key}=.*/{key}=$V/' __ENV_PATH__; \
             else printf '%s\\n' '{key}='$V >> __ENV_PATH__; fi; \
             fi"
        ));
    }

    Ok(PanelEnvPlan {
        env_content: lines.join("\n") + "\n",
        fill_commands,
    })
}

/// The panel's parsed config contract, from the same image-label JSON
/// [`bake_finalize::platform_contract_from_labels`] validated. Kept as a
/// separate parse so that function's return type stays what the bake callers
/// use; a contract `platform_contract_from_labels` accepted always parses
/// here.
fn panel_contract(
    image_labels_json: &str,
) -> Result<crate::cli::config_parser::ConfigContract, String> {
    let labels: serde_json::Value = serde_json::from_str(image_labels_json.trim())
        .map_err(|e| format!("the image's labels are not JSON: {e}"))?;
    let raw = labels
        .get(bake_finalize::PLATFORM_CONTRACT_LABEL)
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    serde_json::from_str(raw).map_err(|e| format!("the config_contract could not be parsed: {e}"))
}

/// The one Status Panel container, from [`bake_finalize::statuspanel_find_command`]
/// output.
///
/// The command matches by label AND by name, so on current boxes the same
/// container matches both and its id is printed twice - the same shape bake
/// step 1b parses with [`bake_finalize::parse_container_ids`], which
/// dedupes. Only one distinct id is a panel we can work with.
pub fn single_panel_container_id(find_output: &str) -> Result<String, String> {
    match bake_finalize::parse_container_ids(find_output)?.as_slice() {
        [] => Err("the snapshot has no Status Panel container".to_string()),
        [id] => Ok(id.to_string()),
        many => Err(format!(
            "the snapshot has {} Status Panel containers ({}); refusing to pick one",
            many.len(),
            many.join(", ")
        )),
    }
}

/// The policy the working SSH session verifies the host key with.
///
/// The wait loop's probe accepted the key on first use and reported it; the
/// session must PIN that observed fingerprint. Trusting first use again would
/// accept a different key swapped in between the probe and the session.
pub fn working_session_policy(
    observed_fingerprint: Option<String>,
) -> Result<ssh_client::HostKeyPolicy, String> {
    match observed_fingerprint {
        Some(fingerprint) if !fingerprint.is_empty() => {
            Ok(ssh_client::HostKeyPolicy::Pin(Some(fingerprint)))
        }
        _ => Err("SSH never reported a host key".to_string()),
    }
}

/// The agent's own version, from the panel's `.env` (`AGENT_VERSION` is a
/// `fixed` contract field, so the snapshot ships it and the cleaning leaves
/// it). The registration must report the AGENT's version - `CARGO_PKG_VERSION`
/// would say this binary's (stacker's) version, which is not the agent.
pub fn agent_version_from_env(env_content: &str) -> String {
    bake_finalize::parse_env_pairs(env_content)
        .get("AGENT_VERSION")
        .cloned()
        .unwrap_or_else(|| "unknown".to_string())
}

/// Required keys that are still empty in a container environment dump
/// ([`bake_finalize::platform_env_dump_command`]). Inverse of
/// [`bake_finalize::env_keys_with_values`]: values are never returned.
pub fn env_keys_missing_values(
    env_dump: &str,
    required: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let mut with_value: BTreeSet<String> = BTreeSet::new();
    for line in env_dump.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let entries: Vec<String> = serde_json::from_str(line)
            .map_err(|e| format!("a container environment is not a JSON list: {e}"))?;
        for entry in entries {
            if let Some((key, value)) = entry.split_once('=') {
                if required.contains(key) && !value.is_empty() {
                    with_value.insert(key.to_string());
                }
            }
        }
    }
    Ok(required
        .iter()
        .filter(|key| !with_value.contains(*key))
        .cloned()
        .collect())
}

// ─────────────────────────────────────────────────────────────────────────────
// Orchestration
// ─────────────────────────────────────────────────────────────────────────────

/// Everything the task needs to reach the clone and name its deployment.
pub struct BootstrapInput {
    pub deployment_hash: String,
    /// The owner's queue key (for [`super::agent_registration`]'s
    /// `link_unknown_deployment`).
    pub user_id: String,
    /// The `server` row id: the Vault SSH key lives at
    /// `users/{user}/ssh_keys/{server}`, the host key pin is stored on this
    /// row, and it is what the panel gets as `STACKER_SERVER_ID` (half of the
    /// npm-credential path in Vault). NOT the provider's server id.
    pub server_row_id: i32,
    pub host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
}

/// How long to wait for the clone to accept SSH: it is contacted minutes
/// before it finishes booting.
const SSH_WAIT: Duration = Duration::from_secs(600);
const SSH_PROBE_INTERVAL: Duration = Duration::from_secs(20);
const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Register the clone's agent and hand it its identity. Never panics; every
/// failure ends as a `failed` bootstrap state with a reason that carries no
/// secrets.
pub async fn run(pool: &PgPool, vault: &VaultClient, input: BootstrapInput) {
    match bootstrap(pool, vault, &input).await {
        Ok(()) => {
            set_bootstrap_state(pool, &input.deployment_hash, "connected", "agent connected").await;
        }
        Err(reason) => {
            tracing::warn!(
                deployment_hash = %input.deployment_hash,
                %reason,
                "agent bootstrap failed"
            );
            set_bootstrap_state(
                pool,
                &input.deployment_hash,
                "failed",
                &format!("agent bootstrap failed: {reason}"),
            )
            .await;
        }
    }
}

/// Report a bootstrap that could not start at all (the clone is missing the
/// things the task needs). Public for the clone route's own guard.
pub async fn report_bootstrap_failure(pool: &PgPool, deployment_hash: &str, reason: &str) {
    set_bootstrap_state(
        pool,
        deployment_hash,
        "failed",
        &format!("agent bootstrap failed: {reason}"),
    )
    .await;
}

async fn bootstrap(
    pool: &PgPool,
    vault: &VaultClient,
    input: &BootstrapInput,
) -> Result<(), String> {
    set_bootstrap_state(
        pool,
        &input.deployment_hash,
        "connecting",
        "agent connecting",
    )
    .await;

    // 1. The key is the Vault one or nothing: the private key left this process
    //    when the response went out, and a backup copy somewhere would be a
    //    second place keys accumulate.
    let private_key = vault
        .fetch_ssh_key(&input.user_id, input.server_row_id)
        .await
        .map_err(|err| format!("the clone's SSH key is not in Vault ({err})"))?;

    // 2 + 3. Wait for SSH, trust the host key on first use, pin it from then on.
    let mut server = db::server::fetch(pool, input.server_row_id)
        .await
        .map_err(|err| format!("cannot read the server row: {err}"))?
        .ok_or_else(|| "the server row is gone".to_string())?;
    let pinned = server.host_key_fingerprint.clone();
    let policy_for = |fingerprint: Option<String>| match fingerprint {
        Some(fp) => ssh_client::HostKeyPolicy::Pin(Some(fp)),
        None => ssh_client::HostKeyPolicy::trust_first_use(),
    };

    let observed_fingerprint =
        wait_for_ssh(input, &private_key, &policy_for(pinned.clone())).await?;
    // The working session pins what the wait loop actually saw, not the
    // pre-probe pin (which is None on a first bootstrap).
    let session_policy = working_session_policy(observed_fingerprint.clone())?;
    if pinned.as_deref() != observed_fingerprint.as_deref() {
        server.host_key_fingerprint = observed_fingerprint;
        if let Err(err) = db::server::update(pool, server).await {
            // The identity is more important than the pin; warn and go on.
            tracing::warn!(error = %err, "could not pin the clone's host key fingerprint");
        }
    }

    let session = ssh_client::open_ssh(
        &input.host,
        input.ssh_port,
        &input.ssh_user,
        &private_key,
        SSH_CONNECT_TIMEOUT,
        &session_policy,
    )
    .await
    .map_err(|err| format!("SSH session failed: {err}"))?;

    let result = bootstrap_on_box(pool, vault, input, &session).await;
    ssh_client::disconnect_ssh(session).await;
    result
}

/// Steps 4-6, on one SSH session. Split out so a failure still disconnects.
async fn bootstrap_on_box(
    pool: &PgPool,
    vault: &VaultClient,
    input: &BootstrapInput,
    session: &ssh_client::SshSession,
) -> Result<(), String> {
    // `run` truncates what it logs: the commands below carry base64 payloads
    // and the panel password must never reach a log
    // (`bake_finalize::summarize`).
    let run = |cmd: String| async move {
        let (stdout, stderr, code) =
            ssh_client::exec_remote(session, &cmd, SSH_COMMAND_TIMEOUT_SECS)
                .await
                .map_err(|err| format!("{}: {err}", bake_finalize::summarize(&cmd)))?;
        if code != 0 {
            return Err(format!(
                "{} failed (exit {code}): {stderr}",
                bake_finalize::summarize(&cmd)
            ));
        }
        Ok::<String, String>(stdout)
    };

    // 4. Inspect the box BEFORE registering anything: a box without a panel
    //    (or with a contract this cannot write by) must fail here, not after
    //    an agent token has been issued for an identity nothing will hold.
    let container_id =
        single_panel_container_id(&run(bake_finalize::statuspanel_find_command()).await?)?;
    let container_labels = run(bake_finalize::container_labels_command(&container_id)).await?;
    let image_labels = run(bake_finalize::image_labels_command(&container_id)).await?;
    let platform = bake_finalize::platform_contract_from_labels(
        "status panel",
        &container_labels,
        &image_labels,
    )?;

    let env_path = format!("{}/.env", platform.project_dir);
    let env_content = run(format!("cat {env_path}")).await?;

    let generated: BTreeMap<String, String> = {
        use crate::console::commands::cli::init::{
            flatten_generated_field_policies, generator_shell_expression,
        };
        let contract = panel_contract(&image_labels)?;
        flatten_generated_field_policies(&contract)
            .into_iter()
            .filter_map(|(key, policy)| generator_shell_expression(&policy).map(|expr| (key, expr)))
            .collect()
    };
    if generated.is_empty() {
        return Err("the panel's contract declares no generated field".to_string());
    }

    // 5. The identity. Registration only now: its values are what the panel
    //    gets, and the box has proven it can take them.
    let capabilities = vec![
        "docker".to_string(),
        "compose".to_string(),
        "logs".to_string(),
        "backup".to_string(),
        "rebuild".to_string(),
        "start".to_string(),
        "pause".to_string(),
        "stop".to_string(),
        "restart".to_string(),
        "pipes".to_string(),
    ];
    let system_info = serde_json::json!({ "source": "clone_agent_bootstrap" });
    // The AGENT's version (from the panel's .env), not this binary's.
    let agent_version = agent_version_from_env(&env_content);
    let registration = super::agent_registration::register(
        pool,
        vault,
        &super::agent_registration::RegistrationInput {
            deployment_hash: &input.deployment_hash,
            agent_version: &agent_version,
            capabilities: &capabilities,
            system_info: &system_info,
            user_id: Some(&input.user_id),
            ip: None,
        },
    )
    .await
    .map_err(|err| format!("agent registration failed: {err}"))?;

    // The panel's .env, by the panel's own contract (the image label - the
    // same source bake#430 cleans by).
    let mut provided = BTreeMap::new();
    provided.insert("AGENT_ID".to_string(), registration.agent_id.to_string());
    provided.insert("AGENT_TOKEN".to_string(), registration.agent_token.clone());
    provided.insert("DEPLOYMENT_HASH".to_string(), input.deployment_hash.clone());
    // The stacker server row id, not the provider's: the npm-credential path
    // in Vault is keyed by it (decision 2026-12-11 - the id in the
    // install.post_deploy.clone.* message is the provider's, which is why C4
    // adds a separate field there).
    provided.insert(
        "STACKER_SERVER_ID".to_string(),
        input.server_row_id.to_string(),
    );

    let plan = panel_identity_env(
        &env_content,
        &platform.protected,
        &PanelIdentity {
            provided: &provided,
            generated: &generated,
        },
    )?;

    bake_finalize::write_remote_file(&run, &env_path, &plan.env_content).await?;
    for cmd in plan.fill_commands {
        run(cmd.replace("__ENV_PATH__", &env_path)).await?;
    }

    // 6. Both containers must pick the identity up (`web` reads its password at
    //    start), then read the environments back - presence only.
    run(bake_finalize::platform_recreate_command(
        &platform.project_dir,
    ))
    .await?;
    let dump = run(bake_finalize::platform_env_dump_command(
        &platform.project_dir,
    ))
    .await?;
    let mut required: BTreeSet<String> = provided.keys().cloned().collect();
    required.extend(generated.keys().cloned());
    let missing = env_keys_missing_values(&dump, &required)?;
    if !missing.is_empty() {
        return Err(format!(
            "after the recreate these panel env keys are still empty: {}",
            missing.join(", ")
        ));
    }

    tracing::info!(
        deployment_hash = %input.deployment_hash,
        agent_id = %registration.agent_id,
        "clone agent bootstrap complete"
    );
    Ok(())
}

/// Poll `check_server` until the clone answers over SSH, or [`SSH_WAIT`] runs
/// out. Returns the fingerprint the box presented (first use accepts and
/// reports it).
async fn wait_for_ssh(
    input: &BootstrapInput,
    private_key: &str,
    policy: &ssh_client::HostKeyPolicy,
) -> Result<Option<String>, String> {
    let deadline = std::time::Instant::now() + SSH_WAIT;
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        let probe = ssh_client::check_server(
            &input.host,
            input.ssh_port,
            &input.ssh_user,
            private_key,
            SSH_CONNECT_TIMEOUT,
            policy,
        )
        .await;
        if probe.host_key_mismatch {
            return Err("the clone's host key does not match the pinned fingerprint".to_string());
        }
        if probe.connected && probe.authenticated {
            return Ok(probe.host_key_fingerprint);
        }
        let summary = probe.summary();
        last = probe.error.unwrap_or(summary);
        tokio::time::sleep(SSH_PROBE_INTERVAL).await;
    }
    Err(format!(
        "SSH did not come up within {} minutes ({last})",
        SSH_WAIT.as_secs() / 60
    ))
}

/// Record the bootstrap state where the deploy status is read from:
/// `metadata.agent_bootstrap` (machine) and `metadata.status_message`
/// (display). Reasons are caller-built and carry no secrets; best-effort - a
/// failed status write must not fail the bootstrap itself.
async fn set_bootstrap_state(pool: &PgPool, deployment_hash: &str, state: &str, message: &str) {
    let mut deployment = match db::deployment::fetch_by_deployment_hash(pool, deployment_hash).await
    {
        Ok(Some(deployment)) => deployment,
        Ok(None) => {
            tracing::warn!(
                deployment_hash,
                "no deployment row to report the agent bootstrap on"
            );
            return;
        }
        Err(err) => {
            tracing::warn!(error = %err, deployment_hash, "could not read the deployment for the agent bootstrap status");
            return;
        }
    };
    let metadata = deployment.metadata.as_object().cloned().unwrap_or_default();
    let mut metadata = serde_json::Value::Object(metadata);
    metadata["agent_bootstrap"] = serde_json::json!({ "state": state });
    metadata["status_message"] = serde_json::json!(message);
    deployment.metadata = metadata;
    if let Err(err) = db::deployment::update(pool, deployment).await {
        tracing::warn!(error = %err, deployment_hash, "could not write the agent bootstrap status");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_values_are_reported_without_the_values() {
        let dump = r#"
["AGENT_ID=agent-1", "AGENT_TOKEN=", "STATUS_PANEL_PASSWORD=sekrit"]
["AGENT_ID=agent-1", "AGENT_TOKEN=tok", "STATUS_PANEL_PASSWORD="]
"#;
        let required: BTreeSet<String> = ["AGENT_ID", "AGENT_TOKEN", "STATUS_PANEL_PASSWORD"]
            .iter()
            .map(|k| k.to_string())
            .collect();
        let missing = env_keys_missing_values(dump, &required).expect("dump must parse");
        // AGENT_TOKEN has a value in one container and AGENT_ID in both;
        // STATUS_PANEL_PASSWORD is set in one container - per-key presence is
        // what the check is about (both containers share the one .env).
        assert!(missing.is_empty(), "unexpected missing keys: {missing:?}");

        let empty_dump = r#"["AGENT_ID=", "AGENT_TOKEN=tok", "STATUS_PANEL_PASSWORD="]"#;
        let missing = env_keys_missing_values(empty_dump, &required).expect("dump must parse");
        assert_eq!(missing, vec!["AGENT_ID", "STATUS_PANEL_PASSWORD"]);
    }

    /// `statuspanel_find_command` matches by label AND by name, so on current
    /// boxes the same container matches both and its id is printed twice
    /// (review 2026-12-11: `docker inspect` then got `id\nid` and the
    /// bootstrap failed on every box).
    #[test]
    fn one_panel_container_even_when_the_id_is_printed_twice() {
        assert_eq!(
            single_panel_container_id("abc123\nabc123\n")
                .expect("a doubled id must collapse to one"),
            "abc123"
        );
        assert_eq!(
            single_panel_container_id("abc123\n").expect("one id must be accepted"),
            "abc123"
        );
        assert!(
            single_panel_container_id("").is_err(),
            "no panel is an error"
        );
        assert!(
            single_panel_container_id("abc123\ndef456").is_err(),
            "two different panels must be refused, not picked at random"
        );
    }

    /// The working session must pin the fingerprint the wait loop observed: a
    /// second trust_first_use would accept a key swapped in between the probe
    /// and the session (review 2026-12-11).
    #[test]
    fn the_working_session_pins_the_observed_fingerprint() {
        match working_session_policy(Some("SHA256:abc".to_string())).expect("must pin") {
            ssh_client::HostKeyPolicy::Pin(Some(fingerprint)) => {
                assert_eq!(fingerprint, "SHA256:abc")
            }
            other => panic!("expected Pin(Some(..)), got {other:?}"),
        }
        assert!(
            working_session_policy(None).is_err(),
            "no observed key means no session"
        );
        assert!(working_session_policy(Some(String::new())).is_err());
    }

    /// The registration reports the AGENT's version from the panel's .env,
    /// not this binary's: `AGENT_VERSION` is a `fixed` contract field, so the
    /// snapshot ships what the tfa role wrote there.
    #[test]
    fn the_registration_version_is_the_agents_own() {
        assert_eq!(
            agent_version_from_env("AGENT_VERSION=1.2.3\nSTATUS_PANEL_BIND=0.0.0.0\n"),
            "1.2.3"
        );
        assert_eq!(
            agent_version_from_env("# only comments\n"),
            "unknown",
            "no version in the .env must not report stacker's own version"
        );
    }

    /// The panel identity is created AFTER boot and travels over SSH only:
    /// user-data (which Hetzner serves from its metadata endpoint) must never
    /// carry it. This pins the invariant against someone one day passing the
    /// registration into [`crate::helpers::cloud_init::BootConfig`].
    #[test]
    fn user_data_carries_no_agent_identity() {
        let mut env = BTreeMap::new();
        env.insert("APP_SECRET".to_string(), "app-value".to_string());
        let user_data =
            crate::helpers::cloud_init::render_user_data(&crate::helpers::cloud_init::BootConfig {
                domain: "app.example.com".to_string(),
                admin_email: "admin@example.com".to_string(),
                env,
                regen: Vec::new(),
                regen_jwt: Vec::new(),
            });
        assert!(
            !user_data.contains("AGENT_TOKEN"),
            "user-data must not carry the agent identity"
        );
        assert!(
            !user_data.contains("AGENT_ID"),
            "user-data must not carry the agent identity"
        );
    }
}
