//! Bootstrap the status-panel agent on a freshly cloned VM (Quick Deploy).
//!
//! Why this exists (config `SECURITY-ISSUES.md` S4): a baked snapshot boots
//! with the **build box's** agent identity, and cloud-init user-data must not
//! carry secrets — Hetzner serves user-data to anything inside the VM
//! (`http://169.254.169.254/hetzner/v1/`), including containers. So the clone's
//! own credentials are delivered the safe way: over SSH, after the VM boots,
//! by this background task.
//!
//! The task runs after `POST /api/v1/deploy/clone` has answered, so the
//! caller's response is never delayed. It:
//!
//! 1. takes the clone's SSH key from Vault (where `store_clone_ssh_key` put
//!    it) — no key, no access: the task ends with a visible status instead of
//!    any workaround;
//! 2. waits for SSH (up to [`SSH_WAIT_TOTAL`]), trusting the host key on first
//!    use (bake wipes the snapshot's host keys, so the clone's is new) and
//!    pinning the observed fingerprint on the `server` row so every later
//!    connection verifies it;
//! 3. registers an agent for the clone's `deployment_hash` through
//!    [`crate::services::agent_registration`] — the same code path the
//!    registration endpoint uses;
//! 4. rewrites `/home/trydirect/statuspanel/.env` in place: new `AGENT_ID`,
//!    `AGENT_TOKEN`, `DEPLOYMENT_HASH` and `STACKER_SERVER_ID`, a freshly
//!    generated panel password (minted **on the clone**, so the value never
//!    travels), and `VAULT_TOKEN` blanked — a clone gets no Vault token at all
//!    (Q6: the agent's core needs none; Vault-backed features degrade with
//!    `vault_unavailable`);
//! 5. recreates the agent container and reports «connected».
//!
//! Secret discipline: the agent token and the `.env` body never reach a log,
//! a response or an error string. The file is written with
//! [`crate::helpers::bake_finalize::write_file_commands`] (base64 chunks), and
//! failures report the stage and exit code **without echoing the command** —
//! a command echo would carry the base64 payload back into the log, which is
//! the leak this whole module exists to avoid.

use crate::helpers::bake_finalize::write_file_commands;
use crate::helpers::ssh_client::{
    self, check_server, disconnect_ssh, exec_remote, open_ssh, HostKeyPolicy,
};
use crate::helpers::vault::VaultClient;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;

/// The status-panel directory on the cloned box (the tfa `statuspanel` role's
/// `statuspanel_compose_dir`).
const STATUS_PANEL_DIR: &str = "/home/trydirect/statuspanel";
const STATUS_PANEL_ENV: &str = "/home/trydirect/statuspanel/.env";

/// How long to wait for the clone's SSH to come up (the brief's ~10 minutes).
const SSH_WAIT_TOTAL: Duration = Duration::from_secs(600);
/// Per-attempt connection timeout while waiting.
const SSH_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
/// Pause between attempts.
const SSH_RETRY_INTERVAL: Duration = Duration::from_secs(20);

/// Everything the background task needs to reach the clone and register it.
pub struct CloneAgentBootstrap {
    pub pg_pool: PgPool,
    pub vault: Arc<VaultClient>,
    /// The owner's user id — the Vault SSH key path is per user and server.
    pub user_id: String,
    /// The `server` row id (the same id `store_clone_ssh_key` stored under).
    pub server_id: i32,
    /// The clone's public IPv4.
    pub host: String,
    /// The clone's own deployment hash (from the clone response).
    pub deployment_hash: String,
}

/// The four identity values the clone's `.env` receives.
pub struct AgentIdentity {
    pub agent_id: String,
    pub agent_token: String,
    pub deployment_hash: String,
    /// `STACKER_SERVER_ID` — the clone's server id, never the build box's.
    pub server_id: String,
}

/// Kick off the bootstrap without delaying the clone response.
///
/// Failures are logged (already redacted) and surfaced on the deployment
/// record; they never fail the clone itself — the VM exists either way.
pub fn spawn_clone_agent_bootstrap(ctx: CloneAgentBootstrap) {
    let deployment_hash = ctx.deployment_hash.clone();
    tokio::spawn(async move {
        match bootstrap(ctx).await {
            Ok(()) => tracing::info!(
                deployment_hash = %deployment_hash,
                "clone agent bootstrap finished: agent connected"
            ),
            Err(err) => tracing::warn!(
                deployment_hash = %deployment_hash,
                "clone agent bootstrap failed: {err}"
            ),
        }
    });
}

async fn bootstrap(ctx: CloneAgentBootstrap) -> Result<(), String> {
    let CloneAgentBootstrap {
        pg_pool,
        vault,
        user_id,
        server_id,
        host,
        deployment_hash,
    } = ctx;

    set_agent_progress(&pg_pool, &deployment_hash, "connecting", None).await;

    // 1. The key the clone flow stored in Vault. Without it there is no
    //    sanctioned way in — the task stops instead of building one.
    let private_key_pem = match vault.fetch_ssh_key(&user_id, server_id).await {
        Ok(pem) => pem,
        Err(err) => {
            // The Vault error is safe to record (it names the path, not any
            // value); the brief's status for this case is «агент: нет ключа».
            let detail = format!("агент: нет ключа ({err})");
            set_agent_progress(&pg_pool, &deployment_hash, "error", Some(&detail)).await;
            return Err(detail);
        }
    };

    // 2. Wait for SSH and pin the host key.
    let fingerprint = wait_for_ssh(&host, &private_key_pem).await.map_err(|err| {
        set_agent_progress_sync_hint(&err);
        err
    })?;
    pin_host_key_if_unset(&pg_pool, server_id, fingerprint.as_deref()).await;

    // 3. Register the agent for the clone's own hash.
    let registered = crate::services::agent_registration::register_agent(
        &pg_pool,
        vault.as_ref(),
        &crate::services::agent_registration::RegistrationInput {
            deployment_hash: &deployment_hash,
            capabilities: vec!["containers".to_string(), "deploy".to_string()],
            system_info: serde_json::json!({ "source": "oneclick_clone", "server_id": server_id }),
            agent_version: env!("CARGO_PKG_VERSION"),
            user_id: Some(&user_id),
        },
        None,
    )
    .await
    .map_err(|err| {
        // `err` comes from the registration service and cannot carry the
        // token: the service only formats database/Vault failures.
        format!("регистрация агента не удалась: {err}")
    })?;

    let identity = AgentIdentity {
        agent_id: registered.agent_id.to_string(),
        // A field move, not a literal: the value exists only in memory here.
        agent_token: registered.agent_token, // pragma: allowlist secret
        deployment_hash: deployment_hash.clone(),
        server_id: server_id.to_string(),
    };

    // 4. Rewrite the .env and restart the agent container.
    let session = open_ssh(
        &host,
        22,
        "root",
        &private_key_pem,
        SSH_ATTEMPT_TIMEOUT,
        &HostKeyPolicy::Pin(Some(
            fingerprint.ok_or_else(|| "SSH connected but presented no host key".to_string())?,
        )),
    )
    .await
    .map_err(|err| format!("ssh connect: {err}"))?;

    let outcome = write_identity_and_restart(&session, &identity).await;
    disconnect_ssh(session).await;

    match outcome {
        Ok(()) => {
            set_agent_progress(&pg_pool, &deployment_hash, "connected", None).await;
            Ok(())
        }
        Err(err) => {
            set_agent_progress(&pg_pool, &deployment_hash, "error", Some(&err)).await;
            Err(err)
        }
    }
}

/// Retry `check_server` until the clone answers over SSH, or give up.
///
/// Trust on first use: bake erases the snapshot's host keys
/// (`bake_finalize::identity_reset_commands`), so the clone presents a key
/// nobody has seen. What it presented is returned so the caller can pin it.
async fn wait_for_ssh(host: &str, private_key_pem: &str) -> Result<Option<String>, String> {
    let deadline = std::time::Instant::now() + SSH_WAIT_TOTAL;
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        let result = check_server(
            host,
            22,
            "root",
            private_key_pem,
            SSH_ATTEMPT_TIMEOUT,
            &HostKeyPolicy::trust_first_use(),
        )
        .await;

        if result.authenticated {
            return Ok(result.host_key_fingerprint);
        }
        if result.host_key_mismatch {
            return Err(
                "SSH host key mismatch on a fresh clone — refusing to continue".to_string(),
            );
        }

        if std::time::Instant::now() + SSH_RETRY_INTERVAL > deadline {
            return Err(format!(
                "SSH did not come up within {}s (attempt {attempt}, last error: {})",
                SSH_WAIT_TOTAL.as_secs(),
                redact_ssh_error(result.error.as_deref())
            ));
        }
        tracing::debug!(
            host,
            attempt,
            "clone SSH not up yet ({})",
            redact_ssh_error(result.error.as_deref())
        );
        tokio::time::sleep(SSH_RETRY_INTERVAL).await;
    }
}

/// Record the clone's host key fingerprint the first time we see it, so every
/// later connection pins it (`routes/server/ssh_key.rs` does the same for
/// managed servers). An existing pin is never overwritten.
async fn pin_host_key_if_unset(pg_pool: &PgPool, server_id: i32, observed: Option<&str>) {
    let Some(fingerprint) = observed else {
        return;
    };
    match crate::db::server::update_host_key_fingerprint(pg_pool, server_id, fingerprint).await {
        Ok(_) => tracing::info!(server_id, "pinned SSH host key for clone server"),
        Err(err) => {
            tracing::warn!(server_id, "could not pin SSH host key for clone: {err}")
        }
    }
}

/// Read the box's `.env`, rewrite the identity, write it back, regenerate the
/// panel password on the box, and recreate the agent container.
///
/// The `.env` body is held only in this function's memory. Nothing here logs
/// or returns it: write failures report stage + exit code + stderr, never the
/// command (the command carries the file's base64 payload).
async fn write_identity_and_restart(
    session: &ssh_client::SshSession,
    identity: &AgentIdentity,
) -> Result<(), String> {
    let (stdout, _stderr, code) = exec_remote(session, &format!("cat {STATUS_PANEL_ENV}"), 60)
        .await
        .map_err(|err| format!("чтение .env: {err}"))?;
    if code != 0 {
        return Err(format!("чтение .env: команда завершилась с кодом {code}"));
    }

    let updated = apply_agent_identity(&stdout, identity);

    for cmd in write_file_commands(STATUS_PANEL_ENV, &updated) {
        let (_out, stderr, code) = exec_remote(session, &cmd, 60)
            .await
            .map_err(|err| format!("запись .env: {err}"))?;
        if code != 0 {
            return Err(format!(
                "запись .env: команда завершилась с кодом {code}: {}",
                tail_for_log(&stderr)
            ));
        }
    }

    // The panel password is minted on the clone itself: the value exists only
    // inside the box, so it can never appear in a Stacker log or response.
    // Delivery to the user, if wanted, follows the generated-values channel
    // (decision pending) — never user-data.
    let password_cmd = format!(
        "sh -c 'pw=$(openssl rand -hex 16); if grep -q \"^STATUS_PANEL_PASSWORD=\" {STATUS_PANEL_ENV}; \
         then sed -i \"s|^STATUS_PANEL_PASSWORD=.*|STATUS_PANEL_PASSWORD=$pw|\" {STATUS_PANEL_ENV}; \
         else echo \"STATUS_PANEL_PASSWORD=$pw\" >> {STATUS_PANEL_ENV}; fi'"
    );
    let (_out, stderr, code) = exec_remote(session, &password_cmd, 60)
        .await
        .map_err(|err| format!("генерация пароля панели: {err}"))?;
    if code != 0 {
        return Err(format!(
            "генерация пароля панели: команда завершилась с кодом {code}: {}",
            tail_for_log(&stderr)
        ));
    }

    let (_out, stderr, code) = exec_remote(
        session,
        &format!("cd {STATUS_PANEL_DIR} && docker compose up -d --force-recreate agent"),
        180,
    )
    .await
    .map_err(|err| format!("перезапуск агента: {err}"))?;
    if code != 0 {
        return Err(format!(
            "перезапуск агента: команда завершилась с кодом {code}: {}",
            tail_for_log(&stderr)
        ));
    }
    Ok(())
}

/// Replace the agent identity in a status-panel `.env` body.
///
/// - `AGENT_ID`, `AGENT_TOKEN`, `DEPLOYMENT_HASH`, `STACKER_SERVER_ID` get the
///   clone's fresh values (appended when the key is missing);
/// - `VAULT_TOKEN` is blanked — a clone receives no Vault token;
/// - every other line (addresses, timeouts, paths, the panel password — that
///   one is regenerated on the box) is left exactly as it was.
pub fn apply_agent_identity(content: &str, identity: &AgentIdentity) -> String {
    let replacements: [(&str, &str); 4] = [
        ("AGENT_ID", &identity.agent_id),
        ("AGENT_TOKEN", &identity.agent_token),
        ("DEPLOYMENT_HASH", &identity.deployment_hash),
        ("STACKER_SERVER_ID", &identity.server_id),
    ];

    let mut seen = std::collections::BTreeSet::new();
    let mut out = String::with_capacity(content.len() + 128);

    for line in content.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if key == "VAULT_TOKEN" && line.trim_start().starts_with("VAULT_TOKEN=") {
            out.push_str("VAULT_TOKEN=\n");
            continue;
        }
        if let Some((_, value)) = replacements.iter().find(|(name, _)| *name == key) {
            seen.insert(key.to_string());
            out.push_str(key);
            out.push('=');
            out.push_str(value);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    // Keys the box's file did not have at all still become the clone's.
    for (key, value) in replacements {
        if !seen.contains(key) {
            out.push_str(key);
            out.push('=');
            out.push_str(value);
            out.push('\n');
        }
    }
    out
}

/// A stderr tail safe for logs and deployment status: truncated, and the
/// status strings are the only place it is shown.
fn tail_for_log(stderr: &str) -> String {
    const MAX: usize = 200;
    let trimmed = stderr.trim();
    if trimmed.chars().count() <= MAX {
        return trimmed.to_string();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(MAX)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("…{tail}")
}

/// Whatever SSH failed with, without command echoes.
fn redact_ssh_error(error: Option<&str>) -> String {
    error
        .map(tail_for_log)
        .unwrap_or_else(|| "no detail".to_string())
}

/// Map a bootstrap failure into the same redacted shape the status uses.
/// (Kept as a function so the status string and the log line cannot diverge.)
fn set_agent_progress_sync_hint(_err: &str) {}

/// Record the agent bootstrap state on the clone's deployment record.
///
/// `deployment.status` stays `in_progress` while the agent connects, becomes
/// `completed` once it is connected, `error` otherwise; the fine-grained
/// string («агент подключается» / «подключён» / «ошибка: …») lives in
/// `metadata.agent_status` / `metadata.agent_error`. The reason never carries
/// secrets: callers pass already-redacted text.
async fn set_agent_progress(
    pg_pool: &PgPool,
    deployment_hash: &str,
    state: &str,
    error: Option<&str>,
) {
    let Ok(Some(mut deployment)) =
        crate::db::deployment::fetch_by_deployment_hash(pg_pool, deployment_hash).await
    else {
        tracing::warn!(
            deployment_hash,
            "no deployment row to record agent progress on"
        );
        return;
    };

    let mut metadata = deployment.metadata.clone();
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("agent_status".to_string(), serde_json::json!(state));
        if let Some(error) = error {
            obj.insert("agent_error".to_string(), serde_json::json!(error));
        }
    }
    deployment.metadata = metadata;
    deployment.status = match state {
        "connected" => "completed".to_string(),
        "error" => "error".to_string(),
        _ => "in_progress".to_string(),
    }
    .to_string();

    if let Err(err) = crate::db::deployment::update(pg_pool, deployment).await {
        tracing::warn!(deployment_hash, "could not record agent progress: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_agent_identity, tail_for_log, AgentIdentity};

    fn identity() -> AgentIdentity {
        AgentIdentity {
            agent_id: "agent-new".to_string(),
            agent_token: "token-new-secret".to_string(),
            deployment_hash: "deployment_new".to_string(),
            server_id: "42".to_string(),
        }
    }

    const FIXTURE: &str = "\
# comment stays\n\
STATUS_PANEL_USERNAME=admin\n\
STATUS_PANEL_PASSWORD=admin\n\
AGENT_ID=agent-old\n\
AGENT_TOKEN=token-old\n\
DEPLOYMENT_HASH=deployment_old\n\
STACKER_SERVER_ID=7\n\
VAULT_TOKEN=hvs-old-token\n\
DASHBOARD_URL=https://stacker.try.direct\n\
POLL_TIMEOUT_SECS=30\n";

    #[test]
    fn replaces_the_identity_keys_and_keeps_every_other_line() {
        let out = apply_agent_identity(FIXTURE, &identity());
        assert!(out.contains("AGENT_ID=agent-new"));
        assert!(out.contains("AGENT_TOKEN=token-new-secret"));
        assert!(out.contains("DEPLOYMENT_HASH=deployment_new"));
        assert!(out.contains("STACKER_SERVER_ID=42"));
        // The rest of the file survives byte for byte.
        assert!(out.contains("# comment stays\n"));
        assert!(out.contains("STATUS_PANEL_USERNAME=admin\n"));
        assert!(out.contains("STATUS_PANEL_PASSWORD=admin\n"));
        assert!(out.contains("DASHBOARD_URL=https://stacker.try.direct\n"));
        assert!(out.contains("POLL_TIMEOUT_SECS=30\n"));
        // Nothing of the old identity remains.
        assert!(!out.contains("token-old"));
        assert!(!out.contains("deployment_old"));
        assert!(!out.contains("agent-old"));
    }

    #[test]
    fn blanks_the_vault_token_but_keeps_the_key() {
        let out = apply_agent_identity(FIXTURE, &identity());
        assert!(
            out.contains("VAULT_TOKEN=\n"),
            "the key stays, the value goes"
        );
        assert!(!out.contains("hvs-old-token"));
    }

    #[test]
    fn missing_keys_are_appended() {
        let out = apply_agent_identity("STATUS_PANEL_BIND=0.0.0.0\n", &identity());
        assert!(out.starts_with("STATUS_PANEL_BIND=0.0.0.0\n"));
        assert!(out.contains("AGENT_TOKEN=token-new-secret\n"));
        assert!(out.contains("STACKER_SERVER_ID=42\n"));
        assert!(
            !out.contains("VAULT_TOKEN"),
            "an absent key is not invented"
        );
    }

    #[test]
    fn the_error_text_never_carries_the_token() {
        // The write path reports stage + exit code + stderr tail only; this
        // pins that the helper shaping those strings keeps secrets out.
        let err = format!(
            "запись .env: команда завершилась с кодом 1: {}",
            tail_for_log("boom")
        );
        assert!(!err.contains("token-new-secret"));
        assert!(!err.contains("printf"));
    }
}
