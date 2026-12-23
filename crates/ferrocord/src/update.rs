//! `ferrocord update`, and the daily check for a new version.
//!
//! An update is put together in a folder inside the install folder: download,
//! check the SHA-256 GitHub lists, unpack, and start the new `ferrocord` once to
//! see that it runs here. Nothing installed has changed up to then. Then every
//! old file is moved aside and every new one into its place, and the proxy is
//! restarted. If any of that fails, the old files go back.
//!
//! Moving works where overwriting doesn't: Windows lets a running exe and a
//! loaded DLL be renamed. It also lets the old proxy serve Discord until the
//! restart, so Discord is offline only for that moment.
//!
//! The hash comes from GitHub, like the download. It catches a damaged download,
//! not a taken-over GitHub account.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ferrocord_core::ca::default_ca_dir;
use ferrocord_core::link::Update;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::handshake;
use hyper::header::{HOST, LOCATION, USER_AGENT};
use hyper::{Request, Response, Uri};
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::config::Config;
use crate::{install, launch, link, notify, owner};

/// The newest release that isn't a draft or a prerelease.
const LATEST: &str = "https://api.github.com/repos/Frozn0014/ferrocord/releases/latest";
/// The same for people.
const RELEASES: &str = "https://github.com/Frozn0014/ferrocord/releases/latest";

/// How the archive for this system ends, as `scripts/release.sh` names it.
const BUILD: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("windows-x64.zip")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("linux-x64.tar.gz")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("macos-arm64.tar.gz")
} else {
    None
};

/// `ferrocord`, then the stub that starts it.
const PROGRAMS: [&str; 2] = if cfg!(windows) {
    ["ferrocord.exe", "ferrocordw.exe"]
} else {
    ["ferrocord", "ferrocordw"]
};

/// Also in the archive, but only updated where they were kept.
const DOCS: [&str; 2] = ["README.md", "LICENSE"];

/// How long GitHub may take to answer, or to send the next piece of a file.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long the new `ferrocord` may take to say its version. A virus scanner
/// can hold up a program's first start.
const TRIAL: Duration = Duration::from_secs(60);

// ---- versions and releases ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u64, u64, u64);

impl Version {
    /// `0.4.0` or `v0.4.0`; anything else is `None`.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut next = || parts.next()?.parse().ok();
        let version = Version(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }

    fn running() -> Result<Self> {
        Self::parse(env!("CARGO_PKG_VERSION")).context("this build has no plain version number")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// What GitHub says about a release, as far as we need it.
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    /// `sha256:…`
    digest: Option<String>,
    browser_download_url: String,
}

impl Release {
    async fn latest() -> Result<Self> {
        // For trying an update before it's released.
        let url = std::env::var("FERROCORD_UPDATE_URL")
            .ok()
            .filter(|_| cfg!(debug_assertions));
        let reply = get(url.as_deref().unwrap_or(LATEST), 1 << 20).await?;
        serde_json::from_slice(&reply).context("reading GitHub's answer")
    }

    fn version(&self) -> Result<Version> {
        Version::parse(&self.tag_name)
            .with_context(|| format!("can't read the version {:?}", self.tag_name))
    }

    /// The archive for the system whose archives end in `build`.
    fn asset(&self, build: &str) -> Result<&Asset> {
        let name = format!("ferrocord-v{}-{build}", self.version()?);
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .with_context(|| format!("the release has no {name}; see {RELEASES}"))
    }
}

impl Asset {
    fn check(&self, bytes: &[u8]) -> Result<()> {
        let want = self
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .with_context(|| format!("GitHub lists no SHA-256 for {}", self.name))?;
        let got: String = ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if !got.eq_ignore_ascii_case(want) {
            bail!(
                "{} arrived damaged: its SHA-256 is {got}, not {want}",
                self.name
            );
        }
        Ok(())
    }
}

// ---- HTTPS ----

/// Fetch `url`, at most `limit` bytes of it. Release files are a redirect away.
async fn get(url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut url: Uri = url.parse()?;
    for _ in 0..5 {
        let reply = timeout(PATIENCE, send(&url))
            .await
            .context("no answer in time")??;
        let status = reply.status();
        if status.is_redirection()
            && let Some(to) = reply.headers().get(LOCATION)
        {
            url = to.to_str()?.parse()?;
            continue;
        }
        if !status.is_success() {
            bail!("{} answered {status}", url.host().unwrap_or("GitHub"));
        }
        let mut body = reply.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = timeout(PATIENCE, body.frame())
            .await
            .context("the connection stalled")?
        {
            if let Ok(data) = frame.context("the connection broke off")?.into_data() {
                bytes.extend_from_slice(&data);
            }
            if bytes.len() as u64 > limit {
                bail!("more than the {limit} bytes expected");
            }
        }
        return Ok(bytes);
    }
    bail!("too many redirects")
}

/// One GET on a connection of its own.
async fn send(url: &Uri) -> Result<Response<Incoming>> {
    let host = url.host().context("no host in the address")?;
    let request = Request::get(url.path_and_query().map_or("/", |path| path.as_str()))
        .header(HOST, host)
        // GitHub insists on one.
        .header(USER_AGENT, "ferrocord")
        .body(Empty::<Bytes>::new())?;
    let connect = async |port| {
        TcpStream::connect((host, url.port_u16().unwrap_or(port)))
            .await
            .with_context(|| format!("connecting to {host}"))
    };
    // Only for tests and `FERROCORD_UPDATE_URL`.
    if cfg!(debug_assertions) && url.scheme_str() == Some("http") {
        let (mut sender, connection) = handshake(TokioIo::new(connect(80).await?)).await?;
        tokio::spawn(connection);
        return Ok(sender.send_request(request).await?);
    }
    if url.scheme_str() != Some("https") {
        bail!("not an https address: {url}");
    }
    #[allow(deprecated)] // as in `run_proxy`
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConnector::from(Arc::new(crate::upstream_config(provider)?))
        .connect(ServerName::try_from(host.to_owned())?, connect(443).await?)
        .await
        .with_context(|| format!("connecting to {host}"))?;
    let (mut sender, connection) = handshake(TokioIo::new(tls)).await?;
    tokio::spawn(connection);
    Ok(sender.send_request(request).await?)
}

// ---- files ----

/// The folder Ferrocord is installed in. The update is put together in a folder
/// inside it, so moving files between the two never crosses disks.
struct Folder(PathBuf);

impl Folder {
    fn installed() -> Result<Self> {
        let exe = std::env::current_exe()?;
        Ok(Folder(exe.parent().context("no folder")?.to_owned()))
    }

    fn work(&self) -> PathBuf {
        self.0.join(".ferrocord-update")
    }

    /// The new files, until they move into place.
    fn new_files(&self) -> PathBuf {
        self.work().join("new")
    }

    /// The old files, once they've moved aside.
    fn old_files(&self) -> PathBuf {
        self.work().join("old")
    }

    /// Exists once an update is through, so the old files can go.
    fn done(&self) -> PathBuf {
        self.work().join("done")
    }

    /// Refuses a copy that something else keeps up to date.
    fn check_ours(&self) -> Result<()> {
        // `cargo install` lists what it installed beside its `bin` folder.
        let cargos = self
            .0
            .parent()
            .and_then(|root| std::fs::read_to_string(root.join(".crates.toml")).ok())
            .is_some_and(|list| list.lines().any(|line| line.starts_with("\"ferrocord ")));
        if cargos {
            let stop = if cfg!(windows) {
                "taskkill /F /IM ferrocord.exe\n  " // or cargo can't replace it
            } else {
                ""
            };
            let overlay = launch::OVERLAY
                .filter(|overlay| self.0.join(overlay).exists())
                .map(|overlay| format!("\nThat leaves the old {overlay}, so replace or delete it."))
                .unwrap_or_default();
            bail!(
                "this copy was installed with `cargo install`, so update it the same way:\n  \
                 {stop}cargo install --git https://github.com/Frozn0014/ferrocord ferrocord\n  \
                 ferrocord install{overlay}"
            );
        }
        if self.0.components().any(|part| part.as_os_str() == "target") {
            bail!("this is a build folder; update it with `git pull` and `cargo build`");
        }
        Ok(())
    }

    /// Keeps a second `ferrocord update` out until the file returned is closed,
    /// which also happens if this one is killed. `None` if the folder can't be
    /// written to, which `prepare` explains.
    fn lock(&self) -> Result<Option<std::fs::File>> {
        let path = self.0.join(".ferrocord-update.lock");
        // Windows locks only a file opened for reading or writing.
        let mut options = std::fs::File::options();
        options.read(true).write(true).create(true).truncate(false);
        let Ok(file) = options.open(path) else {
            return Ok(None);
        };
        if let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
            bail!("another `ferrocord update` is running; wait for it to finish");
        }
        Ok(Some(file))
    }

    /// Makes the work folder, empty. Before downloading, so a folder we can't
    /// change is found out first.
    fn prepare(&self) -> Result<()> {
        let work = self.work();
        self.clean_up();
        if self.done().exists() {
            bail!("Discord still has files from before the last update open; fully quit it first");
        }
        if work.exists() {
            std::fs::remove_dir_all(&work)
                .with_context(|| format!("removing {}", work.display()))?;
        }
        std::fs::create_dir(&work).with_context(|| {
            format!(
                "Ferrocord can't change its own folder, {}. Run `ferrocord uninstall`, unpack the \
                 new version from {RELEASES} into a folder of yours, and run `ferrocord install` \
                 there",
                self.0.display()
            )
        })?;
        std::fs::create_dir(self.new_files())?;
        std::fs::create_dir(self.old_files())?;
        // The proxy would restart as root, with root's settings.
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&work)?) == 0 {
            bail!("run this without sudo");
        }
        Ok(())
    }

    /// Unpacks the archive's one folder into `new_files`. Linux, macOS and
    /// Windows (since 2018) all come with a `tar`, and Windows' reads zip files.
    fn unpack(&self, archive: &[u8]) -> Result<()> {
        let tar = if cfg!(windows) {
            // By its path: another `tar` on PATH, like Git's, can't read zip.
            let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
            Path::new(&windows).join(r"System32\tar.exe")
        } else {
            "tar".into()
        };
        std::fs::write(self.work().join("download"), archive)?;
        let status = std::process::Command::new(&tar)
            .args(["-xf", "download", "-C", "new", "--strip-components=1"])
            .current_dir(self.work())
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("running {}", tar.display()))?;
        if !status.success() {
            bail!("couldn't unpack the download (tar: {status})");
        }
        Ok(())
    }

    /// The files to replace: everything in the download, less the documents
    /// that weren't kept here.
    fn files(&self) -> Result<Vec<&'static str>> {
        let (new, here) = (self.new_files(), &self.0);
        let mut files: Vec<_> = PROGRAMS.into_iter().chain(launch::OVERLAY).collect();
        if let Some(missing) = files.iter().find(|file| !new.join(file).is_file()) {
            bail!("the download has no {missing}");
        }
        files.extend(
            DOCS.into_iter()
                .filter(|doc| new.join(doc).is_file() && here.join(doc).is_file()),
        );
        Ok(files)
    }

    /// Moves the old `files` aside and the new ones into their place. If one
    /// can't be moved, they all go back.
    fn swap(&self, files: &[&str]) -> Result<()> {
        let (new, old) = (self.new_files(), self.old_files());
        let result = files.iter().try_for_each(|file| {
            let here = self.0.join(file);
            if here.exists() {
                rename(&here, &old.join(file))?;
            }
            rename(&new.join(file), &here)
        });
        result.map_err(|e| match self.put_back(files) {
            Ok(()) => e,
            Err(back) => e.context(back),
        })
    }

    /// Undoes `swap`, or the part of it that was done: a file missing from
    /// `new_files` was moved into place, and one in `old_files` moved aside.
    fn put_back(&self, files: &[&str]) -> Result<()> {
        let (new, old) = (self.new_files(), self.old_files());
        let mut result: Result<()> = Ok(());
        for file in files {
            let here = self.0.join(file);
            let undo = || {
                if here.exists() && !new.join(file).exists() {
                    rename(&here, &new.join(file))?;
                }
                if old.join(file).exists() {
                    rename(&old.join(file), &here)?;
                }
                Ok(())
            };
            // Carry on with the rest: the more is back, the better.
            if let Err(e) = undo() {
                result = Err(e);
            }
        }
        result.with_context(|| {
            format!(
                "couldn't put every old file back; the rest are in {}. Copy them from there to {}",
                old.display(),
                self.0.display()
            )
        })
    }

    /// Whether an update was cut off (the PC lost power) with some files moved.
    fn cut_off(&self) -> bool {
        !self.done().exists()
            && std::fs::read_dir(self.old_files()).is_ok_and(|mut files| files.next().is_some())
    }

    /// Removes the files a finished update replaced. On Windows that fails while
    /// they're in use: by the `ferrocord update` that moved them, and by Discord
    /// until it restarts. `watch` tries again.
    fn clean_up(&self) {
        // `done` goes last, or the rest would look like a cut-off update.
        if self.done().exists() && std::fs::remove_dir_all(self.old_files()).is_ok() {
            let _ = std::fs::remove_dir_all(self.work());
        }
    }
}

/// Moves a file. On Windows a virus scanner can hold a file for a moment.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let mut tries = if cfg!(windows) { 20 } else { 0 };
    loop {
        match std::fs::rename(from, to) {
            Err(_) if tries > 0 => tries -= 1,
            result => {
                return result
                    .with_context(|| format!("moving {} to {}", from.display(), to.display()));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Starts the new `ferrocord` to see that it runs on this PC and is the version
/// it should be.
async fn try_out(program: &Path, version: Version) -> Result<()> {
    let output = tokio::process::Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(TRIAL, output)
        .await
        .context("the new version doesn't start")?
        .context("the new version doesn't start")?;
    let said = String::from_utf8_lossy(&output.stdout);
    if said.trim() != format!("ferrocord {version}") {
        bail!(
            "the new version doesn't run here ({}): {}{}",
            output.status,
            said.trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

// ---- ferrocord update ----

/// `ferrocord update`: replace this copy with the newest release.
pub async fn run() -> Result<()> {
    let folder = Folder::installed()?;
    folder.check_ours()?;
    let _lock = folder.lock()?;
    let running = Version::running()?;
    let cut_off = folder.cut_off();
    if cut_off {
        println!("The last update was cut off; putting the old files back first.");
        let moved: Vec<&str> = PROGRAMS
            .into_iter()
            .chain(launch::OVERLAY)
            .chain(DOCS)
            .filter(|file| folder.old_files().join(file).exists())
            .collect();
        folder.put_back(&moved)?;
        // It may be the new version's, started since. On Windows that would keep
        // the work folder from being deleted.
        if owner::ferrocord_listening(crate::LISTEN, 1) {
            install::restart(&folder.0.join(PROGRAMS[1]))
                .context("the old files are back, but their proxy didn't start")?;
        }
        if cfg!(windows) {
            // This program may be the new one, now in the work folder, which
            // Windows can't delete while it runs.
            println!("Done. Run `ferrocord update` again to update.");
            return Ok(());
        }
    }
    let release = Release::latest()
        .await
        .context("asking GitHub for the newest version")?;
    let version = release.version()?;
    // After a cut-off update, this program can be newer than what's installed.
    if version <= running && !cut_off {
        println!("Ferrocord {running} is up to date.");
        return Ok(());
    }
    replace(&folder, &release, install::restart).await?;
    println!("Updated Ferrocord from {running} to {version}.");
    if launch::OVERLAY.is_some() {
        println!(
            "If Discord is open, fully quit it (tray icon → Quit) and open it again: until then \
             it still has the old overlay."
        );
    }
    Ok(())
}

/// Puts `release` in `folder`, and restarts the proxy with `restart` if it's
/// running. On an error, the old version is back in place and running.
async fn replace(
    folder: &Folder,
    release: &Release,
    restart: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let result = replace_files(folder, release, restart).await;
    if result.is_ok() {
        // Without `done`, old files look like a cut-off update's, which the next
        // one would put back. So they have to go now.
        if std::fs::write(folder.done(), "").is_err()
            && let Err(e) = std::fs::remove_dir_all(folder.old_files())
        {
            println!(
                "Couldn't remove the old version's files ({e}). Delete {} before the next update.",
                folder.work().display()
            );
        }
        folder.clean_up();
    } else if !folder.done().exists() && !folder.cut_off() {
        // Not with old files in it: the last update's, still in use, or this
        // one's that couldn't be put back.
        let _ = std::fs::remove_dir_all(folder.work());
    }
    result
}

async fn replace_files(
    folder: &Folder,
    release: &Release,
    restart: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let version = release.version()?;
    let build = BUILD.with_context(|| {
        format!("there are no ready-made builds for this system; see {RELEASES}")
    })?;
    let asset = release.asset(build)?;
    folder.prepare()?;
    println!(
        "Downloading Ferrocord {version} ({:.1} MB)...",
        asset.size as f64 / 1e6
    );
    let archive = get(&asset.browser_download_url, asset.size)
        .await
        .with_context(|| format!("downloading {}", asset.name))?;
    asset.check(&archive)?;
    folder.unpack(&archive)?;
    let files = folder.files()?;
    try_out(&folder.new_files().join(PROGRAMS[0]), version).await?;

    // From here on, stopping halfway would leave a mix of old and new files.
    tokio::spawn(async { while tokio::signal::ctrl_c().await.is_ok() {} });
    let was_running = owner::ferrocord_listening(crate::LISTEN, 1);
    folder
        .swap(&files)
        .context("replacing the files; the old version is still in place")?;
    let stub = folder.0.join(PROGRAMS[1]);
    if was_running && let Err(e) = restart(&stub) {
        folder.put_back(&files).with_context(|| format!("{e:#}"))?;
        restart(&stub).with_context(|| {
            format!(
                "the new version's proxy didn't start ({e:#}). The old version is back, but \
                 didn't start either; Discord is offline until you run `ferrocord install`"
            )
        })?;
        return Err(e.context("the new version's proxy didn't start; the old version is back"));
    }
    Ok(())
}

// ---- the daily check ----

const DAY: u64 = 24 * 60 * 60;
/// How long to wait after a check that failed, such as with no connection.
const RETRY: u64 = 60 * 60;
/// How often to look whether there's something to do.
const TICK: Duration = Duration::from_secs(10);
/// How long the overlay may take to connect once Discord has logged in. After
/// that it isn't running, so there's no menu to show a new version in.
const OVERLAY_WAIT: Duration = Duration::from_secs(5 * 60);

/// What the last check found, kept in `update.json` so that restarting the proxy
/// neither asks again nor forgets the answer.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Checked {
    /// When, in Unix seconds.
    at: u64,
    /// The newest version then.
    newest: String,
    /// The version last shown in a notification.
    notified: String,
}

impl Checked {
    fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) {
        let saved = serde_json::to_vec(self)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(std::fs::write(path, bytes)?));
        if let Err(e) = saved {
            tracing::warn!("saving {}: {e:#}", path.display());
        }
    }

    /// Also when the last check is in the future: the clock was wrong then.
    fn is_due(&self, now: u64) -> bool {
        now.checked_sub(self.at).is_none_or(|ago| ago >= DAY)
    }

    /// The version found, if it's newer than `running`.
    fn newer_than(&self, running: Version) -> Option<Version> {
        Version::parse(&self.newest).filter(|newest| *newest > running)
    }
}

/// Run by the proxy: once a day, if the config says so, asks GitHub for the
/// newest version. The overlay's menu shows a newer one; without the overlay, a
/// notification does, once for each version. Also removes the files a finished
/// update couldn't.
pub async fn watch(config: Arc<RwLock<Config>>) {
    let (folder, running, path) = match (Folder::installed(), Version::running(), default_ca_dir())
    {
        (Ok(folder), Ok(running), Ok(dir)) => (folder, running, dir.join("update.json")),
        _ => return,
    };
    let mut checked = Checked::load(&path);
    let mut not_before = 0;
    let mut notify_not_before = 0;
    let mut overlay_seen = false;
    let mut logged_in: Option<Instant> = None;
    loop {
        folder.clean_up();
        overlay_seen |= link::client().overlay_connected();
        if crate::gateway::seen_ready() {
            logged_in.get_or_insert_with(Instant::now);
        }
        let overlay_missing =
            !overlay_seen && logged_in.is_some_and(|since| since.elapsed() >= OVERLAY_WAIT);
        let (on, has_menu) = {
            let config = config.read();
            (
                config.check_updates() == Some(true),
                config.ui_enabled() && launch::overlay_available() && !overlay_missing,
            )
        };
        let now = unix_seconds();
        if on && checked.is_due(now) && now >= not_before {
            match Release::latest().await.and_then(|r| r.version()) {
                Ok(newest) => {
                    tracing::info!("checked for updates: the newest version is {newest}");
                    checked.at = now;
                    checked.newest = newest.to_string();
                    checked.save(&path);
                }
                Err(e) => {
                    tracing::info!("checking for updates: {e:#}; trying again in an hour");
                    not_before = now + RETRY;
                }
            }
        }
        let newer = checked.newer_than(running).filter(|_| on);
        link::client().set_update(newer.map(|version| Update {
            version: version.to_string(),
            folder: folder.0.display().to_string(),
        }));
        if let Some(version) = newer.map(|version| version.to_string())
            && !has_menu
            && checked.notified != version
            // In quiet hours it waits for their end.
            && !notify::quiet(&config)
            && now >= notify_not_before
        {
            let shown = notify::toast(
                &config,
                &format!("Ferrocord {version} is available"),
                &format!("Run `ferrocord update` in {}", folder.0.display()),
                RELEASES,
            );
            if shown {
                checked.notified = version;
                checked.save(&path);
            } else {
                notify_not_before = now + RETRY;
            }
        }
        tokio::time::sleep(TICK).await;
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Windows adds an extension of its own to a program or library without one.
    const FILES: [&str; 3] = ["a.exe", "b.dll", "c"];

    /// A folder with `FILES` installed and new ones unpacked beside them.
    struct Scene(Folder);

    impl Scene {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferrocord-update-{tag}-{}", std::process::id()));
            std::fs::remove_dir_all(&dir).ok();
            std::fs::create_dir(&dir).unwrap();
            let folder = Folder(dir);
            folder.prepare().unwrap();
            for file in FILES {
                std::fs::write(folder.0.join(file), "old").unwrap();
                std::fs::write(folder.new_files().join(file), "new").unwrap();
            }
            Scene(folder)
        }

        fn installed(&self) -> Vec<String> {
            FILES
                .iter()
                .map(|file| std::fs::read_to_string(self.0.0.join(file)).unwrap_or_default())
                .collect()
        }
    }

    impl Drop for Scene {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0.0).ok();
        }
    }

    #[test]
    fn versions_compare_as_numbers() {
        let v = |text| Version::parse(text).unwrap();
        assert!(v("v0.10.0") > v("0.9.9") && v("1.0.0") > v("0.99.99"));
        assert_eq!(v("v0.4.0"), v("0.4.0"));
        assert_eq!(v("v0.4.0").to_string(), "0.4.0");
        for bad in ["", "v", "0.4", "0.4.0.1", "0.4.0-beta", "0.4.x", "../0.4.0"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version::running().is_ok());
    }

    /// GitHub's answer, cut down to what matters and a few fields that don't.
    const ANSWER: &str = r#"{
        "tag_name": "v0.5.0", "draft": false, "body": "notes",
        "assets": [
            {"name": "ferrocord-v0.5.0-linux-x64.tar.gz", "size": 1, "digest": "sha256:aa",
             "browser_download_url": "https://github.com/l", "state": "uploaded"},
            {"name": "ferrocord-v0.5.0-macos-arm64.tar.gz", "size": 2, "digest": null,
             "browser_download_url": "https://github.com/m"},
            {"name": "ferrocord-v0.5.0-windows-x64.zip", "size": 3, "digest": "sha256:cc",
             "browser_download_url": "https://github.com/w"}
        ]}"#;

    #[test]
    fn each_system_gets_its_own_archive() {
        let mut release: Release = serde_json::from_str(ANSWER).unwrap();
        for (build, size) in [
            ("linux-x64.tar.gz", 1),
            ("macos-arm64.tar.gz", 2),
            ("windows-x64.zip", 3),
        ] {
            assert_eq!(release.asset(build).unwrap().size, size, "{build}");
        }
        assert!(release.asset("linux-arm64.tar.gz").is_err());
        if let Some(build) = BUILD {
            assert!(release.asset(build).is_ok());
        }
        // An archive left over from another version isn't this one's.
        release.tag_name = "v0.6.0".into();
        assert!(release.asset("windows-x64.zip").is_err());
    }

    fn asset(digest: Option<&str>) -> Asset {
        Asset {
            name: "x.zip".into(),
            size: 3,
            digest: digest.map(str::to_owned),
            browser_download_url: String::new(),
        }
    }

    #[test]
    fn only_the_listed_hash_passes() {
        // SHA-256 of "abc", from the standard.
        let abc = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(asset(Some(abc)).check(b"abc").is_ok());
        assert!(asset(Some(abc)).check(b"abd").is_err());
        assert!(asset(Some(abc)).check(b"").is_err());
        assert!(asset(None).check(b"abc").is_err());
        assert!(asset(Some("md5:1234")).check(b"abc").is_err());
    }

    #[test]
    fn every_file_is_replaced_and_can_go_back() {
        let scene = Scene::new("swap");
        std::fs::remove_file(scene.0.0.join("c")).unwrap(); // new in this version
        scene.0.swap(&FILES).unwrap();
        assert_eq!(scene.installed(), ["new"; 3]);
        assert!(scene.0.cut_off(), "not finished yet");
        scene.0.put_back(&FILES).unwrap();
        assert_eq!(scene.installed(), ["old", "old", ""]);
        assert!(!scene.0.cut_off());
    }

    #[test]
    fn a_file_that_cannot_be_moved_leaves_every_old_one() {
        let scene = Scene::new("undo");
        std::fs::remove_file(scene.0.new_files().join("c")).unwrap();
        assert!(scene.0.swap(&FILES).is_err());
        assert_eq!(scene.installed(), ["old"; 3]);
        assert!(!scene.0.cut_off());
    }

    #[test]
    fn old_files_go_only_once_the_update_is_done() {
        let scene = Scene::new("clean");
        scene.0.swap(&FILES).unwrap();
        scene.0.clean_up();
        assert!(scene.0.old_files().join("a.exe").exists());
        std::fs::write(scene.0.done(), "").unwrap();
        scene.0.clean_up();
        assert!(!scene.0.work().exists());
        assert_eq!(scene.installed(), ["new"; 3]);
    }

    #[test]
    fn only_one_update_runs_at_a_time() {
        let scene = Scene::new("lock");
        let first = scene.0.lock().unwrap();
        assert!(first.is_some());
        assert!(scene.0.lock().is_err());
        drop(first);
        assert!(scene.0.lock().unwrap().is_some());
    }

    /// As on Windows until Discord restarts. The next try mustn't take them for
    /// the files of a cut-off update, and put them back.
    #[cfg(unix)]
    #[tokio::test]
    async fn old_files_still_in_use_stay_marked_as_done() {
        use std::os::unix::fs::PermissionsExt;
        let scene = Scene::new("busy");
        let folder = &scene.0;
        folder.swap(&FILES).unwrap();
        std::fs::write(folder.done(), "").unwrap();
        let lock = |mode| {
            std::fs::set_permissions(folder.old_files(), PermissionsExt::from_mode(mode)).unwrap();
        };
        lock(0o555); // nothing in it can be deleted
        let mut release: Release = serde_json::from_str(ANSWER).unwrap();
        release.assets.iter_mut().for_each(|a| a.digest = None);
        for _ in 0..2 {
            assert!(replace(folder, &release, |_| Ok(())).await.is_err());
            assert!(folder.done().exists() && !folder.cut_off());
        }
        lock(0o755);
        folder.clean_up();
        assert!(!folder.work().exists());
        assert_eq!(scene.installed(), ["new"; 3]);
    }

    #[test]
    fn copies_from_cargo_and_build_folders_are_refused() {
        let scene = Scene::new("cargo");
        let bin = Folder(scene.0.0.join("bin"));
        assert!(bin.check_ours().is_ok());
        let list = scene.0.0.join(".crates.toml");
        std::fs::write(&list, "[v1]\n\"ripgrep 15.0.0 (x)\" = [\"rg\"]\n").unwrap();
        assert!(bin.check_ours().is_ok());
        std::fs::write(&list, "[v1]\n\"ferrocord 0.4.0 (x)\" = [\"ferrocord\"]\n").unwrap();
        let refused = bin.check_ours().unwrap_err().to_string();
        assert!(refused.contains("cargo install --git"), "{refused}");
        assert!(Folder("/src/target/debug".into()).check_ours().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_written_to_is_said_so() {
        use std::os::unix::fs::PermissionsExt;
        let scene = Scene::new("locked");
        let dir = scene.0.0.join("theirs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o555)).unwrap();
        let refused = Folder(dir).prepare().unwrap_err().to_string();
        assert!(refused.contains("can't change its own folder"), "{refused}");
    }

    /// What Windows does with files in use, which is what `swap` is built on.
    #[cfg(windows)]
    #[test]
    fn a_running_exe_and_a_loaded_dll_are_replaced() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

        let scene = Scene::new("in-use");
        let (exe, dll) = (scene.0.0.join("a.exe"), scene.0.0.join("b.dll"));
        let system = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(system.join("PING.EXE"), &exe).unwrap();
        std::fs::copy(system.join("version.dll"), &dll).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let wide: Vec<u16> = dll.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: a zero-terminated path, to a system library with no effects.
        let library = unsafe { LoadLibraryW(wide.as_ptr()) };
        assert!(!library.is_null());
        // It can't be overwritten: this is a real test of a file in use.
        assert!(std::fs::write(&dll, "x").is_err());

        scene.0.swap(&FILES).unwrap();
        assert_eq!(scene.installed(), ["new"; 3]);
        // The old files are still in use, so they stay for now, still done.
        std::fs::write(scene.0.done(), "").unwrap();
        scene.0.clean_up();
        assert!(scene.0.done().exists() && !scene.0.cut_off());
        assert!(scene.0.prepare().is_err(), "nor may an update start");
        assert!(scene.0.done().exists());

        child.kill().unwrap();
        child.wait().unwrap();
        // SAFETY: the library loaded above.
        unsafe { FreeLibrary(library) };
        // Windows can take a moment to let go of a killed program's file.
        for _ in 0..50 {
            scene.0.clean_up();
            if !scene.0.work().exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!scene.0.work().exists());
        assert_eq!(scene.installed(), ["new"; 3]);
    }

    /// A program that allows nobody else the file, not even to rename it.
    #[cfg(windows)]
    #[test]
    fn a_locked_file_leaves_every_old_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let scene = Scene::new("held");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(scene.0.0.join("c"))
            .unwrap();
        assert!(scene.0.swap(&FILES).is_err());
        drop(held);
        assert_eq!(scene.installed(), ["old"; 3]);
        assert!(!scene.0.cut_off());
    }

    /// Serves each connection the next of `replies`, and returns the address.
    async fn serve(replies: Vec<Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for reply in replies {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                let _ = client.read(&mut request).await;
                let _ = client.write_all(&reply).await;
            }
        });
        address
    }

    fn reply(length: usize, body: &[u8]) -> Vec<u8> {
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n").into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    #[tokio::test]
    async fn downloads_follow_redirects_and_must_be_whole() {
        let file = serve(vec![reply(5, b"hello")]).await;
        let moved =
            format!("HTTP/1.1 302 Found\r\nLocation: {file}/x\r\nContent-Length: 0\r\n\r\n");
        let url = serve(vec![moved.into_bytes()]).await;
        assert_eq!(get(&url, 5).await.unwrap(), b"hello");

        let cut = serve(vec![reply(500, b"hello")]).await;
        assert!(get(&cut, 500).await.is_err());
        let long = serve(vec![reply(5, b"hello")]).await;
        assert!(get(&long, 4).await.is_err());
        let missing = serve(vec![
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ])
        .await;
        let error = get(&missing, 5).await.unwrap_err().to_string();
        assert!(error.contains("404"), "{error}");
        assert!(get("ftp://127.0.0.1/x", 5).await.is_err());
    }

    /// The archive `scripts/release.sh` would make for this system, holding
    /// `files`, made with the same `tar`.
    fn archive(scene: &Scene, files: &[(&str, &str)]) -> Vec<u8> {
        let dir = scene.0.0.join("dist");
        let inner = dir.join("ferrocord-v9.0.0");
        std::fs::create_dir_all(&inner).unwrap();
        for (file, text) in files {
            let path = inner.join(file);
            std::fs::write(&path, text).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            }
        }
        let (tar, args) = if cfg!(windows) {
            let system = std::env::var_os("SystemRoot").unwrap();
            (
                Path::new(&system).join(r"System32\tar.exe"),
                ["-a", "-c", "-f", "x.zip", "ferrocord-v9.0.0"],
            )
        } else {
            (
                "tar".into(),
                ["-z", "-c", "-f", "x.zip", "ferrocord-v9.0.0"],
            )
        };
        let made = std::process::Command::new(tar)
            .args(args)
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(made.success());
        std::fs::read(dir.join("x.zip")).unwrap()
    }

    #[test]
    fn archives_unpack_without_their_folder() {
        let scene = Scene::new("unpack");
        let archive = archive(&scene, &[("README.md", "read me")]);
        scene.0.unpack(&archive).unwrap();
        let readme = scene.0.new_files().join("README.md");
        assert_eq!(std::fs::read_to_string(readme).unwrap(), "read me");
        assert!(scene.0.unpack(b"not an archive").is_err());
        // Without the programs, it's no release.
        assert!(scene.0.files().is_err());
    }

    /// The whole of `replace`, with scripts for programs. (Windows has no
    /// scripts that pass for an exe.)
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_works_or_leaves_the_old_version() {
        use std::cell::Cell;

        if BUILD.is_none() {
            return;
        }
        let scene = Scene::new("replace");
        let folder = &scene.0;
        let installed = || std::fs::read_to_string(folder.0.join("ferrocord")).unwrap();
        let mut old: Vec<&str> = PROGRAMS.into_iter().chain(launch::OVERLAY).collect();
        old.push("README.md"); // kept here; LICENSE wasn't
        for file in &old {
            std::fs::write(folder.0.join(file), "old").unwrap();
        }
        let says = |text: &str| format!("#!/bin/sh\necho '{text}'\n");
        let release = async |program: &str, damage: fn(&mut Vec<u8>)| {
            let mut files = vec![
                ("ferrocord", program),
                ("ferrocordw", "new"),
                ("README.md", "new"),
                ("LICENSE", "new"),
            ];
            files.extend(launch::OVERLAY.map(|overlay| (overlay, "new")));
            let archive = archive(&scene, &files);
            let digest: String = ring::digest::digest(&ring::digest::SHA256, &archive)
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let size = archive.len();
            let mut sent = archive;
            damage(&mut sent);
            Release {
                tag_name: "v9.0.0".into(),
                assets: vec![Asset {
                    name: format!("ferrocord-v9.0.0-{}", BUILD.unwrap()),
                    size: size as u64,
                    digest: Some(format!("sha256:{digest}")),
                    browser_download_url: serve(vec![reply(size, &sent)]).await,
                }],
            }
        };
        let restarts = Cell::new(0);
        let restart = |_: &Path| {
            restarts.set(restarts.get() + 1);
            Ok(())
        };

        let good = says("ferrocord 9.0.0");
        for (why, release) in [
            ("bad hash", release(&good, |sent| sent[20] ^= 1).await),
            ("cut off", release(&good, |sent| sent.truncate(20)).await),
            (
                "other version",
                release(&says("ferrocord 8.0.0"), |_| {}).await,
            ),
            ("doesn't run", release("#!/bin/sh\nexit 1\n", |_| {}).await),
        ] {
            assert!(replace(folder, &release, restart).await.is_err(), "{why}");
            assert_eq!(installed(), "old", "{why}");
            assert!(!folder.work().exists(), "{why}");
        }
        assert_eq!(restarts.get(), 0);

        let release = release(&good, |_| {}).await;
        replace(folder, &release, restart).await.unwrap();
        assert_eq!(installed(), good);
        for file in &old[1..] {
            assert_eq!(std::fs::read_to_string(folder.0.join(file)).unwrap(), "new");
        }
        assert!(!folder.0.join("LICENSE").exists());
        assert!(!folder.work().exists());
    }

    #[test]
    fn checks_are_a_day_apart_and_only_newer_versions_count() {
        let checked = Checked {
            at: 1_000_000,
            newest: "0.5.0".into(),
            notified: String::new(),
        };
        assert!(Checked::default().is_due(1_000_000), "never checked");
        assert!(!checked.is_due(1_000_000 + DAY - 1));
        assert!(checked.is_due(1_000_000 + DAY));
        assert!(checked.is_due(999_999), "the clock went back");
        assert!(checked.newer_than(Version(0, 4, 9)).is_some());
        assert!(checked.newer_than(Version(0, 5, 0)).is_none());
        assert!(Checked::default().newer_than(Version(0, 0, 0)).is_none());
    }

    /// The real thing: `cargo test -p ferrocord newest_release -- --ignored`
    #[tokio::test]
    #[ignore = "downloads the newest release from GitHub"]
    async fn the_newest_release_downloads_and_checks_out() {
        let release = Release::latest().await.unwrap();
        for build in ["windows-x64.zip", "linux-x64.tar.gz", "macos-arm64.tar.gz"] {
            let asset = release.asset(build).unwrap();
            let archive = get(&asset.browser_download_url, asset.size).await.unwrap();
            asset.check(&archive).unwrap();
        }
    }
}
