//! Preview-only validation behind `stacker config validate --preview`.
//!
//! A managed preview builds and runs a config in a clean machine that has
//! only the project's own files and its env files. No shell exports, no
//! pre-created Docker networks, no host data directories — so a config that
//! builds fine on a developer machine can fail as a preview. The checks here
//! (W005–W010) flag exactly that class of problems; they run only with
//! `--preview`, so plain `stacker config validate` is unchanged.
//!
//! The checks look at the config the way the preview will: `${VAR}`
//! references are filled from the project's env files only (`.env.example`
//! and the `env_file`, default `.env` — the same files the parser falls back
//! to, see `load_env_file_vars_from_yaml` in `config_parser`), never from
//! this machine's process environment. A reference only a shell export
//! satisfies is therefore reported, because the preview has no shell.
//!
//! Scope note: the `networks:` of the *generated* compose file is Stacker's
//! own output (see `generator/compose.rs`, which joins proxied services to
//! the shared `default_network`), not user config — W005 only reads a
//! compose file the config points at via `deploy.compose_file`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path};

use crate::cli::config_parser::{
    deserialize_config_value, inactive_deploy_sections, load_env_file_vars_from_yaml, AppType,
    StackerConfig,
};
use crate::cli::error::{Severity, ValidationIssue};

/// Run every preview-only check against one config file.
///
/// `raw_content` is the file's text as written (references preserved) and
/// `target_override` is the CLI's `--target`, which decides — exactly as the
/// parser does — whether `deploy.server` or `deploy.cloud` is inactive and
/// therefore never resolved.
pub fn validate_preview(
    config_path: &Path,
    raw_content: &str,
    target_override: Option<&str>,
) -> Vec<ValidationIssue> {
    let Ok(raw) = serde_yaml::from_str::<serde_yaml::Value>(raw_content) else {
        // The syntax error is reported by the regular validation path.
        return Vec::new();
    };

    let vars = load_env_file_vars_from_yaml(config_path, raw_content);
    let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));

    // One pass over the raw tree: report W006 for references the preview
    // cannot fill, and fill the rest the way the preview would — the field
    // checks below then see the preview's values.
    let (mut issues, resolved) = preview_view(&raw, &vars, target_override);
    let Ok(config) = deserialize_config_value(resolved) else {
        return issues;
    };

    issues.extend(external_network_issues(&config, config_dir));
    issues.extend(php_fpm_issues(&config, config_dir));
    issues.extend(bind_mount_issues(&config));
    issues.extend(fixed_image_tag_issues(&raw, &config));
    issues.extend(fixed_host_port_issues(&config));
    issues
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// The preview's view of the config (W006 + reference filling)
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// Walk the raw tree once: collect the W006 issues and return a copy of the
/// tree with references filled from `vars` only (the preview's env files).
fn preview_view(
    raw: &serde_yaml::Value,
    vars: &HashMap<String, String>,
    target_override: Option<&str>,
) -> (Vec<ValidationIssue>, serde_yaml::Value) {
    let (skip_server, skip_cloud) = inactive_deploy_sections(raw, target_override);
    let mut walker = Walker {
        vars,
        skip_server,
        skip_cloud,
        seen: HashSet::new(),
        issues: Vec::new(),
    };
    let mut resolved = raw.clone();
    walker.walk(&mut resolved, "");
    (walker.issues, resolved)
}

struct Walker<'a> {
    vars: &'a HashMap<String, String>,
    skip_server: bool,
    skip_cloud: bool,
    /// (field path, variable name) pairs already reported.
    seen: HashSet<(String, String)>,
    issues: Vec<ValidationIssue>,
}

impl Walker<'_> {
    fn walk(&mut self, value: &mut serde_yaml::Value, path: &str) {
        match value {
            serde_yaml::Value::String(text) => {
                for (name, required) in references(text) {
                    if required
                        && !self.vars.contains_key(&name)
                        && self.seen.insert((path.to_string(), name.clone()))
                    {
                        self.issues.push(ValidationIssue {
                            severity: Severity::Warning,
                            code: "W006".to_string(),
                            message: format!(
                                "${{{name}}} has no value in the env files the preview has \
                                 (.env.example and the env_file, default .env) — a value exported \
                                 on this machine is not there. Fix: set {name} in that env file, \
                                 or replace the reference with a literal."
                            ),
                            field: Some(path.to_string()),
                        });
                    }
                }
                let filled = resolve_preview_value(text, self.vars);
                *text = filled;
            }
            serde_yaml::Value::Sequence(items) => {
                for (index, item) in items.iter_mut().enumerate() {
                    self.walk(item, &format!("{path}[{index}]"));
                }
            }
            serde_yaml::Value::Mapping(map) => {
                for (key, item) in map.iter_mut() {
                    let Some(key) = key.as_str() else {
                        continue;
                    };
                    // The parser leaves the inactive deploy section alone
                    // (`inactive_deploy_sections`), so a missing value there
                    // never fails the preview either.
                    if path == "deploy"
                        && ((key == "server" && self.skip_server)
                            || (key == "cloud" && self.skip_cloud))
                    {
                        continue;
                    }
                    let child = if path.is_empty() {
                        key.to_string()
                    } else {
                        format!("{path}.{key}")
                    };
                    self.walk(item, &child);
                }
            }
            _ => {}
        }
    }
}

/// The `${...}` references in a string: the variable name and whether the
/// reference is required (nothing covers a missing value). `${VAR}` and
/// `${VAR:?…}` are required; the `:-`, `-`, `:+`, `+` forms fall back or
/// drop out, so a missing value is not a problem for them.
fn references(value: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let Some(len) = rest[start + 2..].find('}') else {
            break;
        };
        let inner = &rest[start + 2..start + 2 + len];
        if let Some((name, modifier)) = split_reference(inner) {
            let required =
                modifier.is_empty() || modifier.starts_with(":?") || modifier.starts_with('?');
            out.push((name.to_string(), required));
        }
        rest = &rest[start + 2 + len + 1..];
    }
    out
}

/// Split `${NAME<modifier>}` at the first character that cannot be part of
/// the name. The modifiers are the compose ones: `:-x`, `-x`, `:?x`, `?x`,
/// `:+x`, `+x`.
fn split_reference(inner: &str) -> Option<(&str, &str)> {
    let end = inner
        .find(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
        .unwrap_or(inner.len());
    let name = &inner[..end];
    let first = name.chars().next()?;
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return None;
    }
    Some((name, &inner[end..]))
}

/// Fill `${...}` references from `vars` (and only from there), keeping
/// compose's fallback semantics. A required reference with no value is left
/// exactly as written — W006 has already reported it.
fn resolve_preview_value(value: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let Some(len) = rest[start + 2..].find('}') else {
            break;
        };
        out.push_str(&rest[..start]);
        let inner = &rest[start + 2..start + 2 + len];
        let replacement = split_reference(inner).and_then(|(name, modifier)| {
            match (vars.get(name), modifier) {
                // `:+x`/`+x` substitute the replacement when set, nothing
                // when missing.
                (Some(_), m) if m.starts_with(":+") => Some(m[2..].to_string()),
                (Some(_), m) if m.starts_with('+') => Some(m[1..].to_string()),
                (Some(found), _) => Some(found.clone()),
                (None, m) if m.starts_with(":-") => Some(m[2..].to_string()),
                (None, m) if m.starts_with('-') => Some(m[1..].to_string()),
                (None, m) if m.starts_with(":+") || m.starts_with('+') => Some(String::new()),
                // Required and missing: keep the reference as written.
                (None, _) => None,
            }
        });
        match replacement {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + 2 + len + 1]),
        }
        rest = &rest[start + 2 + len + 1..];
    }
    out.push_str(rest);
    out
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// W005 — external networks
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// W005 — a `networks:` entry marked `external` in the compose file the
/// deploy runs instead of generating one (`deploy.compose_file`). A preview
/// machine is clean: the network does not exist there and `docker compose
/// up` refuses to start ("declared as external but could not be found").
fn external_network_issues(config: &StackerConfig, config_dir: &Path) -> Vec<ValidationIssue> {
    let compose_file = config
        .resolve_environment_config(None)
        .ok()
        .flatten()
        .and_then(|(_, environment)| environment.compose_file)
        .or_else(|| config.deploy.compose_file.clone());
    let Some(compose_file) = compose_file else {
        return Vec::new();
    };
    // A compose file that is not there fails the deploy itself; not
    // preview-specific, so it is not a preview warning.
    let Ok(text) = std::fs::read_to_string(config_dir.join(&compose_file)) else {
        return Vec::new();
    };
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return Vec::new();
    };

    let mut issues = Vec::new();
    for name in external_network_names(&doc) {
        issues.push(ValidationIssue {
            severity: Severity::Warning,
            code: "W005".to_string(),
            message: format!(
                "networks.{name} is marked external in {}, but a preview starts on a clean \
                 machine where that network does not exist — `docker compose up` fails with \
                 \"declared as external but could not be found\". Fix: drop `external: true` \
                 (Compose then creates the network), or keep this network out of preview deploys.",
                compose_file.display()
            ),
            field: Some(format!("networks.{name}.external")),
        });
    }
    issues
}

/// The names under top-level `networks:` that are marked external — either
/// `external: true`/`external: {name: …}` on the entry, or a bare `true`.
fn external_network_names(doc: &serde_yaml::Value) -> Vec<String> {
    let Some(networks) = doc.get("networks").and_then(|n| n.as_mapping()) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (key, spec) in networks {
        let Some(name) = key.as_str() else {
            continue;
        };
        let external = match spec {
            serde_yaml::Value::Bool(flag) => *flag,
            serde_yaml::Value::Mapping(_) => match spec.get("external") {
                Some(serde_yaml::Value::Bool(flag)) => *flag,
                Some(serde_yaml::Value::Null) => true,
                Some(serde_yaml::Value::Mapping(_)) => true,
                _ => false,
            },
            _ => false,
        };
        if external {
            names.push(name.to_string());
        }
    }
    names
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// W007 — php-fpm-only app
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// W007 — an app that runs php-fpm (FastCGI) and nothing that serves HTTP.
/// A preview probes the published port over HTTP and never gets an answer.
fn php_fpm_issues(config: &StackerConfig, config_dir: &Path) -> Vec<ValidationIssue> {
    let (runs_fpm, has_web_server, field) = app_http_surface(config, config_dir);
    if !runs_fpm || has_web_server {
        return Vec::new();
    }
    vec![ValidationIssue {
        severity: Severity::Warning,
        code: "W007".to_string(),
        message: "the app runs php-fpm (FastCGI), which speaks no HTTP — a preview probes the \
                  published port over HTTP and never gets an answer. Fix: put a web server in \
                  front (e.g. nginx + php-fpm), or set app.command to a process that serves HTTP."
            .to_string(),
        field: Some(field),
    }]
}

/// What the app container runs, in the terms W007 needs: whether it runs
/// php-fpm, whether something in it serves HTTP, and where the run command
/// comes from (the field to blame).
///
/// Detection is positive-only — a command or image that does not look like
/// php-fpm is assumed to serve HTTP. php-fpm images and base images carry
/// `fpm` in their name/tag by convention, which is what the image and
/// Dockerfile-base cases match on.
fn app_http_surface(config: &StackerConfig, config_dir: &Path) -> (bool, bool, String) {
    if let Some(command) = &config.app.command {
        // `command:` overrides the image's CMD — what runs is known exactly.
        return (
            mentions_fpm(command),
            mentions_web_server(command),
            "app.command".to_string(),
        );
    }
    if let Some(dockerfile) = &config.app.dockerfile {
        let text = std::fs::read_to_string(config_dir.join(dockerfile)).unwrap_or_default();
        let commands = dockerfile_run_commands(&text);
        if commands.is_empty() {
            // No CMD/ENTRYPOINT: the base image's own command runs.
            let base = dockerfile_base_image(&text).unwrap_or_default();
            return (
                mentions_fpm(&base),
                mentions_web_server(&base),
                "app.dockerfile".to_string(),
            );
        }
        return (
            commands.iter().any(|line| mentions_fpm(line)),
            commands.iter().any(|line| mentions_web_server(line)),
            "app.dockerfile".to_string(),
        );
    }
    if let Some(image) = &config.app.image {
        // The image's command cannot be known without pulling it; this
        // matches the php-fpm images by their conventional `fpm` name/tag.
        return (
            mentions_fpm(image),
            mentions_web_server(image),
            "app.image".to_string(),
        );
    }
    match config.app.app_type {
        // The generated php template is `FROM php:8.3-fpm-alpine` with no
        // CMD (generator/dockerfile.rs), so the base image's php-fpm
        // entrypoint runs. The other generated templates run a web stack.
        AppType::Php => (true, false, "app.type".to_string()),
        _ => (false, false, "app.type".to_string()),
    }
}

fn mentions_fpm(text: &str) -> bool {
    text.contains("fpm")
}

fn mentions_web_server(text: &str) -> bool {
    ["nginx", "httpd", "apache", "caddy", "lighttpd"]
        .iter()
        .any(|server| text.contains(server))
}

/// The `CMD`/`ENTRYPOINT` lines of a Dockerfile — the commands the container
/// runs. Multi-line continuations are followed only in the first line, which
/// is enough for the positive detection W007 does.
fn dockerfile_run_commands(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            instruction(line, "CMD").or_else(|| instruction(line, "ENTRYPOINT"))
        })
        .map(|rest| rest.to_string())
        .collect()
}

/// The base image of the last `FROM` line — the stage that gets run.
fn dockerfile_base_image(text: &str) -> Option<String> {
    let mut base = None;
    for line in text.lines() {
        if let Some(rest) = instruction(line.trim(), "FROM") {
            let image = rest
                .split_whitespace()
                .find(|token| !token.starts_with("--"))?;
            base = Some(image.to_string());
        }
    }
    base
}

/// The argument of a Dockerfile instruction, when `line` starts it (the name
/// must end there, so `CMDLINE=1` is not a `CMD`).
fn instruction<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(name)?;
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some(rest.trim())
    } else {
        None
    }
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// W008 — bind mounts the preview machine cannot have
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// W008 — a bind mount whose source is outside the project directory or
/// absolute. A preview machine is clean and does not have that path: Docker
/// creates an empty directory in its place and the app starts against
/// missing data. Named volumes are fine — Compose creates them.
fn bind_mount_issues(config: &StackerConfig) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    for entry in &config.app.volumes {
        if let Some(issue) = bind_mount_issue("app.volumes", entry) {
            issues.push(issue);
        }
    }
    for service in &config.services {
        let field = format!("services.{}.volumes", service.name);
        for entry in &service.volumes {
            if let Some(issue) = bind_mount_issue(&field, entry) {
                issues.push(issue);
            }
        }
    }
    issues
}

fn bind_mount_issue(field: &str, entry: &str) -> Option<ValidationIssue> {
    let (source, _) = entry.split_once(':')?;
    if source.contains("${") {
        return None; // an unfilled reference — W006 reports it
    }
    let absolute = source.starts_with('/') || source.starts_with('~');
    let path_like = source.starts_with('.') || source.contains('/') || source.contains('\\');
    if !absolute && !path_like {
        return None; // a named volume — Compose creates it
    }
    let escaping = !absolute && escapes_project(source);
    if !absolute && !escaping {
        return None; // a project-relative path — the preview has it
    }

    let problem = if absolute {
        "sources an absolute host path"
    } else {
        "sources a path outside the project directory"
    };
    Some(ValidationIssue {
        severity: Severity::Warning,
        code: "W008".to_string(),
        message: format!(
            "bind mount '{entry}' {problem} — a preview machine only has the project's own \
             files, so Docker creates an empty directory in its place and the app starts \
             against missing data. Fix: keep the source inside the project directory (a \
             relative source like ./data), or use a named volume."
        ),
        field: Some(field.to_string()),
    })
}

/// Whether `source`, resolved relative to the project directory, leaves it:
/// every `..` is counted against the directories below the root.
fn escapes_project(source: &str) -> bool {
    let mut depth = 0usize;
    for component in Path::new(source).components() {
        match component {
            Component::ParentDir if depth == 0 => return true,
            Component::ParentDir => depth -= 1,
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// W009 — app.image pins a fixed tag and nothing builds
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// W009 — `app.image` pins a fixed tag and there is no build: a preview
/// pulls that image and never compiles the code under review. An
/// `app.image` whose tag is a `${...}` reference is left alone — the
/// pipeline fills the tag with the build it wants the preview to run.
fn fixed_image_tag_issues(raw: &serde_yaml::Value, config: &StackerConfig) -> Vec<ValidationIssue> {
    let Some(image) = raw
        .get("app")
        .and_then(|app| app.get("image"))
        .and_then(|image| image.as_str())
    else {
        return Vec::new();
    };
    // No tag at all means the fixed `latest` — Docker pulls it just the same.
    if image.contains("${") {
        return Vec::new();
    }
    if config.app.build.is_some() || config.app.dockerfile.is_some() {
        return Vec::new(); // the preview builds this checkout
    }
    vec![ValidationIssue {
        severity: Severity::Warning,
        code: "W009".to_string(),
        message: format!(
            "app.image pins the fixed tag '{image}' and there is no app.build or app.dockerfile \
             — a preview pulls that image and never compiles the code under review, so it shows \
             the released image instead of the change. Fix: add app.build (or app.dockerfile) so \
             the preview builds this checkout, or point app.image at the tag your CI publishes \
             for this commit."
        ),
        field: Some("app.image".to_string()),
    }]
}

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// W010 — fixed host ports
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

/// W010 — a `ports` entry that pins a host port. Previews publish container
/// ports only: the routing reads whatever host port Docker assigns, and a
/// pinned one collides with the other services on the machine (and with the
/// next preview).
fn fixed_host_port_issues(config: &StackerConfig) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    for entry in &config.app.ports {
        if let Some(issue) = fixed_host_port_issue("app.ports", entry) {
            issues.push(issue);
        }
    }
    for service in &config.services {
        let field = format!("services.{}.ports", service.name);
        for entry in &service.ports {
            if let Some(issue) = fixed_host_port_issue(&field, entry) {
                issues.push(issue);
            }
        }
    }
    issues
}

fn fixed_host_port_issue(field: &str, entry: &str) -> Option<ValidationIssue> {
    if entry.contains("${") {
        return None; // an unfilled reference — W006 reports it
    }
    let (host, container) = pinned_host_port(entry)?;
    // The container-only form pins nothing — the preview is fine with it.
    Some(ValidationIssue {
        severity: Severity::Warning,
        code: "W010".to_string(),
        message: format!(
            "ports entry '{entry}' pins host port {host} — previews publish container ports \
             only: the routing reads whatever host port Docker assigns, and a pinned one \
             collides with the other services on the machine. Fix: publish the container \
             port alone (e.g. \"{container}\") and let the preview assign the host port."
        ),
        field: Some(field.to_string()),
    })
}

/// The host and container ports of a compose short-syntax entry when it pins
/// a host port (`8080:80`, `127.0.0.1:8080:80`, `8000-8010:80`, and the
/// bracketed IPv6 form). `None` for the container-only form (`80`), which
/// lets Docker pick the host port.
fn pinned_host_port(entry: &str) -> Option<(String, String)> {
    let mapping = entry.split('/').next().unwrap_or(entry);
    let mapping = match mapping.strip_prefix('[') {
        // `[::1]:8080:80` — drop the bracketed host IP before splitting.
        Some(rest) => {
            let (_, remainder) = rest.split_once(']')?;
            remainder.trim_start_matches(':')
        }
        None => mapping,
    };
    let parts: Vec<&str> = mapping.split(':').collect();
    let (host, container) = match parts.as_slice() {
        [_container] => return None,
        [host, container] => (*host, *container),
        [_ip, host, container] => (*host, *container),
        _ => return None,
    };
    if host.is_empty() {
        return None; // no host port written — Docker picks one
    }
    Some((host.to_string(), container.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write `files` into a temp dir and run the preview checks on
    /// `<dir>/stacker.yml`.
    fn issues_for(files: &[(&str, &str)]) -> Vec<ValidationIssue> {
        let dir = tempfile::TempDir::new().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        let config_path = dir.path().join("stacker.yml");
        let raw = std::fs::read_to_string(&config_path).unwrap();
        validate_preview(&config_path, &raw, None)
    }

    fn codes(issues: &[ValidationIssue]) -> Vec<&str> {
        issues.iter().map(|issue| issue.code.as_str()).collect()
    }

    #[test]
    fn w005_flags_an_external_network_in_the_compose_file() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\ndeploy:\n  target: local\n  compose_file: docker-compose.yml\n",
            ),
            (
                "docker-compose.yml",
                "services:\n  app:\n    image: acme/demo:1.2.3\nnetworks:\n  shared:\n    external: true\n",
            ),
        ]);
        assert_eq!(codes(&issues), ["W005"], "{issues:?}");
        assert_eq!(issues[0].field.as_deref(), Some("networks.shared.external"));
        assert!(issues[0].message.contains("external"));
    }

    #[test]
    fn w005_ignores_networks_compose_creates_itself() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\ndeploy:\n  target: local\n  compose_file: docker-compose.yml\n",
            ),
            (
                "docker-compose.yml",
                "services:\n  app:\n    image: acme/demo:1.2.3\nnetworks:\n  internal:\n    driver: bridge\n",
            ),
        ]);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn w006_flags_references_with_no_value_in_the_env_files() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\n  environment:\n    FROM_FILE: ${E15_PRESENT}\n    MISSING: ${E15_ABSENT_ONE}\n    REQUIRED: ${E15_ABSENT_TWO:?must be set}\nservices:\n  - name: db\n    image: postgres:${E15_ABSENT_THREE}\n",
            ),
            (".env", "E15_PRESENT=1\n"),
        ]);
        assert_eq!(codes(&issues), ["W006", "W006", "W006"], "{issues:?}");
        let fields: Vec<&str> = issues
            .iter()
            .map(|issue| issue.field.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            fields,
            [
                "app.environment.MISSING",
                "app.environment.REQUIRED",
                "services[0].image",
            ],
            "{issues:?}"
        );
        // The satisfied reference is not reported.
        assert!(issues
            .iter()
            .all(|issue| !issue.message.contains("E15_PRESENT")));
    }

    #[test]
    fn w006_skips_fallback_forms_and_the_inactive_deploy_section() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\n  environment:\n    DEFAULTED: ${E15_ABSENT:-fallback}\n    OPTIONAL: ${E15_ABSENT:+set}\ndeploy:\n  target: local\n  cloud:\n    provider: ${E15_ABSENT_CLOUD}\n",
            ),
        ]);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn w007_flags_a_generated_php_app_without_a_web_server() {
        let issues = issues_for(&[("stacker.yml", "name: demo\napp:\n  type: php\n")]);
        assert_eq!(codes(&issues), ["W007"], "{issues:?}");
        assert_eq!(issues[0].field.as_deref(), Some("app.type"));
    }

    #[test]
    fn w007_ignores_php_fpm_with_a_web_server_or_another_command() {
        // A Dockerfile that starts a web server next to php-fpm, and the
        // same app with a command that serves HTTP: both fine.
        let with_nginx = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: custom\n  dockerfile: Dockerfile\n",
            ),
            (
                "Dockerfile",
                "FROM php:8.3-fpm-alpine\nCMD [\"sh\", \"-c\", \"php-fpm & nginx -g 'daemon off;'\"]\n",
            ),
        ]);
        assert!(with_nginx.is_empty(), "{with_nginx:?}");

        let with_command = issues_for(&[(
            "stacker.yml",
            "name: demo\napp:\n  type: php\n  command: nginx -g 'daemon off;'\n",
        )]);
        assert!(with_command.is_empty(), "{with_command:?}");
    }

    #[test]
    fn w008_flags_bind_mounts_the_preview_machine_cannot_have() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\n  volumes:\n    - \"/etc/data:/data\"\n    - \"../../escape:/x\"\n    - \"./uploads:/app/uploads\"\n    - \"app_cache:/app/.cache\"\n",
            ),
        ]);
        assert_eq!(codes(&issues), ["W008", "W008"], "{issues:?}");
        let messages: Vec<&str> = issues.iter().map(|issue| issue.message.as_str()).collect();
        assert!(messages[0].contains("/etc/data:/data"), "{messages:?}");
        assert!(messages[0].contains("absolute"));
        assert!(messages[1].contains("../../escape:/x"), "{messages:?}");
        assert!(messages[1].contains("outside the project"));
    }

    #[test]
    fn w009_flags_a_fixed_image_tag_without_a_build() {
        let issues = issues_for(&[(
            "stacker.yml",
            "name: demo\napp:\n  type: custom\n  image: ghcr.io/acme/demo:1.2.3\n",
        )]);
        assert_eq!(codes(&issues), ["W009"], "{issues:?}");
        assert_eq!(issues[0].field.as_deref(), Some("app.image"));
    }

    #[test]
    fn w009_ignores_a_tag_the_pipeline_fills_and_configs_that_build() {
        let tagged_by_pipeline = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: custom\n  image: ghcr.io/acme/demo:${E15_IMAGE_TAG}\n",
            ),
            (".env", "E15_IMAGE_TAG=pr-123\n"),
        ]);
        assert!(tagged_by_pipeline.is_empty(), "{tagged_by_pipeline:?}");

        let with_build = issues_for(&[(
            "stacker.yml",
            "name: demo\napp:\n  type: node\n  image: ghcr.io/acme/demo:1.2.3\n  build:\n    context: .\n",
        )]);
        assert!(with_build.is_empty(), "{with_build:?}");
    }

    #[test]
    fn w010_flags_fixed_host_ports_but_not_container_only_ones() {
        let issues = issues_for(&[(
            "stacker.yml",
            "name: demo\napp:\n  type: node\n  ports:\n    - \"8080:3000\"\n    - \"9229\"\nservices:\n  - name: db\n    image: postgres:16\n    ports:\n      - \"127.0.0.1:5432:5432\"\n",
        )]);
        assert_eq!(codes(&issues), ["W010", "W010"], "{issues:?}");
        let fields: Vec<&str> = issues
            .iter()
            .map(|issue| issue.field.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(fields, ["app.ports", "services.db.ports"], "{issues:?}");
        assert!(issues[0].message.contains("\"3000\""), "{:?}", issues[0]);
    }

    #[test]
    fn a_clean_config_reports_nothing() {
        let issues = issues_for(&[
            (
                "stacker.yml",
                "name: demo\napp:\n  type: node\n  ports:\n    - \"3000\"\n  volumes:\n    - \"./uploads:/app/uploads\"\n  environment:\n    DATABASE_URL: postgres://app:${E15_DB_PASSWORD}@db:5432/app\nservices:\n  - name: db\n    image: postgres:16\n    volumes:\n      - \"pgdata:/var/lib/postgresql/data\"\nvolumes:\n  pgdata: {}\n",
            ),
            (".env", "E15_DB_PASSWORD=secret\n"),
        ]);
        assert!(issues.is_empty(), "{issues:?}");
    }

    #[test]
    fn pinned_host_port_reads_both_binding_forms() {
        assert_eq!(
            pinned_host_port("8080:80"),
            Some(("8080".to_string(), "80".to_string()))
        );
        assert_eq!(
            pinned_host_port("127.0.0.1:5432:5432"),
            Some(("5432".to_string(), "5432".to_string()))
        );
        assert_eq!(
            pinned_host_port("[::1]:8080:80/tcp"),
            Some(("8080".to_string(), "80".to_string()))
        );
        assert_eq!(pinned_host_port("3000"), None);
        assert_eq!(pinned_host_port("3000/udp"), None);
    }

    #[test]
    fn escapes_project_counts_parent_segments() {
        assert!(escapes_project("../../etc"));
        assert!(escapes_project(".."));
        assert!(!escapes_project("./data"));
        assert!(!escapes_project("data/../uploads"));
        assert!(!escapes_project("."));
    }
}
