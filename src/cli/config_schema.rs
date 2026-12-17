//! JSON Schema for `stacker.yml`, generated from the same structs the parser
//! uses (`cli::config_parser`) via `schemars`.
//!
//! Editors (VS Code + yaml-language-server) validate the file while it is
//! written, and `tests/config_schema.rs` keeps the committed
//! `schemas/stacker.schema.json` in lockstep with the structs: any struct
//! change without a regeneration fails that test.
//!
//! The schema is deliberately **stricter than the parser** about unknown keys
//! (`additionalProperties: false` on every object): serde silently drops a
//! misspelled field in the lenient structs, so the editor is the only place
//! the typo can be caught. Legacy serde aliases (`monitors`, `category_code`)
//! are not in the schema on purpose — new files should use the canonical name.
//!
//! Two places where the schema is **wider** than a naive derive, both to match
//! what the parser actually accepts:
//!
//! * enum positions also accept a `${VAR}` reference (env resolution in
//!   `StackerConfig::from_file` fills them before parsing), and numeric/flag
//!   fields accept the string forms `deserialize_number`/`deserialize_flag`
//!   read;
//! * a root `volumes:` key is admitted but marked `deprecated` — there is no
//!   such field on `StackerConfig`; real files carry it and `stacker` accepts
//!   and silently ignores it (named volumes are declared automatically from
//!   service mounts by `cli::generator::compose`).

use serde_json::{json, Value};

use crate::cli::config_parser::StackerConfig;

/// Canonical URL of the committed schema in the public `trydirect/stacker`
/// repository. Editors fetch it; SchemaStore may mirror it later.
pub const SCHEMA_URL: &str =
    "https://raw.githubusercontent.com/trydirect/stacker/dev/schemas/stacker.schema.json";

/// First line `stacker init` writes to a generated `stacker.yml`, wiring the
/// editor to [`SCHEMA_URL`]. A literal (not `concat!` of [`SCHEMA_URL`])
/// because `concat!` only accepts literals — `tests/config_schema.rs` asserts
/// the two stay consistent.
pub const YAML_LANGUAGE_SERVER_COMMENT: &str = "# yaml-language-server: $schema=https://raw.githubusercontent.com/trydirect/stacker/dev/schemas/stacker.schema.json";

/// The JSON Schema for `stacker.yml`, as a [`Value`].
pub fn stacker_config_schema() -> Value {
    let schema = schemars::schema_for!(StackerConfig);
    let mut root: Value = serde_json::to_value(schema).expect("schema serializes");
    enforce_object_strictness(&mut root);
    relax_enums_for_variable_references(&mut root);

    let object = root.as_object_mut().expect("schema root is an object");
    object.insert("title".into(), json!("stacker.yml"));
    object.insert(
        "description".into(),
        json!(
            "Stacker project configuration (stacker.yml). Generated from the \
             config structs by `stacker config schema`; regenerate the committed \
             schemas/stacker.schema.json after changing them."
        ),
    );
    object.insert("$id".into(), json!(SCHEMA_URL));

    // The one root key allowed without a struct behind it: real files carry
    // `volumes: {}` and `stacker` accepts and silently ignores it (there is
    // no `volumes` field on `StackerConfig`). Admitted, but marked deprecated
    // so the editor says what actually happens.
    if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(
            "volumes".into(),
            json!({
                "type": "object",
                "additionalProperties": {"type": "object"},
                "deprecated": true,
                "description": "Ignored: named volumes are declared automatically from service mounts."
            }),
        );
    }
    root
}

/// The schema as pretty JSON with a trailing newline — the exact bytes of
/// `schemas/stacker.schema.json`.
pub fn stacker_config_schema_json() -> String {
    let mut rendered =
        serde_json::to_string_pretty(&stacker_config_schema()).expect("schema serializes");
    rendered.push('\n');
    rendered
}

/// A `${VAR}` / `$VAR` reference. `StackerConfig::from_file` fills these from
/// the environment before parsing, so a config being written may legitimately
/// carry one anywhere a scalar is expected — including enum positions like
/// `deploy.target: ${DEPLOY_TARGET}`. Mirrors `is_variable_reference` in
/// `config_parser`.
const VARIABLE_REFERENCE_PATTERN: &str =
    "^\\$([A-Za-z_][A-Za-z0-9_]*|\\{[A-Za-z_][A-Za-z0-9_]*(\\:.*)?\\})$";

/// `additionalProperties: false` on every object schema that declares named
/// properties, so a misspelled field fails validation instead of being
/// silently ignored. Map-shaped schemas (`env:`, `environments:`,
/// `services` as a map) declare no `properties` and keep their
/// `additionalProperties` value schema untouched.
fn enforce_object_strictness(node: &mut Value) {
    match node {
        Value::Object(map) => {
            let is_object_with_properties = map.get("type").and_then(Value::as_str)
                == Some("object")
                && map.get("properties").is_some_and(Value::is_object);
            if is_object_with_properties && !map.contains_key("additionalProperties") {
                map.insert("additionalProperties".into(), Value::Bool(false));
            }
            for child in map.values_mut() {
                enforce_object_strictness(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                enforce_object_strictness(item);
            }
        }
        _ => {}
    }
}

/// Every all-string `enum` also accepts a variable reference: the editor
/// validates the file as written, before `from_file` resolves `${VAR}`.
fn relax_enums_for_variable_references(node: &mut Value) {
    let string_enum = match node {
        Value::Object(map) => {
            for child in map.values_mut() {
                relax_enums_for_variable_references(child);
            }
            map.get("enum")
                .and_then(Value::as_array)
                .is_some_and(|values| !values.is_empty() && values.iter().all(Value::is_string))
                .then(|| map.clone())
        }
        Value::Array(items) => {
            for item in items {
                relax_enums_for_variable_references(item);
            }
            None
        }
        _ => None,
    };
    if let Some(strict) = string_enum {
        *node = json!({
            "oneOf": [
                strict,
                {"type": "string", "pattern": VARIABLE_REFERENCE_PATTERN}
            ]
        });
    }
}
