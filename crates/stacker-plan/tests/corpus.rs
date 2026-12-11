//! Corpus e2e (F2): `clone -> plan -> build -> up -> HTTP probe` over real
//! repositories (`corpus/repos.tsv`) and the metric **"came up without
//! edits"** - the percentage of corpus repos the engine plans, builds and
//! serves without a single change to the plan. Regression signal first,
//! absolute number second (the 80% target of the reliability plan is a
//! target, not today's truth).
//!
//! This is not a unit test - it needs Docker, network and git:
//! `cargo test -p stacker-plan --test corpus -- --ignored --nocapture`
//!
//! Env knobs (all optional):
//! - `CORPUS_FILTER` - only rows whose name contains this substring;
//! - `CORPUS_SHARD=k/n` - run every n-th remaining row starting at k (the
//!   nightly workflow shards the corpus across runners);
//! - `CORPUS_FLOOR_PCT` - assert the metric is at least this percent. Unset =
//!   report only. The nightly workflow checks the floor across shards in its
//!   report job, so shards themselves never assert it;
//! - `CORPUS_RESULTS` - the TSV report path (default `corpus-results.tsv`);
//! - `CORPUS_REPO_TIMEOUT_SECS` - per-command deadline (default 600).
//!
//! The corpus measures *this engine's plan*: the generated `Dockerfile` and
//! `.dockerignore` are written over the clone even when the repo ships its own
//! (the daemon's "user Dockerfile wins" path is a different feature). The
//! generated `stacker.yml` is not needed - the runner drives plain docker.

use stacker_plan::{detect, plan, Detection, FsSource};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The manifest columns of one corpus entry.
#[derive(Debug, Clone)]
struct Row {
    name: String,
    url: String,
    git_ref: String,
    /// What the detector should see (`python/fastapi/uv`), for the report.
    expect: String,
    /// HTTP path to probe.
    probe: String,
    notes: String,
}

/// What happened to one corpus entry. Only [`Outcome::Up`] counts as
/// "came up without edits".
#[derive(Debug)]
enum Outcome {
    Up { status: u16 },
    NoPlan,
    BuildFailed(String),
    UpFailed(String),
    ProbeFailed(String),
}

impl Outcome {
    fn tag(&self) -> &'static str {
        match self {
            Outcome::Up { .. } => "up",
            Outcome::NoPlan => "no-plan",
            Outcome::BuildFailed(_) => "build-failed",
            Outcome::UpFailed(_) => "up-failed",
            Outcome::ProbeFailed(_) => "probe-failed",
        }
    }

    fn detail(&self) -> String {
        match self {
            Outcome::Up { status, .. } => format!("HTTP {status}"),
            Outcome::NoPlan => "no plan for this project".to_string(),
            Outcome::BuildFailed(error)
            | Outcome::UpFailed(error)
            | Outcome::ProbeFailed(error) => error.clone(),
        }
    }
}

/// The whole corpus (needs Docker + network + git):
/// `cargo test -p stacker-plan --test corpus -- --ignored --nocapture`
#[test]
#[ignore]
fn the_corpus_comes_up_without_edits() {
    let rows = selected(manifest());
    if rows.is_empty() && env("CORPUS_FILTER").is_some() && env("CORPUS_SHARD").is_some() {
        // A filtered run spreads few rows over the 4 shards, so some shards
        // get none. That is not a failure: write an empty report (the metric
        // job counts rows across all shards against the filtered manifest).
        eprintln!(
            "corpus: no rows in shard {:?} for CORPUS_FILTER={:?}",
            env("CORPUS_SHARD"),
            env("CORPUS_FILTER"),
        );
        write_report(&[]);
        return;
    }
    assert!(!rows.is_empty(), "no corpus rows selected");
    eprintln!(
        "corpus: {} rows selected (CORPUS_FILTER={:?}, CORPUS_SHARD={:?})",
        rows.len(),
        env("CORPUS_FILTER"),
        env("CORPUS_SHARD"),
    );

    let mut reports = Vec::new();
    for row in &rows {
        let started = Instant::now();
        let (outcome, detected) = run_repo(row);
        eprintln!(
            "{:<32} {:<13} {:>4}s  expect={}  detected={}  {}",
            row.name,
            outcome.tag(),
            started.elapsed().as_secs(),
            row.expect,
            if detected.is_empty() {
                "-".to_string()
            } else {
                detected.clone()
            },
            outcome.detail(),
        );
        reports.push((row, outcome, detected, started.elapsed().as_secs()));
    }

    write_report(&reports);
    let up = reports
        .iter()
        .filter(|(_, outcome, _, _)| matches!(outcome, Outcome::Up { .. }))
        .count();
    let metric = 100.0 * up as f64 / reports.len() as f64;
    let planned = reports
        .iter()
        .filter(|(_, outcome, _, _)| !matches!(outcome, Outcome::NoPlan))
        .count();
    let built = reports
        .iter()
        .filter(|(_, outcome, _, _)| {
            matches!(
                outcome,
                Outcome::Up { .. } | Outcome::UpFailed(_) | Outcome::ProbeFailed(_)
            )
        })
        .count();
    eprintln!(
        "corpus metric: {up}/{} came up without edits ({metric:.1}%) - planned {planned}, built {built}",
        reports.len()
    );
    for (row, outcome, _, _) in &reports {
        if !matches!(outcome, Outcome::Up { .. }) {
            eprintln!(
                "  failed: {} [{}] {}",
                row.name,
                outcome.tag(),
                outcome.detail()
            );
        }
    }

    // The floor is opt-in: a shard reports its share, the workflow's report
    // job checks the floor over the whole corpus (see corpus/README.md).
    if let Some(floor) = env("CORPUS_FLOOR_PCT").and_then(|value| value.parse::<f64>().ok()) {
        assert!(
            metric >= floor,
            "corpus metric {metric:.1}% is below the floor {floor}%"
        );
    }
}

/// The corpus manifest (`corpus/repos.tsv`): header + one tab-separated row
/// per repository, refs pinned to a commit SHA so the corpus only moves when
/// someone moves it.
fn manifest() -> Vec<Row> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/corpus/repos.tsv");
    let text = std::fs::read_to_string(path).expect("corpus/repos.tsv");
    text.lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let cells: Vec<&str> = line.split('\t').collect();
            assert!(cells.len() == 6, "corpus row needs 6 columns: {line}");
            Row {
                name: cells[0].to_string(),
                url: cells[1].to_string(),
                git_ref: cells[2].to_string(),
                expect: cells[3].to_string(),
                probe: cells[4].to_string(),
                notes: cells[5].to_string(),
            }
        })
        .collect()
}

/// `CORPUS_FILTER` by name, then `CORPUS_SHARD=k/n` (every n-th row).
fn selected(rows: Vec<Row>) -> Vec<Row> {
    let rows = match env("CORPUS_FILTER") {
        Some(filter) => rows
            .into_iter()
            .filter(|row| row.name.contains(&filter))
            .collect(),
        None => rows,
    };
    match env("CORPUS_SHARD") {
        Some(spec) => {
            let (k, n) = spec.split_once('/').expect("CORPUS_SHARD=k/n");
            let (k, n): (usize, usize) = (
                k.parse().expect("CORPUS_SHARD k"),
                n.parse().expect("CORPUS_SHARD n"),
            );
            assert!(n > 0 && k < n, "CORPUS_SHARD=k/n with 0 <= k < n");
            rows.into_iter()
                .enumerate()
                .filter(|(index, _)| index % n == k)
                .map(|(_, row)| row)
                .collect()
        }
        None => rows,
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// One corpus entry: clone the pinned ref, plan it, build the plan, run it,
/// probe it. Everything is cleaned up by [`RepoGuard`]. Returns the outcome
/// and the engine's detection summary (`""` before detection ran).
fn run_repo(row: &Row) -> (Outcome, String) {
    let mut detected = String::new();
    let outcome = run_stages(row, &mut detected);
    (outcome, detected)
}

fn run_stages(row: &Row, detected: &mut String) -> Outcome {
    let Some(repo) = RepoGuard::new(row) else {
        return Outcome::BuildFailed("could not create the workdir".to_string());
    };

    // 1. clone: fetch the pinned commit by SHA (a shallow clone of a moving
    // branch would make the corpus non-reproducible).
    let mut fetch = Command::new("git");
    fetch
        .current_dir(&repo.dir)
        .args(["fetch", "--depth", "1", "origin", &row.git_ref]);
    if let Err(error) = run(&mut fetch, "git fetch") {
        return Outcome::BuildFailed(format!("clone: {error}"));
    }
    let mut checkout = Command::new("git");
    checkout
        .current_dir(&repo.dir)
        .args(["checkout", "FETCH_HEAD"]);
    if let Err(error) = run(&mut checkout, "git checkout") {
        return Outcome::BuildFailed(format!("clone: {error}"));
    }

    // 2. plan: the engine's own detect -> plan, over the real checkout.
    let detection = detect(&FsSource::new(&repo.dir));
    *detected = detection_summary(&detection);
    let Some(build) = plan(&row.name, &detection) else {
        return Outcome::NoPlan;
    };
    std::fs::write(repo.dir.join("Dockerfile"), &build.dockerfile).unwrap();
    let existing = std::fs::read_to_string(repo.dir.join(".dockerignore")).ok();
    std::fs::write(
        repo.dir.join(".dockerignore"),
        merge_dockerignore(existing.as_deref(), &build.dockerignore),
    )
    .unwrap();

    // 3. build: the generated Dockerfile, nothing else. No `-q`: on failure
    // the whole build error must reach the report, not just "Dockerfile:4".
    let mut build_cmd = Command::new("docker");
    build_cmd.args(["build", "-t", &repo.image]).arg(&repo.dir);
    if let Err(error) = run(&mut build_cmd, "docker build") {
        return Outcome::BuildFailed(error);
    }

    // 4. up: publish the plan's container port to an ephemeral host port.
    // No `--rm`: a crashed container must keep its logs readable below - the
    // RepoGuard removes it either way.
    let port = detection.port.unwrap_or(80);
    let mut up = Command::new("docker");
    up.args([
        "run",
        "-d",
        "-p",
        &format!("127.0.0.1::{port}"),
        "--name",
        &repo.container,
        &repo.image,
    ]);
    if let Err(error) = run(&mut up, "docker run") {
        return Outcome::UpFailed(error);
    }
    let mut inspect = Command::new("docker");
    inspect.args(["port", &repo.container, &port.to_string()]);
    let mapping = match run(&mut inspect, "docker port") {
        Ok(output) => output,
        Err(error) => {
            return Outcome::UpFailed(format!(
                "port: {error} | logs: {}",
                logs_tail(&repo.container)
            ));
        }
    };
    let Some(host_port) = mapping
        .trim()
        .rsplit(':')
        .next()
        .and_then(|port| port.parse::<u16>().ok())
    else {
        return Outcome::UpFailed(format!("unparsable port mapping {mapping:?}"));
    };

    // 5. probe: any HTTP answer means the app came up (the status is
    // recorded; boot, not app correctness, is what the metric measures).
    let started = Instant::now();
    let status = loop {
        match probe(host_port, &row.probe) {
            Ok(status) => break status,
            Err(error) => {
                if started.elapsed() > Duration::from_secs(30) {
                    return Outcome::ProbeFailed(format!(
                        "{error} | logs: {}",
                        logs_tail(&repo.container)
                    ));
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    Outcome::Up { status }
}

/// A raw HTTP GET - the crate has no HTTP client by design, and "did anything
/// answer" is one request line and one status line.
fn probe(host_port: u16, path: &str) -> Result<u16, String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", host_port))
        .map_err(|error| format!("connect: {error}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    write!(
        stream,
        "GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .map_err(|error| format!("write: {error}"))?;
    let mut head = [0u8; 256];
    let read = stream
        .read(&mut head)
        .map_err(|error| format!("read: {error}"))?;
    if read == 0 {
        return Err("empty response".to_string());
    }
    let head = String::from_utf8_lossy(&head[..read]);
    head.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("not an HTTP response: {head:?}"))
}

/// Run `cmd` to completion under a deadline (a hung clone or build must not
/// hang the corpus - the pipes are drained by threads so a chatty `docker
/// build` cannot deadlock the 64k pipe buffer). Returns combined output.
fn run(cmd: &mut Command, what: &str) -> Result<String, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("{what}: spawn: {error}"))?;
    let stdout = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });

    let deadline = Duration::from_secs(
        env("CORPUS_REPO_TIMEOUT_SECS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(600),
    );
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{what}: timed out after {}s", deadline.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(error) => return Err(format!("{what}: wait: {error}")),
        }
    };
    let mut output = String::new();
    for handle in [stdout, stderr].into_iter().flatten() {
        if let Ok(bytes) = handle.join() {
            output.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    if status.success() {
        Ok(output)
    } else {
        Err(format!(
            "{what}: exit {}: {}",
            status.code().unwrap_or(-1),
            output.trim()
        ))
    }
}

/// The container's last log lines - why a started app is not answering.
fn logs_tail(container: &str) -> String {
    run(
        Command::new("docker").args(["logs", "--tail", "20", container]),
        "docker logs",
    )
    .unwrap_or_else(|error| error)
}

/// The report cell of an error: one line, the *tail* of the whole error -
/// command output summarizes its failure at the end ("ERROR: failed to
/// solve: …", `fatal: …`) and the head is progress noise ("#0 building …").
fn detail_cell(text: &str) -> String {
    let flat = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    let total = flat.chars().count();
    if total <= MAX_DETAIL_CHARS {
        return flat;
    }
    let skip = total - MAX_DETAIL_CHARS;
    format!("…{}", flat.chars().skip(skip).collect::<String>())
}

const MAX_DETAIL_CHARS: usize = 300;

/// The plan's `.dockerignore` entries appended to the repo's own (the same
/// contract as the daemon's `write_plan`: never overwrite a user's file).
fn merge_dockerignore(existing: Option<&str>, entries: &str) -> String {
    let mut out = existing.unwrap_or_default().to_string();
    for entry in entries.lines().filter(|line| !line.is_empty()) {
        if !out.lines().any(|line| line.trim() == entry) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(entry);
            out.push('\n');
        }
    }
    out
}

/// "python, FastAPI, uv, port 8000" - the same summary the PR comment shows.
fn detection_summary(detection: &Detection) -> String {
    let mut parts = vec![format!("{:?}", detection.kind).to_ascii_lowercase()];
    if let Some(framework) = detection.framework {
        parts.push(format!("{framework:?}"));
    }
    if let Some(manager) = detection.package_manager {
        parts.push(format!("{manager:?}").to_ascii_lowercase());
    }
    if let Some(port) = detection.port {
        parts.push(format!("port {port}"));
    }
    parts.join(", ")
}

/// The TSV report: one row per corpus entry, shard-mergeable (the workflow
/// concatenates shard files and computes the metric over all of them).
fn write_report(reports: &[(&Row, Outcome, String, u64)]) {
    let path = env("CORPUS_RESULTS").unwrap_or_else(|| "corpus-results.tsv".to_string());
    let mut out = String::from("name\tresult\thttp\texpect\tdetected\tsecs\tnotes\tdetail\n");
    for (row, outcome, detected, secs) in reports {
        let http = match outcome {
            Outcome::Up { status } => status.to_string(),
            _ => String::new(),
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            row.name,
            outcome.tag(),
            http,
            row.expect,
            detected,
            secs,
            row.notes,
            detail_cell(&outcome.detail()),
        ));
    }
    std::fs::write(&path, out).unwrap_or_else(|error| panic!("write {path}: {error}"));
    eprintln!("corpus report: {path}");
}

/// Workdir + container + image of one corpus entry; all three are cleaned up
/// when dropped - a nightly run must not fill the disk with clone trees and
/// 30+ images.
struct RepoGuard {
    dir: std::path::PathBuf,
    container: String,
    image: String,
}

impl RepoGuard {
    fn new(row: &Row) -> Option<Self> {
        let dir = std::env::temp_dir().join(format!(
            "stacker-corpus-{}-{}",
            row.name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        let mut init = Command::new("git");
        init.current_dir(&dir).args(["init", "-q"]);
        run(&mut init, "git init").ok()?;
        let mut remote = Command::new("git");
        remote
            .current_dir(&dir)
            .args(["remote", "add", "origin", &row.url]);
        run(&mut remote, "git remote add").ok()?;
        let container = format!("stacker-corpus-{}", row.name);
        // A killed run leaves containers behind; `docker run --name` would
        // then fail with "already in use" and the row would fail on noise.
        let mut stale = Command::new("docker");
        let _ = run(stale.args(["rm", "-f", &container]), "docker rm");
        Some(Self {
            dir,
            container: container.clone(),
            image: container,
        })
    }
}

impl Drop for RepoGuard {
    fn drop(&mut self) {
        let mut down = Command::new("docker");
        let _ = run(down.args(["rm", "-f", &self.container]), "docker rm");
        let mut untag = Command::new("docker");
        let _ = run(untag.args(["rmi", "-f", &self.image]), "docker rmi");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
