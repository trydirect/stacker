//! Finalize a build box before it is snapshotted (immutable-deploy BAKE step).
//!
//! A bake snapshots the *whole disk* of a build box that the author deployed
//! normally. That disk carries three classes of the author's own secrets, none
//! of which a buyer's clone should inherit:
//!
//! 1. **Machine identity** — SSH host keys and `machine-id`. Left in place,
//!    every clone of the image shares them, so any buyer can impersonate the
//!    SSH host of any other buyer. This is the standard "sysprep" step every
//!    golden-image pipeline performs (`virt-sysprep`, Packer, the DigitalOcean
//!    1-Click checklist); we had none.
//! 2. **The co-located `.env`** — shipped verbatim next to the compose file by
//!    the deploy bundle, so the author's literal secrets sit in the image even
//!    when the compose itself is fully parameterized. Parameterizing compose
//!    alone just moves the secret from one file in the image to another.
//! 3. **Initialized data volumes** — a secret the app wrote into its own
//!    database/volume on first run is frozen in the snapshot and is *not*
//!    governed by environment variables any more. Postgres is the canonical
//!    case: `POSTGRES_PASSWORD` is honoured only when it initializes an empty
//!    data directory, so a cloned box silently keeps the author's role password.
//!
//! Everything here is a pure function producing shell, so the policy is
//! unit-tested without infra; [`crate::helpers::bake`] wires it to a real SSH
//! session.

use std::collections::BTreeSet;

/// Volumes the author declared `mutability: fixed` — the ones whose content
/// travels into the image.
///
/// Everything else resets, declared or not. The error direction is deliberate:
/// forgetting a declaration costs a rebuild of cheap state, while keeping a
/// credential-bearing volume hands the author's secrets to every buyer.
///
/// This used to be a `match` on the stack slug in this file. The author knows
/// which of their volumes are expensive and which hold credentials; the platform
/// does not, and a hardcoded list needed a code change and a rebuilt binary for
/// every new stack.
pub fn volumes_to_keep(contract: &crate::cli::config_parser::ConfigContract) -> Vec<String> {
    // Compose volumes are global, so two services may declare the same one.
    // Deduplicated; a disagreement is refused by `check_volume_declarations`
    // before this is used.
    let unique: BTreeSet<String> = contract
        .services
        .values()
        .flat_map(|service| service.fixed_volumes())
        .collect();
    unique.into_iter().collect()
}

/// Validate the author's volume declarations.
///
/// Only what a machine can actually establish is checked here: that the name is
/// safe to interpolate into a shell `case` pattern. Whether a volume is *safe to
/// keep* is the author's call, and deliberately so.
///
/// An earlier version refused any volume belonging to a service that declares
/// `generated` or `provided` fields, on the theory that such a service wrote the
/// secret into its own data. Measurement killed that rule: a Postgres data
/// directory holds `SCRAM-SHA-256$4096:…`, a hash — the password appears nowhere,
/// literally or base64-encoded; n8n keeps its own encryption key in
/// `database.sqlite`; and a Qdrant volume holds nothing but collections, because
/// Qdrant reads its API key from the environment on every start. Searching the
/// volume for the secret finds nothing in any of the three, so that cannot
/// distinguish them either.
///
/// The real difference is behavioural — whether the service derives persistent
/// state from the secret — and it is not visible in the volume's bytes. The
/// author knows it; the platform cannot compute it. So the platform checks what
/// it can and trusts the author with the rest, the same way `config_contract`
/// trusts the author about which fields are sensitive.
pub fn check_volume_declarations(
    contract: &crate::cli::config_parser::ConfigContract,
) -> Result<(), crate::helpers::bake::BakeError> {
    // A volume named by two services with different policies: taking either one
    // silently would mean an explicit `generated` loses to another block's
    // `fixed`, shipping state that was meant to reset.
    let mut declared: std::collections::BTreeMap<
        String,
        (&str, crate::cli::config_parser::Mutability),
    > = std::collections::BTreeMap::new();
    for (service_name, service) in &contract.services {
        for (volume, policy) in &service.volumes {
            if let Some((other_service, other)) = declared.get(volume) {
                if *other != policy.mutability {
                    return Err(crate::helpers::bake::BakeError::Finalize(format!(
                        "volume `{volume}` is declared by both `{other_service}` and \
                         `{service_name}` with different policies. Compose volumes are \
                         global, so the two declarations describe one volume and cannot \
                         both hold. Decide whether its content ships in the image."
                    )));
                }
            } else {
                declared.insert(volume.clone(), (service_name, policy.mutability));
            }
        }
    }

    for (service_name, service) in &contract.services {
        for volume in service.fixed_volumes() {
            if !is_plain_volume_name(&volume) {
                return Err(crate::helpers::bake::BakeError::Finalize(format!(
                    "volume `{volume}` on service `{service_name}` contains characters \
                     that are shell pattern syntax. It would match something other than \
                     intended, and keeping a volume that should have been reset leaves \
                     the author's credentials in the image. Use only letters, digits, \
                     `_`, `-` and `.`."
                )));
            }
        }
    }

    Ok(())
}

/// Values a service would lose when the buyer's machine replaces the env file.
///
/// A service declaring `env_file:` reads its values out of that file rather than
/// through `${VAR}` in the compose. At first boot the buyer's machine overwrites
/// the file wholesale from `/etc/stacker/env`, which carries only contract
/// fields and the buyer's own values — so every other key in it disappears, and
/// the container starts without values it had on the build box.
///
/// Returns the keys that would be lost, in sorted order. Empty when the compose
/// declares no `env_file:` (stacker's own generator writes values into
/// `environment:` instead, so this only arises with a hand-written
/// `deploy.compose_file`).
///
/// The author's fix is to move those values into an `environment:` block, where
/// they become literals in the image and survive.
pub fn env_file_values_lost_on_clone(
    compose_content: &str,
    env_values: &std::collections::BTreeMap<String, String>,
    protected: &BTreeSet<String>,
) -> Vec<String> {
    let declares_env_file = compose_content
        .lines()
        .any(|line| line.trim_start().starts_with("env_file:"));

    if !declares_env_file {
        return Vec::new();
    }

    env_values
        .keys()
        .filter(|key| !protected.contains(*key))
        .cloned()
        .collect()
}

/// Refuse a bake that has no field policy to sanitize against.
///
/// With no protected keys the embedded-secret scan substitutes nothing and the
/// `.env` scrub clears nothing, yet the bake would still print a confident
/// "Sanitized" line and publish an image carrying the author's credentials.
/// The usual causes are mundane — the template is not approved yet, so
/// `get_approved_by_slug` returns nothing; `DATABASE_URL` is unset so the
/// contract was never looked up; or the author declared no fields at all.
///
/// A stack that genuinely has no secrets can pass `--allow-unsanitized-snapshot`.
pub fn check_contract_usable(
    protected: &BTreeSet<String>,
    allow_unsanitized: bool,
) -> Result<(), crate::helpers::bake::BakeError> {
    if allow_unsanitized || !protected.is_empty() {
        return Ok(());
    }

    Err(crate::helpers::bake::BakeError::Finalize(
        "no config_contract fields resolved for this stack, so there is nothing to \
         sanitize and the image would keep the author's values. Usual causes: the \
         template is not approved yet, DATABASE_URL is not set, or the contract \
         declares no generated/provided fields. Pass --allow-unsanitized-snapshot \
         if the stack really has no secrets."
            .to_string(),
    ))
}

/// Report a blind spot in the embedded-secret scan, if there is one.
///
/// The scan finds a credential hidden inside a larger value (the DSN case) by
/// searching for the *values* the contract protects. With no values to search
/// for — no `.env` beside the compose — it cannot run, and a DSN would sail
/// through untouched.
///
/// A project having no `.env` is perfectly normal, so this is not an error: a
/// reference the buyer's machine cannot fill is already caught separately, by
/// [`crate::cli::generator::compose::resolve_non_contract_references`]. This
/// only says out loud that one check did not happen, because a mistyped
/// `--project-dir` looks identical from here.
pub fn env_scan_warning(
    env_values: &std::collections::BTreeMap<String, String>,
    protected: &BTreeSet<String>,
) -> Option<String> {
    if protected.is_empty() || !env_values.is_empty() {
        return None;
    }

    Some(
        "no values were found beside the compose file, so secrets embedded inside \
         larger values (a password inside DATABASE_URL, for example) could not be \
         searched for. If this stack does ship a .env, check --project-dir."
            .to_string(),
    )
}

/// Shell to strip everything host- or author-specific, so a clone boots as a
/// distinct machine that its author cannot reach.
///
/// Two separate problems, both solved by removal:
///
/// **Machine identity.** `sshd` regenerates host keys on first boot when none
/// are present and `systemd` repopulates an empty `/etc/machine-id`; clearing
/// cloud-init's instance state makes it treat the clone as a new instance and
/// re-run its per-instance modules. Left in place, every clone of the image
/// shares one host key, so any buyer can impersonate another buyer's server.
///
/// **The author's own access.** Hetzner's cloud-init *appends* the buyer's key
/// to `authorized_keys` — it never truncates the file. A key left in the image
/// therefore grants its holder root on every server ever cloned from that
/// snapshot. The same applies to private keys, `known_hosts`, and to
/// `~/.docker/config.json`, which holds base64 registry credentials whenever the
/// build performed a `docker login`.
///
/// **The build box's status-panel agent.** The agent runs on the build box as a
/// platform service and is kept in the image, but its identity is the build
/// box's: the mTLS client certificate and key it uses to reach Vault
/// (`/home/trydirect/.vault/certs/client.*`, written by the tfa `statuspanel`
/// role) and a self-registration file, if one was saved. Left in place, every
/// buyer's disk carries the build box's Vault client credential. The CA
/// certificate is public and stays. A clone's agent gets its own identity at
/// first boot, never the build box's.
///
/// `/etc/stacker/env` is deliberately absent from this list: cloud-init
/// overwrites it wholesale on the buyer's first boot (see `helpers::cloud_init`),
/// and the co-located `.env` is cleared separately by [`scrub_env_file`].
pub fn identity_reset_commands() -> Vec<String> {
    vec![
        // Machine identity.
        "rm -f /etc/ssh/ssh_host_*".to_string(),
        ": > /etc/machine-id".to_string(),
        "rm -f /var/lib/dbus/machine-id".to_string(),
        "rm -rf /var/lib/cloud/instances /var/lib/cloud/instance".to_string(),
        // The author's access — root and any other account on the box.
        "rm -f /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys".to_string(),
        "rm -f /root/.ssh/id_* /home/*/.ssh/id_*".to_string(),
        "rm -f /root/.ssh/known_hosts /home/*/.ssh/known_hosts".to_string(),
        // The build box's status-panel agent identity (see above).
        "rm -f /home/trydirect/.vault/certs/client.crt /home/trydirect/.vault/certs/client.key"
            .to_string(),
        "rm -f /etc/status-panel/registration.json".to_string(),
        // Registry credentials left by a `docker login` during the build.
        "rm -f /root/.docker/config.json /home/*/.docker/config.json".to_string(),
        // Traces of the build itself.
        "rm -f /root/.bash_history /home/*/.bash_history".to_string(),
        "find /var/log -type f -exec truncate -s 0 {} + 2>/dev/null || true".to_string(),
    ]
}

/// Shell to stop the stack and drop its credential-bearing data volumes, so the
/// buyer's box initializes them from scratch with the buyer's own values.
///
/// Scoped to **this project's declared volumes only**. A build box also runs
/// platform-managed services in their own Compose projects — the nginx-proxy-manager
/// ingress and the status-panel agent — whose volumes hold Let's Encrypt
/// certificates and agent state. Enumerating the host (`docker volume ls` with no
/// filter) would delete those, and would additionally abort the bake: `docker volume
/// rm` refuses a volume still held by a running container, and `-f` only suppresses
/// "no such volume", not "volume is in use".
///
/// So the list comes from `docker compose config --volumes` (the names this stack
/// declares), and each is resolved to its real volume through Compose's own
/// `com.docker.compose.volume` label rather than by guessing the project prefix.
pub fn volume_reset_commands(
    project_dir: &str,
    keep: &[&str],
) -> Result<Vec<String>, crate::helpers::bake::BakeError> {
    if let Some(bad) = keep.iter().find(|name| !is_plain_volume_name(name)) {
        return Err(crate::helpers::bake::BakeError::Finalize(format!(
            "volume keep entry `{bad}` contains characters that are shell pattern syntax. \
             It would match something other than intended, and keeping a volume that should \
             have been reset leaves the author's credentials in the image. Use only letters, \
             digits, `_`, `-` and `.`."
        )));
    }

    // Exact names. The list now comes from the author's contract, which names
    // the compose volumes directly, so there is nothing to match loosely.
    //
    // An earlier revision generated `*[-_]{name}`, `{name}[-_]*` and
    // `*[-_]{name}[-_]*` alongside the exact name, from when the list held
    // platform-side fragments like `ollama`. Those also matched
    // `not-ollama-backup` — keeping a volume that should have been reset, which
    // is the leak this module exists to prevent.
    let skip_kept = if keep.is_empty() {
        String::new()
    } else {
        let patterns = keep.join("|");
        format!("case \"$v\" in {patterns}) continue;; esac; ")
    };

    Ok(vec![
        format!("cd {project_dir} && docker compose down --remove-orphans"),
        format!(
            "cd {project_dir} && for v in $(docker compose config --volumes); do \
             {skip_kept}docker volume ls -q \
             --filter label=com.docker.compose.volume=\"$v\" \
             | xargs -r docker volume rm -f; done"
        ),
    ])
}

/// A volume name safe to interpolate into a shell `case` pattern: no `*`, `?`,
/// `[`, `|`, `)` or anything else the shell would read as syntax.
fn is_plain_volume_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Blank the author's secret values in a `.env` file while keeping the file's
/// shape: keys, comments, blank lines and non-secret values survive.
///
/// **The contract is the only authority.** A value is blanked when its key is
/// declared `generated`/`provided` in `config_contract`, or when the value
/// *contains* such a secret — the DSN case, where the credential hides inside a
/// larger string under a name no policy mentions
/// (`DATABASE_URL=postgres://user:<password>@host/db`). Nothing is guessed from
/// key names: name heuristics both miss real secrets and blank harmless values,
/// and the author already told us which fields are sensitive.
///
/// The keys are kept (rather than the lines dropped) so the file still
/// documents what the stack expects; on the buyer's box the whole file is
/// replaced from `/etc/stacker/env` by the systemd unit's `ExecStartPre`, so
/// the blanked values are never read.
pub fn scrub_env_file(content: &str, protected: &BTreeSet<String>) -> String {
    // The literal values the contract protects — what a DSN may be hiding.
    let secrets: Vec<String> = parse_env_pairs(content)
        .into_iter()
        .filter(|(key, value)| protected.contains(key) && value.len() >= MIN_EMBEDDED_SECRET_LEN)
        .map(|(_, value)| value)
        .collect();

    let mut out = String::with_capacity(content.len());

    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        match line.split_once('=') {
            Some((key, value))
                if protected.contains(key.trim())
                    || secrets.iter().any(|secret| value.contains(secret.as_str())) =>
            {
                out.push_str(key);
                out.push_str("=\n");
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    out
}

/// Shortest value treated as a secret when searching *inside* another value.
/// Short strings collide with ordinary text and would blank harmless lines.
const MIN_EMBEDDED_SECRET_LEN: usize = 12;

/// The image label a platform service publishes its `config_contract` in, as
/// minified JSON. The `my.stacker.*` prefix is the project's label namespace
/// (stacker.my), shared with `my.stacker.service` and `my.stacker.scope`.
pub const PLATFORM_CONTRACT_LABEL: &str = "my.stacker.config_contract";

/// Compose's own label for the directory a container's project runs from.
const COMPOSE_WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";

/// Shell that lists the status-panel agent container, if the box has one.
///
/// The status panel is a platform service in its own Compose project
/// (`/home/trydirect/statuspanel` from the tfa `statuspanel` role), next to the
/// stack. Its `.env` holds the build box's agent identity, Vault token and
/// panel password, and nothing else on the bake path touches it. The tfa
/// template labels the agent `my.stacker.service=statuspanel_agent`; boxes
/// provisioned before those labels existed are found by the container name,
/// the same way `tfa/post_clone_setup.yml` finds it.
pub fn statuspanel_find_command() -> String {
    "docker ps -aq --filter label=my.stacker.service=statuspanel_agent; \
     docker ps -aq --filter name=statuspanel_agent"
        .to_string()
}

/// The container ids in `docker ps -q` output, deduplicated, in order.
///
/// An id is interpolated into later commands, so anything that is not plain
/// hex is refused rather than passed to the shell.
pub fn parse_container_ids(output: &str) -> Result<Vec<String>, String> {
    let mut ids: Vec<String> = Vec::new();
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !line.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("`{line}` is not a container id"));
        }
        if !ids.iter().any(|id| id == line) {
            ids.push(line.to_string());
        }
    }
    Ok(ids)
}

/// Shell printing a container's labels as JSON (`null` when it has none).
pub fn container_labels_command(id: &str) -> String {
    format!("docker inspect -f '{{{{json .Config.Labels}}}}' {id}")
}

/// Shell printing the labels of the image a container runs, as JSON.
///
/// The image's own labels, not the container's: Compose may add or override
/// labels on the container, while the contract belongs to the image build.
pub fn image_labels_command(id: &str) -> String {
    format!(
        "docker image inspect -f '{{{{json .Config.Labels}}}}' \
         \"$(docker inspect -f '{{{{.Image}}}}' {id})\""
    )
}

/// A platform service found on the build box, with the fields its own
/// contract says must not ship in the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformContract {
    /// Where its Compose project lives (`.env` and `docker-compose.yml`).
    pub project_dir: String,
    /// Its `generated` and `provided` fields.
    pub protected: BTreeSet<String>,
}

fn labels_map(json: &str) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match serde_json::from_str::<serde_json::Value>(json.trim()) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(serde_json::Value::Null) => Ok(serde_json::Map::new()),
        Ok(other) => Err(format!("labels are not a JSON object: {other}")),
        Err(e) => Err(format!("labels are not JSON: {e}")),
    }
}

/// A path safe to interpolate into a shell command unquoted.
fn is_plain_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
        && !path.split('/').any(|part| part == "..")
}

/// The contract a platform service's image carries, from `docker inspect`
/// output.
///
/// **No label, no bake.** A build box whose status panel predates the label
/// (status#158) has no contract to clean the panel's `.env` by. Skipping would
/// ship the build box's agent token, Vault token and panel password into
/// every clone; guessing the keys from a list in this code is what the
/// contract replaced. So the bake stops and says how to get a usable box.
pub fn platform_contract_from_labels(
    service: &str,
    container_labels_json: &str,
    image_labels_json: &str,
) -> Result<PlatformContract, String> {
    let container_labels = labels_map(container_labels_json)
        .map_err(|e| format!("could not read the {service} container's labels: {e}"))?;
    let project_dir = container_labels
        .get(COMPOSE_WORKING_DIR_LABEL)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !is_plain_path(&project_dir) {
        return Err(format!(
            "the {service} container has no usable `{COMPOSE_WORKING_DIR_LABEL}` label \
             (`{project_dir}`), so its .env cannot be found"
        ));
    }

    let image_labels = labels_map(image_labels_json)
        .map_err(|e| format!("could not read the {service} image's labels: {e}"))?;
    let raw = image_labels
        .get(PLATFORM_CONTRACT_LABEL)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim();
    if raw.is_empty() {
        return Err(format!(
            "the {service} image on the build box has no `{PLATFORM_CONTRACT_LABEL}` label, \
             so there is no contract to clean its .env by, and the build box's agent \
             identity, Vault token and panel password would ship in every clone. Deploy a \
             fresh build box whose {service} runs an image built with its config_contract \
             (status#158 or later) and bake that."
        ));
    }

    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        format!("the {service} image's `{PLATFORM_CONTRACT_LABEL}` label is not JSON: {e}")
    })?;
    // Parse with the same types the stack's contract uses: a contract this
    // binary cannot read is refused, not half-applied.
    serde_json::from_value::<crate::cli::config_parser::ConfigContract>(value.clone()).map_err(
        |e| {
            format!(
                "the {service} image's config_contract could not be parsed: {e}. If it uses \
                 a newer contract feature, rebuild this binary."
            )
        },
    )?;
    let protected = protected_keys_from_contract(&value);
    if protected.is_empty() {
        return Err(format!(
            "the {service} image's config_contract marks no field provided or generated, \
             so cleaning by it would leave the build box's identity in place"
        ));
    }

    Ok(PlatformContract {
        project_dir,
        protected,
    })
}

/// Protected keys a compose file sets as literals in an `environment:` block.
///
/// `environment:` overrides `env_file:`, and its literals live in the compose
/// file itself, so clearing `.env` would not remove them. The status-panel
/// template used to pin `DEPLOYMENT_HASH` this way (fixed in tfa#174).
pub fn pinned_protected_keys(compose: &str, protected: &BTreeSet<String>) -> Vec<String> {
    let mut pinned = Vec::new();
    for line in compose.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let entry = trimmed
            .strip_prefix('-')
            .unwrap_or(trimmed)
            .trim_start()
            .trim_start_matches(['"', '\'']);
        let Some(end) = entry.find(['=', ':']) else {
            continue;
        };
        let key = entry[..end].trim();
        if protected.contains(key) && !pinned.iter().any(|k| k == key) {
            pinned.push(key.to_string());
        }
    }
    pinned
}

/// Shell that recreates a platform service's containers from its `.env`.
///
/// Docker stores a container's environment in the container's own config on
/// disk when it is created, so a cleared `.env` reaches the image only once
/// the containers are recreated from it. A restart keeps the old values.
pub fn platform_recreate_command(project_dir: &str) -> String {
    format!("cd {project_dir} && docker compose up -d --force-recreate --remove-orphans")
}

/// Shell printing the environment of every container in a Compose project,
/// one JSON array per line.
pub fn platform_env_dump_command(project_dir: &str) -> String {
    format!(
        "cd {project_dir} && for c in $(docker compose ps -aq); do \
         docker inspect -f '{{{{json .Config.Env}}}}' \"$c\"; done"
    )
}

/// Protected keys that still have a value in the containers' environment,
/// from [`platform_env_dump_command`] output. Values are never returned.
pub fn env_keys_with_values(
    env_dump: &str,
    protected: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for line in env_dump.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let entries: Vec<String> = serde_json::from_str(line)
            .map_err(|e| format!("a container environment is not a JSON list: {e}"))?;
        for entry in entries {
            if let Some((key, value)) = entry.split_once('=') {
                if protected.contains(key) && !value.is_empty() && !found.iter().any(|k| k == key) {
                    found.push(key.to_string());
                }
            }
        }
    }
    Ok(found)
}

/// Everything the finalize step needs to reach and sanitize a build box.
#[derive(Debug, Clone)]
pub struct FinalizeContext {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub private_key_pem: String,
    /// Where the deploy put the compose file and its co-located `.env`.
    pub project_dir: String,
    /// Stack slug — selects the volume keep-list.
    pub stack: String,
    /// The author's field policy, parsed — used for the volume declarations,
    /// which are per-service.
    pub contract: crate::cli::config_parser::ConfigContract,
    /// The protected field names, derived from the contract **as stored**.
    ///
    /// Passed in rather than re-derived here. `Serialize` moves a
    /// default-shaped generated secret out of `fields` into the legacy
    /// `secret:` list, which `protected_keys_from_contract` does not read — so
    /// deriving this from the parsed contract yields an empty set for the most
    /// ordinary contract there is, and the whole sanitize step then does
    /// nothing while reporting success.
    pub protected_keys: BTreeSet<String>,
}

/// What the finalize step learned about the image it just sanitized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeOutcome {
    /// `${VAR}` names the sanitized compose references — pinned to the snapshot
    /// so the clone path can fail closed on an environment that cannot satisfy
    /// them.
    pub required_env_keys: BTreeSet<String>,
}

/// Sanitize a build box in place, immediately before it is snapshotted.
///
/// Order matters: the compose/env rewrite has to happen while the stack is
/// still described on disk, the volume reset tears the stack down, and the
/// identity reset goes last because it leaves the box unable to present a
/// stable SSH identity afterwards. The build box is throwaway, so none of this
/// needs to be reversible.
pub async fn finalize_build_box(
    ctx: &FinalizeContext,
) -> Result<FinalizeOutcome, crate::helpers::bake::BakeError> {
    use crate::helpers::bake::BakeError;
    use crate::helpers::ssh_client::{disconnect_ssh, exec_remote, open_ssh};

    let fail = |stage: &str, err: String| BakeError::Finalize(format!("{stage}: {err}"));

    // The build box is created for this bake and destroyed afterwards. It has no
    // `server` row, so there is nothing to pin a host key against and no second
    // connection that a pin could protect.
    let session = open_ssh(
        &ctx.host,
        ctx.port,
        &ctx.user,
        &ctx.private_key_pem,
        std::time::Duration::from_secs(30),
        &crate::helpers::ssh_client::HostKeyPolicy::trust_first_use(),
    )
    .await
    .map_err(|e| fail("ssh connect", e.to_string()))?;

    let run = |cmd: String| {
        let session = &session;
        async move {
            let (stdout, stderr, code) = exec_remote(session, &cmd, 300)
                .await
                .map_err(|e| e.to_string())?;
            if code != 0 {
                // Never echo the command back whole: a file write carries the
                // file's own contents as a base64 argument.
                return Err(format!("`{}` exited {code}: {stderr}", summarize(&cmd)));
            }
            Ok::<String, String>(stdout)
        }
    };

    let compose_path = format!("{}/docker-compose.yml", ctx.project_dir);
    let env_path = format!("{}/.env", ctx.project_dir);

    // The steps are not transactional, so a failure has to be able to say what
    // already happened — see `recovery_advice`.
    let mut done: Vec<FinalizeStage> = Vec::new();

    // Refuse a declaration that would ship the author's credentials, before
    // anything on the box is touched.
    if let Err(err) = check_volume_declarations(&ctx.contract) {
        disconnect_ssh(session).await;
        return Err(err);
    }

    let result = async {
        // 1. Read what the deploy left on the box.
        let compose = run(format!("cat {compose_path}"))
            .await
            .map_err(|e| fail("read compose", e))?;
        // A stack may legitimately have no .env; treat that as empty.
        let env_raw = run(format!("cat {env_path} 2>/dev/null || true"))
            .await
            .map_err(|e| fail("read .env", e))?;
        done.push(FinalizeStage::Read);
        let env_values = parse_env_pairs(&env_raw);

        let lost = env_file_values_lost_on_clone(&compose, &env_values, &ctx.protected_keys);
        if !lost.is_empty() {
            return Err(BakeError::Finalize(format!(
                "this compose reads values through `env_file:`, and {} of them are not \
                 contract fields ({}). The buyer's machine replaces that file wholesale \
                 from /etc/stacker/env, which carries only contract fields and the buyer's \
                 own values, so those would silently disappear at first boot. Move them \
                 into an `environment:` block, where they become part of the image.",
                lost.len(),
                lost.join(", ")
            )));
        }
        if let Some(warning) = env_scan_warning(&env_values, &ctx.protected_keys) {
            eprintln!("WARNING: {warning}");
        }

        // 1b. The status panel, a platform service in its own Compose project,
        //     is cleaned by the contract its image carries. Everything that can
        //     refuse runs here, before anything on the box is changed.
        let ids = parse_container_ids(
            &run(statuspanel_find_command())
                .await
                .map_err(|e| fail("status panel", e))?,
        )
        .map_err(|e| fail("status panel", e))?;
        let statuspanel = match ids.as_slice() {
            [] => None,
            [id] => {
                let container_labels = run(container_labels_command(id))
                    .await
                    .map_err(|e| fail("status panel", e))?;
                let image_labels = run(image_labels_command(id))
                    .await
                    .map_err(|e| fail("status panel", e))?;
                let platform =
                    platform_contract_from_labels("status panel", &container_labels, &image_labels)
                        .map_err(|e| fail("status panel", e))?;
                let panel_compose = run(format!("cat {}/docker-compose.yml", platform.project_dir))
                    .await
                    .map_err(|e| fail("status panel", e))?;
                let pinned = pinned_protected_keys(&panel_compose, &platform.protected);
                if !pinned.is_empty() {
                    return Err(fail(
                        "status panel",
                        format!(
                            "{}/docker-compose.yml sets {} in an `environment:` block, which \
                             overrides .env and would keep the build box's value in the image. \
                             Redeploy the status panel with a current tfa role.",
                            platform.project_dir,
                            pinned.join(", ")
                        ),
                    ));
                }
                let panel_env = run(format!("cat {}/.env", platform.project_dir))
                    .await
                    .map_err(|e| fail("status panel", e))?;
                Some((platform, panel_env))
            }
            many => {
                return Err(fail(
                    "status panel",
                    format!(
                        "{} status-panel agent containers on the build box; expected one",
                        many.len()
                    ),
                ))
            }
        };

        // 2. Stop the stack and drop its credential-bearing data volumes, while
        //    the compose and .env on disk are still the ones Compose itself
        //    wrote. Doing this after the rewrites would hand `docker compose`
        //    a cleared .env, and any `${VAR}` outside an environment block
        //    (`image: ${REGISTRY}/app:${TAG}`) would then resolve empty and fail
        //    the teardown — with the files already modified and no way back.
        let keep = volumes_to_keep(&ctx.contract);
        let keep_refs: Vec<&str> = keep.iter().map(String::as_str).collect();
        for cmd in volume_reset_commands(&ctx.project_dir, &keep_refs)? {
            run(cmd).await.map_err(|e| fail("volume reset", e))?;
        }
        done.push(FinalizeStage::Teardown);

        // 3. Replace secrets embedded inside larger values (DSNs) with ${KEY}
        //    references. Whole-value keys were already parameterized at deploy
        //    time by `parameterize_compose_env_vars`.
        let sanitized = crate::cli::generator::compose::parameterize_embedded_secret_values(
            &compose,
            &env_values,
            &ctx.protected_keys,
        )
        .map_err(|conflict| BakeError::Finalize(conflict.to_string()))?;

        // 4. Put back the literal value of every reference the contract does not
        //    cover. Stage 4 in the CLI turns plain top-level `env:` keys into
        //    references too, and nothing fills those on the buyer's machine —
        //    the .env there is replaced wholesale from /etc/stacker/env, which
        //    only ever holds contract fields and the buyer's own values.
        let (sanitized, unresolved) =
            crate::cli::generator::compose::resolve_non_contract_references(
                &sanitized,
                &env_values,
                &ctx.protected_keys,
            );
        if !unresolved.is_empty() {
            let names: Vec<&str> = unresolved.iter().map(|r| r.name.as_str()).collect();
            return Err(BakeError::Finalize(format!(
                "the compose references {} environment variable(s) with no value on the \
                 build box and no default ({}). They are not contract fields, so nothing \
                 will fill them on a buyer's machine either — they would resolve to empty \
                 strings at boot.",
                names.len(),
                names.join(", ")
            )));
        }

        if sanitized != compose {
            write_remote_file(&run, &compose_path, &sanitized)
                .await
                .map_err(|e| fail("write compose", e))?;
            done.push(FinalizeStage::RewriteCompose);
        }

        // 5. Record what the image needs from the buyer's env file — taken from
        //    the contract, not from the text of the file. A reference only counts
        //    as required when something is expected to supply it.
        let required_env_keys =
            crate::cli::generator::compose::required_env_keys(&sanitized, &ctx.protected_keys);

        // 6. Clear the author's secrets in the co-located .env. The buyer's box
        //    overwrites this file wholesale from /etc/stacker/env at boot, so
        //    the blanked values are never read.
        if !env_raw.trim().is_empty() {
            let scrubbed = scrub_env_file(&env_raw, &ctx.protected_keys);
            write_remote_file(&run, &env_path, &scrubbed)
                .await
                .map_err(|e| fail("write .env", e))?;
            done.push(FinalizeStage::ClearEnv);
        }

        // 6b. Clear the status panel's protected fields and recreate its
        //     containers from the cleared file: Docker keeps the environment a
        //     container was created with in the container's own config, which
        //     the snapshot carries too. Then read it back, as post_clone_setup
        //     does, because `up` exiting 0 has not proven the values changed.
        if let Some((platform, panel_env)) = &statuspanel {
            let scrubbed = scrub_env_file(panel_env, &platform.protected);
            write_remote_file(&run, &format!("{}/.env", platform.project_dir), &scrubbed)
                .await
                .map_err(|e| fail("status panel", e))?;
            done.push(FinalizeStage::PlatformEnv);
            run(platform_recreate_command(&platform.project_dir))
                .await
                .map_err(|e| fail("status panel", e))?;
            let dump = run(platform_env_dump_command(&platform.project_dir))
                .await
                .map_err(|e| fail("status panel", e))?;
            let left = env_keys_with_values(&dump, &platform.protected)
                .map_err(|e| fail("status panel", e))?;
            if !left.is_empty() {
                return Err(fail(
                    "status panel",
                    format!(
                        "after recreating its containers, {} still have a value in their \
                         environment",
                        left.join(", ")
                    ),
                ));
            }
        } else {
            eprintln!("No status panel on the build box; nothing to clean there.");
        }

        // 7. Install the unit a clone's first boot restarts (cloud_init.rs).
        //    The deploy does not reliably ship it (the tfa role only runs
        //    when the install service passes its tag, and it does not), and
        //    without it a clone boots with the stack stopped: step 2 tore it
        //    down and nothing brings it back.
        if !run(COMPOSE_UNIT_PRECHECK.to_string())
            .await
            .map_err(|e| fail("boot unit", e))?
            .trim()
            .is_empty()
        {
            return Err(BakeError::Finalize(
                "boot unit: /usr/bin/docker with the compose plugin is required on the build \
                 box (the unit runs `/usr/bin/docker compose up`)"
                    .to_string(),
            ));
        }
        write_remote_file(
            &run,
            COMPOSE_UNIT_PATH,
            &compose_unit_file(&ctx.project_dir),
        )
        .await
        .map_err(|e| fail("boot unit", e))?;
        for cmd in compose_unit_enable_commands() {
            run(cmd).await.map_err(|e| fail("boot unit", e))?;
        }
        let enabled = run(format!("systemctl is-enabled {COMPOSE_UNIT_NAME} || true"))
            .await
            .map_err(|e| fail("boot unit", e))?;
        if enabled.trim() != "enabled" {
            return Err(BakeError::Finalize(format!(
                "boot unit: {COMPOSE_UNIT_NAME} is `{}` after enabling it, so a clone would \
                 boot with the stack stopped",
                enabled.trim()
            )));
        }
        done.push(FinalizeStage::BootUnit);

        // 8. Strip machine identity last.
        for cmd in identity_reset_commands() {
            run(cmd).await.map_err(|e| fail("identity reset", e))?;
        }
        done.push(FinalizeStage::StripIdentity);

        // 9. Flush to disk. The snapshot follows within seconds and images a
        //    running disk, so it holds what a power cut would leave: ext4
        //    writes file contents back seconds after the call that wrote them.
        //    Without this, the boot unit written in step 7 reached the image
        //    as an empty file, which systemd treats as masked (preview-base
        //    v4, 2026-12-10), and the clone booted with the stack stopped.
        for cmd in flush_commands() {
            run(cmd).await.map_err(|e| fail("flush to disk", e))?;
        }

        Ok(FinalizeOutcome { required_env_keys })
    }
    .await;

    disconnect_ssh(session).await;

    result.map_err(|err| match err {
        BakeError::Finalize(message) => {
            BakeError::Finalize(format!("{message}\n\n{}", recovery_advice(&done)))
        }
        other => other,
    })
}

/// The last commands of finalize: write everything back to disk before the
/// snapshot. `sync` waits until dirty pages of every filesystem are written.
pub fn flush_commands() -> Vec<String> {
    vec!["sync".to_string()]
}

/// A step of [`finalize_build_box`], in the order they run.
///
/// Tracked so a failure can say what already happened: the steps are not
/// transactional and most of them are not reversible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeStage {
    /// Read the compose file and the co-located `.env`.
    Read,
    /// Stop the stack and drop its data volumes.
    Teardown,
    /// Write the sanitized compose back.
    RewriteCompose,
    /// Write the cleared `.env` back.
    ClearEnv,
    /// Clear the status panel's `.env` by its own contract and recreate its
    /// containers.
    PlatformEnv,
    /// Install and enable the unit that starts the stack on a clone's boot.
    BootUnit,
    /// Remove machine identity and the author's access.
    StripIdentity,
}

impl FinalizeStage {
    fn describe(self) -> &'static str {
        match self {
            FinalizeStage::Read => "read the compose file and .env",
            FinalizeStage::Teardown => "stopped the stack and dropped its data volumes",
            FinalizeStage::RewriteCompose => "rewrote the compose file",
            FinalizeStage::ClearEnv => "cleared the .env",
            FinalizeStage::PlatformEnv => {
                "cleared the status panel's .env and recreated its containers"
            }
            FinalizeStage::BootUnit => "installed and enabled the boot unit",
            FinalizeStage::StripIdentity => "stripped machine identity and the author's access",
        }
    }
}

/// What the operator needs to know after a failed finalize.
///
/// Re-running against the same box is rarely equivalent: the compose is already
/// sanitized so the embedded-secret scan has nothing left to find, the `.env` is
/// already cleared so there are no values to search for, and the data volumes
/// are gone. Saying this plainly is the difference between a lost afternoon and
/// a fresh build box.
pub fn recovery_advice(completed: &[FinalizeStage]) -> String {
    let mut lines = Vec::new();

    if completed.is_empty() {
        lines.push("Nothing was changed on the build box.".to_string());
    } else {
        lines.push("Completed before the failure:".to_string());
        for stage in completed {
            lines.push(format!("  - {}", stage.describe()));
        }
    }

    let touched_files = completed.iter().any(|s| {
        matches!(
            s,
            FinalizeStage::RewriteCompose | FinalizeStage::ClearEnv | FinalizeStage::PlatformEnv
        )
    });
    let torn_down = completed.contains(&FinalizeStage::Teardown);
    let lost_access = completed.contains(&FinalizeStage::StripIdentity);

    if lost_access {
        lines.push(
            "The box no longer accepts the bake key, so it cannot be reconnected to.".to_string(),
        );
    }
    if torn_down {
        lines.push(
            "Its data volumes are gone and the stack is stopped, so it no longer \
             represents a working deployment."
                .to_string(),
        );
    }
    if touched_files {
        lines.push(
            "Its compose and .env are already sanitized, so a retry would find nothing \
             left to search for and would report success over an unchecked image."
                .to_string(),
        );
    }

    if lost_access || torn_down || touched_files {
        lines.push("Deploy a fresh build box and bake that instead.".to_string());
    } else {
        lines.push("The bake can be retried against this box as-is.".to_string());
    }

    lines.join("\n")
}

/// The unit a clone's cloud-init restarts after writing `/etc/stacker/env`
/// (`cloud_init.rs`, `regen_runcmds`). The name is the boot contract.
pub const COMPOSE_UNIT_NAME: &str = "stacker-compose.service";
const COMPOSE_UNIT_PATH: &str = "/etc/systemd/system/stacker-compose.service";
/// Prints nothing when the unit's ExecStart can run on this box.
const COMPOSE_UNIT_PRECHECK: &str =
    "test -x /usr/bin/docker && /usr/bin/docker compose version >/dev/null 2>&1 || echo missing";

/// The boot unit for the stack in `project_dir`. Same shape as tfa's
/// `roles/stacker_compose_unit` template: copy the buyer's env into the
/// compose's `.env`, then `docker compose up -d`.
///
/// The env copy is what puts the buyer's values into the stack: Compose reads
/// `./.env`, cloud-init writes only `/etc/stacker/env`. Enabled, not started:
/// the stack was just torn down for the snapshot and must stay down.
pub fn compose_unit_file(project_dir: &str) -> String {
    format!(
        "# Installed by the Stacker bake (bake_finalize.rs). Do not edit on the host.\n\
         # A clone's cloud-init writes /etc/stacker/env, then restarts this unit.\n\
         [Unit]\n\
         Description=Stacker baked application stack (docker compose)\n\
         Requires=docker.service\n\
         After=docker.service network-online.target\n\
         Wants=network-online.target\n\
         ConditionPathIsDirectory={project_dir}\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         WorkingDirectory={project_dir}\n\
         ExecStartPre=/bin/sh -c 'test -f /etc/stacker/env && install -o root -g root -m 0600 /etc/stacker/env ./.env || true'\n\
         ExecStart=/usr/bin/docker compose up -d --remove-orphans\n\
         ExecStop=/usr/bin/docker compose down\n\
         TimeoutStartSec=0\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Make the written unit known to systemd and start it on every boot.
pub fn compose_unit_enable_commands() -> Vec<String> {
    vec![
        format!("chmod 0644 {COMPOSE_UNIT_PATH}"),
        "systemctl daemon-reload".to_string(),
        format!("systemctl enable {COMPOSE_UNIT_NAME}"),
    ]
}

/// A command shortened for an error message. A file write carries the file's
/// own contents as a base64 argument, which must not end up in the bake log.
pub fn summarize(cmd: &str) -> String {
    const MAX: usize = 120;
    if cmd.len() <= MAX {
        return cmd.to_string();
    }
    let head: String = cmd.chars().take(MAX).collect();
    format!("{head}… ({} chars)", cmd.len())
}

/// Source bytes per chunk. Kept a multiple of 3 so every chunk is a whole
/// number of base64 groups and decodes on its own; 48 KiB of source becomes
/// 64 KiB of base64, comfortably inside Linux's 128 KiB limit on a single
/// command-line argument (`MAX_ARG_STRLEN`).
const WRITE_CHUNK_BYTES: usize = 48 * 1024;

/// The shell to write `content` to `path`, split so no single command exceeds
/// the argument-length limit.
///
/// The payload travels base64-encoded, which sidesteps every quoting hazard —
/// a compose file is full of `$`, quotes and newlines. The first command
/// truncates, the rest append.
pub fn write_file_commands(path: &str, content: &str) -> Vec<String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let bytes = content.as_bytes();
    if bytes.is_empty() {
        // Still create (or truncate) the file.
        return vec![format!(": > {path}")];
    }

    bytes
        .chunks(WRITE_CHUNK_BYTES)
        .enumerate()
        .map(|(index, chunk)| {
            let redirect = if index == 0 { ">" } else { ">>" };
            let encoded = STANDARD.encode(chunk);
            format!("printf %s {encoded} | base64 -d {redirect} {path}")
        })
        .collect()
}

/// Write `content` to `path` on the remote box.
pub async fn write_remote_file<F, Fut>(run: &F, path: &str, content: &str) -> Result<(), String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    for cmd in write_file_commands(path, content) {
        run(cmd).await?;
    }
    Ok(())
}

/// Parse `KEY=value` lines into a map, skipping comments and blanks.
pub fn parse_env_pairs(content: &str) -> std::collections::BTreeMap<String, String> {
    let mut pairs = std::collections::BTreeMap::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let value = value.trim();
            if !value.is_empty() {
                pairs.insert(key.trim().to_string(), value.to_string());
            }
        }
    }

    pairs
}

/// The contract fields a buyer's box regenerates or supplies — i.e. the ones a
/// `${KEY}` reference can safely point at.
///
/// Mirrors the selection `compose_env_keys` makes at deploy time
/// (`src/console/commands/cli/deploy.rs`), reading the contract as raw JSON so
/// an unparseable or partially-shaped contract degrades to "nothing protected"
/// rather than failing the bake outright.
pub fn protected_keys_from_contract(contract: &serde_json::Value) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();

    let Some(services) = contract.get("services").and_then(|v| v.as_object()) else {
        return keys;
    };

    for service in services.values() {
        if let Some(fields) = service.get("fields").and_then(|v| v.as_object()) {
            for (name, policy) in fields {
                let protected = matches!(
                    policy.get("mutability").and_then(|v| v.as_str()),
                    Some("generated") | Some("provided")
                );
                if protected {
                    keys.insert(name.clone());
                }
            }
        }

        // The legacy `secret:` list means the same thing as a `generated` field,
        // and a contract can arrive in that shape two ways: written by hand, or
        // round-tripped through `Serialize`, which moves a default-shaped
        // generated secret out of `fields` and into this list. Reading only
        // `fields` made the most ordinary contract look like it protected
        // nothing.
        if let Some(secret) = service.get("secret").and_then(|v| v.as_array()) {
            keys.extend(
                secret
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string),
            );
        }
    }

    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protected(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    /// Compose volumes are global, so two services can legitimately mount the
    /// same one. If they disagree about its fate, the flattened keep-list would
    /// silently take `fixed` — an explicit `generated` overridden by another
    /// block, in the unsafe direction and with no diagnostic.
    #[test]
    fn two_services_disagreeing_about_one_volume_is_refused() {
        let c = contract(serde_json::json!({
            "services": {
                "writer": { "volumes": { "shared_data": { "mutability": "fixed" } } },
                "reader": { "volumes": { "shared_data": { "mutability": "generated" } } }
            }
        }));
        let err = check_volume_declarations(&c).expect_err("conflict must be refused");
        assert!(err.to_string().contains("shared_data"), "{err}");
    }

    /// Agreeing is fine, however many services declare it.
    #[test]
    fn two_services_agreeing_about_one_volume_is_accepted() {
        let c = contract(serde_json::json!({
            "services": {
                "writer": { "volumes": { "shared_models": { "mutability": "fixed" } } },
                "reader": { "volumes": { "shared_models": { "mutability": "fixed" } } }
            }
        }));
        assert!(check_volume_declarations(&c).is_ok());
        assert_eq!(volumes_to_keep(&c), vec!["shared_models".to_string()]);
    }

    /// The set finalize sanitizes against must equal the set derived from the
    /// stored contract. They diverged once: `FinalizeContext` began carrying the
    /// parsed contract, and the flat set was re-derived by serializing it back —
    /// but `Serialize` moves a default-shaped generated secret out of `fields`
    /// and into the legacy `secret:` list, which `protected_keys_from_contract`
    /// does not read. The set came out empty.
    ///
    /// Empty is worse than useless here: `resolve_non_contract_references` then
    /// treats every `${VAR}` as unmanaged and restores its literal value,
    /// undoing the deploy-time parameterization and writing the author's
    /// passwords back into the compose — while the bake reports "Sanitized".
    #[test]
    fn the_protected_set_survives_a_serialization_round_trip() {
        let raw = serde_json::json!({
            "services": {
                "db": {
                    "fields": {
                        "POSTGRES_PASSWORD": {
                            "mutability": "generated",
                            "required": true,
                            "type": "alphanumeric",
                            "min_length": 32
                        }
                    }
                }
            }
        });
        let parsed: crate::cli::config_parser::ConfigContract =
            serde_json::from_value(raw.clone()).expect("contract parses");

        assert_eq!(
            protected_keys_from_contract(&raw),
            protected_keys_from_contract(&serde_json::to_value(&parsed).unwrap()),
            "a round trip must not change which keys are protected"
        );
        assert!(
            protected_keys_from_contract(&raw).contains("POSTGRES_PASSWORD"),
            "and the key must actually be in there"
        );
    }

    fn contract(yaml: serde_json::Value) -> crate::cli::config_parser::ConfigContract {
        serde_json::from_value(yaml).expect("contract parses")
    }

    /// The author declares which volumes survive; the platform stops hardcoding
    /// a list per stack slug.
    #[test]
    fn kept_volumes_come_from_the_contract() {
        let c = contract(serde_json::json!({
            "services": {
                "ollama": { "volumes": { "app_ollama": { "mutability": "fixed" } } },
                "db": { "volumes": { "app_pgdata": { "mutability": "generated" } } }
            }
        }));
        let mut kept = volumes_to_keep(&c);
        kept.sort();
        assert_eq!(kept, vec!["app_ollama".to_string()]);
    }

    #[test]
    fn a_contract_declaring_no_volume_keeps_nothing() {
        let c = contract(serde_json::json!({
            "services": { "app": { "fields": { "SECRET_KEY": { "mutability": "generated", "type": "hex" } } } }
        }));
        assert!(volumes_to_keep(&c).is_empty());
    }

    /// The author decides which volumes are safe to keep, including on services
    /// that regenerate secrets — because a machine cannot tell the difference.
    ///
    /// Measured on real containers: a Postgres data directory stores
    /// `SCRAM-SHA-256$4096:...`, so the password is not in the volume in any
    /// searchable form; n8n keeps its own encryption key inside
    /// `database.sqlite`; a Qdrant volume holds only collections, because Qdrant
    /// reads its API key from the environment at every start. All three look
    /// identical to any automated check — yet the first two must be reset and the
    /// third must be kept. The difference is behavioural, not observable.
    ///
    /// An earlier revision refused a kept volume whenever its service declared a
    /// protected field. That rule would have forced `ai-knowledge-base` to
    /// recompute its embeddings on every buyer's machine — precisely the expense
    /// the snapshot exists to avoid.
    #[test]
    fn a_volume_of_a_service_with_generated_fields_is_the_authors_call() {
        let c = contract(serde_json::json!({
            "services": {
                "qdrant": {
                    "fields": { "QDRANT__SERVICE__API_KEY": { "mutability": "generated", "type": "alphanumeric" } },
                    "volumes": { "kb_qdrant_data": { "mutability": "fixed" } }
                }
            }
        }));
        assert!(
            check_volume_declarations(&c).is_ok(),
            "Qdrant reads its key from the environment; its volume holds only vectors"
        );
        assert_eq!(volumes_to_keep(&c), vec!["kb_qdrant_data".to_string()]);
    }

    #[test]
    fn a_service_without_protected_fields_may_keep_its_volume() {
        let c = contract(serde_json::json!({
            "services": {
                "ollama": { "volumes": { "app_ollama": { "mutability": "fixed" } } },
                "web": { "fields": { "LOG_LEVEL": { "mutability": "editable" } } }
            }
        }));
        assert!(check_volume_declarations(&c).is_ok());
    }

    /// Names now arrive from an author rather than a constant, so the shell
    /// pattern gate applies to them.
    #[test]
    fn an_author_supplied_name_with_shell_syntax_is_refused() {
        let c = contract(serde_json::json!({
            "services": { "app": { "volumes": { "oll*ama": { "mutability": "fixed" } } } }
        }));
        assert!(check_volume_declarations(&c).is_err());
    }

    /// L1 — a keep entry is interpolated into a shell `case` pattern, where
    /// `|`, `)`, `*`, `?` and `[` are all syntax. An entry carrying one of them
    /// would silently match something else, or break the command outright.
    /// Keeping a volume that should have been reset leaks the author's
    /// credentials, so this fails rather than guesses.
    #[test]
    fn a_keep_entry_with_shell_syntax_is_refused() {
        for bad in ["oll*ama", "a|b", "x)y", "a[bc]", "back`tick`", "semi;colon"] {
            assert!(
                volume_reset_commands("/home/trydirect/project", &[bad]).is_err(),
                "`{bad}` must not reach a shell pattern"
            );
        }
    }

    #[test]
    fn ordinary_volume_names_are_accepted() {
        for good in ["ollama", "stackpilot_ollama", "model-cache", "data1"] {
            assert!(
                volume_reset_commands("/home/trydirect/project", &[good]).is_ok(),
                "`{good}` should be usable"
            );
        }
    }

    /// Matching is on whole path segments, so `ollama` keeps
    /// `stackpilot_ollama` without also keeping `not-ollama-backup`.
    #[test]
    fn a_keep_entry_does_not_match_a_longer_unrelated_name() {
        let cmds = volume_reset_commands("/home/trydirect/project", &["ollama"])
            .expect("valid")
            .join(" ; ");
        assert!(
            !cmds.contains("*ollama*"),
            "a bare substring match would also keep `not-ollama-backup`: {cmds}"
        );
    }

    /// H3 — a service reading its values through `env_file:` takes them from the
    /// file, not through `${VAR}`. On the buyer's machine that file is replaced
    /// wholesale from `/etc/stacker/env`, which only carries contract fields and
    /// the buyer's own values, so everything else in it simply disappears.
    #[test]
    fn env_file_values_outside_the_contract_are_reported_as_lost() {
        let compose = "services:\n  app:\n    env_file:\n      - .env\n";
        let env: std::collections::BTreeMap<String, String> = [
            ("SECRET_KEY".to_string(), "value".to_string()),
            ("OLLAMA_MODEL".to_string(), "llama3.1".to_string()),
        ]
        .into_iter()
        .collect();

        let lost =
            env_file_values_lost_on_clone(compose, &env, &protected(["SECRET_KEY"].as_slice()));

        assert_eq!(
            lost,
            vec!["OLLAMA_MODEL".to_string()],
            "contract fields survive; anything else does not"
        );
    }

    #[test]
    fn a_compose_without_env_file_loses_nothing() {
        let compose = "services:\n  app:\n    environment:\n      A: b\n";
        let env: std::collections::BTreeMap<String, String> =
            [("OLLAMA_MODEL".to_string(), "llama3.1".to_string())]
                .into_iter()
                .collect();

        assert!(env_file_values_lost_on_clone(compose, &env, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn env_file_carrying_only_contract_fields_is_fine() {
        let compose = "services:\n  app:\n    env_file: .env\n";
        let env: std::collections::BTreeMap<String, String> =
            [("SECRET_KEY".to_string(), "value".to_string())]
                .into_iter()
                .collect();

        assert!(env_file_values_lost_on_clone(
            compose,
            &env,
            &protected(["SECRET_KEY"].as_slice())
        )
        .is_empty());
    }

    /// H5 — the steps are not transactional. When one fails, the operator has
    /// to be told what already happened, because most of it is not reversible
    /// and a retry against the same box is not equivalent.
    #[test]
    fn nothing_done_means_the_bake_can_be_retried() {
        let advice = recovery_advice(&[FinalizeStage::Read]);
        assert!(
            advice.contains("can be retried"),
            "a read-only failure leaves the box usable: {advice}"
        );
        assert!(!advice.contains("fresh build box"), "no need: {advice}");
    }

    #[test]
    fn modified_files_require_a_fresh_build_box() {
        let advice = recovery_advice(&[FinalizeStage::Read, FinalizeStage::RewriteCompose]);
        assert!(advice.contains("fresh build box"), "{advice}");
        assert!(
            advice.contains("already sanitized") || advice.contains("already-sanitized"),
            "the reason a retry is not equivalent should be stated: {advice}"
        );
    }

    #[test]
    fn a_completed_teardown_is_called_out_as_destructive() {
        let advice = recovery_advice(&[FinalizeStage::Read, FinalizeStage::Teardown]);
        assert!(advice.contains("data volumes"), "{advice}");
        assert!(advice.contains("fresh build box"), "{advice}");
    }

    #[test]
    fn a_completed_identity_reset_means_no_way_back_in() {
        let advice = recovery_advice(&[
            FinalizeStage::Read,
            FinalizeStage::Teardown,
            FinalizeStage::StripIdentity,
        ]);
        assert!(
            advice.contains("no longer accepts"),
            "losing SSH access must be stated plainly: {advice}"
        );
    }

    #[test]
    fn the_advice_lists_what_completed() {
        let advice = recovery_advice(&[FinalizeStage::Read, FinalizeStage::Teardown]);
        assert!(advice.contains("read"), "{advice}");
        assert!(advice.contains("stopped the stack"), "{advice}");
    }

    /// M4 — the payload travels as a shell command, and Linux caps a single
    /// argument at 128 KiB. A large compose must therefore be written in pieces
    /// rather than aborting the sanitize half-way with "Argument list too long".
    #[test]
    fn a_small_file_is_written_in_one_command() {
        let cmds = write_file_commands("/tmp/x", "hello");
        assert_eq!(cmds.len(), 1);
        assert!(
            cmds[0].contains("> /tmp/x"),
            "truncating write: {}",
            cmds[0]
        );
        assert!(!cmds[0].contains(">> /tmp/x"), "not appending: {}", cmds[0]);
    }

    #[test]
    fn a_large_file_is_written_in_appended_chunks() {
        let big = "x".repeat(300_000);
        let cmds = write_file_commands("/tmp/x", &big);

        assert!(cmds.len() > 1, "expected chunking, got {}", cmds.len());
        assert!(cmds[0].contains("> /tmp/x") && !cmds[0].contains(">> /tmp/x"));
        for cmd in &cmds[1..] {
            assert!(cmd.contains(">> /tmp/x"), "chunk must append: {cmd}");
        }
    }

    #[test]
    fn every_chunk_stays_under_the_argument_limit() {
        let big = "y".repeat(500_000);
        for cmd in write_file_commands("/tmp/x", &big) {
            assert!(
                cmd.len() < 128 * 1024,
                "a single command must fit in one argument, got {}",
                cmd.len()
            );
        }
    }

    /// Each chunk has to decode on its own, so the split must fall on a 3-byte
    /// boundary — otherwise base64 padding corrupts the seams.
    #[test]
    fn chunks_round_trip_to_the_original_content() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let original: String = (0..200_000)
            .map(|i| ((i % 26) as u8 + b'a') as char)
            .collect();
        let mut rebuilt = Vec::new();

        for cmd in write_file_commands("/tmp/x", &original) {
            let encoded = cmd.split_whitespace().nth(2).expect("printf %s <payload>");
            rebuilt.extend(STANDARD.decode(encoded).expect("each chunk decodes alone"));
        }

        assert_eq!(String::from_utf8(rebuilt).unwrap(), original);
    }

    #[test]
    fn an_empty_file_still_produces_a_write() {
        let cmds = write_file_commands("/tmp/x", "");
        assert_eq!(cmds.len(), 1, "the file must still be created/truncated");
    }

    /// H6 — a contract that did not resolve must stop the bake, not produce a
    /// confident "Sanitized" line over an image that still carries the author's
    /// credentials.
    #[test]
    fn empty_contract_refuses_the_bake() {
        let err = check_contract_usable(&BTreeSet::new(), false)
            .expect_err("an empty contract cannot sanitize anything");
        let message = err.to_string();
        assert!(
            message.contains("approved"),
            "the message should name the usual cause: {message}"
        );
    }

    #[test]
    fn empty_contract_is_allowed_only_deliberately() {
        assert!(check_contract_usable(&BTreeSet::new(), true).is_ok());
    }

    #[test]
    fn a_contract_with_fields_passes() {
        assert!(check_contract_usable(&protected(["SECRET_KEY"].as_slice()), false).is_ok());
    }

    /// M2 — a project may legitimately ship no `.env`, so its absence is not an
    /// error. What it does mean is that the embedded-secret scan has nothing to
    /// search for, which is a blind spot worth saying out loud — a wrong
    /// `--project-dir` looks exactly the same from here.
    #[test]
    fn missing_env_file_warns_when_secrets_are_declared() {
        let warning = env_scan_warning(
            &std::collections::BTreeMap::new(),
            &protected(["SECRET_KEY"].as_slice()),
        )
        .expect("a blind spot should be reported");
        assert!(
            warning.contains("--project-dir"),
            "the warning should name the likely cause: {warning}"
        );
    }

    #[test]
    fn missing_env_file_is_silent_when_nothing_is_declared() {
        assert!(env_scan_warning(&std::collections::BTreeMap::new(), &BTreeSet::new()).is_none());
    }

    #[test]
    fn present_env_values_warn_about_nothing() {
        let env: std::collections::BTreeMap<String, String> =
            [("SECRET_KEY".to_string(), "value".to_string())]
                .into_iter()
                .collect();
        assert!(env_scan_warning(&env, &protected(["SECRET_KEY"].as_slice())).is_none());
    }

    #[test]
    fn scrub_blanks_contract_declared_keys() {
        let env = "SECRET_KEY=b838f1f2\nOLLAMA_MODEL=llama3.1\n";
        let out = scrub_env_file(env, &protected(["SECRET_KEY"].as_slice()));
        assert!(out.contains("SECRET_KEY=\n"), "blanked:\n{out}");
        assert!(
            out.contains("OLLAMA_MODEL=llama3.1"),
            "non-secret kept:\n{out}"
        );
    }

    /// Without a contract nothing is a declared secret, so nothing is blanked.
    /// The contract is the only authority — no name guessing.
    #[test]
    fn scrub_without_a_contract_blanks_nothing() {
        let env = "DB_PASSWORD=0123456789abcdef0123456789abcdef\nADMIN_USER=admin\n";
        let out = scrub_env_file(env, &BTreeSet::new());
        assert_eq!(out, env);
    }

    /// The DSN case: the credential hides inside a value whose own key is not
    /// declared anywhere.
    #[test]
    fn scrub_blanks_a_value_that_embeds_a_declared_secret() {
        let env = "POSTGRES_PASSWORD=0123456789abcdef0123456789abcdef\n\
                   DATABASE_URL=postgresql://stackpilot:0123456789abcdef0123456789abcdef@db/s\n\
                   REDIS_URL=redis://stackpilot-redis:6379\n";
        let out = scrub_env_file(env, &protected(["POSTGRES_PASSWORD"].as_slice()));

        assert!(out.contains("POSTGRES_PASSWORD=\n"), "declared key:\n{out}");
        assert!(out.contains("DATABASE_URL=\n"), "embedded secret:\n{out}");
        assert!(
            !out.contains("0123456789abcdef0123456789abcdef"),
            "no literal anywhere:\n{out}"
        );
        assert!(
            out.contains("REDIS_URL=redis://stackpilot-redis:6379"),
            "credential-free URL kept:\n{out}"
        );
    }

    /// A short declared value must not blank unrelated lines that happen to
    /// contain it as a substring.
    #[test]
    fn scrub_ignores_short_declared_values_when_scanning_inside_others() {
        let env = "PORT_TOKEN=8080\nPUBLIC_URL=http://host:8080/app\n";
        let out = scrub_env_file(env, &protected(["PORT_TOKEN"].as_slice()));
        assert!(
            out.contains("PORT_TOKEN=\n"),
            "declared key still blanked:\n{out}"
        );
        assert!(
            out.contains("PUBLIC_URL=http://host:8080/app"),
            "short value must not match inside others:\n{out}"
        );
    }

    #[test]
    fn scrub_preserves_comments_and_blank_lines() {
        let env = "# Secrets\n\nSECRET_KEY=abc\n";
        let out = scrub_env_file(env, &protected(["SECRET_KEY"].as_slice()));
        assert_eq!(out, "# Secrets\n\nSECRET_KEY=\n");
    }

    #[test]
    fn scrub_keeps_values_containing_equals_signs() {
        // A blanked key must not be confused by '=' inside a kept value.
        let env = "OLLAMA_MODEL=llama3.1\nJWT_SECRET=a=b=c\n";
        let out = scrub_env_file(env, &protected(["JWT_SECRET"].as_slice()));
        assert!(out.contains("OLLAMA_MODEL=llama3.1"), "kept:\n{out}");
        assert!(out.contains("JWT_SECRET=\n"), "blanked:\n{out}");
    }

    /// The author's own access must not survive into a buyer's server.
    ///
    /// Hetzner's cloud-init *appends* the buyer's key to `authorized_keys`; it
    /// never truncates the file. An author key left in the image therefore
    /// grants its holder root on every server ever cloned from that snapshot —
    /// the same class of defect as the shared host keys, and a worse one.
    #[test]
    fn identity_reset_removes_operator_access_to_the_image() {
        let cmds = identity_reset_commands().join(" ; ");
        assert!(
            cmds.contains("/root/.ssh/authorized_keys"),
            "the author's SSH access must not be baked in: {cmds}"
        );
        assert!(
            cmds.contains("/home/*/.ssh/authorized_keys"),
            "non-root accounts carry authorized_keys too: {cmds}"
        );
    }

    /// A registry login performed during the build leaves base64 credentials in
    /// `~/.docker/config.json`, which the snapshot would hand to every buyer.
    #[test]
    fn identity_reset_removes_registry_credentials() {
        let cmds = identity_reset_commands().join(" ; ");
        assert!(
            cmds.contains("/root/.docker/config.json"),
            "registry credentials must not be baked in: {cmds}"
        );
    }

    /// Private keys and the operator's known_hosts are equally author-specific.
    #[test]
    fn identity_reset_removes_operator_private_keys() {
        let cmds = identity_reset_commands().join(" ; ");
        assert!(
            cmds.contains("/root/.ssh/id_"),
            "operator private keys must not be baked in: {cmds}"
        );
        assert!(
            cmds.contains("known_hosts"),
            "known_hosts is author-specific: {cmds}"
        );
    }

    /// The status-panel agent is kept in the image as a platform service, but
    /// its Vault client credential and registration belong to the build box:
    /// every buyer's disk would otherwise carry them.
    #[test]
    fn identity_reset_removes_the_build_box_agent_identity() {
        let cmds = identity_reset_commands().join(" ; ");
        assert!(
            cmds.contains("/home/trydirect/.vault/certs/client.key"),
            "agent mTLS key: {cmds}"
        );
        assert!(
            cmds.contains("/home/trydirect/.vault/certs/client.crt"),
            "agent mTLS certificate: {cmds}"
        );
        assert!(
            cmds.contains("/etc/status-panel/registration.json"),
            "agent registration: {cmds}"
        );
        assert!(
            !cmds.contains("ca.crt"),
            "the public CA certificate stays: {cmds}"
        );
    }

    #[test]
    fn identity_reset_covers_host_keys_machine_id_and_cloud_init() {
        let cmds = identity_reset_commands().join(" ; ");
        assert!(cmds.contains("/etc/ssh/ssh_host_*"), "host keys: {cmds}");
        assert!(cmds.contains("/etc/machine-id"), "machine-id: {cmds}");
        assert!(
            cmds.contains("/var/lib/cloud/instance"),
            "cloud-init: {cmds}"
        );
    }

    #[test]
    fn volume_reset_preserves_the_kept_volumes() {
        let cmds = volume_reset_commands("/home/trydirect/project", &["ollama"])
            .expect("valid keep list")
            .join(" ; ");
        assert!(
            cmds.contains("docker compose down"),
            "stack stopped: {cmds}"
        );
        assert!(
            cmds.contains(r#"case "$v" in ollama)"#),
            "kept volume skipped: {cmds}"
        );
    }

    /// The comment used to promise that keeping `ollama` would not also keep
    /// `not-ollama-backup`. It did keep it: one of the generated patterns was
    /// `*[-_]ollama[-_]*`, which that name matches. The test only checked that
    /// the literal `*ollama*` was absent, so it passed against the bug.
    #[test]
    fn a_kept_name_does_not_match_a_longer_one() {
        let cmds = volume_reset_commands("/home/trydirect/project", &["ollama"])
            .expect("valid")
            .join(" ; ");

        // Exactly the declared name, nothing wider.
        assert!(cmds.contains(r#"case "$v" in ollama)"#), "{cmds}");
        for wider in ["*ollama*", "*[-_]ollama", "ollama[-_]*", "*[-_]ollama[-_]*"] {
            assert!(
                !cmds.contains(wider),
                "`{wider}` would also keep `not-ollama-backup`: {cmds}"
            );
        }
    }

    /// Regression: enumerating the host would delete the nginx-proxy-manager
    /// ingress' certificates and the agent's state, and would abort the bake on
    /// the first volume still held by a running container.
    #[test]
    fn volume_reset_never_enumerates_the_whole_host() {
        for keep in [&[][..], &["ollama"][..]] {
            let cmds = volume_reset_commands("/home/trydirect/project", keep)
                .expect("valid keep list")
                .join(" ; ");
            assert!(
                !cmds.contains("docker volume ls -q |"),
                "must not pipe an unfiltered host-wide listing: {cmds}"
            );
            assert!(
                cmds.contains("docker compose config --volumes"),
                "volume list must come from the project's compose: {cmds}"
            );
            assert!(
                cmds.contains("--filter label=com.docker.compose.volume="),
                "removal must be scoped by compose's own label: {cmds}"
            );
        }
    }

    #[test]
    fn volume_reset_without_a_keep_list_skips_nothing() {
        let cmds = volume_reset_commands("/home/trydirect/project", &[])
            .expect("valid keep list")
            .join(" ; ");
        assert!(!cmds.contains("case "), "no skip clause: {cmds}");
    }

    #[test]
    fn parse_env_pairs_skips_comments_blanks_and_empty_values() {
        let env = "# header\n\nA=1\nEMPTY=\nB=two\n";
        let pairs = parse_env_pairs(env);
        assert_eq!(pairs.get("A").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("B").map(String::as_str), Some("two"));
        assert!(!pairs.contains_key("EMPTY"), "empty value is not a secret");
    }

    #[test]
    fn protected_keys_cover_generated_and_provided_only() {
        let contract = serde_json::json!({
            "services": {
                "db": { "fields": {
                    "POSTGRES_PASSWORD": { "mutability": "generated" },
                    "POSTGRES_USER": { "mutability": "fixed" }
                }},
                "app": { "fields": {
                    "LICENSE_KEY": { "mutability": "provided" },
                    "LOG_LEVEL": { "mutability": "editable" }
                }}
            }
        });
        let keys = protected_keys_from_contract(&contract);
        assert!(keys.contains("POSTGRES_PASSWORD"));
        assert!(keys.contains("LICENSE_KEY"));
        assert!(!keys.contains("POSTGRES_USER"), "fixed is not regenerated");
        assert!(!keys.contains("LOG_LEVEL"), "editable is not regenerated");
    }

    #[test]
    fn protected_keys_from_a_shapeless_contract_is_empty() {
        assert!(protected_keys_from_contract(&serde_json::Value::Null).is_empty());
    }

    const PANEL_DIR_LABELS: &str = r#"{"com.docker.compose.project.working_dir":"/home/trydirect/statuspanel","my.stacker.service":"statuspanel_agent"}"#;

    fn image_labels(contract: serde_json::Value) -> String {
        serde_json::json!({ PLATFORM_CONTRACT_LABEL: contract.to_string() }).to_string()
    }

    fn panel_contract() -> serde_json::Value {
        serde_json::json!({ "services": { "agent": { "fields": {
            "AGENT_TOKEN": { "mutability": "provided" },
            "STATUS_PANEL_PASSWORD": { "mutability": "generated", "type": "hex", "min_length": 32 },
            "DASHBOARD_URL": { "mutability": "editable" },
            "POLLING_TIMEOUT_SECS": { "mutability": "fixed" }
        } } } })
    }

    #[test]
    fn the_panel_contract_protects_provided_and_generated_fields() {
        let found = platform_contract_from_labels(
            "status panel",
            PANEL_DIR_LABELS,
            &image_labels(panel_contract()),
        )
        .expect("a labelled image is accepted");
        assert_eq!(found.project_dir, "/home/trydirect/statuspanel");
        assert_eq!(
            found.protected,
            protected(&["AGENT_TOKEN", "STATUS_PANEL_PASSWORD"])
        );
    }

    /// The decision of 2026-12-10: no label stops the bake.
    #[test]
    fn an_image_without_the_contract_label_stops_the_bake() {
        for labels in ["null", "{}", r#"{"my.stacker.config_contract":""}"#] {
            let err = platform_contract_from_labels("status panel", PANEL_DIR_LABELS, labels)
                .expect_err("no contract must refuse");
            assert!(err.contains(PLATFORM_CONTRACT_LABEL), "{err}");
            assert!(err.contains("fresh build box"), "{err}");
        }
    }

    #[test]
    fn a_contract_the_parser_rejects_stops_the_bake() {
        let bad = serde_json::json!({ "services": { "agent": { "fields": {
            "AGENT_TOKEN": { "mutability": "readonly" }
        } } } });
        let err =
            platform_contract_from_labels("status panel", PANEL_DIR_LABELS, &image_labels(bad))
                .expect_err("an unparseable contract must refuse");
        assert!(err.contains("could not be parsed"), "{err}");

        let not_json = serde_json::json!({ PLATFORM_CONTRACT_LABEL: "{not json" }).to_string();
        assert!(
            platform_contract_from_labels("status panel", PANEL_DIR_LABELS, &not_json).is_err()
        );
    }

    #[test]
    fn a_contract_that_protects_nothing_stops_the_bake() {
        let none = serde_json::json!({ "services": { "agent": { "fields": {
            "DASHBOARD_URL": { "mutability": "editable" }
        } } } });
        let err =
            platform_contract_from_labels("status panel", PANEL_DIR_LABELS, &image_labels(none))
                .expect_err("nothing protected must refuse");
        assert!(err.contains("no field provided or generated"), "{err}");
    }

    /// The directory goes into shell commands unquoted.
    #[test]
    fn an_unusable_project_dir_stops_the_bake() {
        for dir in ["", "relative/dir", "/home/x; rm -rf /", "/home/../etc"] {
            let labels =
                serde_json::json!({ "com.docker.compose.project.working_dir": dir }).to_string();
            assert!(
                platform_contract_from_labels(
                    "status panel",
                    &labels,
                    &image_labels(panel_contract())
                )
                .is_err(),
                "{dir}"
            );
        }
    }

    #[test]
    fn container_ids_are_deduplicated_and_must_be_hex() {
        assert_eq!(
            parse_container_ids("abc123\nabc123\n\ndef456\n").unwrap(),
            vec!["abc123".to_string(), "def456".to_string()]
        );
        assert!(parse_container_ids("").unwrap().is_empty());
        assert!(parse_container_ids("abc; rm -rf /").is_err());
    }

    /// `environment:` overrides `env_file:`, so a literal there survives a
    /// cleared .env. Comments mention key names and must not count.
    #[test]
    fn a_compose_pinning_a_protected_key_is_found() {
        let compose = "services:\n  agent:\n    environment:\n      # DEPLOYMENT_HASH is not pinned here\n      - DASHBOARD_URL=https://x\n      - AGENT_TOKEN=abc\n  web:\n    environment:\n      STATUS_PANEL_PASSWORD: \"x\"\n";
        let keys = protected(&["AGENT_TOKEN", "STATUS_PANEL_PASSWORD", "DEPLOYMENT_HASH"]);
        assert_eq!(
            pinned_protected_keys(compose, &keys),
            vec![
                "AGENT_TOKEN".to_string(),
                "STATUS_PANEL_PASSWORD".to_string()
            ]
        );
        let clean = "services:\n  agent:\n    env_file:\n      - .env\n    environment:\n      - DASHBOARD_URL=https://x\n";
        assert!(pinned_protected_keys(clean, &keys).is_empty());
    }

    /// The containers are read back after the recreate; a value left behind
    /// is named, never printed.
    #[test]
    fn a_protected_value_left_in_a_container_is_named_without_its_value() {
        let keys = protected(&["AGENT_TOKEN", "STATUS_PANEL_PASSWORD"]);
        let dump = "[\"AGENT_TOKEN=\",\"DASHBOARD_URL=https://x\"]\n[\"STATUS_PANEL_PASSWORD=s3cr3t-value\",\"PATH=/bin\"]\n";
        let left = env_keys_with_values(dump, &keys).unwrap();
        assert_eq!(left, vec!["STATUS_PANEL_PASSWORD".to_string()]);
        assert!(!format!("{left:?}").contains("s3cr3t"));
        assert!(env_keys_with_values("[\"AGENT_TOKEN=\"]", &keys)
            .unwrap()
            .is_empty());
        assert!(env_keys_with_values("not json", &keys).is_err());
    }

    #[test]
    fn the_panel_is_recreated_from_its_own_project_dir() {
        let cmd = platform_recreate_command("/home/trydirect/statuspanel");
        assert!(
            cmd.starts_with("cd /home/trydirect/statuspanel && "),
            "{cmd}"
        );
        assert!(cmd.contains("--force-recreate"), "{cmd}");
        assert!(
            image_labels_command("abc123").contains("{{json .Config.Labels}}"),
            "the docker template must reach the shell with single braces"
        );
    }

    #[test]
    fn a_failure_after_the_panel_was_cleared_asks_for_a_fresh_box() {
        let advice = recovery_advice(&[
            FinalizeStage::Read,
            FinalizeStage::Teardown,
            FinalizeStage::PlatformEnv,
        ]);
        assert!(advice.contains("status panel"), "{advice}");
        assert!(advice.contains("fresh build box"), "{advice}");
    }

    /// A contract that declares nothing keeps nothing — the same default the
    /// stack-slug `match` used to give an unlisted stack, now without needing
    /// the platform to know the stack at all.
    #[test]
    fn a_contract_that_declares_nothing_keeps_nothing() {
        let empty = crate::cli::config_parser::ConfigContract::default();
        assert!(volumes_to_keep(&empty).is_empty());
        assert!(check_volume_declarations(&empty).is_ok());
    }

    #[test]
    fn the_boot_unit_runs_the_baked_stack_with_the_buyers_env() {
        let unit = compose_unit_file("/home/trydirect/project");
        assert!(
            unit.contains("WorkingDirectory=/home/trydirect/project\n"),
            "{unit}"
        );
        assert!(unit.contains("ConditionPathIsDirectory=/home/trydirect/project\n"));
        // The buyer's values reach Compose only through ./.env.
        assert!(
            unit.contains("install -o root -g root -m 0600 /etc/stacker/env ./.env"),
            "{unit}"
        );
        assert!(unit.contains("ExecStart=/usr/bin/docker compose up -d --remove-orphans\n"));
        assert!(unit.contains("WantedBy=multi-user.target"));
    }

    /// The unit lands where the deploy put the stack, not at a default path:
    /// a CLI deploy uses /home/trydirect/<identity>.
    #[test]
    fn the_boot_unit_follows_the_project_dir() {
        let unit = compose_unit_file("/home/trydirect/preview-daemon");
        assert!(unit.contains("WorkingDirectory=/home/trydirect/preview-daemon\n"));
        assert!(!unit.contains("/home/trydirect/project"));
    }

    /// Enabled for boot, never started: the stack was just torn down for the
    /// snapshot.
    #[test]
    fn the_boot_unit_is_enabled_not_started() {
        let cmds = compose_unit_enable_commands();
        assert!(cmds.contains(&"systemctl daemon-reload".to_string()));
        assert!(cmds.contains(&format!("systemctl enable {COMPOSE_UNIT_NAME}")));
        assert!(cmds
            .iter()
            .all(|c| !c.contains("--now") && !c.contains("start") && !c.contains("restart")));
    }

    #[test]
    fn a_failure_after_the_boot_unit_says_so() {
        let advice = recovery_advice(&[
            FinalizeStage::Read,
            FinalizeStage::Teardown,
            FinalizeStage::BootUnit,
        ]);
        assert!(
            advice.contains("installed and enabled the boot unit"),
            "{advice}"
        );
        assert!(advice.contains("Deploy a fresh build box"), "{advice}");
    }

    /// Finalize ends by flushing: a boot unit written seconds before the
    /// snapshot reached preview-base v4 as an empty (masked) file.
    #[test]
    fn finalize_flushes_the_disk_before_the_snapshot() {
        assert_eq!(flush_commands(), vec!["sync".to_string()]);
    }
}
