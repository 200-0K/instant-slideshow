//! A whole update from a server of the test's own, putting this build's
//! program in the place of one that runs.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use instant_slideshow::update::{self, Cancel, Failure, Server, Step, Version};
use sha2::{Digest, Sha256};

const BUILT: &str = env!("CARGO_BIN_EXE_instant-slideshow");
const NEW: &str = env!("CARGO_PKG_VERSION");

/// A program that knows no more than this version: the real one is big in
/// a debug build on Linux.
fn program() -> Vec<u8> {
    if cfg!(unix) { format!("#!/bin/sh\necho instant-slideshow {NEW}\n").into_bytes() } else { fs::read(BUILT).unwrap() }
}

/// The package with this name holds `files`; the program goes into it as
/// it is in a release.
#[cfg(windows)]
fn package(files: &[(&str, &[u8])]) -> (&'static str, Vec<u8>) {
    use std::io::Write;

    use zip::write::SimpleFileOptions;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in files {
        zip.start_file(format!("instant-slideshow-windows-x86_64/{name}"), SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    ("instant-slideshow-windows-x86_64.zip", zip.finish().unwrap().into_inner())
}

#[cfg(unix)]
fn package(files: &[(&str, &[u8])]) -> (&'static str, Vec<u8>) {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, format!("instant-slideshow-linux-x86_64/{name}"), *data).unwrap();
    }
    ("instant-slideshow-linux-x86_64.tar.gz", tar.into_inner().unwrap().finish().unwrap())
}

/// Answers like GitHub for a release `version` with `files`.  `spoil`
/// changes the package after its size and SHA-256 were taken.
fn github(version: &str, files: &[(&str, &[u8])], spoil: fn(&mut Vec<u8>)) -> Server {
    let (name, mut package) = package(files);
    let digest: String = Sha256::digest(&package).iter().map(|b| format!("{b:02x}")).collect();
    let size = package.len();
    spoil(&mut package);
    let http = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let at = format!("http://{}", http.server_addr());
    let json = format!(
        r#"{{"tag_name": "v{version}", "assets": [{{"name": "{name}", "state": "uploaded", "size": {size},
            "digest": "sha256:{digest}", "browser_download_url": "{at}/package"}}]}}"#
    );
    std::thread::spawn(move || {
        for request in http.incoming_requests() {
            if request.url() == "/moved" {
                // As GitHub does, to where its files are.
                let _ = request.respond(tiny_http::Response::from_data(package.clone()));
            } else if request.url() == "/package" {
                let to = tiny_http::Header::from_bytes("Location", "/moved").unwrap();
                let _ = request.respond(tiny_http::Response::empty(302).with_header(to));
            } else {
                let _ = request.respond(tiny_http::Response::from_string(json.clone()));
            }
        }
    });
    Server::new(format!("{at}/newest"), false)
}

/// A folder with an old version in it, that runs.
struct Old {
    dir: tempfile::TempDir,
    exe: PathBuf,
    running: Child,
}

impl Old {
    fn start() -> Old {
        let dir = tempfile::tempdir().unwrap();
        // Any program that keeps running, under a name of the user's own.
        let (program, args): (_, &[&str]) = if cfg!(windows) {
            (PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\ping.exe"), &["-n", "300", "127.0.0.1"])
        } else {
            ("/bin/sleep".into(), &["300"])
        };
        let exe = dir.path().join(if cfg!(windows) { "My slides.exe" } else { "My slides" });
        fs::copy(program, &exe).unwrap();
        let mut command = Command::new(&exe);
        command.args(args).stdin(Stdio::null()).stdout(Stdio::null());
        // A program that another test starts while the copy is written holds
        // the copy open for a moment, and Linux runs no such file.
        let started = Instant::now();
        let running = loop {
            match command.spawn() {
                Err(e) if e.kind() == ErrorKind::ExecutableFileBusy && started.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                spawned => break spawned.unwrap(),
            }
        };
        fs::write(dir.path().join("README.txt"), "INSTANT SLIDESHOW\n\nThe old one").unwrap();
        fs::write(dir.path().join("libmpv-2.dll"), "the old one").unwrap();
        fs::write(dir.path().join("holiday.jpg"), "a picture").unwrap();
        Old { dir, exe, running }
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    /// What is in the folder.
    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(self.dir.path()).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// Try to update to `server`'s newest, which must fail and change
    /// nothing.
    fn fails(&self, server: &Server) -> Failure {
        let before = (self.names(), fs::read(&self.exe).unwrap());
        let newest = server.newest().unwrap().unwrap();
        let failure = update::install(server, &newest, &self.exe, &Cancel::default(), &|_| {}).unwrap_err();
        assert_eq!((self.names(), fs::read(&self.exe).unwrap()), before);
        assert_eq!((self.read("libmpv-2.dll"), self.read("README.txt").contains("The old one")), ("the old one".into(), true));
        failure
    }
}

impl Drop for Old {
    fn drop(&mut self) {
        let _ = self.running.kill();
        let _ = self.running.wait();
    }
}

/// The program's name in a package.
fn name() -> &'static str {
    Path::new(BUILT).file_name().unwrap().to_str().unwrap()
}

#[test]
fn a_running_program_is_replaced() {
    let built = fs::read(BUILT).unwrap();
    let files: [(&str, &[u8]); 4] = [
        (name(), &built),
        ("libmpv-2.dll", b"the new one"),
        ("README.txt", b"INSTANT SLIDESHOW\n\nThe new one"),
        ("LICENSE", b"The licence"),
    ];
    let server = github(NEW, &files, |_| {});
    let mut old = Old::start();
    let newest = server.newest().unwrap().unwrap();
    let (tx, steps) = channel();
    update::install(&server, &newest, &old.exe, &Cancel::default(), &|step| tx.send(step).unwrap()).unwrap();
    let steps: Vec<Step> = steps.try_iter().collect();
    let size = newest.package.unwrap().size;
    assert_eq!((steps.first(), steps.last()), (Some(&Step::Downloaded(0)), Some(&Step::Installing)));
    assert!(steps.contains(&Step::Downloaded(size)));

    // The old one goes on, ...
    assert!(old.running.try_wait().unwrap().is_none());
    // ... and the new one is where it was.
    let said = Command::new(&old.exe).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&said.stdout).trim().ends_with(NEW));
    assert!(fs::read(&old.exe).unwrap() == built);
    assert_eq!(
        (old.read("libmpv-2.dll"), old.read("LICENSE"), old.read("holiday.jpg")),
        ("the new one".into(), "The licence".into(), "a picture".into())
    );
    assert!(old.read("README.txt").contains("The new one"));

    // Once it has ended, the next start tidies up.
    old.running.kill().unwrap();
    old.running.wait().unwrap();
    // It was "updated" to the same version: nothing to tell.
    assert_eq!(update::clean_up(&old.exe), None);
    let exe = old.exe.file_name().unwrap().to_str().unwrap();
    assert_eq!(old.names(), ["LICENSE", exe, "README.txt", "holiday.jpg", "libmpv-2.dll"]);
}

#[test]
fn a_package_that_is_not_right_changes_nothing() {
    let old = Old::start();
    let built = program();
    let why = |failure| match failure {
        Failure::Other(why) => why,
        other => panic!("{other:?}"),
    };
    // One wrong byte; cut short; too long.
    let spoils: [fn(&mut Vec<u8>); 3] = [|p| p[20] ^= 1, |p| p.truncate(50), |p| p.push(0)];
    for spoil in spoils {
        let why = why(old.fails(&github(NEW, &[(name(), &built)], spoil)));
        assert!(why.contains("damaged") || why.contains("download stopped"), "{why}");
    }
    let whys = [
        (github(NEW, &[("libmpv-2.dll", b"no program")], |_| {}), "no program in it"),
        (github("999.0.0", &[(name(), &built)], |_| {}), "holds another version"),
        (github(NEW, &[(name(), b"not a program")], |_| {}), "does not run on this computer"),
    ];
    for (server, expected) in whys {
        let why = why(old.fails(&server));
        assert!(why.contains(expected), "{why}");
    }
}

#[test]
fn an_update_can_be_cancelled_until_it_is_done() {
    let built = program();
    let server = github(NEW, &[(name(), &built)], |_| {});
    let newest = server.newest().unwrap().unwrap();
    assert_eq!(newest.version, Version::current());
    let old = Old::start();
    for at in [Step::Downloaded(0), Step::Installing] {
        let (before, cancel) = (old.names(), Cancel::default());
        let step = |s| {
            if s == at {
                cancel.cancel();
            }
        };
        assert_eq!(update::install(&server, &newest, &old.exe, &cancel, &step), Err(Failure::Cancelled));
        assert_eq!(old.names(), before);
    }
}

#[test]
#[cfg(unix)]
fn a_folder_that_takes_no_files_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let built = program();
    let server = github(NEW, &[(name(), &built)], |_| {});
    let old = Old::start();
    fs::set_permissions(old.dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes anywhere.
    if fs::File::create(old.dir.path().join("test")).is_err() {
        assert_eq!(old.fails(&server), Failure::Folder);
    }
    fs::set_permissions(old.dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
}
