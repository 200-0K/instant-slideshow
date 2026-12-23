//! Updating the program: what the newest release is, and putting it in the
//! place of the one that runs.
//!
//! GitHub's API says what the newest release is, and gives the size and
//! SHA-256 of its files.  The request carries nothing but the program's
//! name.  Everything goes over HTTPS, checked against the system's
//! certificates; whoever can publish a release can update the program.
//!
//! An update downloads the package into a work folder next to the program
//! (the same disk, so files move in one step), checks it, unpacks it, and
//! starts the new program once to see that it runs here.  Only then do the
//! new files take the old ones' places, which move to the work folder: a
//! program that runs, or a DLL in use, can be moved on Windows but not
//! overwritten.  If any of them cannot, all go back.  The next start removes
//! the work folder.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::store::fresh_seed;

/// The page of the releases, for people.
const RELEASES: &str = "https://github.com/200-0K/instant-slideshow/releases";
const NEWEST: &str = "https://api.github.com/repos/200-0K/instant-slideshow/releases/latest";

/// The package a release has for this system; None where there is none.
const PACKAGE: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("instant-slideshow-windows-x86_64.zip")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("instant-slideshow-linux-x86_64.tar.gz")
} else {
    None
};
/// The program in a package.  In place it keeps the name it has.
const PROGRAM: &str = if cfg!(windows) { "instant-slideshow.exe" } else { "instant-slideshow" };

/// How the README.txt of a package begins: a folder that has it is the
/// program's own, and its texts are updated too.
const README_BEGINS: &str = "INSTANT SLIDESHOW";

/// Work folders begin with this.
const WORK: &str = "instant-slideshow-update-";
/// In a work folder: held while the update is at work, ...
const LOCK: &str = "lock";
/// ... made once it is in place, holding the version before, ...
const DONE: &str = "done";
/// ... and what that becomes once the new version has started.
const SEEN: &str = "seen";

/// Most bytes a package, and what it unpacks to, may have.
const MAX_BYTES: u64 = 4 << 30;
/// How long the new program may take to say its version: a virus scanner
/// reads all of it first.
const FIRST_START: Duration = Duration::from_secs(60);
/// How long a finished update's files may stay in use by the program that
/// is ending.
const OLD_ENDS: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    /// "2.1.0", or "v2.1.0" as the tags have it.
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.strip_prefix('v').unwrap_or(s).split('.').map(|p| p.parse().ok());
        let version = Version([parts.next()??, parts.next()??, parts.next()??]);
        parts.next().is_none().then_some(version)
    }

    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the package's version is three numbers")
    }

    /// The page that says what is new in it.
    pub fn page(self) -> String {
        format!("{RELEASES}/tag/v{self}")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [a, b, c] = self.0;
        write!(f, "{a}.{b}.{c}")
    }
}

/// A published version, with its package for this system.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub package: Option<Package>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    url: String,
    pub size: u64,
    sha256: Vec<u8>,
}

/// Where releases are: GitHub, or in tests a server of their own.
pub struct Server {
    newest: String,
    agent: ureq::Agent,
}

impl Server {
    pub fn github() -> Server {
        Server::new(NEWEST.into(), true)
    }

    /// `newest` answers as GitHub's API does for the newest release.
    pub fn new(newest: String, https_only: bool) -> Server {
        use ureq::tls::{RootCerts, TlsConfig};
        // A build of its own, in Rust and a little assembly.  What it lacks
        // would keep a public download secret from future computers.
        #[expect(deprecated, reason = "the other one needs a C library built")]
        let crypto = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).unversioned_rustls_crypto_provider(Arc::new(crypto)).build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(https_only)
            .user_agent("instant-slideshow")
            .timeout_resolve(Some(Duration::from_secs(15)))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build();
        Server { newest, agent: config.into() }
    }

    /// The newest release, or None while its package for this system is
    /// still to come: a release is published before its packages are built.
    pub fn newest(&self) -> Result<Option<Release>, String> {
        let mut answer = self.agent.get(&self.newest).header("Accept", "application/vnd.github+json").call().map_err(plain)?;
        let json = answer.body_mut().with_config().limit(4 << 20).read_to_vec().map_err(plain)?;
        release(&json, PACKAGE)
    }
}

/// Why GitHub did not answer, in words for the user.
fn plain(e: ureq::Error) -> String {
    use ureq::Error::{ConnectionFailed, HostNotFound, Io, StatusCode, Timeout};
    match e {
        StatusCode(n) => format!("GitHub answered with error {n}"),
        Io(e) => format!("GitHub cannot be reached ({e})"),
        HostNotFound | ConnectionFailed | Timeout(_) => format!("GitHub cannot be reached ({e})"),
        other => other.to_string(),
    }
}

/// The release that `json` (GitHub's answer) describes; see
/// `Server::newest`.  `package` is the name of this system's.
fn release(json: &[u8], package: Option<&str>) -> Result<Option<Release>, String> {
    #[derive(Deserialize)]
    struct Published {
        tag_name: String,
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        state: String,
        size: u64,
        digest: Option<String>,
        browser_download_url: String,
    }
    let release: Published = serde_json::from_slice(json).map_err(|e| format!("the answer makes no sense: {e}"))?;
    let version = Version::parse(&release.tag_name).ok_or_else(|| format!("{:?} is not a version", release.tag_name))?;
    let Some(name) = package else { return Ok(Some(Release { version, package: None })) };
    let Some(asset) = release.assets.into_iter().find(|a| a.name == name && a.state == "uploaded") else { return Ok(None) };
    let sha256 = asset.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")).and_then(from_hex);
    let sha256 = sha256.ok_or("the package has no SHA-256 to check it by")?;
    Ok(Some(Release { version, package: Some(Package { url: asset.browser_download_url, size: asset.size, sha256 }) }))
}

/// 64 hexadecimal digits as bytes.
fn from_hex(s: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u32>> = s.chars().map(|c| c.to_digit(16)).collect();
    let digits = digits.filter(|d| d.len() == 64)?;
    Some(digits.as_chunks::<2>().0.iter().map(|[a, b]| (a * 16 + b) as u8).collect())
}

/// The file of the program that runs.  Ask before an update: Linux follows
/// a file that was moved.
pub fn program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Windows gives the link's path where it was started through one.
    if exe.is_symlink() { exe.canonicalize().ok() } else { Some(exe) }
}

/// Whether releases have a package for this system.
pub const fn packaged() -> bool {
    PACKAGE.is_some()
}

/// Ends an update from another thread.
#[derive(Default)]
pub struct Cancel(Mutex<bool>);

impl Cancel {
    /// End the update, unless it is done.  Waits while files are moving
    /// into their places, a matter of milliseconds: afterwards the program
    /// may exit.
    pub fn cancel(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }

    fn check(&self) -> Result<(), Failure> {
        if *self.0.lock().unwrap_or_else(PoisonError::into_inner) { Err(Failure::Cancelled) } else { Ok(()) }
    }
}

/// How far an update has got.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// So many bytes of the package are here.
    Downloaded(u64),
    /// The package is here and checked.
    Installing,
}

/// Why a program was not updated.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Cancelled,
    /// Its folder takes no new files.
    Folder,
    Other(String),
}

impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure::Other(why)
    }
}

impl From<&str> for Failure {
    fn from(why: &str) -> Failure {
        why.to_owned().into()
    }
}

/// Put `release` in the place of `exe`, telling `step` how far it is.
/// After a failure everything is as it was.
pub fn install(server: &Server, release: &Release, exe: &Path, cancel: &Cancel, step: &dyn Fn(Step)) -> Result<(), Failure> {
    let package = release.package.as_ref().ok_or("there is no package for this system")?;
    let work = Work::begin(exe).map_err(|e| {
        log::warn!("the folder of {} takes no update: {e}", exe.display());
        Failure::Folder
    })?;
    let file = work.dir.join("package");
    download(server, package, &file, cancel, step)?;
    step(Step::Installing);
    let new = work.dir.join("new");
    let names = unpack(&file, &new).map_err(|e| format!("the package could not be unpacked: {e}"))?;
    let _ = fs::remove_file(&file);
    let program = new.join(PROGRAM);
    if !program.exists() {
        return Err("the package has no program in it".into());
    }
    runs(&program, release.version, cancel)?;
    let cancelled = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
    if *cancelled {
        return Err(Failure::Cancelled);
    }
    swap(&placed(&names, &new, exe), &work.dir.join("old"))?;
    work.done();
    Ok(())
}

/// Download `package` to `to`, and check that it is all there and as it
/// was published.
fn download(server: &Server, package: &Package, to: &Path, cancel: &Cancel, step: &dyn Fn(Step)) -> Result<(), Failure> {
    if package.size > MAX_BYTES {
        return Err(format!("the package is too big ({} bytes)", package.size).into());
    }
    let broke = |e: &dyn fmt::Display| format!("the download stopped: {e}");
    let saved = |e: io::Error| format!("the download could not be saved: {e}");
    let answer = server.agent.get(&package.url).call().map_err(|e| broke(&plain(e)))?;
    let mut body = answer.into_body().into_with_config().limit(package.size + 1).reader();
    let mut file = File::create_new(to).map_err(saved)?;
    let (mut sha256, mut done, mut buf) = (Sha256::new(), 0, vec![0; 1 << 16]);
    loop {
        cancel.check()?;
        step(Step::Downloaded(done));
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(broke(&e).into()),
        };
        sha256.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(saved)?;
        done += n as u64;
    }
    if done != package.size || sha256.finalize()[..] != package.sha256[..] {
        return Err("the download arrived damaged".into());
    }
    Ok(())
}

/// Unpack the files of `package` into `to` (a new folder), and return
/// their names.
fn unpack(package: &Path, to: &Path) -> io::Result<Vec<String>> {
    fs::create_dir(to)?;
    let package = File::open(package)?;
    let mut unpacked = Unpacked { to, names: Vec::new(), room: MAX_BYTES };
    #[cfg(windows)]
    {
        let mut zip = zip::ZipArchive::new(package)?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            if entry.is_file() {
                let name = entry.name().to_owned();
                unpacked.save(&name, &mut entry)?;
            }
        }
    }
    #[cfg(unix)]
    {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(io::BufReader::new(package)));
        for entry in tar.entries()? {
            let mut entry = entry?;
            if entry.header().entry_type().is_file() {
                let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
                unpacked.save(&name, &mut entry)?;
            }
        }
    }
    Ok(unpacked.names)
}

struct Unpacked<'a> {
    to: &'a Path,
    names: Vec<String>,
    /// Bytes that may still come.
    room: u64,
}

impl Unpacked<'_> {
    /// Save the file at `path` in the package, if it lies where a package
    /// has its files.
    fn save(&mut self, path: &str, data: &mut dyn Read) -> io::Result<()> {
        let Some(name) = plain_name(path) else { return Ok(()) };
        let to = self.to.join(name);
        let mut file = File::create_new(&to)?;
        self.room -= io::copy(&mut data.take(self.room), &mut file)?;
        if self.room == 0 {
            return Err(io::Error::other("it is too big"));
        }
        #[cfg(unix)]
        if name == PROGRAM {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        // All of it, before it takes another file's place.
        file.sync_all()?;
        self.names.push(name.into());
        Ok(())
    }
}

/// The file's name, for one directly in a package's one folder.  Nothing
/// else is unpacked, so nothing lands outside of the program's folder.
fn plain_name(path: &str) -> Option<&str> {
    let (_, name) = path.strip_prefix("./").unwrap_or(path).split_once('/')?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    (name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain)).then_some(name)
}

/// Whether the new program starts here and is `version`: it may need a
/// newer system than this one, or something may keep it from starting.
fn runs(program: &Path, version: Version, cancel: &Cancel) -> Result<(), Failure> {
    let mut command = Command::new(program);
    command.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    let fails = |why: &dyn fmt::Display| format!("the new version does not run on this computer ({why})");
    let started = Instant::now();
    let mut child = loop {
        match command.spawn() {
            // A process that another thread was starting still has the file
            // open, as it was when written.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && started.elapsed() < OLD_ENDS => {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => break other.map_err(|e| fails(&e))?,
        }
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < FIRST_START && cancel.check().is_ok() => std::thread::sleep(Duration::from_millis(20)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                cancel.check()?;
                return Err(other.map_or_else(|e| fails(&e), |_| fails(&"it did not answer")).into());
            }
        }
    };
    let mut said = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = out.take(1000).read_to_string(&mut said);
    }
    if !status.success() {
        return Err(fails(&status).into());
    }
    if said.split_whitespace().last().and_then(Version::parse) != Some(version) {
        return Err(format!("the package holds another version ({:?})", said.trim()).into());
    }
    Ok(())
}

/// Which of the unpacked files `names`, in `new`, go where: the program in
/// the place of `exe`, whatever it is called there, and last, so that the
/// others are there for it; its libraries next to it; and the texts, if the
/// folder is the program's own.  In a folder of other things, a README.txt
/// is somebody else's.
fn placed(names: &[String], new: &Path, exe: &Path) -> Vec<(PathBuf, PathBuf)> {
    let dir = exe.parent().unwrap_or(Path::new(""));
    let mut begins = [0; README_BEGINS.len()];
    let own = File::open(dir.join("README.txt")).and_then(|mut f| f.read_exact(&mut begins)).is_ok() && begins == *README_BEGINS.as_bytes();
    let mut files: Vec<_> = names
        .iter()
        .filter(|n| *n != PROGRAM && (own || n.to_ascii_lowercase().ends_with(".dll")))
        .map(|n| (new.join(n), dir.join(n)))
        .collect();
    files.push((new.join(PROGRAM), exe.to_owned()));
    files
}

/// Move each file to its place, and what was there to `old` (a new
/// folder).  If one cannot move, all go back.
fn swap(files: &[(PathBuf, PathBuf)], old: &Path) -> Result<(), String> {
    let stuck = |what: &Path, e: io::Error| format!("{} could not be replaced: {e}", what.display());
    fs::create_dir(old).map_err(|e| stuck(old, e))?;
    let mut moved: Vec<(&Path, PathBuf)> = Vec::new();
    for (new, place) in files {
        let aside = old.join(new.file_name().unwrap_or_default());
        let was_there = place.symlink_metadata().is_ok();
        for (from, to) in [(place, &aside), (new, place)].into_iter().skip(usize::from(!was_there)) {
            if let Err(e) = move_file(from, to) {
                let lost = moved.iter().rev().filter(|(from, to)| move_file(to, from).is_err()).count();
                let kept = if lost > 0 { format!(". The files before it are in {}", old.display()) } else { String::new() };
                return Err(stuck(place, e) + &kept);
            }
            moved.push((from, to.clone()));
        }
    }
    Ok(())
}

/// `fs::rename`, trying for a while on Windows, where a virus scanner may
/// have a file open that is new or just ran.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let started = Instant::now();
    loop {
        match fs::rename(from, to) {
            Err(e) if cfg!(windows) && e.kind() != io::ErrorKind::NotFound && started.elapsed() < Duration::from_secs(3) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// A folder next to the program for one update.  It goes away with this,
/// unless the update is done: the program that runs is then in it.
struct Work {
    dir: PathBuf,
    /// Tells other windows that it is in use.
    lock: Option<File>,
}

impl Work {
    fn begin(exe: &Path) -> io::Result<Work> {
        let dir = exe.parent().unwrap_or(Path::new("")).join(format!("{WORK}{:016x}", fresh_seed()));
        fs::create_dir(&dir)?;
        let mut work = Work { dir, lock: None };
        let lock = OpenOptions::new().read(true).write(true).create_new(true).open(work.dir.join(LOCK))?;
        // A disk that cannot lock leaves only a file.
        let _ = lock.try_lock();
        work.lock = Some(lock);
        Ok(work)
    }

    fn done(self) {
        if let Err(e) = fs::write(self.dir.join(DONE), Version::current().to_string()) {
            log::warn!("{} stays behind: {e}", self.dir.display());
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.lock = None;
        if !holds_old(&self.dir) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Whether a work folder has files that were moved out of their places.
fn holds_old(dir: &Path) -> bool {
    fs::read_dir(dir.join("old")).is_ok_and(|mut files| files.next().is_some())
}

/// Remove what updates of `exe` left behind.  Returns the version before,
/// when this is the first start after an update.  It may take a while, as
/// the program before may still be ending.
pub fn clean_up(exe: &Path) -> Option<Version> {
    let mut before = None;
    for entry in fs::read_dir(exe.parent()?).ok()?.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(WORK) {
            continue;
        }
        let dir = entry.path();
        // Without a lock it has only just begun; with one that is held,
        // another window's update is at work in it.
        let Ok(lock) = File::open(dir.join(LOCK)) else { continue };
        if matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
            continue;
        }
        drop(lock);
        if let Ok(version) = fs::read_to_string(dir.join(DONE)) {
            before = Version::parse(version.trim()).or(before);
            let _ = fs::rename(dir.join(DONE), dir.join(SEEN));
        } else if !dir.join(SEEN).exists() && holds_old(&dir) {
            // The only copy: an update failed, and its files could not go
            // back.
            continue;
        }
        let started = Instant::now();
        while holds_old(&dir) && fs::remove_dir_all(dir.join("old")).is_err() && started.elapsed() < OLD_ENDS {
            std::thread::sleep(Duration::from_millis(200));
        }
        // What is still in use goes at a later start.
        if !holds_old(&dir) {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    before.filter(|v| *v != Version::current())
}

/// Start the program again, updated: in the place of this process on Unix,
/// so that a terminal it was started from keeps it.  Returns only if it
/// failed, or on Windows.
pub fn restart(exe: &Path) -> io::Result<()> {
    let mut command = Command::new(exe);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec())
    }
    // Without the console this one let go of (see `free_console`).
    #[cfg(not(unix))]
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("2.10.0") > v("2.9.9") && v("v3.0.0") > v("2.99.99"));
        assert_eq!(v("v2.1.0").to_string(), "2.1.0");
        for bad in ["", "v", "2.1", "2.1.0.0", "2.1.0-rc.1", "2.1.x", "latest"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    fn published(assets: &str) -> String {
        format!(r#"{{"tag_name": "v9.8.7", "body": "…", "assets": [{assets}]}}"#)
    }

    fn asset(name: &str, state: &str, digest: &str) -> String {
        format!(r#"{{"name": "{name}", "state": "{state}", "size": 12, "digest": {digest}, "browser_download_url": "https://x/{name}"}}"#)
    }

    #[test]
    fn a_release_counts_once_its_package_is_there() {
        let read = |json: String| release(json.as_bytes(), Some("mine.zip"));
        let digest = format!("\"sha256:{}\"", "0f".repeat(32));
        let version = Version([9, 8, 7]);
        let got = read(published(&[asset("other.zip", "uploaded", &digest), asset("mine.zip", "uploaded", &digest)].join(", ")));
        let package = Package { url: "https://x/mine.zip".into(), size: 12, sha256: vec![15; 32] };
        assert_eq!(got, Ok(Some(Release { version, package: Some(package) })));
        // Published, but its packages are still being built or uploaded.
        for assets in [String::new(), asset("other.zip", "uploaded", &digest), asset("mine.zip", "starter", &digest)] {
            assert_eq!(read(published(&assets)), Ok(None), "{assets}");
        }
        // Nothing to check it by.
        for digest in ["null", "\"sha256:0f0f\"", "\"md5:0f0f\""] {
            assert!(read(published(&asset("mine.zip", "uploaded", digest))).is_err(), "{digest}");
        }
        assert!(read("<html>".into()).is_err());
        assert!(read(published("").replace("v9.8.7", "nightly")).is_err());
        // A system without packages hears of the version all the same.
        assert_eq!(release(published("").as_bytes(), None), Ok(Some(Release { version, package: None })));
    }

    #[test]
    fn only_plain_files_of_the_packages_folder_count() {
        for (path, name) in [("a/instant-slideshow.exe", "instant-slideshow.exe"), ("./a/LICENSE", "LICENSE"), ("a/x_1-2.dll", "x_1-2.dll")]
        {
            assert_eq!(plain_name(path), Some(name));
        }
        for path in ["LICENSE", "a/b/c.dll", "a/../c.dll", "/etc/passwd", "a/..", "a/", "a/.hidden", r"a/b\c.dll", "a/c:x", "a/x y"] {
            assert_eq!(plain_name(path), None, "{path}");
        }
    }

    #[test]
    fn a_swap_that_fails_puts_everything_back() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let at = |name: &str| dir.join(name);
        fs::create_dir(at("new")).unwrap();
        for (name, text) in [("a", "old a"), ("new/a", "new a"), ("new/b", "new b"), ("c", "old c")] {
            fs::write(at(name), text).unwrap();
        }
        // The last is missing among the new files.
        let files = ["a", "b", "c"].map(|n| (at("new").join(n), at(n)));
        assert!(swap(&files, &at("old")).is_err());
        let read = |name: &str| fs::read_to_string(at(name)).ok();
        assert_eq!([read("a"), read("b"), read("c")], [Some("old a".into()), None, Some("old c".into())]);
        assert!(!holds_old(dir));

        fs::remove_dir(at("old")).unwrap();
        fs::write(at("new/c"), "new c").unwrap();
        swap(&files, &at("old")).unwrap();
        assert_eq!([read("a"), read("b"), read("c")].map(Option::unwrap), ["new a", "new b", "new c"]);
        assert_eq!([read("old/a"), read("old/b"), read("old/c")], [Some("old a".into()), None, Some("old c".into())]);
    }

    #[test]
    fn texts_are_updated_only_in_the_programs_own_folder() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let exe = dir.join("slides.exe");
        let names = [PROGRAM, "LICENSE", "README.txt", "libmpv-2.dll"].map(String::from);
        let to = || placed(&names, Path::new("new"), &exe).into_iter().map(|(_, to)| to).collect::<Vec<_>>();
        assert_eq!(to(), [dir.join("libmpv-2.dll"), exe.clone()]);
        fs::write(dir.join("README.txt"), "My own notes").unwrap();
        assert_eq!(to(), [dir.join("libmpv-2.dll"), exe.clone()]);
        fs::write(dir.join("README.txt"), include_str!("../packaging/README.txt")).unwrap();
        assert_eq!(to(), ["LICENSE", "README.txt", "libmpv-2.dll", "slides.exe"].map(|n| dir.join(n)));
    }

    #[test]
    fn work_folders_go_unless_they_hold_the_only_copy() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let exe = dir.join(PROGRAM);
        let left = || fs::read_dir(dir).unwrap().count();
        // One that ends with nothing done.
        let work = Work::begin(&exe).unwrap();
        // Another window leaves it alone meanwhile.
        assert_eq!((clean_up(&exe), left()), (None, 1));
        drop(work);
        assert_eq!(left(), 0);
        // One cut short, by a crash say.
        let work = Work::begin(&exe).unwrap();
        let cut = work.dir.clone();
        drop(work);
        fs::create_dir_all(cut.join("new")).unwrap();
        fs::write(cut.join(LOCK), "").unwrap();
        assert_eq!((clean_up(&exe), left()), (None, 0));
        // One whose files could not go back.
        fs::create_dir_all(cut.join("old")).unwrap();
        fs::write(cut.join(LOCK), "").unwrap();
        fs::write(cut.join("old").join(PROGRAM), "the only copy").unwrap();
        assert_eq!((clean_up(&exe), left()), (None, 1));
        // One that is done: said once, and removed.
        fs::write(cut.join(DONE), "1.2.3").unwrap();
        assert_eq!((clean_up(&exe), left()), (Version::parse("1.2.3"), 0));
    }
}
