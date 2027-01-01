//! Runs the `project_files` and `image` dump and restore argv from the plans
//! against the local Docker, the way the agent does (argv spawned directly,
//! archive on stdout / stdin).
//!
//! Needs Docker. Ignored by default:
//! `cargo test -p backup-core --test files_image_live -- --ignored`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use backup_core::{
    build_dump_plan, build_restore_plan, Auth, BackupSpec, DownloadTarget, DumpSource, UploadBody,
    UploadTarget,
};

fn spec(source: DumpSource, target: &str) -> BackupSpec {
    BackupSpec {
        source,
        target: target.to_string(),
        database: String::new(),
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

/// A scratch directory under the system temp dir (shared with Docker
/// Desktop), removed file by file on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir()
            .canonicalize()
            .expect("temp dir")
            .join(format!("backup-core-live-{}-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.0.join(rel)).ok()
    }

    fn clear(&self) {
        remove_tree(&self.0, false);
    }
}

fn remove_tree(dir: &Path, remove_self: bool) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                remove_tree(&path, true);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    if remove_self {
        let _ = std::fs::remove_dir(dir);
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        remove_tree(&self.0, true);
    }
}

#[test]
#[ignore = "needs Docker"]
fn project_files_round_trip_leaves_env_files_out() {
    let dir = ScratchDir::new("files");
    dir.write("docker-compose.yml", "services: {}\n");
    dir.write("nginx/site.conf", "server {}\n");
    dir.write(".env", "SECRET=top\n");
    dir.write("app/docker/prod/.env", "SECRET=deep\n");
    dir.write(".env.local", "SECRET=local\n");
    let target = dir.0.to_str().unwrap().to_string();

    let spec = spec(DumpSource::ProjectFiles, &target);
    let archive = dump(&build_dump_plan(&spec, upload()).expect("dump plan").argv);
    let listing = String::from_utf8_lossy(&archive);
    assert!(listing.contains("nginx/site.conf"));
    assert!(
        !listing.contains("SECRET="),
        "an .env file entered the archive"
    );

    dir.clear();
    restore(
        &build_restore_plan(&spec, download())
            .expect("restore plan")
            .argv,
        &archive,
    );
    assert_eq!(
        dir.read("docker-compose.yml").as_deref(),
        Some("services: {}\n")
    );
    assert_eq!(dir.read("nginx/site.conf").as_deref(), Some("server {}\n"));
    assert_eq!(dir.read(".env"), None);
    assert_eq!(dir.read("app/docker/prod/.env"), None);
    assert_eq!(dir.read(".env.local"), None);
}

struct TaggedImage(String);

impl Drop for TaggedImage {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rmi", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn image_exists(reference: &str) -> bool {
    Command::new("docker")
        .args(["image", "inspect", reference])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("docker image inspect")
        .success()
}

#[test]
#[ignore = "needs Docker"]
fn image_round_trip_through_save_and_load() {
    let status = Command::new("docker")
        .args(["pull", "-q", "alpine"])
        .stdout(Stdio::null())
        .status()
        .expect("docker pull");
    assert!(status.success());
    let image = TaggedImage(format!("backup-core-live-{}:s1", std::process::id()));
    assert!(Command::new("docker")
        .args(["tag", "alpine", &image.0])
        .status()
        .expect("docker tag")
        .success());

    let spec = spec(DumpSource::Image, &image.0);
    let archive = dump(&build_dump_plan(&spec, upload()).expect("dump plan").argv);

    assert!(Command::new("docker")
        .args(["rmi", &image.0])
        .stdout(Stdio::null())
        .status()
        .expect("docker rmi")
        .success());
    assert!(!image_exists(&image.0));

    restore(
        &build_restore_plan(&spec, download())
            .expect("restore plan")
            .argv,
        &archive,
    );
    assert!(
        image_exists(&image.0),
        "docker load did not bring the image back"
    );
}
