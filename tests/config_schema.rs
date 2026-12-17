//! The JSON Schema for `stacker.yml` (`schemas/stacker.schema.json`) is
//! generated from the config structs, so the two cannot drift without this
//! suite failing: the committed file must equal what `stacker config schema`
//! prints, every documented example config must validate, and a misspelled
//! field must be rejected.

use std::fs;
use std::path::{Path, PathBuf};

use stacker::cli::config_parser::StackerConfig;
use stacker::cli::config_schema::{
    stacker_config_schema, stacker_config_schema_json, SCHEMA_URL, YAML_LANGUAGE_SERVER_COMMENT,
};
use stacker::console::commands::cli::init::generate_config;

const COMMITTED_SCHEMA: &str = include_str!("../schemas/stacker.schema.json");

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Parse a YAML document and convert it to the JSON instance shape the
/// schema validator works on.
fn yaml_instance(text: &str) -> serde_json::Value {
    let document: serde_yaml::Value =
        serde_yaml::from_str(text).expect("example must be valid YAML");
    serde_json::to_value(document).expect("YAML converts to a JSON instance")
}

/// All validation errors the generated schema reports for an instance.
fn schema_errors(instance: &serde_json::Value) -> Vec<String> {
    let validator =
        jsonschema::validator_for(&stacker_config_schema()).expect("generated schema compiles");
    validator
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect()
}

/// Whole-config `yaml` code blocks in a markdown file: a block counts only if
/// its first non-comment, non-empty line is `name:` — section fragments like
/// a lone `deploy:` block are not configs and cannot be validated standalone.
fn whole_config_yaml_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<Vec<&str>> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        match open.as_mut() {
            Some(buffer) if trimmed.starts_with("```") => {
                let text = buffer.join("\n");
                open = None;
                let first_meaningful = text
                    .lines()
                    .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'));
                if first_meaningful.is_some_and(|l| l.trim_start().starts_with("name:")) {
                    blocks.push(text);
                }
            }
            Some(buffer) => buffer.push(line),
            None if trimmed.starts_with("```yaml") || trimmed.starts_with("```yml") => {
                open = Some(Vec::new());
            }
            None => {}
        }
    }
    blocks
}

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

#[test]
fn the_committed_schema_matches_the_config_structs() {
    let generated = stacker_config_schema_json();
    assert_eq!(
        generated, COMMITTED_SCHEMA,
        "schemas/stacker.schema.json is out of sync with the config structs — \
         regenerate it with `stacker config schema > schemas/stacker.schema.json`"
    );
}

#[test]
fn the_schema_command_prints_the_committed_schema() {
    let output = assert_cmd::Command::cargo_bin("stacker-cli")
        .expect("stacker-cli binary not found")
        .args(["config", "schema"])
        .output()
        .expect("run stacker-cli config schema");
    assert!(output.status.success(), "config schema must succeed");
    let printed = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert_eq!(
        printed, COMMITTED_SCHEMA,
        "`stacker config schema` must print the committed schema"
    );
}

#[test]
fn the_generated_config_points_editors_at_the_schema_and_validates() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("index.html"), "<h1>hello</h1>").unwrap();
    generate_config(dir.path(), None, false, false, true).expect("stacker init generates");

    let content = fs::read_to_string(dir.path().join("stacker.yml")).expect("config written");
    let first_line = content.lines().next().expect("non-empty generated config");
    assert_eq!(
        first_line, YAML_LANGUAGE_SERVER_COMMENT,
        "the generated config must open with the yaml-language-server schema comment"
    );
    assert!(
        YAML_LANGUAGE_SERVER_COMMENT.contains(SCHEMA_URL),
        "the comment must point at the committed schema URL"
    );

    let errors = schema_errors(&yaml_instance(&content));
    assert!(errors.is_empty(), "init output must validate: {errors:?}");
}

#[test]
fn the_example_configs_in_tests_validate_and_parse() {
    for name in [
        "stacker_full.yml",
        "stacker_cloud.yml",
        "stacker_minimal.yml",
    ] {
        let path = manifest_dir().join("tests/mock_data").join(name);
        let text = fs::read_to_string(&path).expect("example exists");

        let errors = schema_errors(&yaml_instance(&text));
        assert!(errors.is_empty(), "{name} must validate: {errors:?}");

        // The schema and the parser must agree on an example: validating
        // green while `stacker` refuses the file is the drift this guards.
        match StackerConfig::from_str(&text) {
            Ok(_) => {}
            Err(error) => panic!("{name} must parse with the real parser: {error}"),
        }
    }
}

#[test]
fn the_example_configs_in_docs_validate() {
    let mut markdown = Vec::new();
    markdown_files(&manifest_dir().join("docs"), &mut markdown);
    assert!(
        !markdown.is_empty(),
        "docs/*.md must be found for this test to mean anything"
    );

    let mut checked = 0;
    let mut failures = Vec::new();
    for file in &markdown {
        let text = fs::read_to_string(file).expect("readable markdown");
        for block in whole_config_yaml_blocks(&text) {
            checked += 1;
            let errors = schema_errors(&yaml_instance(&block));
            if !errors.is_empty() {
                failures.push(format!(
                    "{}: documented example must validate: {errors:?}\n---\n{block}",
                    file.display()
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} documented example(s) do not validate:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    // Whole-config examples exist in docs; without this the loop above could
    // pass vacuously the day the docs move to fragments only.
    assert!(
        checked >= 10,
        "expected at least 10 whole-config examples in docs/, found {checked}"
    );
}

#[test]
fn a_misspelled_field_fails_validation() {
    let typos: &[(&str, &str, &str)] = &[
        (
            "top-level key",
            "nmae",
            "name: typo-test\nnmae: my-app\ndeploy:\n  target: local\n",
        ),
        (
            "app section key",
            "tpye",
            "name: typo-test\napp:\n  tpye: node\ndeploy:\n  target: local\n",
        ),
        (
            "service entry key",
            "iamge",
            "name: typo-test\nservices:\n  - name: postgres\n    iamge: postgres:16\ndeploy:\n  target: local\n",
        ),
    ];

    for (label, typo, yaml) in typos {
        let errors = schema_errors(&yaml_instance(yaml));
        assert!(
            !errors.is_empty(),
            "{label}: a misspelled field must fail validation"
        );
        assert!(
            errors.iter().any(|error| error.contains(typo)),
            "{label}: the error must name the offending key `{typo}`: {errors:?}"
        );
    }
}

#[test]
fn the_invalid_fixture_is_rejected() {
    let path = manifest_dir().join("tests/mock_data/stacker_invalid.yml");
    let text = fs::read_to_string(&path).expect("example exists");
    let errors = schema_errors(&yaml_instance(&text));
    assert!(
        !errors.is_empty(),
        "stacker_invalid.yml is invalid on purpose — the schema must reject it"
    );
}
