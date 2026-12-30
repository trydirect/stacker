//! Runs the postgres dump and restore argv from the plans against a real
//! `postgres:16-alpine` container with a non-default `POSTGRES_USER`, the way
//! the agent does (argv spawned directly, archive on stdout / stdin).
//!
//! Needs Docker. Ignored by default:
//! `cargo test -p backup-core --test postgres_live -- --ignored`

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use backup_core::{
    build_dump_plan, build_restore_plan, Auth, BackupSpec, DownloadTarget, DumpSource, UploadBody,
    UploadTarget,
};

struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn psql(container: &str, sql: &str) -> String {
    let out = Command::new("docker")
        .args([
            "exec",
            container,
            "psql",
            "-U",
            "stackpilot",
            "-d",
            "stackpilot",
            "-tAc",
            sql,
        ])
        .output()
        .expect("run psql");
    assert!(
        out.status.success(),
        "psql failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn start_postgres(tag: &str) -> Container {
    let name = format!("backup-core-live-{}-{}", std::process::id(), tag);
    let status = Command::new("docker")
        .args([
            "run",
            "-d",
            "--name",
            &name,
            "-e",
            "POSTGRES_USER=stackpilot",
            "-e",
            "POSTGRES_PASSWORD=test-only",
            "-e",
            "POSTGRES_DB=stackpilot",
            "postgres:16-alpine",
        ])
        .stdout(Stdio::null())
        .status()
        .expect("start postgres container");
    assert!(status.success(), "failed to start postgres container");
    let container = Container(name);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ready = Command::new("docker")
            .args([
                "exec",
                &container.0,
                "psql",
                "-U",
                "stackpilot",
                "-d",
                "stackpilot",
                "-tAc",
                "select 1",
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "postgres did not become ready");
        std::thread::sleep(Duration::from_millis(500));
    }
    container
}

fn spec(target: &str, database: &str) -> BackupSpec {
    BackupSpec {
        source: DumpSource::Postgres,
        target: target.to_string(),
        database: database.to_string(),
    }
}

fn dump(argv: &[String]) -> Vec<u8> {
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .expect("run dump argv");
    assert!(
        out.status.success(),
        "dump failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn restore(argv: &[String], archive: &[u8]) {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run restore argv");
    child
        .stdin
        .take()
        .expect("restore stdin")
        .write_all(archive)
        .expect("write archive");
    let out = child.wait_with_output().expect("wait restore");
    assert!(
        out.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn upload() -> UploadTarget {
    UploadTarget {
        url: "https://backup.example/upload".to_string(),
        body: UploadBody::Raw,
        auth: Auth::None,
        headers: Vec::new(),
    }
}

fn download() -> DownloadTarget {
    DownloadTarget {
        url: "https://backup.example/upload/files/f-1".to_string(),
        auth: Auth::None,
        headers: Vec::new(),
    }
}

fn round_trip(tag: &str, database: &str) {
    let pg = start_postgres(tag);
    psql(
        &pg.0,
        "create table notes(id int primary key, body text); insert into notes values (1, 'kept')",
    );

    let spec = spec(&pg.0, database);
    let archive = dump(&build_dump_plan(&spec, upload()).expect("dump plan").argv);
    assert!(archive.starts_with(b"PGDMP"), "not a pg_dump -Fc archive");

    psql(&pg.0, "delete from notes");
    assert_eq!(psql(&pg.0, "select count(*) from notes"), "0");

    restore(
        &build_restore_plan(&spec, download())
            .expect("restore plan")
            .argv,
        &archive,
    );
    assert_eq!(psql(&pg.0, "select body from notes where id = 1"), "kept");
}

#[test]
#[ignore = "needs Docker"]
fn postgres_round_trip_with_a_named_database() {
    round_trip("named", "stackpilot");
}

#[test]
#[ignore = "needs Docker"]
fn postgres_round_trip_with_the_container_default_database() {
    round_trip("default", "");
}
