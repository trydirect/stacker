//! Comment-preserving edits of `stacker.yml` (BUGS.md #69).
//!
//! A serde_yaml round-trip drops every comment, blank line and quoting choice
//! in the file. The CLI commands that change one value (`deployment use`,
//! `config setup server`, `config unlock`, `--lock`) used to rewrite the whole
//! file that way. [`splice`] instead rewrites only the text the change touches:
//!
//! 1. a scalar child of a top-level mapping (`deploy.deployment_hash`) is
//!    replaced, added or removed as one line;
//! 2. any other change re-renders only the top-level section it is in
//!    (`deploy:`), the way `proxy add` does since BUGS.md #37.
//!
//! Every result is parsed back and compared with the intended document. When
//! the text cannot be spliced safely (flow style, quoted keys, anchors,
//! multi-line scalars, ...) [`splice`] returns `None` and the caller falls
//! back to the full rewrite, so the file is never left with a value other
//! than the one the command meant to write.

use serde_yaml::{Mapping, Value};

/// Apply the change from `before` to `after` (both the parsed root mapping of
/// `raw`) to the text of `raw`, keeping everything the change does not touch
/// byte for byte. `None` when that is not possible.
pub fn splice(raw: &str, before: &Mapping, after: &Mapping) -> Option<String> {
    let mut text = raw.to_string();
    let mut keys: Vec<&Value> = before.keys().collect();
    for key in after.keys() {
        if !before.contains_key(key) {
            keys.push(key);
        }
    }

    for key in keys {
        let old = before.get(key);
        let new = after.get(key);
        if old == new {
            continue;
        }
        let name = plain_key(key)?;
        text = edit_children(&text, name, old, new)
            .or_else(|| replace_section(&text, name, key, new))?;
    }

    let parsed: Value = serde_yaml::from_str(&text).ok()?;
    match parsed {
        Value::Mapping(ref root) if root == after => Some(text),
        _ => None,
    }
}

/// A key the line scanner can find: a plain, unquoted word.
fn plain_key(key: &Value) -> Option<&str> {
    let name = key.as_str()?;
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
    plain.then_some(name)
}

fn is_scalar(value: Option<&Value>) -> bool {
    matches!(
        value,
        None | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_))
    )
}

/// One scalar rendered on a single line, quoted by serde_yaml where needed.
fn render_scalar(value: &Value) -> Option<String> {
    let rendered = serde_yaml::to_string(value).ok()?;
    let rendered = rendered.trim_end_matches('\n');
    (!rendered.contains('\n')).then(|| rendered.to_string())
}

struct Lines<'a> {
    raw: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(raw: &'a str) -> Self {
        let mut starts = vec![0];
        for (idx, ch) in raw.char_indices() {
            if ch == '\n' && idx + 1 < raw.len() {
                starts.push(idx + 1);
            }
        }
        if raw.is_empty() {
            starts.clear();
        }
        Self { raw, starts }
    }

    fn len(&self) -> usize {
        self.starts.len()
    }

    fn start(&self, i: usize) -> usize {
        self.starts.get(i).copied().unwrap_or(self.raw.len())
    }

    /// Line `i` including its line break.
    fn get(&self, i: usize) -> &'a str {
        &self.raw[self.start(i)..self.start(i + 1)]
    }

    /// Line `i` without its line break.
    fn text(&self, i: usize) -> &'a str {
        self.get(i).trim_end_matches(['\n', '\r'])
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// `line` (without break, already de-indented) starts the mapping key `key`.
fn starts_key(line: &str, key: &str) -> bool {
    line.strip_prefix(key)
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// Where a top-level section sits in the text: its key line, and the last
/// indented line that belongs to it (`content_end == start` for a section
/// whose value is on the key line).
struct Section {
    start: usize,
    content_end: usize,
}

fn find_section(lines: &Lines, key: &str) -> Option<Section> {
    let start = (0..lines.len()).find(|&i| starts_key(lines.text(i), key))?;
    // The section spans following blank, indented, or column-0 comment lines;
    // it ends at the last indented line, so trailing blanks/comments stay put.
    let mut content_end = start;
    let mut i = start + 1;
    while i < lines.len() {
        let line = lines.text(i);
        if line.starts_with(' ') && !line.trim().is_empty() {
            content_end = i;
        } else if !(line.trim().is_empty() || line.starts_with('#')) {
            break;
        }
        i += 1;
    }
    Some(Section { start, content_end })
}

/// Change scalar children of a top-level mapping line by line.
fn edit_children(raw: &str, key: &str, old: Option<&Value>, new: Option<&Value>) -> Option<String> {
    let (Some(Value::Mapping(old)), Some(Value::Mapping(new))) = (old, new) else {
        return None;
    };
    let lines = Lines::new(raw);
    let section = find_section(&lines, key)?;
    // The section must be a block mapping: nothing after the key on its line.
    let after_key = lines.text(section.start)[key.len() + 1..].trim();
    if !(after_key.is_empty() || after_key.starts_with('#')) {
        return None;
    }
    let indent = (section.start + 1..=section.content_end)
        .map(|i| lines.text(i))
        .find(|line| !is_blank_or_comment(line))
        .map(indent_of)
        .filter(|&n| n > 0)?;

    // Per line: None = keep, Some("") = drop, Some(text) = replace.
    let mut replace: Vec<Option<String>> = vec![None; lines.len()];
    let mut append = String::new();

    let mut children: Vec<&Value> = old.keys().collect();
    for child in new.keys() {
        if !old.contains_key(child) {
            children.push(child);
        }
    }
    for child in children {
        let before = old.get(child);
        let after = new.get(child);
        if before == after {
            continue;
        }
        if !is_scalar(before) || !is_scalar(after) {
            return None;
        }
        let name = plain_key(child)?;
        let found = (section.start + 1..=section.content_end).find(|&i| {
            let line = lines.text(i);
            indent_of(line) == indent && starts_key(&line[indent..], name)
        });
        if let Some(i) = found {
            // A single-line value only: the next content line is not deeper.
            let continues = (i + 1..=section.content_end)
                .map(|j| lines.text(j))
                .find(|line| !is_blank_or_comment(line))
                .is_some_and(|line| indent_of(line) > indent);
            if continues {
                return None;
            }
        }
        let new_line = match after {
            Some(value) => Some(format!(
                "{}{}: {}",
                " ".repeat(indent),
                name,
                render_scalar(value)?
            )),
            None => None,
        };
        match (found, new_line) {
            (Some(i), Some(line)) => replace[i] = Some(line),
            (Some(i), None) => replace[i] = Some(String::new()),
            (None, Some(line)) => {
                append.push_str(&line);
                append.push('\n');
            }
            (None, None) => {}
        }
    }

    let mut out = String::with_capacity(raw.len() + append.len());
    for i in 0..lines.len() {
        let original = lines.get(i);
        match &replace[i] {
            None => out.push_str(original),
            Some(line) if line.is_empty() => {}
            Some(line) => {
                out.push_str(line);
                out.push_str(&original[lines.text(i).len()..]);
            }
        }
        if i == section.content_end && !append.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&append);
        }
    }
    Some(out)
}

/// Re-render one top-level section; add it at the end, or remove it.
fn replace_section(raw: &str, name: &str, key: &Value, new: Option<&Value>) -> Option<String> {
    let block = match new {
        Some(value) => {
            let mut single = Mapping::new();
            single.insert(key.clone(), value.clone());
            serde_yaml::to_string(&single).ok()?
        }
        None => String::new(),
    };
    let lines = Lines::new(raw);
    let Some(section) = find_section(&lines, name) else {
        let mut out = raw.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block);
        return Some(out);
    };
    let mut out = String::with_capacity(raw.len() + block.len());
    out.push_str(&raw[..lines.start(section.start)]);
    out.push_str(&block);
    out.push_str(&raw[lines.start(section.content_end + 1)..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(raw: &str) -> Mapping {
        match serde_yaml::from_str(raw).unwrap() {
            Value::Mapping(map) => map,
            other => panic!("not a mapping: {other:?}"),
        }
    }

    fn edited(raw: &str, mutate: impl FnOnce(&mut Mapping)) -> Option<String> {
        let before = root(raw);
        let mut after = before.clone();
        mutate(&mut after);
        splice(raw, &before, &after)
    }

    fn deploy(map: &mut Mapping) -> &mut Mapping {
        map.get_mut("deploy").unwrap().as_mapping_mut().unwrap()
    }

    const CONFIG: &str = "\
# Project file - the comments are documentation.
name: demo
app:
  # Runtime env
  environment:
    A: ${A} # inline note
    # B aliases C
    B: ${C}

deploy:
  target: server
  environment: prod
  deployment_hash: null
  server:
    host: 203.0.113.10 # the box
    port: 22
";

    #[test]
    fn replacing_a_scalar_changes_one_line() {
        let out = edited(CONFIG, |m| {
            deploy(m).insert("deployment_hash".into(), "deployment_1545".into());
        })
        .unwrap();
        assert_eq!(
            out,
            CONFIG.replace("deployment_hash: null", "deployment_hash: deployment_1545")
        );
    }

    #[test]
    fn removing_a_scalar_drops_one_line() {
        let out = edited(CONFIG, |m| {
            deploy(m).remove("deployment_hash");
        })
        .unwrap();
        assert_eq!(out, CONFIG.replace("  deployment_hash: null\n", ""));
    }

    #[test]
    fn adding_a_scalar_appends_it_to_the_section() {
        let raw = "# keep me\nname: demo\ndeploy:\n  target: server # why\n\n# tail\n";
        let out = edited(raw, |m| {
            deploy(m).insert("deployment_hash".into(), "deployment_1545".into());
        })
        .unwrap();
        assert_eq!(
            out,
            "# keep me\nname: demo\ndeploy:\n  target: server # why\n  deployment_hash: deployment_1545\n\n# tail\n"
        );
    }

    #[test]
    fn a_nested_change_rewrites_only_its_section() {
        let out = edited(CONFIG, |m| {
            let mut server = Mapping::new();
            server.insert("host".into(), "198.51.100.7".into());
            server.insert("port".into(), Value::Number(2222.into()));
            deploy(m).insert("server".into(), Value::Mapping(server));
        })
        .unwrap();
        let (head, _) = CONFIG.split_once("deploy:\n").unwrap();
        assert!(
            out.starts_with(head),
            "everything above deploy: is untouched:\n{out}"
        );
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(doc["deploy"]["server"]["port"], 2222);
        assert_eq!(doc["deploy"]["target"], "server");
    }

    #[test]
    fn adding_a_top_level_section_appends_it() {
        let raw = "name: demo # n\n";
        let out = edited(raw, |m| {
            let mut d = Mapping::new();
            d.insert("deployment_hash".into(), "deployment_1".into());
            m.insert("deploy".into(), Value::Mapping(d));
        })
        .unwrap();
        assert_eq!(
            out,
            "name: demo # n\ndeploy:\n  deployment_hash: deployment_1\n"
        );
    }

    #[test]
    fn a_value_that_needs_quotes_is_quoted() {
        let out = edited(CONFIG, |m| {
            deploy(m).insert("deployment_hash".into(), "a: b".into());
        })
        .unwrap();
        let doc: Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(doc["deploy"]["deployment_hash"], "a: b");
    }

    #[test]
    fn flow_style_falls_back_to_none_or_a_correct_section() {
        let raw = "name: demo\ndeploy: {target: server}\n";
        let out = edited(raw, |m| {
            deploy(m).insert("deployment_hash".into(), "deployment_1".into());
        });
        // Either a correct splice of the deploy section, or None for the
        // caller's full rewrite - never a wrong value.
        if let Some(out) = out {
            assert!(out.starts_with("name: demo\n"));
            let doc: Value = serde_yaml::from_str(&out).unwrap();
            assert_eq!(doc["deploy"]["deployment_hash"], "deployment_1");
        }
    }

    #[test]
    fn a_key_inside_a_block_scalar_is_not_mistaken_for_the_section() {
        let raw = "note: |\n  deploy: fake\ndeploy:\n  target: server\n";
        let out = edited(raw, |m| {
            deploy(m).insert("target".into(), "cloud".into());
        })
        .unwrap();
        assert_eq!(out, "note: |\n  deploy: fake\ndeploy:\n  target: cloud\n");
    }
}
