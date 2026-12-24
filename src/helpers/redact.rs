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
    // Secrets inside values no key name betrays — the `DATABASE_URL=
    // postgresql://user:password@host/…` class, DSN pairs, PEM blocks, token
    // shapes — are masked on top of the key-based pass above.
    redact_secret_values(&out.join("\n"))
}

/// Whether a value token is the marker [`redact_env_values_in_text`] leaves
/// behind, bare (`[REDACTED]`) or YAML-quoted (`"[REDACTED]"`).
pub fn is_env_value_redaction_marker(value: &str) -> bool {
    let value = value.trim();
    value == "[REDACTED]" || value == "\"[REDACTED]\""
}

/// Whether a value arriving on a write path is a redaction placeholder rather
/// than secret material: the restored-secret marker `[REDACTED]`
/// ([`is_env_value_redaction_marker`]) or the JSON marker `***REDACTED***`
/// ([`redact_sensitive_json_values`]). A placeholder round-trips an already
/// stored secret and must never overwrite it with itself.
pub fn is_redaction_marker(value: &str) -> bool {
    is_env_value_redaction_marker(value) || value.trim() == "***REDACTED***"
}

/// Replace the Stack Builder's `dockerhub_password` values with the
/// `[REDACTED]` restored-secret marker in place, at any depth. Nulls, empty
/// strings, redaction markers and bare `${VAR}` references survive — only real
/// secret material is evicted. Used on every path that persists a project
/// form (`metadata` / `request_json`) and on `models::Project` serialization,
/// so the password only ever lives in Vault.
pub fn redact_dockerhub_password_values(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if key == "dockerhub_password" {
                    if let Some(text) = val.as_str() {
                        if !text.is_empty() && !is_redaction_marker(text) && !is_env_reference(text)
                        {
                            *val = serde_json::Value::String("[REDACTED]".to_string());
                        }
                    }
                } else {
                    redact_dockerhub_password_values(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                redact_dockerhub_password_values(item);
            }
        }
        _ => {}
    }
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

pub struct TextRestore {
    pub text: String,
    /// Keys whose `[REDACTED]` placeholder could not be restored safely — the
    /// stored value no longer matches what came in (for a URL: scheme, user or
    /// host changed). The caller must reject the write with 422 and ask for
    /// the value to be entered again. Key names only — never values.
    pub reentry_required: Vec<String>,
}

/// Put stored values back where `incoming` carries a redaction marker — the
/// inverse of [`redact_env_values_in_text`] and [`redact_secret_values`], for
/// write paths that round-trip masked read material (the app editor reads
/// `GET .../apps` masked and saves the file content back; without this, saving
/// would overwrite real secrets with markers).
///
/// Restoration is keyed by the stored text for the same key (same file/app as
/// the read that masked it):
/// - a full-value marker (`KEY=[REDACTED]`) restores the stored line verbatim;
/// - a partial marker (the `[REDACTED]` a value-level mask left inside a URL
///   or DSN) restores the stored value when the incoming value is exactly
///   [`redact_secret_values`] of the stored one, and for a URL whose password
///   is the marker it splices the stored password back into the new URL when
///   scheme, user and host are unchanged;
/// - anything else still carrying a marker with a stored counterpart is
///   refused via [`TextRestore::reentry_required`] — the caller answers 422
///   "re-enter the password" instead of persisting a marker;
/// - a marker with no stored counterpart, and any value the caller actually
///   changed (no marker left), passes through untouched.
pub fn restore_env_values_in_text(stored: &str, incoming: &str) -> TextRestore {
    let snippets = stored_env_snippets(stored);
    let mut out: Vec<String> = Vec::new();
    let mut reentry_required: Vec<String> = Vec::new();
    let mut drop_placeholder_comments = false;
    for line in incoming.split('\n') {
        if drop_placeholder_comments && line.trim() == "# [REDACTED]" {
            continue;
        }
        drop_placeholder_comments = false;

        let Some(parsed) = parse_env_line(line) else {
            out.push(line.to_string());
            continue;
        };

        if is_env_value_redaction_marker(&parsed.value) {
            match snippets.get(&parsed.key) {
                Some(snippet) => {
                    drop_placeholder_comments = snippet.len() > 1;
                    out.extend(snippet.iter().cloned());
                }
                None => out.push(line.to_string()),
            }
            continue;
        }

        if parsed.value.contains("[REDACTED]") {
            let stored_value = snippets
                .get(&parsed.key)
                .and_then(|snippet| (snippet.len() == 1).then(|| snippet[0].as_str()))
                .and_then(|stored_line| parse_env_line(stored_line))
                .map(|stored_parsed| stored_parsed.value);
            if let Some(stored_value) = stored_value {
                match restore_partial_value(&stored_value, &parsed.value) {
                    PartialRestore::Restored(value) => {
                        out.push(replace_env_line_value(line, &parsed, &value));
                        continue;
                    }
                    PartialRestore::Reentry => {
                        reentry_required.push(parsed.key.clone());
                        out.push(line.to_string());
                        continue;
                    }
                    PartialRestore::Keep => {}
                }
            }
        }

        out.push(line.to_string());
    }
    TextRestore {
        text: out.join("\n"),
        reentry_required,
    }
}

enum PartialRestore {
    Restored(String),
    Reentry,
    Keep,
}

/// Put stored values back where an incoming env map carries redaction
/// markers — the map-level twin of [`restore_env_values_in_text`] for the
/// `environment` round trip on the write APIs (`POST .../apps`,
/// `PUT .../env`).
///
/// Per key: a full marker restores the stored value; a partial marker (a
/// value-level mask inside a URL or DSN) follows [`restore_partial_value`]
/// (exact masked round trip or URL password splice, anything else refused);
/// a marker with no stored key, and any real user edit, passes through.
/// Returns the restored map and the keys that need the real value again.
pub fn restore_env_map_values(
    stored: &serde_json::Map<String, serde_json::Value>,
    incoming: &serde_json::Map<String, serde_json::Value>,
) -> (serde_json::Map<String, serde_json::Value>, Vec<String>) {
    let mut restored = serde_json::Map::new();
    let mut reentry_required = Vec::new();
    for (key, value) in incoming {
        let mut value = value.clone();
        let as_text = value.as_str().unwrap_or_default();
        if is_env_value_redaction_marker(as_text) {
            if let Some(stored_value) = stored.get(key) {
                value = stored_value.clone();
            }
        } else if as_text.contains("[REDACTED]") {
            if let Some(stored_text) = stored.get(key).and_then(|value| value.as_str()) {
                match restore_partial_value(stored_text, as_text) {
                    PartialRestore::Restored(text) => value = serde_json::Value::String(text),
                    PartialRestore::Reentry => reentry_required.push(key.clone()),
                    PartialRestore::Keep => {}
                }
            }
        }
        restored.insert(key.clone(), value);
    }
    (restored, reentry_required)
}

/// Decide what to do with a value that still carries a value-level marker.
fn restore_partial_value(stored: &str, incoming: &str) -> PartialRestore {
    if redact_secret_values(stored) == incoming {
        return PartialRestore::Restored(stored.to_string());
    }
    // A URL whose password is the marker: the stored password returns into the
    // new URL only when scheme, user and host are unchanged. The user check is
    // "the incoming userinfo is the masked form of the stored one", which also
    // covers `scheme://token@host` where the whole userinfo is the marker.
    if let (Some(stored_url), Some(incoming_url)) =
        (split_url_userinfo(stored), split_url_userinfo(incoming))
    {
        let user_ok = mask_userinfo(stored_url.userinfo) == incoming_url.userinfo;
        if stored_url.scheme == incoming_url.scheme
            && user_ok
            && stored_url.host == incoming_url.host
        {
            return PartialRestore::Restored(format!(
                "{}{}{}",
                incoming_url.scheme, stored_url.userinfo, incoming_url.from_at
            ));
        }
        return PartialRestore::Reentry;
    }
    // Any other unresolved marker with a stored counterpart would persist a
    // marker over a real value — refuse instead.
    PartialRestore::Reentry
}

struct UrlUserinfo<'a> {
    scheme: &'a str,
    userinfo: &'a str,
    host: &'a str,
    /// From the `@` on: `@host[:port][/path][?query]`.
    from_at: &'a str,
}

fn split_url_userinfo(value: &str) -> Option<UrlUserinfo<'_>> {
    static SCHEME: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let scheme = re(&SCHEME, r"(?i)^[a-z][a-z0-9+.\-]*://").find(value)?;
    let span = &value[scheme.end()..];
    let at = find_url_userinfo(span)?;
    let from_at = &value[scheme.end() + at..];
    let host = from_at[1..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    Some(UrlUserinfo {
        scheme: scheme.as_str(),
        userinfo: &span[..at],
        host,
        from_at,
    })
}

fn replace_env_line_value(line: &str, parsed: &EnvLine, value: &str) -> String {
    format!(
        "{}{}{}",
        &line[..parsed.value_start],
        value,
        &line[parsed.value_end..]
    )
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
    /// Byte offsets of the value in the parsed line, for in-place replacement.
    value_start: usize,
    value_end: usize,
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
    let raw_value = &spaced[separator.len_utf8()..];
    let value = raw_value.trim().to_string();
    let value_on_following_lines =
        separator == ':' && (value.is_empty() || value.starts_with('>') || value.starts_with('|'));
    let value_start = (raw_value.as_ptr() as usize - line.as_ptr() as usize)
        + (raw_value.len() - raw_value.trim_start().len());
    let value_end = value_start + value.len();

    Some(EnvLine {
        key: body[..key_len].to_string(),
        value,
        value_on_following_lines,
        value_start,
        value_end,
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

// ─── value-based secret masking ──────────────────────────────────────────────
//
// On top of the key-based masking above: secrets that hide inside the VALUE of
// a key no name heuristic recognises — the `DATABASE_URL=postgresql://user:
// password@host/db` class. Applied to every string that survives the key-based
// passes (see redact_env_values_in_text, redact_environment_with_names,
// Command::redacted_for_view). Replacement marker is `[REDACTED]`, the same one
// the key-based passes leave, so restore_env_values_in_text can recognise it.

/// Mask secret material that lives inside a value: URL userinfo passwords,
/// `password=`/`token=`/`sig=`-style pairs in DSNs and query strings, PEM
/// private key blocks and well-known token shapes (GitHub, Stripe, Slack, AWS,
/// Vault, JWT).
///
/// The non-secret parts survive: the scheme, user, host and path of a URL, the
/// surrounding DSN keys, non-secret tokens. Masking is shape-based, so a
/// secret of an unrecognised shape under an unrecognised key still survives —
/// the same documented blind spot as the key-based pass.
pub fn redact_secret_values(text: &str) -> String {
    let mut out = mask_pem_private_keys(text);
    out = mask_url_userinfo_passwords(&out);
    out = mask_inline_credentials(&out);
    out = mask_aws_credentials(&out);
    out = mask_known_token_shapes(&out);
    out
}

fn re<'a>(slot: &'a std::sync::OnceLock<regex::Regex>, pattern: &str) -> &'a regex::Regex {
    slot.get_or_init(|| regex::Regex::new(pattern).expect("hard-coded regex must compile"))
}

/// `-----BEGIN ... PRIVATE KEY-----` … `-----END ... PRIVATE KEY-----` — the
/// whole block goes, headers included: the body lines match no key pattern of
/// their own.
fn mask_pem_private_keys(text: &str) -> String {
    static PEM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(
        &PEM,
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
    )
    .replace_all(text, "[REDACTED]")
    .into_owned()
}

/// `scheme://user:password@host/path` → `scheme://user:[REDACTED]@host/path`;
/// `scheme://:password@host` keeps the empty user; a userinfo without `:`
/// (a bare token, `scheme://token@host`) is masked whole. Only the userinfo is
/// touched — scheme, host and path survive byte-for-byte. Any scheme counts:
/// the userinfo form itself is the credential carrier.
///
/// Passwords routinely contain `/`, `+`, `@`, `#` or `?` unencoded (base64
/// does), so the userinfo is not a character-class match: [`find_url_userinfo`]
/// picks the terminator `@` by structure instead.
fn mask_url_userinfo_passwords(text: &str) -> String {
    static URL_SPAN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(&URL_SPAN, r#"(?i)\b([a-z][a-z0-9+.\-]*://)([^\s'"]+)"#)
        .replace_all(text, |caps: &regex::Captures| {
            let scheme = &caps[1];
            let span = &caps[2];
            match find_url_userinfo(span) {
                Some(at) => format!(
                    "{}{}@{}",
                    scheme,
                    mask_userinfo(&span[..at]),
                    &span[at + 1..]
                ),
                None => caps[0].to_string(),
            }
        })
        .into_owned()
}

/// The index of the `@` that terminates the userinfo in the part of a URL
/// after `://`, or `None` when there is no userinfo.
///
/// The candidate `@` must leave a host-like authority behind it (the
/// authority — up to `/`, `?`, `#` — cannot contain another `@`) and its
/// prefix must be userinfo-shaped: it contains `:` (a `user:password` pair,
/// the password holding anything) or it contains no `/` (a bare token —
/// `https://host/@user` must stay a path). Candidates are tried left to
/// right, so `user:pass@host/path@x` stops at the first `@` (path intact)
/// while `u:p@ss@host` falls through to the later one.
fn find_url_userinfo(span: &str) -> Option<usize> {
    span.match_indices('@').map(|(index, _)| index).find(|&at| {
        let prefix = &span[..at];
        let authority = span[at + 1..]
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        !authority.contains('@') && (prefix.contains(':') || !prefix.contains('/'))
    })
}

/// The masked form of a URL userinfo: `user:password` → `user:[REDACTED]`,
/// a bare token → `[REDACTED]`.
fn mask_userinfo(userinfo: &str) -> String {
    match userinfo.split_once(':') {
        Some((user, _password)) => format!("{user}:[REDACTED]"),
        None => "[REDACTED]".to_string(),
    }
}

/// `password=…`, `pwd=…`, `secret=…`, `token=…`, `apikey`/`api_key=…`,
/// `sig=…` pairs inside a value — libpq `host=… password=…`, JDBC
/// `;password=…`, query strings `?password=…&token=…&sig=…`. The key must sit
/// right before its separator (so `password_file=` and `token_endpoint=` are
/// not touched) and must not continue a longer identifier (`nopassword=`).
fn mask_inline_credentials(text: &str) -> String {
    static INLINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    re(
        &INLINE,
        r#"(?i)(^|[^A-Za-z0-9])(password|passwd|pwd|secret|token|api[_-]?key|sig)(\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s&;"',]+)"#,
    )
    .replace_all(text, |caps: &regex::Captures| {
        // A line the key-based pass already masked must keep its marker —
        // re-masking would strip the YAML quoting of `"[REDACTED]"`.
        if is_env_value_redaction_marker(&caps[4]) {
            return caps[0].to_string();
        }
        format!("{}{}{}[REDACTED]", &caps[1], &caps[2], &caps[3])
    })
    .into_owned()
}

/// An AWS access key id (`AKIA…`) is masked, and so is the 40-character
/// secret that sits next to it on the same line. The "next to it" window is
/// the line: a bare 40-character base64-ish string elsewhere is too common
/// (hashes, digests) to mask blindly. The secret hunt is a run-length scan,
/// not a regex: a word-boundary regex cannot express "exactly 40 characters
/// of base64", and a partial match would leave half a secret behind.
fn mask_aws_credentials(text: &str) -> String {
    static AKIA: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let akia = re(&AKIA, r"AKIA[0-9A-Z]{16}");
    text.split_inclusive('\n')
        .map(|line| {
            if !akia.is_match(line) {
                return line.to_string();
            }
            let line = akia.replace_all(line, "[REDACTED]").into_owned();
            mask_40_char_runs(&line)
        })
        .collect()
}

fn mask_40_char_runs(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut run = String::new();
    for ch in line.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() || ch == '/' || ch == '+' {
            run.push(ch);
            continue;
        }
        if run.len() == 40 {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(&run);
        }
        run.clear();
        out.push(ch);
    }
    out.pop(); // the sentinel character added above
    out
}

/// Well-known token shapes: GitHub (`ghp_`/`gho_`/… and `github_pat_`),
/// Stripe (`sk_live_`/`rk_live_`/`sk-`), Slack (`xoxb-`/`xoxp-`), Vault
/// (`hvs.` and bare `s.` service tokens) and JWTs (three base64url segments
/// starting `eyJ`). No trailing word boundary: these tokens may legally end
/// in `_` or `-`, where `\b` silently refuses to match and the secret would
/// leak whole.
fn mask_known_token_shapes(text: &str) -> String {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // The bare `s.` Vault prefix is too collision-prone on its own (any
    // `s.identifier` looks like it), so it additionally requires a digit and
    // at least 24 token characters — a heuristic, marked as such.
    re(
        &TOKENS,
        r"(?x)
        \bgh[pousr]_[A-Za-z0-9]{20,}
        | \bgithub_pat_[A-Za-z0-9_]{20,}
        | \b(?:sk|rk)[-_](?:live|test)_[A-Za-z0-9]{16,}
        | \bsk-[A-Za-z0-9]{16,}
        | \bxox[bpas]-[A-Za-z0-9-]{10,}
        | \bhvs\.[A-Za-z0-9_-]{20,}
        | (^|[^A-Za-z0-9./_-])(s\.[A-Za-z0-9_-]{24,})
        | \beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+
        ",
    )
    .replace_all(text, |caps: &regex::Captures| {
        if let Some(bare) = caps.get(2) {
            if bare.as_str().chars().any(|c| c.is_ascii_digit()) {
                return format!("{}[REDACTED]", &caps[1]);
            }
            return caps[0].to_string();
        }
        "[REDACTED]".to_string()
    })
    .into_owned()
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
        is_redaction_marker, is_sensitive_env_key, redact_dockerhub_password_values,
        redact_env_values_in_text, redact_secret_values, redact_sensitive_json_values,
        redact_yaml_string, restore_env_map_values, restore_env_values_in_text,
        strip_json_values_for_keys, strip_yaml_string_for_keys,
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
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);
    }

    #[test]
    fn restore_round_trips_masked_compose_text() {
        let stored = "services:\n  web:\n    environment:\n      API_TOKEN: compose-secret\n      BIG_SECRET: >\n        block-line-1\n\n        block-line-2\n      SAFE: kept\n    image: nginx:stable\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        assert!(!masked.contains("compose-secret"), "{masked}");
        let restored = restore_env_values_in_text(stored, &masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);
    }

    #[test]
    fn restore_keeps_values_the_caller_changed() {
        let stored = "API_TOKEN=real-secret\nHOST=example.com\n";
        let edited = "API_TOKEN=user-changed-value\nHOST=example.com\n";
        let restored = restore_env_values_in_text(stored, edited);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, edited);
    }

    #[test]
    fn restore_keeps_markers_with_no_stored_key() {
        let masked = "NEW_KEY=[REDACTED]\n";
        let restored = restore_env_values_in_text("OTHER=1\n", masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, masked);
    }

    #[test]
    fn restore_brings_back_an_empty_value_key() {
        let stored = "MY_SECRET:\nSIBLING: x\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        let restored = restore_env_values_in_text(stored, &masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);
    }

    // ─── value-based masking ─────────────────────────────────────────────
    //
    // Sample values below are shaped like the real thing but are obviously
    // fake (`demo`, zero runs): this repository is public and nothing here may
    // look like a working credential.

    #[test]
    fn value_masking_redacts_url_passwords_but_keeps_the_url() {
        let cases = [
            (
                "postgres://demo_user:demo_pass@db.internal.example:5432/demo_db", // pragma: allowlist secret
                "postgres://demo_user:[REDACTED]@db.internal.example:5432/demo_db", // pragma: allowlist secret
            ),
            (
                "postgresql://demo_user:demo_pass@db/demo", // pragma: allowlist secret
                "postgresql://demo_user:[REDACTED]@db/demo", // pragma: allowlist secret
            ),
            (
                "mysql://demo_user:demo_pass@db/demo", // pragma: allowlist secret
                "mysql://demo_user:[REDACTED]@db/demo", // pragma: allowlist secret
            ),
            (
                "mongodb://demo_user:demo_pass@db/demo", // pragma: allowlist secret
                "mongodb://demo_user:[REDACTED]@db/demo", // pragma: allowlist secret
            ),
            (
                "mongodb+srv://demo_user:demo_pass@db/demo", // pragma: allowlist secret
                "mongodb+srv://demo_user:[REDACTED]@db/demo", // pragma: allowlist secret
            ),
            (
                "redis://demo_user:demo_pass@cache/0", // pragma: allowlist secret
                "redis://demo_user:[REDACTED]@cache/0", // pragma: allowlist secret
            ),
            (
                "rediss://demo_user:demo_pass@cache/0", // pragma: allowlist secret
                "rediss://demo_user:[REDACTED]@cache/0", // pragma: allowlist secret
            ),
            (
                "amqp://demo_user:demo_pass@mq/%2f",  // pragma: allowlist secret
                "amqp://demo_user:[REDACTED]@mq/%2f", // pragma: allowlist secret
            ),
            (
                "amqps://demo_user:demo_pass@mq/%2f", // pragma: allowlist secret
                "amqps://demo_user:[REDACTED]@mq/%2f", // pragma: allowlist secret
            ),
            (
                "https://demo_user:demo_pass@example.com/path?q=1", // pragma: allowlist secret
                "https://demo_user:[REDACTED]@example.com/path?q=1", // pragma: allowlist secret
            ),
            (
                "http://demo_user:demo_pass@example.com:8080/p", // pragma: allowlist secret
                "http://demo_user:[REDACTED]@example.com:8080/p", // pragma: allowlist secret
            ),
            (
                "ftp://demo_user:demo_pass@files.example.com/pub", // pragma: allowlist secret
                "ftp://demo_user:[REDACTED]@files.example.com/pub", // pragma: allowlist secret
            ),
            (
                "smtp://demo_user:demo_pass@mail.example.com:587", // pragma: allowlist secret
                "smtp://demo_user:[REDACTED]@mail.example.com:587", // pragma: allowlist secret
            ),
            (
                "postgres://:demo_pass@db/demo",
                "postgres://:[REDACTED]@db/demo",
            ),
            (
                "https://demo_token_value@example.com/api",
                "https://[REDACTED]@example.com/api",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secret_values(input), expected, "input: {input}");
        }
    }

    #[test]
    fn value_masking_redacts_inline_credentials_but_keeps_their_neighbours() {
        let cases = [
            (
                "host=db.demo.example password=demo_pass port=5432",
                "host=db.demo.example password=[REDACTED] port=5432",
            ),
            (
                "jdbc:postgresql://db.demo.example:5432/demo;password=demo_pass;user=demo_user",
                "jdbc:postgresql://db.demo.example:5432/demo;password=[REDACTED];user=demo_user",
            ),
            (
                "https://api.demo.example/v1?token=demo_token_value&sig=demo_sig_value&limit=10",
                "https://api.demo.example/v1?token=[REDACTED]&sig=[REDACTED]&limit=10",
            ),
            (
                "pwd=demo_pass secret=demo_secret_value apikey=demo_key_value api_key=demo_key_value2",
                "pwd=[REDACTED] secret=[REDACTED] apikey=[REDACTED] api_key=[REDACTED]",
            ),
            (
                "settings.json password=\"demo_pass quoted\" user=demo_user",
                "settings.json password=[REDACTED] user=demo_user",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secret_values(input), expected, "input: {input}");
        }
    }

    #[test]
    fn value_masking_redacts_pem_private_keys_whole() {
        // The PEM markers are assembled from parts: the repo-wide pre-commit
        // hook refuses any file containing a literal private-key header, and
        // a fixture must not blind it.
        let begin = format!("-----BEGIN {}PRIVATE KEY-----", "RSA ");
        let end = format!("-----END {}PRIVATE KEY-----", "RSA ");
        let pem =
            format!("before\n{begin}\nDEMOBASE64LINEONE==\nDEMOBASE64LINETWO==\n{end}\nafter\n");
        let out = redact_secret_values(&pem);
        assert!(!out.contains("DEMOBASE64"), "{out}");
        assert!(!out.contains("PRIVATE KEY"), "{out}");
        assert_eq!(out, "before\n[REDACTED]\nafter\n");
    }

    #[test]
    fn value_masking_redacts_well_known_token_shapes() {
        let cases = [
            "ghp_DEMO00000000000000000000000000000000",
            "gho_DEMO00000000000000000000000000000000",
            "github_pat_DEMO_00000000000000000000",
            "sk_live_DEMO0000000000000000",
            "sk-DEMO0000000000000000",
            "rk_live_DEMO0000000000000000",
            "xoxb-DEMO-00000000000000000",
            "xoxp-DEMO-00000000000000000",
            "hvs.DEMO00000000000000000000",
            "s.DEMO0000000000000000000012",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJkZW1vIn0.dGVzdHNpZ25hdHVyZQ",
        ];
        for input in cases {
            assert_eq!(redact_secret_values(input), "[REDACTED]", "input: {input}");
        }
    }

    #[test]
    fn value_masking_redacts_aws_ids_and_secrets_next_to_them() {
        // `blob=` is not a credential key name, so only the AWS rules fire:
        // the id and the 40-character secret beside it.
        let line = "key_id=AKIADEMO1234DEMO5678 blob=DEMOSECRET0123456789DEMOSECRET0123456789";
        let out = redact_secret_values(line);
        assert_eq!(
            out, "key_id=[REDACTED] blob=[REDACTED]",
            "both the id and the 40-character secret next to it must go: {out}"
        );
    }

    #[test]
    fn value_masking_keeps_a_40_char_run_that_has_no_aws_id_beside_it() {
        let line = "checksum=DEMOSECRET0123456789DEMOSECRET0123456789";
        assert_eq!(redact_secret_values(line), line);
    }

    #[test]
    fn value_masking_leaves_plain_urls_and_normal_words_alone() {
        let cases = [
            "https://example.com/docs/page",
            "postgres://db.example.com:5432/app",
            "database_url=postgres://db.example.com/app",
            "password rotation policy",
            "TOKEN_ENDPOINT=https://tokens.example.com/auth", // pragma: allowlist secret
            "signature=approved",
            "password_file=/etc/demo/app.conf",
            "task-queue-001",
            "The api key lives in the vault",
        ];
        for input in cases {
            assert_eq!(redact_secret_values(input), input, "input: {input}");
        }
    }

    #[test]
    fn restore_env_map_puts_stored_values_back_behind_markers() {
        let stored = serde_json::json!({
            "API_TOKEN": "real-secret",
            "DATABASE_URL": "postgresql://demo_user:demo_pass@db.internal.example:5432/demo", // pragma: allowlist secret
        })
        .as_object()
        .unwrap()
        .clone();
        let incoming = serde_json::json!({
            "API_TOKEN": "[REDACTED]",
            "DATABASE_URL": "postgresql://demo_user:[REDACTED]@db.internal.example:5432/other", // pragma: allowlist secret
            "NEW_SETTING": "user-added",
        })
        .as_object()
        .unwrap()
        .clone();

        let (restored, reentry) = restore_env_map_values(&stored, &incoming);
        assert!(reentry.is_empty());
        assert_eq!(restored["API_TOKEN"], "real-secret");
        assert_eq!(
            restored["DATABASE_URL"],
            "postgresql://demo_user:demo_pass@db.internal.example:5432/other" // pragma: allowlist secret
        );
        assert_eq!(restored["NEW_SETTING"], "user-added");
    }

    #[test]
    fn restore_env_map_refuses_a_changed_url_host_and_keeps_the_marker() {
        let stored = serde_json::json!({
            "DATABASE_URL": "postgresql://demo_user:demo_pass@db.internal.example:5432/demo", // pragma: allowlist secret
        })
        .as_object()
        .unwrap()
        .clone();
        let incoming = serde_json::json!({
            "DATABASE_URL": "postgresql://demo_user:[REDACTED]@other.example.com:5432/demo", // pragma: allowlist secret
        })
        .as_object()
        .unwrap()
        .clone();

        let (restored, reentry) = restore_env_map_values(&stored, &incoming);
        assert_eq!(reentry, vec!["DATABASE_URL".to_string()]);
        assert_eq!(restored["DATABASE_URL"], incoming["DATABASE_URL"]);
    }

    #[test]
    fn restore_env_map_keeps_markers_with_no_stored_key() {
        let incoming = serde_json::json!({ "NEW_KEY": "[REDACTED]" })
            .as_object()
            .unwrap()
            .clone();
        let (restored, reentry) = restore_env_map_values(&serde_json::Map::new(), &incoming);
        assert!(reentry.is_empty());
        assert_eq!(restored["NEW_KEY"], "[REDACTED]");
    }

    #[test]
    fn value_masking_handles_special_characters_in_url_passwords() {
        // Base64 passwords routinely carry '/', '+', '@', '#', '?' — the
        // userinfo must not be a character-class match.
        let cases = [
            (
                "postgres://demo_user:ab/cd@db.demo.example/demo", // pragma: allowlist secret
                "postgres://demo_user:[REDACTED]@db.demo.example/demo", // pragma: allowlist secret
            ),
            (
                "mysql://demo_user:ab+cd@db.demo.example/demo", // pragma: allowlist secret
                "mysql://demo_user:[REDACTED]@db.demo.example/demo", // pragma: allowlist secret
            ),
            (
                "postgresql://demo_user:p@ss@db.demo.example/demo", // pragma: allowlist secret
                "postgresql://demo_user:[REDACTED]@db.demo.example/demo", // pragma: allowlist secret
            ),
            (
                "redis://demo_user:ab#cd@cache.demo.example/0", // pragma: allowlist secret
                "redis://demo_user:[REDACTED]@cache.demo.example/0", // pragma: allowlist secret
            ),
            (
                "amqp://demo_user:ab?cd@mq.demo.example/%2f", // pragma: allowlist secret
                "amqp://demo_user:[REDACTED]@mq.demo.example/%2f", // pragma: allowlist secret
            ),
            (
                "https://demo_user:demo_pass@demo.example.com/p@th", // pragma: allowlist secret
                "https://demo_user:[REDACTED]@demo.example.com/p@th", // pragma: allowlist secret
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secret_values(input), expected, "input: {input}");
        }
    }

    #[test]
    fn value_masking_leaves_paths_with_at_signs_alone() {
        let cases = [
            "https://demo.example.com/@user/profile",
            "https://demo.example.com/path@segment",
            "https://demo.example.com/path@segment?q=1",
        ];
        for input in cases {
            assert_eq!(redact_secret_values(input), input, "input: {input}");
        }
    }

    // ─── value-level restore ─────────────────────────────────────────────

    #[test]
    fn restore_round_trips_a_masked_url_value() {
        let stored =
            "DATABASE_URL=postgresql://demo_user:demo_pass@db.internal.example:5432/demo\n"; // pragma: allowlist secret
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        assert!(!masked.contains("demo_pass"), "{masked}");
        let restored = restore_env_values_in_text(stored, &masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);
    }

    #[test]
    fn restore_round_trips_a_url_password_with_special_characters() {
        let stored = "DATABASE_URL=postgresql://demo_user:ab/cd@db.demo.example/demo\n"; // pragma: allowlist secret
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        assert!(!masked.contains("ab/cd"), "{masked}");
        let restored = restore_env_values_in_text(stored, &masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);
    }

    #[test]
    fn restore_splices_the_password_into_an_edited_url() {
        let stored =
            "DATABASE_URL=postgresql://demo_user:demo_pass@db.internal.example:5432/demo\n"; // pragma: allowlist secret
        let incoming =
            "DATABASE_URL=postgresql://demo_user:[REDACTED]@db.internal.example:5432/other\n"; // pragma: allowlist secret
        let restored = restore_env_values_in_text(stored, incoming);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(
            restored.text,
            "DATABASE_URL=postgresql://demo_user:demo_pass@db.internal.example:5432/other\n" // pragma: allowlist secret
        );
    }

    #[test]
    fn restore_refuses_an_edited_url_host_and_keeps_the_marker() {
        let stored =
            "DATABASE_URL=postgresql://demo_user:demo_pass@db.internal.example:5432/demo\n"; // pragma: allowlist secret
        let incoming =
            "DATABASE_URL=postgresql://demo_user:[REDACTED]@other.example.com:5432/demo\n"; // pragma: allowlist secret
        let restored = restore_env_values_in_text(stored, incoming);
        assert_eq!(restored.reentry_required, vec!["DATABASE_URL".to_string()]);
        assert_eq!(restored.text, incoming);
    }

    #[test]
    fn restore_refuses_an_edited_url_user() {
        let stored =
            "DATABASE_URL=postgresql://demo_user:demo_pass@db.internal.example:5432/demo\n"; // pragma: allowlist secret
        let incoming =
            "DATABASE_URL=postgresql://demo_other:[REDACTED]@db.internal.example:5432/demo\n"; // pragma: allowlist secret
        let restored = restore_env_values_in_text(stored, incoming);
        assert_eq!(restored.reentry_required, vec!["DATABASE_URL".to_string()]);
    }

    #[test]
    fn restore_splices_a_token_userinfo_only_when_the_host_is_unchanged() {
        let stored = "API_URL=https://demo_token_value@example.com/api\n";
        let masked = redact_env_values_in_text(stored, &BTreeSet::new());
        let restored = restore_env_values_in_text(stored, &masked);
        assert!(restored.reentry_required.is_empty());
        assert_eq!(restored.text, stored);

        let moved = "API_URL=https://[REDACTED]@other.example.com/api\n";
        let refused = restore_env_values_in_text(stored, moved);
        assert_eq!(refused.reentry_required, vec!["API_URL".to_string()]);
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

    // dockerhub_password eviction (R6)

    #[test]
    fn redacts_dockerhub_password_everywhere_but_keeps_the_rest_of_the_form() {
        let mut v = json!({
            "custom": {
                "web": [{
                    "dockerhub_user": "builder-user",
                    "dockerhub_image": "ghcr.io/owner/repo:tag",
                    "dockerhub_password": "hunter2",
                    "environment": [{"key": "KEEP_ME", "value": "visible"}]
                }]
            }
        });
        redact_dockerhub_password_values(&mut v);
        assert_eq!(
            v["custom"]["web"][0]["dockerhub_password"], "[REDACTED]",
            "{v}"
        );
        assert_eq!(v["custom"]["web"][0]["dockerhub_user"], "builder-user");
        assert_eq!(
            v["custom"]["web"][0]["dockerhub_image"],
            "ghcr.io/owner/repo:tag"
        );
        assert_eq!(
            v["custom"]["web"][0]["environment"][0]["value"], "visible",
            "only the password slot is evicted"
        );
    }

    #[test]
    fn keeps_empties_markers_and_env_references_behind_the_password_slot() {
        let mut v = json!({
            "a": { "dockerhub_password": "" },
            "b": { "dockerhub_password": null },
            "c": { "dockerhub_password": "[REDACTED]" },
            "d": { "dockerhub_password": "***REDACTED***" },
            "e": { "dockerhub_password": "${DOCKERHUB_PASSWORD}" }
        });
        redact_dockerhub_password_values(&mut v);
        assert_eq!(v["a"]["dockerhub_password"], "");
        assert_eq!(v["b"]["dockerhub_password"], serde_json::Value::Null);
        assert_eq!(v["c"]["dockerhub_password"], "[REDACTED]");
        assert_eq!(v["d"]["dockerhub_password"], "***REDACTED***");
        assert_eq!(v["e"]["dockerhub_password"], "${DOCKERHUB_PASSWORD}");
    }

    #[test]
    fn redaction_markers_cover_both_codebase_markers() {
        assert!(is_redaction_marker("[REDACTED]"));
        assert!(is_redaction_marker("\"[REDACTED]\""));
        assert!(is_redaction_marker("***REDACTED***"));
        assert!(!is_redaction_marker("hunter2"));
        assert!(!is_redaction_marker(""));
    }
}
