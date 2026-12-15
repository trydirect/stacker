//! Shared deployment context resolution.
//!
//! Single source of truth for "where does this stack live?" — consumed by
//! `logs`, `status`, `agent`, `proxy`, `pipe`, and friends.
//!
//! Resolution order (facts beat declarations):
//! 1. Explicit `--deployment <HASH>` flag → `Remote(hash)`.
//! 2. `.stacker/active-target` → that target's context (written by
//!    `stacker target` and by `stacker deploy` — unless the deployment watch
//!    reported failure).
//! 3. Deployment locks: exactly one → adopt it (and self-heal
//!    `active-target`); more than one → ambiguous, the user must pick with
//!    `stacker target <local|cloud|server>`.
//! 4. `stacker.yml` `deploy.target` as a last resort.
//!
//! A local deployment never needs a deployment hash: it is inspected through
//! Docker directly. Only `Remote` contexts resolve a hash via the Stacker API.
//! Agent-mediated commands use [`resolve_agent_deployment_hash`], which never
//! gates on a local placement — a pinned `deploy.deployment_hash` stays
//! reachable even when the active target is `local`.
//!
//! The pinned `deploy.deployment_hash` is read from the raw `stacker.yml`
//! (no `${VAR}` substitution) so a missing env var can never hide it; a
//! `stacker.yml` that cannot be parsed is an error with the path and the
//! cause, never a silent fallthrough to the locks (BUGS.md #70). When the
//! pin wins over a lock that names a different deployment, that is said out
//! loud.

use std::path::Path;

use crate::cli::config_parser::{DeployTarget, StackerConfig};
use crate::cli::deployment_lock::{DeploymentLock, LockChoice};
use crate::cli::error::CliError;
use crate::cli::runtime::CliRuntime;

const DEFAULT_CONFIG_FILE: &str = "stacker.yml";

/// Error message shown when multiple deployment locks exist and no
/// `.stacker/active-target` disambiguates them. Matches the wording of
/// `stacker target` with no argument.
pub const AMBIGUOUS_TARGET_MESSAGE: &str =
    "No active target set. Use: stacker target <local|cloud|server>";

/// Error message shown when no deployment evidence exists at all.
const UNKNOWN_CONTEXT_MESSAGE: &str = "Cannot determine deployment context.\n\
     Use --deployment <HASH>, run `stacker target local` for local mode,\n\
     or run from a directory with a deployment lock or stacker.yml.";

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Placement — API-free classification of where the stack lives
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Where the stack currently lives, derived from lockfiles and config only.
///
/// `Unknown` means no evidence exists at all (no active-target, no lock, no
/// usable `stacker.yml`) — callers typically fall through to their natural
/// "No deployment found. Run 'stacker deploy' first." error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeploymentPlacement {
    /// Local Docker deployment (inspect via `docker compose`).
    Local,
    /// Remote deployment on target `cloud` or `server` (inspect via agent/API).
    Remote {
        /// The deploy target the remote stack lives on ("cloud" / "server").
        target: String,
    },
    /// No deployment evidence found.
    Unknown,
}

impl DeploymentPlacement {
    pub fn is_local(&self) -> bool {
        matches!(self, DeploymentPlacement::Local)
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, DeploymentPlacement::Remote { .. })
    }
}

/// List the deployment targets that have a lockfile in `.stacker/`.
///
/// Counts per-target locks AND the legacy `deployment.lock` (deduped by
/// target) — a mixed legacy + per-target state is genuinely ambiguous and
/// must not be silently collapsed into one.
fn locked_targets(project_dir: &Path) -> Result<Vec<String>, CliError> {
    let mut found = Vec::new();
    for target in ["cloud", "server", "local"] {
        if DeploymentLock::exists_for_target(project_dir, target) {
            found.push(target.to_string());
        }
    }
    if let Some(legacy) = DeploymentLock::load_legacy(project_dir, None)? {
        if !found.contains(&legacy.target) {
            found.push(legacy.target.clone());
        }
    }
    Ok(found)
}

fn placement_for_target(target: &str) -> DeploymentPlacement {
    if target == "local" {
        DeploymentPlacement::Local
    } else {
        DeploymentPlacement::Remote {
            target: target.to_string(),
        }
    }
}

/// Classify where the stack lives without contacting the Stacker API.
///
/// When exactly one deployment lock exists and no active target is set, the
/// lock is adopted and `.stacker/active-target` is written (best-effort
/// self-heal) so subsequent resolutions are unambiguous.
pub fn resolve_deploy_placement(project_dir: &Path) -> Result<DeploymentPlacement, CliError> {
    // 1. Explicit active target (set by `stacker target` / `stacker deploy` / `stacker init`).
    if let Some(target) = DeploymentLock::read_active_target(project_dir)? {
        return match target.as_str() {
            "local" => Ok(DeploymentPlacement::Local),
            "cloud" | "server" => Ok(DeploymentPlacement::Remote { target }),
            other => Err(CliError::ConfigValidation(format!(
                "Unknown active target '{}'. Use: local, cloud, or server.",
                other
            ))),
        };
    }

    // 2. Deployment locks are the facts on the ground.
    let locked = locked_targets(project_dir)?;
    match locked.len() {
        1 => {
            let target = locked[0].clone();
            // Self-heal: record the disambiguator so this branch never fires twice.
            let _ = DeploymentLock::write_active_target(project_dir, &target);
            Ok(placement_for_target(&target))
        }
        0 => {
            // 3. No locks — fall back to the declared target in stacker.yml.
            let config_path = project_dir.join(DEFAULT_CONFIG_FILE);
            if let Ok(config) = StackerConfig::from_file(&config_path)
                .and_then(|config| config.with_resolved_deploy_target(None))
            {
                return Ok(match config.deploy.target {
                    DeployTarget::Local => DeploymentPlacement::Local,
                    other => placement_for_target(&other.to_string()),
                });
            }
            Ok(DeploymentPlacement::Unknown)
        }
        _ => Err(CliError::ConfigValidation(format!(
            "{}\n\
             Multiple deployment locks found: {}.",
            AMBIGUOUS_TARGET_MESSAGE,
            locked.join(", ")
        ))),
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// DeploymentContext — placement + resolved deployment hash
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Deployment context resolved from CLI flags, active target, or lockfiles.
#[derive(Debug, Clone, PartialEq)]
pub enum DeploymentContext {
    /// Remote deployment identified by hash.
    Remote(String),
    /// Local mode — no deployment hash, operations run against local Docker.
    Local,
}

impl DeploymentContext {
    /// Returns `true` when in local mode.
    pub fn is_local(&self) -> bool {
        matches!(self, DeploymentContext::Local)
    }

    /// Returns the deployment hash if remote.
    pub fn hash(&self) -> Option<&str> {
        match self {
            DeploymentContext::Remote(h) => Some(h),
            DeploymentContext::Local => None,
        }
    }
}

/// Helper that prepends `[local] ` when in local mode.
pub fn mode_prefix(ctx_mode: &DeploymentContext) -> &'static str {
    match ctx_mode {
        DeploymentContext::Local => "\x1b[36m[local]\x1b[0m ",
        DeploymentContext::Remote(_) => "",
    }
}

/// Error shown when a remote-only command runs against a local deployment.
fn local_target_error() -> CliError {
    CliError::ConfigValidation(
        "This command requires a remote deployment, but the active target is 'local'.\n\
         Use --deployment <HASH>, or switch with: stacker target <cloud|server>"
            .to_string(),
    )
}

/// Pure decision step before any API lookup: explicit flag or
/// placement-derived context.
#[derive(Debug, Clone, PartialEq)]
enum ContextDecision {
    /// Resolved without touching the API.
    Resolved(DeploymentContext),
    /// Remote placement — the hash must be resolved via the Stacker API.
    NeedsRemoteHash(String),
}

fn decide_context(
    explicit: &Option<String>,
    project_dir: &Path,
) -> Result<ContextDecision, CliError> {
    // Explicit flag always wins.
    if let Some(hash) = explicit {
        if !hash.is_empty() {
            return Ok(ContextDecision::Resolved(DeploymentContext::Remote(
                hash.clone(),
            )));
        }
    }

    match resolve_deploy_placement(project_dir)? {
        DeploymentPlacement::Local => Ok(ContextDecision::Resolved(DeploymentContext::Local)),
        DeploymentPlacement::Remote { target } => Ok(ContextDecision::NeedsRemoteHash(target)),
        DeploymentPlacement::Unknown => Err(CliError::ConfigValidation(
            UNKNOWN_CONTEXT_MESSAGE.to_string(),
        )),
    }
}

/// Resolve the deployment context from an explicit hash flag, the active
/// target, deployment locks, or `stacker.yml`.
///
/// Resolution order:
/// 1. Explicit `--deployment` flag value → `Remote(hash)`
/// 2. Placement (`resolve_deploy_placement`): `Local` → `Local`;
///    `Remote` → resolve the deployment hash via the Stacker API.
pub fn resolve_deployment_context(
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<DeploymentContext, CliError> {
    let project_dir = std::env::current_dir().map_err(CliError::Io)?;
    resolve_deployment_context_at(&project_dir, explicit, ctx)
}

/// [`resolve_deployment_context`] with an explicit project directory.
pub fn resolve_deployment_context_at(
    project_dir: &Path,
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<DeploymentContext, CliError> {
    match decide_context(explicit, project_dir)? {
        ContextDecision::Resolved(context) => Ok(context),
        ContextDecision::NeedsRemoteHash(target) => Ok(DeploymentContext::Remote(
            resolve_remote_hash(project_dir, Some(&target), ctx)?,
        )),
    }
}

/// Resolve a deployment hash, erroring when the active context is local.
///
/// Same as [`resolve_deployment_context`] for remote deployments; a local
/// deployment has no hash by design. Used by `pipe` commands that require a
/// remote deployment.
pub fn resolve_deployment_hash(
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<String, CliError> {
    let project_dir = std::env::current_dir().map_err(CliError::Io)?;
    resolve_deployment_hash_at(&project_dir, explicit, ctx)
}

/// [`resolve_deployment_hash`] with an explicit project directory.
pub fn resolve_deployment_hash_at(
    project_dir: &Path,
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<String, CliError> {
    match decide_context(explicit, project_dir)? {
        ContextDecision::Resolved(DeploymentContext::Remote(hash)) => Ok(hash),
        ContextDecision::Resolved(DeploymentContext::Local) => Err(local_target_error()),
        ContextDecision::NeedsRemoteHash(target) => {
            resolve_remote_hash(project_dir, Some(&target), ctx)
        }
    }
}

/// Resolve a deployment hash for agent-mediated commands (`stacker agent *`,
/// single-service deploy, `monitor`).
///
/// These always talk to a remote agent, so — unlike
/// [`resolve_deployment_hash`] — a local placement never short-circuits: the
/// pinned `deploy.deployment_hash` (written by `stacker agent install`) and
/// the API hash chain stay reachable even when the active target is `local`.
pub fn resolve_agent_deployment_hash(
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<String, CliError> {
    let project_dir = std::env::current_dir().map_err(CliError::Io)?;
    resolve_agent_deployment_hash_at(&project_dir, explicit, ctx)
}

/// [`resolve_agent_deployment_hash`] with an explicit project directory.
pub fn resolve_agent_deployment_hash_at(
    project_dir: &Path,
    explicit: &Option<String>,
    ctx: &CliRuntime,
) -> Result<String, CliError> {
    if let Some(hash) = explicit {
        if !hash.is_empty() {
            return Ok(hash.clone());
        }
    }
    resolve_remote_hash(project_dir, None, ctx)
}

/// Best-effort local context probe used by pipe commands: `Some(Local)` when
/// the resolved placement is local and no explicit hash was requested,
/// `None` otherwise. Never contacts the API.
pub fn resolve_local_deployment_context(
    explicit: &Option<String>,
    project_dir: &Path,
) -> Result<Option<DeploymentContext>, CliError> {
    if explicit
        .as_ref()
        .map(|hash| !hash.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(None);
    }

    match resolve_deploy_placement(project_dir)? {
        DeploymentPlacement::Local => Ok(Some(DeploymentContext::Local)),
        _ => Ok(None),
    }
}

/// A resolved deployment hash together with where it came from.
///
/// BUGS.md #55: a silent wrong guess must become something the user can
/// see — every agent command says what it resolved and from where.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedDeployment {
    pub hash: String,
    /// Human-readable origin, e.g. `.stacker/deployment-server.lock, target: server`.
    pub source: String,
}

/// The lock stage of resolution, offline (BUGS.md #55): the first ranked
/// lock that can identify a remote deployment — the preferred/active target's
/// lock first, then newest-first — skipping local locks that carry neither a
/// hash nor a deployment id.
fn choose_lock(
    project_dir: &Path,
    preferred_target: Option<&str>,
) -> Result<Option<LockChoice>, CliError> {
    let ranked = DeploymentLock::rank_locks(project_dir, preferred_target)?;
    Ok(ranked.into_iter().find(|choice| {
        choice
            .lock
            .deployment_hash
            .as_deref()
            .map(|hash| !hash.trim().is_empty())
            .unwrap_or(false)
            || choice.lock.deployment_id.is_some()
    }))
}

/// Warning for BUGS.md #55 item 2: `Some(message)` when a newer lock exists
/// than the one chosen. Pure so the wording is testable.
fn newer_lock_warning(ranked: &[LockChoice], chosen: &LockChoice) -> Option<String> {
    let newer = ranked
        .iter()
        .filter(|other| other.is_newer_than(chosen))
        .max_by(|a, b| a.cmp_deployed_at(b))?;
    Some(format!(
        "A newer deployment lock exists for target '{}' (deployed {}) than the resolved '{}' \
lock (deployed {}) — pass --deployment <HASH> or run `stacker deployment use <HASH>` to pin the \
deployment you mean.",
        newer.lock.target, newer.lock.deployed_at, chosen.lock.target, chosen.lock.deployed_at
    ))
}

/// Warning for BUGS.md #70: `Some(message)` when the pin wins over the lock
/// the command would otherwise have used and that lock names a different
/// deployment. The two local facts disagree — a silent choice between them is
/// what sent commands to a deployment nobody serves.
pub(crate) fn pin_lock_mismatch_warning(
    project_dir: &Path,
    preferred_target: Option<&str>,
    pin: &str,
) -> Option<String> {
    let chosen = choose_lock(project_dir, preferred_target).ok()??;
    // Locks from before #55 carry only a deployment id — nothing to compare
    // without the API.
    let lock_hash = chosen
        .lock
        .deployment_hash
        .as_deref()
        .map(str::trim)
        .filter(|hash| !hash.is_empty())?;
    if lock_hash == pin.trim() {
        return None;
    }
    Some(format!(
        "warning: stacker.yml pins {}, but .stacker/{} points to {} — using the pin",
        pin.trim(),
        chosen.source_file,
        lock_hash
    ))
}

/// The one line every implicit resolution prints (BUGS.md #55): what was
/// resolved and where it came from. Shared so `status`, `deployment
/// state/events`, `secrets push` and `resolve` print it identically.
pub(crate) fn report_resolved_deployment(hash: &str, source: &str) {
    eprintln!("  \u{2139} resolved deployment {} (from {})", hash, source);
}

/// Resolve the deployment hash for a remote deployment.
///
/// Chain:
/// 1. `stacker.yml` `deploy.deployment_hash` (pinned by `stacker deployment
///    use` / `stacker agent install`), read from the raw YAML with no
///    `${VAR}` substitution (BUGS.md #70); a file that cannot be parsed is an
///    error, and a lock naming a different deployment draws a warning.
/// 2. Deployment lock → recorded `deployment_hash`, or `deployment_id` →
///    Stacker API lookup. When `preferred_target` is set, that target's lock
///    is used; otherwise the active target's lock, then the newest — never a
///    fixed target order (BUGS.md #55).
/// 3. `stacker.yml` project identity/name → active agent (most recent heartbeat).
/// 4. `stacker.yml` project identity/name → most recent deployment.
pub(crate) fn resolve_remote_hash(
    project_dir: &Path,
    preferred_target: Option<&str>,
    ctx: &CliRuntime,
) -> Result<String, CliError> {
    resolve_remote_hash_detailed(project_dir, preferred_target, ctx).map(|resolved| resolved.hash)
}

/// [`resolve_remote_hash`], keeping the origin so callers can report it.
///
/// Prints one line saying what was resolved and from where (BUGS.md #55) —
/// except for explicit `--deployment` values, which callers handle before
/// ever getting here.
pub(crate) fn resolve_remote_hash_detailed(
    project_dir: &Path,
    preferred_target: Option<&str>,
    ctx: &CliRuntime,
) -> Result<ResolvedDeployment, CliError> {
    let resolved = resolve_remote_hash_inner(project_dir, preferred_target, ctx)?;
    report_resolved_deployment(&resolved.hash, &resolved.source);
    Ok(resolved)
}

fn resolve_remote_hash_inner(
    project_dir: &Path,
    preferred_target: Option<&str>,
    ctx: &CliRuntime,
) -> Result<ResolvedDeployment, CliError> {
    // 1. Explicit deployment hash pinned in stacker.yml (`stacker deployment
    // use`), read from the raw YAML — a missing env var must never hide the
    // pin (BUGS.md #70), and a broken stacker.yml must never fall through to
    // the locks.
    if let Some(hash) = DeploymentLock::read_pinned_hash(project_dir)? {
        if let Some(warning) = pin_lock_mismatch_warning(project_dir, preferred_target, &hash) {
            eprintln!("{}", warning);
        }
        return Ok(ResolvedDeployment {
            hash,
            source: "stacker.yml deploy.deployment_hash".to_string(),
        });
    }

    // 2. Locks: preferred/active target first, then newest-first.
    let ranked = DeploymentLock::rank_locks(project_dir, preferred_target)?;
    if let Some(chosen) = choose_lock(project_dir, preferred_target)? {
        if let Some(warning) = newer_lock_warning(&ranked, &chosen) {
            eprintln!("  \u{26a0} {}", warning);
        }
        let source = format!(
            ".stacker/{}, target: {}",
            chosen.source_file, chosen.lock.target
        );
        if let Some(hash) = chosen
            .lock
            .deployment_hash
            .as_deref()
            .map(str::trim)
            .filter(|hash| !hash.is_empty())
        {
            return Ok(ResolvedDeployment {
                hash: hash.to_string(),
                source,
            });
        }
        if let Some(dep_id) = chosen.lock.deployment_id {
            if let Some(info) = ctx.block_on(ctx.client.get_deployment_status(dep_id as i32))? {
                return Ok(ResolvedDeployment {
                    hash: info.deployment_hash,
                    source,
                });
            }
        }
    }

    // Project identity, falling back to config name — the same env-free raw
    // read as the pin (BUGS.md #70).
    let project_name = DeploymentLock::read_raw_config(project_dir)?
        .and_then(|doc| {
            let identity = doc
                .get("project")
                .and_then(|project| project.get("identity"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            let name = doc
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned);
            identity.or(name)
        })
        .unwrap_or_default();
    let project_name = project_name.as_str();

    if !project_name.is_empty() {
        if let Ok(Some(proj)) = ctx.block_on(ctx.client.find_project_by_name(project_name)) {
            // 3. Active agent for the project (most reliable).
            match ctx.block_on(ctx.client.agent_snapshot_by_project(proj.id)) {
                Ok((_, hash)) => {
                    return Ok(ResolvedDeployment {
                        hash,
                        source: format!("active agent for project '{}'", project_name),
                    });
                }
                Err(_) => {}
            }

            // 4. Most recent deployment for the project.
            if let Ok(deployments) =
                ctx.block_on(ctx.client.list_deployments(Some(proj.id), Some(1)))
            {
                if let Some(dep) = deployments.into_iter().next() {
                    return Ok(ResolvedDeployment {
                        hash: dep.deployment_hash,
                        source: format!("newest deployment of project '{}'", project_name),
                    });
                }
            }
        }
    }

    // Build the error from the evidence actually found.
    let mut evidence: Vec<String> = Vec::new();
    match ranked.first() {
        Some(choice) => match choice.lock.deployment_id {
            Some(dep_id) => evidence.push(format!(
                "The deployment lock for target '{}' (deployment id {}) cannot be resolved on the active Stacker API.",
                choice.lock.target, dep_id
            )),
            None => evidence.push(format!(
                "The deployment lock for target '{}' carries no deployment id.",
                choice.lock.target
            )),
        },
        None => evidence.push("No deployment lock was found in .stacker/.".to_string()),
    }
    if project_name.is_empty() {
        evidence.push("No stacker.yml project is configured for API lookup.".to_string());
    } else {
        evidence.push(format!(
            "Project '{}' was not found on the active Stacker API (or has no agent or deployment).",
            project_name
        ));
    }

    Err(CliError::ConfigValidation(format!(
        "Cannot determine deployment hash{}.\n\
         {}\n\
         Use --deployment <HASH>, verify the API with `stacker whoami`, or switch the target \
with `stacker target <local|cloud|server>`.",
        preferred_target
            .map(|t| format!(" for the '{t}' deployment"))
            .unwrap_or_default(),
        evidence.join(" ")
    )))
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// Tests
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::config_parser::ServerConfig;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn write_config(dir: &Path, body: &str) {
        std::fs::write(dir.join(DEFAULT_CONFIG_FILE), body).unwrap();
    }

    fn write_lock(dir: &Path, target: &str, deployed_at: &str, deployment_id: Option<i64>) {
        let mut lock = DeploymentLock::for_local();
        lock.target = target.to_string();
        lock.deployed_at = deployed_at.to_string();
        lock.deployment_id = deployment_id;
        lock.save(dir).unwrap();
    }

    // BUGS.md #55: the agent commands resolved the first of a fixed
    // cloud→server→local order — the inactive target's, days-older
    // deployment — while the active target named the live one.
    #[test]
    fn choose_lock_follows_the_active_target_and_says_where_it_came_from() {
        let dir = TempDir::new().unwrap();
        write_lock(dir.path(), "cloud", "2026-11-16T13:43:00+00:00", Some(1544));
        write_lock(
            dir.path(),
            "server",
            "2026-11-17T13:41:00+00:00",
            Some(1545),
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();

        let chosen = choose_lock(dir.path(), None).unwrap().expect("a lock");
        assert_eq!(chosen.lock.deployment_id, Some(1545));
        assert_eq!(chosen.source_file, "deployment-server.lock");
        assert_eq!(chosen.lock.target, "server");
    }

    #[test]
    fn choose_lock_skips_local_locks_that_cannot_name_a_deployment() {
        let dir = TempDir::new().unwrap();
        write_lock(dir.path(), "cloud", "2026-11-16T13:43:00+00:00", Some(1544));
        // A newer local lock carries neither a hash nor a deployment id — it
        // cannot answer "which deployment?" and must not shadow the cloud one.
        write_lock(dir.path(), "local", "2026-11-17T13:41:00+00:00", None);

        let chosen = choose_lock(dir.path(), None).unwrap().expect("a lock");
        assert_eq!(chosen.lock.deployment_id, Some(1544));
    }

    #[test]
    fn newer_lock_warning_names_the_newer_lock_and_the_pinning_commands() {
        let dir = TempDir::new().unwrap();
        write_lock(dir.path(), "cloud", "2026-11-16T13:43:00+00:00", Some(1544));
        write_lock(
            dir.path(),
            "server",
            "2026-11-17T13:41:00+00:00",
            Some(1545),
        );
        DeploymentLock::write_active_target(dir.path(), "cloud").unwrap();

        let ranked = DeploymentLock::rank_locks(dir.path(), None).unwrap();
        let chosen = choose_lock(dir.path(), None).unwrap().expect("a lock");
        let warning = newer_lock_warning(&ranked, &chosen).expect("a newer lock must warn");
        assert!(warning.contains("target 'server'"), "{warning}");
        assert!(warning.contains("deployment use"), "{warning}");
    }

    #[test]
    fn newer_lock_warning_is_silent_for_the_newest_lock() {
        let dir = TempDir::new().unwrap();
        write_lock(dir.path(), "cloud", "2026-11-16T13:43:00+00:00", Some(1544));
        write_lock(
            dir.path(),
            "server",
            "2026-11-17T13:41:00+00:00",
            Some(1545),
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();

        let ranked = DeploymentLock::rank_locks(dir.path(), None).unwrap();
        let chosen = choose_lock(dir.path(), None).unwrap().expect("a lock");
        assert!(newer_lock_warning(&ranked, &chosen).is_none());
    }

    fn write_lock_with_hash(dir: &Path, target: &str, deployed_at: &str, deployment_hash: &str) {
        let mut lock = DeploymentLock::for_local();
        lock.target = target.to_string();
        lock.deployed_at = deployed_at.to_string();
        lock.deployment_hash = Some(deployment_hash.to_string());
        lock.save(dir).unwrap();
    }

    // BUGS.md #70: a missing env var must not hide the pin — deployment
    // choice reads stacker.yml without ${VAR} substitution.
    #[test]
    fn resolve_prefers_the_pin_even_when_env_substitution_fails() {
        let dir = TempDir::new().unwrap();
        write_lock_with_hash(
            dir.path(),
            "server",
            "2026-12-01T10:00:00+00:00",
            "deployment_old",
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();
        write_config(
            dir.path(),
            "name: demo\napp:\n  environment:\n    TOKEN: ${MISSING_VAR}\ndeploy:\n  \
             target: server\n  deployment_hash: deployment_pinned\n",
        );

        let resolved = resolve_remote_hash(dir.path(), None, &CliRuntime::for_tests()).unwrap();
        assert_eq!(resolved, "deployment_pinned");
    }

    #[test]
    fn pin_lock_mismatch_warning_names_both_hashes_and_is_silent_on_a_match() {
        let dir = TempDir::new().unwrap();
        write_lock_with_hash(
            dir.path(),
            "server",
            "2026-12-01T10:00:00+00:00",
            "deployment_old",
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();

        let warning =
            pin_lock_mismatch_warning(dir.path(), None, "deployment_pinned").expect("a mismatch");
        assert!(warning.contains("pins deployment_pinned"), "{warning}");
        assert!(warning.contains("deployment-server.lock"), "{warning}");
        assert!(warning.contains("points to deployment_old"), "{warning}");

        assert!(pin_lock_mismatch_warning(dir.path(), None, "deployment_old").is_none());
    }

    // BUGS.md #70: a broken stacker.yml is an error with the path and the
    // cause — never a silent fallthrough to a stale lock.
    #[test]
    fn resolve_reports_a_broken_stacker_yml_instead_of_falling_back_to_the_lock() {
        let dir = TempDir::new().unwrap();
        write_lock_with_hash(
            dir.path(),
            "server",
            "2026-12-01T10:00:00+00:00",
            "deployment_old",
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();
        std::fs::write(
            dir.path().join("stacker.yml"),
            "deploy:\n  target: [unclosed\n",
        )
        .unwrap();

        let err = resolve_remote_hash(dir.path(), None, &CliRuntime::for_tests()).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("stacker.yml"), "{msg}");
        assert!(msg.contains("could not be parsed"), "{msg}");
    }

    #[test]
    fn resolve_falls_back_to_the_lock_when_no_pin_is_set() {
        let dir = TempDir::new().unwrap();
        write_lock_with_hash(
            dir.path(),
            "server",
            "2026-12-01T10:00:00+00:00",
            "deployment_old",
        );
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();
        write_config(dir.path(), "name: demo\ndeploy:\n  target: server\n");

        let resolved = resolve_remote_hash(dir.path(), None, &CliRuntime::for_tests()).unwrap();
        assert_eq!(resolved, "deployment_old");
    }

    fn write_local_lock(dir: &Path) {
        DeploymentLock::for_local().save(dir).unwrap();
    }

    fn write_server_lock(dir: &Path) {
        DeploymentLock::for_server(&ServerConfig {
            host: "203.0.113.10".to_string(),
            user: "root".to_string(),
            ssh_key: Some(PathBuf::from("/tmp/id_ed25519")),
            port: 22,
        })
        .save(dir)
        .unwrap();
    }

    // ── Placement: active-target wins ────────────────────────────────

    #[test]
    fn active_target_local_wins_over_server_lock() {
        // Regression: posthog repro — both locks present, local selected
        // explicitly via `stacker target local`.
        let dir = TempDir::new().unwrap();
        write_server_lock(dir.path());
        write_local_lock(dir.path());
        write_config(dir.path(), "name: posthog\ndeploy:\n  target: server\n");
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        let placement = resolve_deploy_placement(dir.path()).unwrap();
        assert_eq!(placement, DeploymentPlacement::Local);
    }

    #[test]
    fn active_target_server_wins_over_newer_local_lock() {
        let dir = TempDir::new().unwrap();
        write_local_lock(dir.path());
        write_server_lock(dir.path());
        DeploymentLock::write_active_target(dir.path(), "server").unwrap();

        let placement = resolve_deploy_placement(dir.path()).unwrap();
        assert_eq!(
            placement,
            DeploymentPlacement::Remote {
                target: "server".to_string()
            }
        );
    }

    #[test]
    fn unknown_active_target_is_rejected() {
        let dir = TempDir::new().unwrap();
        DeploymentLock::write_active_target(dir.path(), "Local").unwrap();

        let err = resolve_deploy_placement(dir.path()).unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("Unknown active target 'Local'"),
            "got: {}",
            msg
        );
    }

    // ── Placement: ambiguity ─────────────────────────────────────────

    #[test]
    fn multiple_locks_without_active_target_are_ambiguous() {
        // Regression: posthog repro — deployment-local.lock (new) and
        // deployment-server.lock (old), no .stacker/active-target. Must not
        // silently prefer one of them.
        let dir = TempDir::new().unwrap();
        write_server_lock(dir.path());
        write_local_lock(dir.path());
        write_config(dir.path(), "name: posthog\ndeploy:\n  target: server\n");

        let err = resolve_deploy_placement(dir.path()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains(AMBIGUOUS_TARGET_MESSAGE), "got: {}", msg);
        assert!(
            msg.contains("Multiple deployment locks found: server, local."),
            "got: {}",
            msg
        );
    }

    #[test]
    fn mixed_legacy_and_per_target_locks_are_ambiguous() {
        // Upgraded project: legacy deployment.lock (target cloud) plus a newer
        // deployment-local.lock. Two targets' worth of evidence = ambiguous.
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        let mut legacy = DeploymentLock::for_local();
        legacy.target = "cloud".to_string();
        std::fs::write(
            stacker_dir.join("deployment.lock"),
            serde_yaml::to_string(&legacy).unwrap(),
        )
        .unwrap();
        write_local_lock(dir.path());

        let err = resolve_deploy_placement(dir.path()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains(AMBIGUOUS_TARGET_MESSAGE), "got: {}", msg);
    }

    // ── Placement: single lock + self-heal ───────────────────────────

    #[test]
    fn single_local_lock_adopts_and_self_heals_active_target() {
        let dir = TempDir::new().unwrap();
        write_local_lock(dir.path());
        write_config(dir.path(), "name: demo\ndeploy:\n  target: server\n");

        let placement = resolve_deploy_placement(dir.path()).unwrap();
        assert_eq!(placement, DeploymentPlacement::Local);
        assert_eq!(
            DeploymentLock::read_active_target(dir.path()).unwrap(),
            Some("local".to_string())
        );
    }

    #[test]
    fn single_server_lock_adopts_and_self_heals_active_target() {
        let dir = TempDir::new().unwrap();
        write_server_lock(dir.path());

        let placement = resolve_deploy_placement(dir.path()).unwrap();
        assert_eq!(
            placement,
            DeploymentPlacement::Remote {
                target: "server".to_string()
            }
        );
        assert_eq!(
            DeploymentLock::read_active_target(dir.path()).unwrap(),
            Some("server".to_string())
        );
    }

    #[test]
    fn legacy_single_lock_counts_as_one() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        let lock = DeploymentLock::for_server(&ServerConfig {
            host: "203.0.113.11".to_string(),
            user: "root".to_string(),
            ssh_key: None,
            port: 22,
        });
        std::fs::write(
            stacker_dir.join("deployment.lock"),
            serde_yaml::to_string(&lock).unwrap(),
        )
        .unwrap();

        let placement = resolve_deploy_placement(dir.path()).unwrap();
        assert_eq!(
            placement,
            DeploymentPlacement::Remote {
                target: "server".to_string()
            }
        );
        assert_eq!(
            DeploymentLock::read_active_target(dir.path()).unwrap(),
            Some("server".to_string())
        );
    }

    #[test]
    fn legacy_lock_with_same_target_is_deduped() {
        let dir = TempDir::new().unwrap();
        let stacker_dir = dir.path().join(".stacker");
        std::fs::create_dir_all(&stacker_dir).unwrap();
        let lock = DeploymentLock::for_server(&ServerConfig {
            host: "203.0.113.12".to_string(),
            user: "root".to_string(),
            ssh_key: None,
            port: 22,
        });
        std::fs::write(
            stacker_dir.join("deployment.lock"),
            serde_yaml::to_string(&lock).unwrap(),
        )
        .unwrap();
        write_server_lock(dir.path());

        assert_eq!(
            resolve_deploy_placement(dir.path()).unwrap(),
            DeploymentPlacement::Remote {
                target: "server".to_string()
            }
        );
    }

    // ── Placement: stacker.yml fallback ──────────────────────────────

    #[test]
    fn no_locks_fall_back_to_config_target_local() {
        let dir = TempDir::new().unwrap();
        write_config(dir.path(), "name: demo\ndeploy:\n  target: local\n");

        assert_eq!(
            resolve_deploy_placement(dir.path()).unwrap(),
            DeploymentPlacement::Local
        );
    }

    #[test]
    fn no_locks_fall_back_to_config_target_server() {
        let dir = TempDir::new().unwrap();
        write_config(
            dir.path(),
            "name: demo\ndeploy:\n  target: server\n  server:\n    host: 10.0.0.8\n",
        );

        assert_eq!(
            resolve_deploy_placement(dir.path()).unwrap(),
            DeploymentPlacement::Remote {
                target: "server".to_string()
            }
        );
    }

    #[test]
    fn no_evidence_is_unknown() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            resolve_deploy_placement(dir.path()).unwrap(),
            DeploymentPlacement::Unknown
        );
    }

    // ── Context decisions (API-free paths) ───────────────────────────

    #[test]
    fn explicit_flag_wins_over_local_placement() {
        let dir = TempDir::new().unwrap();
        write_local_lock(dir.path());
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        let explicit = Some("deployment_abc".to_string());
        assert_eq!(
            decide_context(&explicit, dir.path()).unwrap(),
            ContextDecision::Resolved(DeploymentContext::Remote("deployment_abc".to_string()))
        );
    }

    #[test]
    fn local_placement_decides_local() {
        let dir = TempDir::new().unwrap();
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        assert_eq!(
            decide_context(&None, dir.path()).unwrap(),
            ContextDecision::Resolved(DeploymentContext::Local)
        );
    }

    #[test]
    fn unknown_placement_errors_with_actionable_message() {
        let dir = TempDir::new().unwrap();
        let err = decide_context(&None, dir.path()).unwrap_err();
        let msg = format!("{}", err);
        assert!(
            msg.contains("Cannot determine deployment context"),
            "got: {}",
            msg
        );
    }

    #[test]
    fn hash_resolution_errors_on_local_placement() {
        let dir = TempDir::new().unwrap();
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        let err =
            resolve_deployment_hash_at(dir.path(), &None, &CliRuntime::for_tests()).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("active target is 'local'"), "got: {}", msg);
    }

    // ── Agent hash resolution (M1 regression) ────────────────────────

    #[test]
    fn agent_hash_reaches_pinned_hash_despite_local_placement() {
        // Regression: `stacker agent install` pins deploy.deployment_hash so
        // later `stacker agent status/logs` work without --deployment. A local
        // active target must not block that path.
        let dir = TempDir::new().unwrap();
        write_local_lock(dir.path());
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();
        write_config(
            dir.path(),
            "name: demo\ndeploy:\n  deployment_hash: deployment_abc\n",
        );

        let hash =
            resolve_agent_deployment_hash_at(dir.path(), &None, &CliRuntime::for_tests()).unwrap();
        assert_eq!(hash, "deployment_abc");
    }

    #[test]
    fn agent_hash_honest_error_without_lock() {
        let dir = TempDir::new().unwrap();
        let err = resolve_agent_deployment_hash_at(dir.path(), &None, &CliRuntime::for_tests())
            .unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("No deployment lock was found"), "got: {}", msg);
        assert!(msg.contains("stacker whoami"), "got: {}", msg);
        assert!(!msg.contains("is present, but"), "got: {}", msg);
    }

    // ── Local context probe ──────────────────────────────────────────

    #[test]
    fn local_context_probe_respects_explicit_hash() {
        let dir = TempDir::new().unwrap();
        DeploymentLock::write_active_target(dir.path(), "local").unwrap();

        let explicit = Some("deployment_abc".to_string());
        assert_eq!(
            resolve_local_deployment_context(&explicit, dir.path()).unwrap(),
            None
        );
        assert_eq!(
            resolve_local_deployment_context(&None, dir.path()).unwrap(),
            Some(DeploymentContext::Local)
        );
    }

    #[test]
    fn local_context_probe_none_for_remote_placement() {
        let dir = TempDir::new().unwrap();
        write_server_lock(dir.path());
        assert_eq!(
            resolve_local_deployment_context(&None, dir.path()).unwrap(),
            None
        );
    }

    // ── Context helpers ──────────────────────────────────────────────

    #[test]
    fn context_helpers() {
        assert!(DeploymentContext::Local.is_local());
        assert_eq!(DeploymentContext::Local.hash(), None);

        let remote = DeploymentContext::Remote("deployment_abc".to_string());
        assert!(!remote.is_local());
        assert_eq!(remote.hash(), Some("deployment_abc"));

        assert_eq!(
            mode_prefix(&DeploymentContext::Local),
            "\x1b[36m[local]\x1b[0m "
        );
        assert_eq!(mode_prefix(&remote), "");
    }
}
