//! Runs the mysql and mongo dump and restore argv from the plans against real
//! `mysql:8.4` and `mongo:7` containers configured the way their official
//! images document it (root password / root user), the way the agent does
//! (argv spawned directly, archive on stdout / stdin).
//!
//! Needs Docker. Ignored by default:
//! `cargo test -p backup-core --test mysql_mongo_live -- --ignored`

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

fn start(tag: &str, image: &str, env: &[&str]) -> Container {
    let name = format!("backup-core-live-{}-{}", std::process::id(), tag);
    let mut args = vec!["run", "-d", "--name", &name];
    for e in env {
        args.push("-e");
        args.push(e);
    }
    args.push(image);
    let status = Command::new("docker")
        .args(&args)
        .stdout(Stdio::null())
        .status()
        .expect("start container");
    assert!(status.success(), "failed to start {image}");
    Container(name)
}

fn exec(container: &str, argv: &[&str]) -> std::process::Output {
    Command::new("docker")
        .arg("exec")
        .arg(container)
        .args(argv)
        .output()
        .expect("docker exec")
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !ready() {
        assert!(Instant::now() < deadline, "{what} did not become ready");
        std::thread::sleep(Duration::from_millis(1000));
    }
}

fn spec(source: DumpSource, target: &str, database: &str) -> BackupSpec {
    BackupSpec {
        source,
        target: target.to_string(),
        database: database.to_string(),
    }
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
    assert!(!out.stdout.is_empty(), "dump wrote nothing");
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

// ── MySQL ───────────────────────────────────────────────────────────────

const MYSQL_PW: &str = "test-only";

fn mysql(container: &str, sql: &str) -> String {
    let pw = format!("-p{MYSQL_PW}");
    let out = exec(container, &["mysql", "-uroot", &pw, "-N", "-B", "-e", sql]);
    assert!(
        out.status.success(),
        "mysql failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn mysql_round_trip(tag: &str, database: &str) {
    let c = start(
        tag,
        "mysql:8.4",
        &[
            &format!("MYSQL_ROOT_PASSWORD={MYSQL_PW}"),
            "MYSQL_DATABASE=shop",
        ],
    );
    let pw = format!("-p{MYSQL_PW}");
    // The image's first start runs a temporary server on the socket only
    // (`--skip-networking`), then restarts; only the final server answers
    // over TCP, so a TCP `select 1` means initialisation is done.
    wait_until("mysql", || {
        exec(
            &c.0,
            &[
                "mysql",
                "-uroot",
                &pw,
                "-h127.0.0.1",
                "--protocol=TCP",
                "-e",
                "select 1",
            ],
        )
        .status
        .success()
    });
    mysql(
        &c.0,
        "create table shop.notes(id int primary key, body text); insert into shop.notes values (1, 'kept'); create database other; create table other.t(id int); insert into other.t values (7)",
    );

    let spec = spec(DumpSource::Mysql, &c.0, database);
    let archive = dump(&build_dump_plan(&spec, upload()).expect("dump plan").argv);
    let text = String::from_utf8_lossy(&archive);
    if database.is_empty() {
        assert!(
            text.contains("`other`"),
            "a dump without a database keeps every database"
        );
    } else {
        assert!(
            !text.contains("`other`"),
            "a dump of one database must not carry another"
        );
    }

    mysql(&c.0, "delete from shop.notes");
    restore(
        &build_restore_plan(&spec, download())
            .expect("restore plan")
            .argv,
        &archive,
    );
    assert_eq!(
        mysql(&c.0, "select body from shop.notes where id = 1"),
        "kept"
    );
}

#[test]
#[ignore = "needs Docker"]
fn mysql_round_trip_with_a_named_database() {
    mysql_round_trip("mysql-named", "shop");
}

#[test]
#[ignore = "needs Docker"]
fn mysql_round_trip_with_all_databases() {
    mysql_round_trip("mysql-all", "");
}

// ── MongoDB ─────────────────────────────────────────────────────────────

fn mongo(container: &str, js: &str) -> String {
    let out = exec(
        container,
        &[
            "mongosh",
            "--quiet",
            "-u",
            "root",
            "-p",
            "test-only",
            "--authenticationDatabase",
            "admin",
            "--eval",
            js,
        ],
    );
    assert!(
        out.status.success(),
        "mongosh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn mongo_round_trip(tag: &str, database: &str) {
    let c = start(
        tag,
        "mongo:7",
        &[
            "MONGO_INITDB_ROOT_USERNAME=root",
            "MONGO_INITDB_ROOT_PASSWORD=test-only",
        ],
    );
    wait_until("mongo", || {
        exec(
            &c.0,
            &[
                "mongosh",
                "--quiet",
                "-u",
                "root",
                "-p",
                "test-only",
                "--authenticationDatabase",
                "admin",
                "--eval",
                "db.runCommand({ping:1}).ok",
            ],
        )
        .status
        .success()
    });
    mongo(
        &c.0,
        "db.getSiblingDB('shop').notes.insertOne({_id:1, body:'kept'}); db.getSiblingDB('other').t.insertOne({_id:7})",
    );

    let spec = spec(DumpSource::Mongo, &c.0, database);
    let archive = dump(&build_dump_plan(&spec, upload()).expect("dump plan").argv);

    mongo(
        &c.0,
        "db.getSiblingDB('shop').notes.deleteMany({}); db.getSiblingDB('other').dropDatabase()",
    );
    restore(
        &build_restore_plan(&spec, download())
            .expect("restore plan")
            .argv,
        &archive,
    );
    assert_eq!(
        mongo(&c.0, "db.getSiblingDB('shop').notes.findOne({_id:1}).body"),
        "kept"
    );
    let other = mongo(&c.0, "db.getSiblingDB('other').t.countDocuments()");
    if database.is_empty() {
        assert_eq!(other, "1", "a dump without a database keeps every database");
    } else {
        assert_eq!(other, "0", "a dump of one database must not carry another");
    }
}

#[test]
#[ignore = "needs Docker"]
fn mongo_round_trip_with_a_named_database() {
    mongo_round_trip("mongo-named", "shop");
}

#[test]
#[ignore = "needs Docker"]
fn mongo_round_trip_with_all_databases() {
    mongo_round_trip("mongo-all", "");
}
