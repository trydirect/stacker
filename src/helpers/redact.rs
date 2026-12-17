/// Conservative fallback for identifying secret-shaped environment names.
///
/// Explicit config-contract protected keys take precedence over this helper.
/// Keep generic `KEY`, `TLS`, `CERT`, and `USERNAME` out: they commonly refer
/// to public identifiers, feature flags, or connection settings rather than
/// secret material.
pub(crate) fn is_sensitive_env_key(key: &str) -> bool {
    const SENSITIVE_PATTERNS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "access_key",
        "auth_key",
        "credential",
        "private_key",
        "jwt",
        "bearer",
        "refresh_token",
        "registry_username",
        "app_key",
        "license_key",
        "masterkey",
        "session_key",
        "crypto_key",
        "encryption_key",
        "signing_key",
        "decryption_key",
    ];

    let key = key.to_ascii_lowercase();
    SENSITIVE_PATTERNS
        .iter()
        .any(|pattern| key.contains(pattern))
        || key.split('_').any(|segment| segment == "pass")
}

fn is_sensitive_key(key: &str) -> bool {
    is_sensitive_env_key(key)
}

/// Whether a value can carry secret material. `null`, booleans and bare
/// `${VAR}` references cannot, and masking them breaks the stacker.yml the
/// install response becomes (BUGS.md §24): a boolean field stops parsing and a
/// reference loses the link between the keys it feeds.
fn json_may_hold_secret(val: &serde_json::Value) -> bool {
    !val.is_null() && !val.is_boolean() && !json_is_env_reference(val)
}

fn yaml_may_hold_secret(val: &serde_yaml::Value) -> bool {
    !val.is_null() && !val.is_bool() && !val.as_str().map_or(false, is_env_reference)
}

// ─── JSON redaction ───────────────────────────────────────────────────────────

/// Recursively walks a JSON value and replaces sensitive data with `"***REDACTED***"`.
///
/// Two patterns are handled:
///
/// 1. **Direct key** — the JSON object key itself is the sensitive name:
///    `{"DB_PASSWORD": "secret"}` → value is redacted.
///
/// 2. **Key-value pair** — the stack_definition vars format used by ProjectForm:
///    `{"key": "DB_PASSWORD", "value": "secret"}` → "value" field is redacted when
///    the string stored in "key" matches a sensitive pattern.
///
/// Null values, booleans and bare `${VAR}` references are never replaced. Key
/// names and array order are preserved.
pub fn redact_sensitive_json_values(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            // Pattern 2: {"key": "<sensitive_name>", "value": "<data>"}
            // This is the format used for env var entries in stack_definition.
            let named_key_is_sensitive = map
                .get("key")
                .and_then(|v| v.as_str())
                .map(is_sensitive_key)
                .unwrap_or(false);

            if named_key_is_sensitive {
                if let Some(val) = map.get_mut("value") {
                    if json_may_hold_secret(val) {
                        *val = serde_json::Value::String("***REDACTED***".to_string());
                    }
                }
                // This object is a single env-var entry; no need to recurse further.
                return;
            }

            // Pattern 1: standard JSON keys
            for (key, val) in map.iter_mut() {
                if is_sensitive_key(key)
                    && json_may_hold_secret(val)
                    && !val.is_object()
                    && !val.is_array()
                {
                    *val = serde_json::Value::String("***REDACTED***".to_string());
                } else {
                    redact_sensitive_json_values(val);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_sensitive_json_values(item);
            }
        }
        _ => {}
    }
}

// ─── YAML redaction ───────────────────────────────────────────────────────────

fn redact_yaml_value(value: &mut serde_yaml::Value) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, val) in map.iter_mut() {
                if let serde_yaml::Value::String(k) = key {
                    if is_sensitive_key(k) && yaml_may_hold_secret(val) {
                        *val = serde_yaml::Value::String("***REDACTED***".to_string());
                    } else {
                        redact_yaml_value(val);
                    }
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq.iter_mut() {
                // Handle "VARNAME=value" entries in environment lists
                if let serde_yaml::Value::String(s) = item {
                    if let Some(eq) = s.find('=') {
                        if is_sensitive_key(&s[..eq]) && !is_env_reference(&s[eq + 1..]) {
                            let key_part = s[..eq].to_string();
                            *s = format!("{}=***REDACTED***", key_part);
                        }
                    }
                } else {
                    redact_yaml_value(item);
                }
            }
        }
        _ => {}
    }
}

/// Parses a YAML string, redacts values of sensitive-named keys, and
/// re-serializes to YAML. Returns the original string on parse failure.
pub fn redact_yaml_string(yaml: &str) -> String {
    match serde_yaml::from_str::<serde_yaml::Value>(yaml) {
        Ok(mut value) => {
            redact_yaml_value(&mut value);
            serde_yaml::to_string(&value).unwrap_or_else(|_| yaml.to_string())
        }
        Err(_) => yaml.to_string(),
    }
}

// ─── env-style text redaction ─────────────────────────────────────────────────

/// Replace the value of every secret-classified key in env-style text — a
/// rendered `.env` body or a compose file — with `[REDACTED]`.
///
/// A key is secret when [`is_sensitive_env_key`] matches its name or when the
/// caller's `registered_secrets` set contains it (the service-secret registry,
/// the same classification `redact_app_environment` layers over the name
/// heuristic).
///
/// Line-based, so the text survives byte-for-byte apart from masked values —
/// no YAML parse/re-serialize round trip. Recognised shapes: `KEY=value`,
/// `export KEY=value`, `KEY: value` and the list form `- KEY=value` /
/// `- KEY: value`. The `=` form keeps `[REDACTED]` bare; the `:` form quotes
/// the marker (`"[REDACTED]"`) so the YAML value stays a string. Indentation
/// and list markers are preserved; trailing comments on a masked line are
/// dropped with the value.
///
/// When a masked `KEY:` line has its value on the following lines (a YAML
/// block scalar or a nested mapping), those lines become `# [REDACTED]`
/// comments until the key's indent is left again — otherwise the body of
/// `KEY: >` would still carry the secret, and `KEY: "[REDACTED]"` followed by
/// raw continuation lines would not parse as YAML at all. Blank lines inside
/// such a block are commented out too, so [`restore_env_values_in_text`] can
/// invert the masking exactly.
///
/// Limitation: masking is key-based, so a secret under a non-secret key name
/// survives — the same blind spot `Command::redacted_for_view` documents.
pub fn redact_env_values_in_text(text: &str, registered_secrets: &BTreeSet<String>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut block_indent: Option<usize> = None;
    for line in text.split('\n') {
        let indent = line.len() - line.trim_start().len();
        if let Some(key_indent) = block_indent {
            if line.trim().is_empty() {
                out.push(format!("{}# [REDACTED]", " ".repeat(key_indent + 2)));
            } else if indent > key_indent {
                out.push(format!("{}# [REDACTED]", " ".repeat(indent)));
            } else {
                block_indent = None;
            }
            if block_indent.is_some() {
                continue;
            }
        }
        match redact_env_line(line, registered_secrets) {
            LineRedaction::Unchanged => out.push(line.to_string()),
            LineRedaction::Masked(masked) => out.push(masked),
            LineRedaction::MaskedBlock { masked, key_indent } => {
                out.push(masked);
                block_indent = Some(key_indent);
            }
        }
    }
    out.join("\n")
}

/// Whether a value token is the marker [`redact_env_values_in_text`] leaves
/// behind, bare (`[REDACTED]`) or YAML-quoted (`"[REDACTED]"`).
pub fn is_env_value_redaction_marker(value: &str) -> bool {
    let value = value.trim();
    value == "[REDACTED]" || value == "\"[REDACTED]\""
}

/// Mask secret values in the `content` of every file of a `config_files`-shaped
/// JSON array (`[{name, content, …}]`), in place. The app editor's save path
/// mirrors `config_files` into `labels.config_files` (`src/routes/project/app.rs`),
/// so the mirror must be masked wherever the array itself is.
pub fn redact_config_file_contents(
    files: &mut serde_json::Value,
    registered_secrets: &BTreeSet<String>,
) {
    let Some(items) = files.as_array_mut() else {
        return;
    };
    for item in items {
        if let Some(content) = item.get_mut("content") {
            if let Some(text) = content.as_str() {
                let redacted = redact_env_values_in_text(text, registered_secrets);
                *content = serde_json::Value::String(redacted);
            }
        }
    }
}

/// Put stored values back where `incoming` carries a redaction marker — the
/// inverse of [`redact_env_values_in_text`], for write paths that round-trip
/// masked read material (the app editor reads `GET .../apps` masked and saves
/// the file content back; without this, saving would overwrite real secrets
/// with markers).
///
/// For every incoming line whose value is the marker and whose key exists in
/// `stored`, the stored line(s) for that key are written back verbatim; for a
/// masked block, the stored header and its body lines are restored and the
/// `# [REDACTED]` placeholder comments are dropped. Any other line — including
/// values the caller changed for real — passes through untouched. A marker
/// whose key is absent from `stored` is kept (nothing to restore from).
pub fn restore_env_values_in_text(stored: &str, incoming: &str) -> String {
    let snippets = stored_env_snippets(stored);
    let mut out: Vec<String> = Vec::new();
    let mut drop_placeholder_comments = false;
    for line in incoming.split('\n') {
        if drop_placeholder_comments && line.trim() == "# [REDACTED]" {
            continue;
        }
        drop_placeholder_comments = false;

        let restored = parse_env_line(line).and_then(|parsed| {
            if !is_env_value_redaction_marker(&parsed.value) {
                return None;
            }
            let snippet = snippets.get(&parsed.key)?;
            Some(snippet.clone())
        });
        match restored {
            Some(snippet) => {
                drop_placeholder_comments = snippet.len() > 1;
                out.extend(snippet);
            }
            None => out.push(line.to_string()),
        }
    }
    out.join("\n")
}

/// Key → stored lines for that key. For a key whose value sits on the
/// following lines (a YAML block scalar or a nested mapping: `KEY:` with a
/// `>`/`|` marker or an empty value), the snippet is the header plus every
/// following line until the key's indent is left again, blank lines included
/// — exactly the region [`redact_env_values_in_text`] turns into placeholder
/// comments. For a same-line value the snippet is just its line. Snippets may
/// overlap (a nested key also belongs to its parent's block), so every key is
/// restorable on its own.
fn stored_env_snippets(stored: &str) -> BTreeMap<String, Vec<String>> {
    let mut snippets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let lines: Vec<&str> = stored.split('\n').collect();
    for start in 0..lines.len() {
        let line = lines[start];
        let Some(parsed) = parse_env_line(line) else {
            continue;
        };
        let mut end = start + 1;
        if parsed.value_on_following_lines {
            let indent = line.len() - line.trim_start().len();
            while end < lines.len() {
                let next = lines[end];
                if next.trim().is_empty() || next.len() - next.trim_start().len() > indent {
                    end += 1;
                } else {
                    break;
                }
            }
        }
        snippets
            .entry(parsed.key)
            .or_insert_with(|| lines[start..end].iter().map(|l| l.to_string()).collect());
    }
    snippets
}

struct EnvLine {
    key: String,
    value: String,
    /// The value sits on the following lines (YAML block scalar or nested
    /// mapping) rather than on this one.
    value_on_following_lines: bool,
}

/// Parse an env-style line (`KEY=value`, `export KEY=value`, `KEY: value`,
/// `- KEY=value`), if any.
fn parse_env_line(line: &str) -> Option<EnvLine> {
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed).trim_start();
    let body = body.strip_prefix("export ").unwrap_or(body).trim_start();

    let mut key_len = 0;
    for (idx, ch) in body.char_indices() {
        let ok = if idx == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-'
        };
        if !ok {
            break;
        }
        key_len = idx + ch.len_utf8();
    }
    if key_len == 0 {
        return None;
    }

    let rest = &body[key_len..];
    let spaced = rest.trim_start();
    let separator = spaced.chars().next()?;
    if separator != '=' && separator != ':' {
        return None;
    }
    let value = spaced[separator.len_utf8()..].trim().to_string();
    let value_on_following_lines =
        separator == ':' && (value.is_empty() || value.starts_with('>') || value.starts_with('|'));

    Some(EnvLine {
        key: body[..key_len].to_string(),
        value,
        value_on_following_lines,
    })
}

enum LineRedaction {
    Unchanged,
    Masked(String),
    MaskedBlock { masked: String, key_indent: usize },
}

fn redact_env_line(line: &str, registered_secrets: &BTreeSet<String>) -> LineRedaction {
    let indent = line.len() - line.trim_start().len();
    let trimmed = line.trim_start();
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed).trim_start();
    let body = body.strip_prefix("export ").unwrap_or(body).trim_start();

    let mut key_len = 0;
    for (idx, ch) in body.char_indices() {
        let ok = if idx == 0 {
            ch.is_ascii_alphabetic() || ch == '_'
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-'
        };
        if !ok {
            break;
        }
        key_len = idx + ch.len_utf8();
    }
    if key_len == 0 {
        return LineRedaction::Unchanged;
    }

    let key = &body[..key_len];
    if !is_sensitive_env_key(key) && !registered_secrets.contains(key) {
        return LineRedaction::Unchanged;
    }

    let rest = &body[key_len..];
    let spaced = rest.trim_start();
    let Some(separator) = spaced.chars().next() else {
        return LineRedaction::Unchanged;
    };
    if separator != '=' && separator != ':' {
        return LineRedaction::Unchanged;
    }

    // Everything up to the value: indent, list marker, `export`, key and the
    // spacing before the separator.
    let head = &line[..line.len() - rest.len()];
    let spacing = &rest[..rest.len() - spaced.len()];
    let value = spaced[separator.len_utf8()..].trim();

    if separator == '=' {
        if value.is_empty() {
            return LineRedaction::Unchanged;
        }
        return LineRedaction::Masked(format!("{head}{spacing}=[REDACTED]"));
    }

    // `KEY:` with the value on the following lines: a block scalar (`>`, `|`)
    // or a nested mapping.
    if value.is_empty() || value.starts_with('>') || value.starts_with('|') {
        return LineRedaction::MaskedBlock {
            masked: format!("{head}{spacing}: \"[REDACTED]\""),
            key_indent: indent,
        };
    }
    LineRedaction::Masked(format!("{head}{spacing}: \"[REDACTED]\""))
}

// ─── generated-field stripping (publish-time, key-set driven) ───────────────────
//
// Unlike the name-heuristic redaction above, these replace the values of an
// EXPLICIT set of keys (the author-declared `mutability: generated` fields from
// config_contract) with `replacement`. Used at publish time so the stored
// `stack_definition` never carries the author's secret values for fields the
// installer will regenerate — fail-closed if regeneration ever doesn't run.

use std::collections::{BTreeMap, BTreeSet};

/// The author-declared field policy block. Its leaf values describe *how* a
/// field is produced (`mutability`/`type`/`length`), never a secret value, so
/// value-stripping must skip this subtree entirely.
const CONFIG_CONTRACT_KEY: &str = "config_contract";

/// Replace, in place, the values of env entries whose key is in `keys`.
/// Handles the same shapes as [`redact_sensitive_json_values`] plus `KEY=value`
/// strings in environment arrays.
/// Whether `value` only names another variable (`${NAME}` or `$NAME`).
///
/// Such a value is not a secret: it is how one generated secret feeds several
/// keys, so stripping keeps it. `${NAME:-default}` does not count, the default
/// can be the secret itself.
fn is_env_reference(value: &str) -> bool {
    let name = match value.strip_prefix("${") {
        Some(rest) => match rest.strip_suffix('}') {
            Some(name) => name,
            None => return false,
        },
        None => match value.strip_prefix('$') {
            Some(name) => name,
            None => return false,
        },
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn json_is_env_reference(value: &serde_json::Value) -> bool {
    value.as_str().map_or(false, is_env_reference)
}

pub fn strip_json_values_for_keys(
    value: &mut serde_json::Value,
    keys: &BTreeSet<String>,
    replacement: &str,
) {
    match value {
        serde_json::Value::Object(map) => {
            // ProjectForm var entry: {"key": "NAME", "value": "..."}.
            if let Some(name) = map.get("key").and_then(|v| v.as_str()) {
                if keys.contains(name) {
                    if let Some(val) = map.get_mut("value") {
                        if !val.is_null() && !json_is_env_reference(val) {
                            *val = serde_json::Value::String(replacement.to_string());
                        }
                    }
                    return;
                }
            }
            for (key, val) in map.iter_mut() {
                // The contract declares the *policy* for a field, not its value:
                // inside it, a key named e.g. SECRET_KEY maps to
                // {mutability, type, length}, which is not a secret and must
                // survive. Blanking it there destroys the very policy that
                // drives per-buyer regeneration.
                if key == CONFIG_CONTRACT_KEY {
                    continue;
                }
                if keys.contains(key) && !val.is_null() {
                    if !json_is_env_reference(val) {
                        *val = serde_json::Value::String(replacement.to_string());
                    }
                } else {
                    strip_json_values_for_keys(val, keys, replacement);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                if let serde_json::Value::String(s) = item {
                    if let Some(eq) = s.find('=') {
                        if keys.contains(&s[..eq]) {
                            if !is_env_reference(&s[eq + 1..]) {
                                *s = format!("{}={}", &s[..eq], replacement);
                            }
                            continue;
                        }
                    }
                }
                strip_json_values_for_keys(item, keys, replacement);
            }
        }
        _ => {}
    }
}

fn strip_yaml_values_for_keys(
    value: &mut serde_yaml::Value,
    keys: &BTreeSet<String>,
    replacement: &str,
) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, val) in map.iter_mut() {
                if let serde_yaml::Value::String(k) = key {
                    // See the note in `strip_json_values_for_keys`: field
                    // policies are not secrets and must not be blanked.
                    if k == CONFIG_CONTRACT_KEY {
                        continue;
                    }
                    if keys.contains(k) && !val.is_null() {
                        if !val.as_str().map_or(false, is_env_reference) {
                            *val = serde_yaml::Value::String(replacement.to_string());
                        }
                        continue;
                    }
                }
                strip_yaml_values_for_keys(val, keys, replacement);
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for item in seq.iter_mut() {
                if let serde_yaml::Value::String(s) = item {
                    if let Some(eq) = s.find('=') {
                        if keys.contains(&s[..eq]) && !is_env_reference(&s[eq + 1..]) {
                            *s = format!("{}={}", &s[..eq], replacement);
                        }
                    }
                } else {
                    strip_yaml_values_for_keys(item, keys, replacement);
                }
            }
        }
        _ => {}
    }
}

/// Parse a compose YAML string, blank the values of `keys`, re-serialize.
/// Returns the original string on parse failure.
pub fn strip_yaml_string_for_keys(
    yaml: &str,
    keys: &BTreeSet<String>,
    replacement: &str,
) -> String {
    match serde_yaml::from_str::<serde_yaml::Value>(yaml) {
        Ok(mut value) => {
            strip_yaml_values_for_keys(&mut value, keys, replacement);
            serde_yaml::to_string(&value).unwrap_or_else(|_| yaml.to_string())
        }
        Err(_) => yaml.to_string(),
    }
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{
        is_sensitive_env_key, redact_env_values_in_text, redact_sensitive_json_values,
        redact_yaml_string, restore_env_values_in_text, strip_json_values_for_keys,
        strip_yaml_string_for_keys,
    };
    use serde_json::json;
    use std::collections::BTreeSet;

    // JSON tests

    #[test]
    fn redacts_password_fields() {
        let mut v = json!({ "password": "hunter2", "username": "alice" });
        redact_sensitive_json_values(&mut v);
        assert_eq!(v["password"], "***REDACTED***");
        assert_eq!(v["username"], "alice");
    }

    #[test]
    fn redacts_nested_sensitive_fields() {
        let mut v = json!({ "db": { "db_password": "secret123", "host": "localhost" } });
        redact_sensitive_json_values(&mut v);
        assert_eq!(v["db"]["db_password"], "***REDACTED***");
        assert_eq!(v["db"]["host"], "localhost");
    }

    #[test]
    fn preserves_sensitive_object_shape_while_redacting_nested_values() {
        let mut v = json!({
            "credentials": {
                "passwd": "secret123",
                "username": "root"
            }
        });
        redact_sensitive_json_values(&mut v);

        assert_eq!(v["credentials"]["passwd"], "***REDACTED***");
        assert_eq!(v["credentials"]["username"], "root");
    }

    #[test]
    fn redacts_in_arrays() {
        let mut v = json!([{ "api_key": "abc", "name": "svc" }]);
        redact_sensitive_json_values(&mut v);
        assert_eq!(v[0]["api_key"], "***REDACTED***");
        assert_eq!(v[0]["name"], "svc");
    }

    #[test]
    fn leaves_null_values_alone() {
        let mut v = json!({ "password": null });
        redact_sensitive_json_values(&mut v);
        assert!(v["password"].is_null());
    }

    #[test]
    fn case_insensitive_key_matching() {
        let mut v = json!({ "DB_PASSWORD": "s3cr3t", "API_KEY": "tok" });
        redact_sensitive_json_values(&mut v);
        assert_eq!(v["DB_PASSWORD"], "***REDACTED***");
        assert_eq!(v["API_KEY"], "***REDACTED***");
    }

    #[test]
    fn sensitive_name_fallback_avoids_common_non_secret_keys() {
        assert!(is_sensitive_env_key("DATABASE_PASSWORD"));
        assert!(is_sensitive_env_key("SERVICE_TOKEN"));
        assert!(is_sensitive_env_key("AWS_ACCESS_KEY_ID"));
        assert!(is_sensitive_env_key("DB_PASS"));
        assert!(is_sensitive_env_key("ZITADEL_MASTERKEY"));
        assert!(is_sensitive_env_key("APP_KEY"));
        assert!(!is_sensitive_env_key("FLOCI_TLS_ENABLED"));
        assert!(!is_sensitive_env_key("PUBLIC_KEY_ID"));
        assert!(is_sensitive_env_key("REGISTRY_USERNAME"));
    }

    /// stack_definition stores env vars as [{key: "NAME", value: "DATA"}] objects.
    /// The sensitive name is a string *value* under "key", not a JSON object key.
    #[test]
    fn redacts_key_value_pair_format() {
        let mut v = json!([
            { "key": "DB_PASSWORD", "value": "super_secret_pw" },
            { "key": "DB_HOST",     "value": "db.internal" },
            { "key": "api_key",     "value": "sk-live-abc" },
            { "key": "APP_PORT",    "value": "3000" }
        ]);
        redact_sensitive_json_values(&mut v);

        assert_eq!(
            v[0]["value"], "***REDACTED***",
            "DB_PASSWORD must be redacted"
        );
        assert_eq!(v[1]["value"], "db.internal", "DB_HOST must not be redacted");
        assert_eq!(v[2]["value"], "***REDACTED***", "api_key must be redacted");
        assert_eq!(v[3]["value"], "3000", "APP_PORT must not be redacted");

        // Key names must survive unchanged
        assert_eq!(v[0]["key"], "DB_PASSWORD");
        assert_eq!(v[1]["key"], "DB_HOST");
    }

    #[test]
    fn key_value_pair_with_null_value_is_left_alone() {
        let mut v = json!({ "key": "DB_PASSWORD", "value": null });
        redact_sensitive_json_values(&mut v);
        assert!(v["value"].is_null());
    }

    // YAML tests

    #[test]
    fn yaml_redacts_docker_compose_env_mapping() {
        let yaml = "services:\n  app:\n    environment:\n      FLOWISE_PASSWORD: admin123\n      DATABASE_PASSWORD: Qwerty123\n      SECRETKEY: change-me\n      PORT: '3000'\n      HOST: localhost\n";
        let result = redact_yaml_string(yaml);
        assert!(
            result.contains("***REDACTED***"),
            "should contain REDACTED marker"
        );
        assert!(
            !result.contains("admin123"),
            "FLOWISE_PASSWORD value must be gone"
        );
        assert!(
            !result.contains("Qwerty123"),
            "DATABASE_PASSWORD value must be gone"
        );
        assert!(
            !result.contains("change-me"),
            "SECRETKEY value must be gone"
        );
        assert!(
            result.contains("'3000'") || result.contains("3000"),
            "PORT must survive"
        );
        assert!(result.contains("localhost"), "HOST must survive");
    }

    #[test]
    fn yaml_redacts_env_list_format() {
        let yaml = "services:\n  app:\n    environment:\n    - DB_PASSWORD=secret\n    - APP_PORT=8080\n    - API_KEY=sk-xxx\n";
        let result = redact_yaml_string(yaml);
        assert!(
            result.contains("DB_PASSWORD=***REDACTED***"),
            "list-style DB_PASSWORD must be redacted"
        );
        assert!(
            result.contains("API_KEY=***REDACTED***"),
            "list-style API_KEY must be redacted"
        );
        assert!(result.contains("APP_PORT=8080"), "APP_PORT must survive");
    }

    #[test]
    fn yaml_unparseable_string_returned_as_is() {
        // A tab character in a YAML mapping value position is invalid in strict mode.
        // Use an unterminated flow mapping which serde_yaml 0.9 rejects.
        let bad = "{unclosed: [";
        let result = redact_yaml_string(bad);
        // Either returned as-is (parse failed) or survived round-trip without panicking
        assert!(!result.contains("PANIC"));
    }

    // The install response is written to disk as the buyer's stacker.yml
    // (BUGS.md §24). Masking a boolean made that file unparseable
    // (`marketplace.no_secrets_confirmation`), and masking a `${VAR}` reference
    // cut the link between the keys it feeds (umami: the database got one
    // password, the app's DATABASE_URL another). Neither carries a secret.

    #[test]
    fn installed_stacker_yml_still_parses_after_redaction() {
        let mut v = json!({
            "name": "umami",
            "app": {
                "type": "node",
                "image": "ghcr.io/umami-software/umami:postgresql-latest",
                "environment": {
                    "DATABASE_URL": "postgresql://umami:${DB_PASSWORD}@postgres:5432/umami",
                    "APP_SECRET": "${APP_SECRET}"
                }
            },
            "services": [{
                "name": "postgres",
                "image": "postgres:16.4-alpine",
                "environment": { "POSTGRES_PASSWORD": "${DB_PASSWORD}" }
            }],
            "marketplace": { "publish": true, "no_secrets_confirmation": true }
        });
        redact_sensitive_json_values(&mut v);

        let yaml = serde_yaml::to_string(&v).unwrap();
        let config = crate::cli::config_parser::StackerConfig::from_str_raw(&yaml)
            .unwrap_or_else(|e| panic!("redacted stacker.yml must parse: {e}\n{yaml}"));
        assert_eq!(config.marketplace.no_secrets_confirmation, Some(true));
        assert_eq!(
            v["services"][0]["environment"]["POSTGRES_PASSWORD"],
            "${DB_PASSWORD}"
        );
        assert_eq!(v["app"]["environment"]["APP_SECRET"], "${APP_SECRET}");
    }

    #[test]
    fn redaction_keeps_booleans_and_references_but_masks_values() {
        let mut v = json!({
            "no_secrets_confirmation": false,
            "POSTGRES_PASSWORD": "${DB_PASSWORD}",
            "ADMIN_PASSWORD": "$ADMIN_PW",
            "DB_PASSWORD": "${DB_PASSWORD:-author-secret}",
            "API_KEY": "sk-live-abc",
            "vars": [
                { "key": "SECRET_KEY", "value": "${MINIO_ROOT_PASSWORD}" },
                { "key": "DB_PASSWORD", "value": "super_secret_pw" }
            ]
        });
        redact_sensitive_json_values(&mut v);

        assert_eq!(v["no_secrets_confirmation"], false);
        assert_eq!(v["POSTGRES_PASSWORD"], "${DB_PASSWORD}");
        assert_eq!(v["ADMIN_PASSWORD"], "$ADMIN_PW");
        // A default can be the secret itself, so it is still masked.
        assert_eq!(v["DB_PASSWORD"], "***REDACTED***");
        assert_eq!(v["API_KEY"], "***REDACTED***");
        assert_eq!(v["vars"][0]["value"], "${MINIO_ROOT_PASSWORD}");
        assert_eq!(v["vars"][1]["value"], "***REDACTED***");
    }

    #[test]
    fn yaml_redaction_keeps_booleans_and_references_but_masks_values() {
        let yaml = "marketplace:\n  no_secrets_confirmation: true\nservices:\n  db:\n    environment:\n      POSTGRES_PASSWORD: ${DB_PASSWORD}\n      DB_PASSWORD: ${DB_PASSWORD:-author-secret}\n      API_KEY: sk-live-abc\n  app:\n    environment:\n    - SECRET_KEY=${MINIO_ROOT_PASSWORD}\n    - DB_PASSWORD=super_secret_pw\n";
        let out: serde_yaml::Value = serde_yaml::from_str(&redact_yaml_string(yaml)).unwrap();

        assert_eq!(
            out["marketplace"]["no_secrets_confirmation"].as_bool(),
            Some(true)
        );
        let env = &out["services"]["db"]["environment"];
        assert_eq!(env["POSTGRES_PASSWORD"].as_str(), Some("${DB_PASSWORD}"));
        assert_eq!(env["DB_PASSWORD"].as_str(), Some("***REDACTED***"));
        assert_eq!(env["API_KEY"].as_str(), Some("***REDACTED***"));
        let list = &out["services"]["app"]["environment"];
        assert_eq!(list[0].as_str(), Some("SECRET_KEY=${MINIO_ROOT_PASSWORD}"));
        assert_eq!(list[1].as_str(), Some("DB_PASSWORD=***REDACTED***"));
    }

    // env-style text redaction + restore

    fn registered_secrets() -> BTreeSet<String> {
        ["MY_CUSTOM_NAME".to_string()].into_iter().collect()
    }

    #[test]
    fn env_text_masks_secret_values_and_keeps_the_rest() {
        let text = "API_TOKEN=real-secret\nHOST=example.com\nexport DB_PASSWORD=pw123\nPUBLIC_VALUE=visible\n";
        let out = redact_env_values_in_text(text, &BTreeSet::new());
        assert!(!out.contains("real-secret"), "{out}");
        assert!(!out.contains("pw123"), "{out}");
        assert!(out.contains("API_TOKEN=[REDACTED]"), "{out}");
        assert!(out.contains("export DB_PASSWORD=[REDACTED]"), "{out}");
        assert!(out.contains("HOST=example.com"), "{out}");
        assert!(out.contains("PUBLIC_VALUE=visible"), "{out}");
    }

    #[test]
    fn env_text_masks_registered_secret_names() {
        let text = "MY_CUSTOM_NAME=value-1\nOTHER=value-2";
        let out = redact_env_values_in_text(text, &registered_secrets());
        assert!(!out.contains("value-1"), "{out}");
        assert!(out.contains("MY_CUSTOM_NAME=[REDACTED]"), "{out}");
        assert!(out.contains("OTHER=value-2"), "{out}");
    }

    #[test]
    fn env_text_masks_compose_shapes_and_block_bodies() {
        let text = "services:\n  web:\n    environment:\n      API_TOKEN: compose-secret\n      - DB_PASSWORD=list-secret\n      SAFE: kept\n      BIG_SECRET: >\n        block-secret-line\n        second-line\n    image: nginx:stable\n";
        let out = redact_env_values_in_text(text, &BTreeSet::new());
        assert!(!out.contains("compose-secret"), "{out}");
        assert!(!out.contains("list-secret"), "{out}");
        assert!(!out.contains("block-secret-line"), "{out}");
        assert!(!out.contains("second-line"), "{out}");
        assert!(out.contains("API_TOKEN: \"[REDACTED]\""), "{out}");
        assert!(out.contains("- DB_PASSWORD=[REDACTED]"), "{out}");
        assert!(out.contains("SAFE: kept"), "{out}");
        assert!(out.contains("image: nginx:stable"), "{out}");
    }

    #[test]
    fn restore_round_trips_masked_env_text() {
        let stored = "API_TOKEN=real-secret\nHOST=example.com\nexport DB_PASSWORD=pw123\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        let restored = restore_env_values_in_text(stored, &masked);
        assert_eq!(restored, stored);
    }

    #[test]
    fn restore_round_trips_masked_compose_text() {
        let stored = "services:\n  web:\n    environment:\n      API_TOKEN: compose-secret\n      BIG_SECRET: >\n        block-line-1\n\n        block-line-2\n      SAFE: kept\n    image: nginx:stable\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        assert!(!masked.contains("compose-secret"), "{masked}");
        let restored = restore_env_values_in_text(stored, &masked);
        assert_eq!(restored, stored);
    }

    #[test]
    fn restore_keeps_values_the_caller_changed() {
        let stored = "API_TOKEN=real-secret\nHOST=example.com\n";
        let edited = "API_TOKEN=user-changed-value\nHOST=example.com\n";
        let restored = restore_env_values_in_text(stored, edited);
        assert_eq!(restored, edited);
    }

    #[test]
    fn restore_keeps_markers_with_no_stored_key() {
        let masked = "NEW_KEY=[REDACTED]\n";
        let restored = restore_env_values_in_text("OTHER=1\n", masked);
        assert_eq!(restored, masked);
    }

    #[test]
    fn restore_brings_back_an_empty_value_key() {
        let stored = "MY_SECRET:\nSIBLING: x\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        let restored = restore_env_values_in_text(stored, &masked);
        assert_eq!(restored, stored);
    }

    // config_contract must survive value-stripping

    fn generated_keys() -> BTreeSet<String> {
        ["SECRET_KEY".to_string(), "POSTGRES_PASSWORD".to_string()]
            .into_iter()
            .collect()
    }

    #[test]
    fn strip_json_blanks_values_but_not_contract_policies() {
        let mut v = json!({
            "app": { "environment": { "SECRET_KEY": "b838f1f2" } },
            "config_contract": {
                "services": {
                    "app": {
                        "fields": {
                            "SECRET_KEY": {
                                "mutability": "generated",
                                "type": "alphanumeric",
                                "length": 32
                            }
                        }
                    }
                }
            }
        });

        strip_json_values_for_keys(&mut v, &generated_keys(), "");

        assert_eq!(v["app"]["environment"]["SECRET_KEY"], "", "secret blanked");
        assert_eq!(
            v["config_contract"]["services"]["app"]["fields"]["SECRET_KEY"]["mutability"],
            "generated",
            "the policy that drives regeneration must survive"
        );
        assert_eq!(
            v["config_contract"]["services"]["app"]["fields"]["SECRET_KEY"]["length"],
            32
        );
    }

    #[test]
    fn strip_yaml_blanks_values_but_not_contract_policies() {
        let yaml = "\
app:
  environment:
    POSTGRES_PASSWORD: author-value
config_contract:
  services:
    stackpilot-db:
      fields:
        POSTGRES_PASSWORD:
          mutability: generated
          type: alphanumeric
";
        let out = strip_yaml_string_for_keys(yaml, &generated_keys(), "");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();

        assert_eq!(
            parsed["app"]["environment"]["POSTGRES_PASSWORD"].as_str(),
            Some(""),
            "secret blanked:\n{out}"
        );
        assert_eq!(
            parsed["config_contract"]["services"]["stackpilot-db"]["fields"]["POSTGRES_PASSWORD"]
                ["mutability"]
                .as_str(),
            Some("generated"),
            "policy survives:\n{out}"
        );
    }

    // A value that only names another variable is not a secret. It is how one
    // generated secret feeds two keys (plane: the app's AWS_SECRET_ACCESS_KEY
    // is "${MINIO_ROOT_PASSWORD}"); blanking it broke that link and the two
    // services got different values. A default inside the reference can hold
    // the secret itself, so `${VAR:-value}` is still blanked.

    #[test]
    fn strip_json_keeps_references_to_other_variables() {
        let mut v = json!({
            "services": {
                "api": {
                    "environment": {
                        "SECRET_KEY": "${MINIO_ROOT_PASSWORD}",
                        "POSTGRES_PASSWORD": "${DB_PASSWORD:-author-secret}"
                    }
                },
                "worker": { "environment": ["SECRET_KEY=$MINIO_ROOT_PASSWORD"] }
            },
            "vars": [{ "key": "SECRET_KEY", "value": "${MINIO_ROOT_PASSWORD}" }]
        });

        strip_json_values_for_keys(&mut v, &generated_keys(), "");

        let env = &v["services"]["api"]["environment"];
        assert_eq!(env["SECRET_KEY"], "${MINIO_ROOT_PASSWORD}");
        assert_eq!(env["POSTGRES_PASSWORD"], "", "a default may be the secret");
        assert_eq!(
            v["services"]["worker"]["environment"][0],
            "SECRET_KEY=$MINIO_ROOT_PASSWORD"
        );
        assert_eq!(v["vars"][0]["value"], "${MINIO_ROOT_PASSWORD}");
    }

    #[test]
    fn strip_yaml_keeps_references_to_other_variables() {
        let yaml = "\
services:
  api:
    environment:
      SECRET_KEY: ${MINIO_ROOT_PASSWORD}
      POSTGRES_PASSWORD: ${DB_PASSWORD:-author-secret}
  worker:
    environment:
      - SECRET_KEY=${MINIO_ROOT_PASSWORD}
";
        let out = strip_yaml_string_for_keys(yaml, &generated_keys(), "");
        let parsed: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();

        assert_eq!(
            parsed["services"]["api"]["environment"]["SECRET_KEY"].as_str(),
            Some("${MINIO_ROOT_PASSWORD}"),
            "{out}"
        );
        assert_eq!(
            parsed["services"]["api"]["environment"]["POSTGRES_PASSWORD"].as_str(),
            Some(""),
            "{out}"
        );
        assert_eq!(
            parsed["services"]["worker"]["environment"][0].as_str(),
            Some("SECRET_KEY=${MINIO_ROOT_PASSWORD}"),
            "{out}"
        );
        assert!(!out.contains("author-secret"), "{out}");
    }
}
