//! In-app updates from the GitHub releases of `eapolinario/clipster`.
//!
//! **Source.** Clipster reads releases using the user's GitHub sign-in: the GitHub CLI
//! (`gh auth token`), then the Git Credential Manager (`git credential fill`,
//! never interactive). The token is sent only to the GitHub API. An installer
//! download redirects to GitHub's storage hosts; those redirects are followed
//! here, without the token, and only to known hosts.
//!
//! **Trust.** The installer is not code-signed, so Clipster runs it only if its
//! size and SHA-256 match the digest that GitHub publishes for the release
//! asset. A release asset without a digest is refused. The file is checked
//! again, and kept open against changes, until the installer has started.
//!
//! **Install.** The verified installer runs with `/UPDATE /P /R`: it stops
//! Clipster, replaces `clipster.exe` in place without running the old
//! uninstaller (see `windows/installer.nsi`), and starts Clipster again. The
//! data in `%APPDATA%\clipster` is never touched, and the "clear on exit"
//! setting is skipped for this exit, so unpinned history is kept too.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager};

const API_BASE: &str = "https://api.github.com/repos/eapolinario/clipster";
const API_VERSION: &str = "2022-11-28";
const RELEASES_URL: &str = "https://github.com/eapolinario/clipster/releases";
/// Hosts that GitHub redirects a release-asset download to.
const DOWNLOAD_HOSTS: &[&str] = &[
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];
const MAX_REDIRECTS: usize = 5;
/// Upper bound for `gh` / `git` to return a token.
const HELPER_TIMEOUT: Duration = Duration::from_secs(15);
/// `/UPDATE` updates the install in place and keeps its data, `/P` shows only a
/// progress bar, and `/R` starts Clipster again when it is done.
const INSTALLER_ARGS: [&str; 3] = ["/UPDATE", "/P", "/R"];
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x1;

/// Why an update check or install failed, worded for the Settings dialog.
#[derive(Debug, PartialEq)]
pub enum UpdateError {
    NoSignIn,
    SignInRejected,
    SsoRequired,
    NoAccess,
    RateLimited,
    Http(u16),
    Network(String),
    BadRelease(String),
    Integrity(String),
    Io(String),
    NotInstalled,
    UpToDate,
    Busy,
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSignIn => f.write_str(
                "Clipster reads its releases with your GitHub sign-in, and it found none. \
                 Sign in with the GitHub CLI (gh auth login) or with Git, then try again.",
            ),
            Self::SignInRejected => f.write_str(
                "GitHub didn't accept your sign-in. Sign in again (gh auth login), then try again.",
            ),
            Self::SsoRequired => f.write_str(
                "Your GitHub sign-in requires SSO authorization to access this repository. \
                 Authorize it for single sign-on, then try again.",
            ),
            Self::NoAccess => f.write_str(
                "Your GitHub account can't see Clipster releases. \
                 Make sure it has access to the repository.",
            ),
            Self::RateLimited => f.write_str("GitHub's rate limit was reached. Try again later."),
            Self::Http(code) => write!(f, "GitHub answered HTTP {code}. Try again later."),
            Self::Network(detail) => write!(f, "Couldn't reach GitHub: {detail}"),
            Self::BadRelease(detail) => {
                write!(f, "The latest Clipster release can't be used: {detail}.")
            }
            Self::Integrity(detail) => write!(
                f,
                "The downloaded installer failed verification ({detail}), so it was deleted."
            ),
            Self::Io(detail) => write!(f, "Couldn't install the update: {detail}"),
            Self::NotInstalled => f.write_str(
                "This copy of Clipster wasn't installed with the Clipster installer, so it \
                 can't update itself. Get the installer from the release page.",
            ),
            Self::UpToDate => f.write_str("Clipster is already up to date."),
            Self::Busy => f.write_str("An update is already in progress."),
        }
    }
}

impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl UpdateError {
    /// Errors that another GitHub sign-in on this computer might not have.
    fn try_next_sign_in(&self) -> bool {
        matches!(
            self,
            Self::SignInRejected | Self::SsoRequired | Self::NoAccess
        )
    }
}

/// A `major.minor.patch` release version. Pre-release tags are not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u64, u64, u64);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Parse `1.2.3` or a `v1.2.3` tag.
fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
    let mut next = || parts.next()?.parse::<u64>().ok();
    let version = Version(next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// The installer architecture for this build of Clipster.
fn current_arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// The asset name that the release workflow gives each installer.
fn installer_name(version: Version, arch: &str) -> String {
    format!("clipster_{version}_{arch}-setup.exe")
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    size: u64,
    /// The asset's API address; with `Accept: application/octet-stream` it
    /// redirects to a short-lived download URL.
    url: String,
    /// `sha256:<hex>`, computed by GitHub when the asset was uploaded.
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Installer {
    name: String,
    size: u64,
    /// Lowercase hex.
    sha256: String,
    api_url: String,
}

#[derive(Debug)]
struct Release {
    version: Version,
    page_url: String,
    /// The verified-download details, or why there are none for this computer.
    installer: Result<Installer, String>,
}

/// Where releases come from: GitHub, or a loopback server in tests.
struct Feed {
    api_base: String,
    /// Tests only: the `http://127.0.0.1:<port>/` origin that may serve downloads.
    test_origin: Option<String>,
}

impl Feed {
    fn github() -> Self {
        Self {
            api_base: API_BASE.to_string(),
            test_origin: None,
        }
    }

    fn latest_url(&self) -> String {
        format!("{}/releases/latest", self.api_base)
    }

    /// The only addresses that receive the token: this repository's asset API.
    fn is_asset_api_url(&self, url: &str) -> bool {
        url.strip_prefix(&format!("{}/releases/assets/", self.api_base))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Where a download redirect may go.
    fn is_download_url(&self, url: &url::Url) -> bool {
        match &self.test_origin {
            Some(origin) => url.as_str().starts_with(origin.as_str()),
            None => {
                url.scheme() == "https"
                    && url.port().is_none()
                    && url.host_str().is_some_and(|h| DOWNLOAD_HOSTS.contains(&h))
            }
        }
    }
}

fn parse_sha256_digest(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

fn parse_release(feed: &Feed, body: &str, arch: Option<&str>) -> Result<Release, UpdateError> {
    let raw: GhRelease = serde_json::from_str(body).map_err(|e| {
        UpdateError::BadRelease(format!("GitHub sent an unexpected response ({e})"))
    })?;
    if raw.draft || raw.prerelease {
        return Err(UpdateError::BadRelease(
            "GitHub returned a draft or a pre-release".into(),
        ));
    }
    let version = parse_version(&raw.tag_name).ok_or_else(|| {
        UpdateError::BadRelease(format!("its tag \"{}\" isn't a version", raw.tag_name))
    })?;
    let page_url = if raw.html_url.starts_with(&format!("{RELEASES_URL}/")) {
        raw.html_url.clone()
    } else {
        RELEASES_URL.to_string()
    };
    Ok(Release {
        version,
        page_url,
        installer: select_installer(feed, &raw.assets, version, arch),
    })
}

fn select_installer(
    feed: &Feed,
    assets: &[GhAsset],
    version: Version,
    arch: Option<&str>,
) -> Result<Installer, String> {
    let arch = arch.ok_or("there is no installer for this kind of processor")?;
    let name = installer_name(version, arch);
    let asset = assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("the release has no {name}"))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(parse_sha256_digest)
        .ok_or_else(|| format!("GitHub published no SHA-256 digest for {name}"))?;
    if !feed.is_asset_api_url(&asset.url) {
        return Err(format!("{name} has an unexpected download address"));
    }
    if asset.size == 0 {
        return Err(format!("{name} is empty"));
    }
    Ok(Installer {
        name,
        size: asset.size,
        sha256,
        api_url: asset.url.clone(),
    })
}

/// The result of "Check for updates", for the Settings dialog.
#[derive(Debug, Serialize, PartialEq)]
pub struct UpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    /// The release page, for "Release notes".
    pub release_url: String,
    /// Whether "Update and restart" can run.
    pub can_install: bool,
    /// Why it can't, when an update is available.
    pub install_blocker: Option<String>,
}

fn summarize(current: Version, release: &Release, installed: bool) -> UpdateCheck {
    let update_available = release.version > current;
    let install_blocker = match (&release.installer, installed) {
        _ if !update_available => None,
        (Err(why), _) => Some(format!(
            "Clipster can't install it by itself because {why}. \
             Get the installer from the release page."
        )),
        (Ok(_), false) => Some(UpdateError::NotInstalled.to_string()),
        (Ok(_), true) => None,
    };
    UpdateCheck {
        current_version: current.to_string(),
        latest_version: release.version.to_string(),
        update_available,
        release_url: release.page_url.clone(),
        can_install: update_available && install_blocker.is_none(),
        install_blocker,
    }
}

/// Run `gh` or `git` without a console window and return what it prints, if it
/// succeeds within [`HELPER_TIMEOUT`].
fn run_helper(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    input: Option<&str>,
) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().ok()?;
    if let Some(text) = input {
        // Dropping stdin after the write closes it, so the helper sees the end.
        let written = child.stdin.take()?.write_all(text.as_bytes());
        if written.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    status.success().then_some(out)
}

fn parse_gh_token(out: &str) -> Option<String> {
    let token = out.trim();
    (!token.is_empty() && !token.contains(char::is_whitespace)).then(|| token.to_string())
}

fn parse_credential(out: &str) -> Option<String> {
    out.lines()
        .find_map(|line| line.strip_prefix("password="))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(String::from)
}

fn gh_token() -> Option<String> {
    run_helper(
        "gh",
        &["auth", "token", "--hostname", "github.com"],
        &[],
        None,
    )
    .as_deref()
    .and_then(parse_gh_token)
}

/// The github.com credential that Git keeps, usually in the Git Credential
/// Manager. Prompts are off, so a missing credential never opens a window.
fn git_credential_token() -> Option<String> {
    run_helper(
        "git",
        &["credential", "fill"],
        &[
            ("GCM_INTERACTIVE", "never"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ASKPASS", ""),
            ("SSH_ASKPASS", ""),
        ],
        Some("protocol=https\nhost=github.com\n\n"),
    )
    .as_deref()
    .and_then(parse_credential)
}

type TokenSource = fn() -> Option<String>;
const TOKEN_SOURCES: [TokenSource; 2] = [gh_token, git_credential_token];

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        // Redirects are followed by hand, so the token never leaves the API.
        .redirects(0)
        .user_agent(concat!("clipster/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn status_error(code: u16, sso: bool, rate_limit_exhausted: bool) -> UpdateError {
    match code {
        401 => UpdateError::SignInRejected,
        403 if sso => UpdateError::SsoRequired,
        403 if rate_limit_exhausted => UpdateError::RateLimited,
        429 => UpdateError::RateLimited,
        403 | 404 => UpdateError::NoAccess,
        _ => UpdateError::Http(code),
    }
}

fn api_get(
    agent: &ureq::Agent,
    url: &str,
    token: &str,
    accept: &str,
) -> Result<ureq::Response, UpdateError> {
    let result = agent
        .get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", accept)
        .set("X-GitHub-Api-Version", API_VERSION)
        .call();
    match result {
        Ok(response) => Ok(response),
        Err(ureq::Error::Status(code, response)) => Err(status_error(
            code,
            response.header("x-github-sso").is_some(),
            response.header("x-ratelimit-remaining") == Some("0"),
        )),
        Err(ureq::Error::Transport(e)) => Err(UpdateError::Network(e.to_string())),
    }
}

fn fetch_release(feed: &Feed, token: &str) -> Result<Release, UpdateError> {
    let response = api_get(
        &agent(),
        &feed.latest_url(),
        token,
        "application/vnd.github+json",
    )?;
    if response.status() != 200 {
        return Err(UpdateError::Http(response.status()));
    }
    let body = response
        .into_string()
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    parse_release(feed, &body, current_arch())
}

/// The latest release, read with the first GitHub sign-in that can see it.
fn latest_release(feed: &Feed, sources: &[TokenSource]) -> Result<(Release, String), UpdateError> {
    let mut last = UpdateError::NoSignIn;
    for source in sources {
        let Some(token) = source() else { continue };
        match fetch_release(feed, &token) {
            Ok(release) => return Ok((release, token)),
            Err(e) if e.try_next_sign_in() => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Download `installer` into `dir` and verify its size and SHA-256. The token
/// goes only to the asset API; the redirect target gets no credentials.
fn download_installer(
    feed: &Feed,
    token: &str,
    installer: &Installer,
    dir: &Path,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, UpdateError> {
    if !feed.is_asset_api_url(&installer.api_url) {
        return Err(UpdateError::BadRelease(format!(
            "{} has an unexpected download address",
            installer.name
        )));
    }
    let agent = agent();
    let mut response = api_get(
        &agent,
        &installer.api_url,
        token,
        "application/octet-stream",
    )?;
    let mut url = installer.api_url.clone();
    let mut hops = 0;
    while (300..400).contains(&response.status()) {
        hops += 1;
        let location = response.header("location").unwrap_or_default();
        let next = url::Url::parse(&url)
            .and_then(|base| base.join(location))
            .ok()
            .filter(|next| feed.is_download_url(next))
            .ok_or_else(|| {
                UpdateError::BadRelease("GitHub redirected the download to an unknown host".into())
            })?;
        if hops > MAX_REDIRECTS {
            return Err(UpdateError::Network("too many redirects".into()));
        }
        url = next.to_string();
        response = match agent.get(&url).call() {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) => return Err(UpdateError::Http(code)),
            Err(ureq::Error::Transport(e)) => return Err(UpdateError::Network(e.to_string())),
        };
    }
    if response.status() != 200 {
        return Err(UpdateError::Http(response.status()));
    }

    fs::create_dir_all(dir)?;
    let final_path = dir.join(&installer.name);
    let part = dir.join(format!("{}.part", installer.name));
    let result = (|| {
        let mut file = File::create(&part)?;
        // One byte more than expected is enough to detect an oversized body.
        let mut reader = response.into_reader().take(installer.size + 1);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut done = 0u64;
        on_progress(0, installer.size);
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| UpdateError::Network(e.to_string()))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            done += n as u64;
            on_progress(done.min(installer.size), installer.size);
        }
        file.sync_all()?;
        if done != installer.size {
            return Err(UpdateError::Integrity(format!(
                "{done} bytes instead of {}",
                installer.size
            )));
        }
        if to_hex(&hasher.finalize()) != installer.sha256 {
            return Err(UpdateError::Integrity("the SHA-256 doesn't match".into()));
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    let _ = fs::remove_file(&final_path);
    fs::rename(&part, &final_path)?;
    Ok(final_path)
}

/// Open the downloaded installer so that nobody can change it, and verify it
/// again. Keep the returned file open until the installer has started.
fn open_verified(path: &Path, installer: &Installer) -> Result<File, UpdateError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options.open(path)?;
    let mut hasher = Sha256::new();
    let size = std::io::copy(&mut file, &mut hasher)?;
    if size != installer.size || to_hex(&hasher.finalize()) != installer.sha256 {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(UpdateError::Integrity(
            "the installer changed after it was downloaded".into(),
        ));
    }
    Ok(file)
}

/// The folder of an installed Clipster. The installer puts `uninstall.exe` next
/// to `clipster.exe`. A development build or a copied exe has none, and an
/// update would not replace it.
fn installed_dir() -> Result<PathBuf, UpdateError> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or(UpdateError::NotInstalled)?;
    if dir.join("uninstall.exe").is_file() {
        Ok(dir.to_path_buf())
    } else {
        Err(UpdateError::NotInstalled)
    }
}

/// Shared update status: one update at a time, and whether Clipster is quitting
/// for the installer.
#[derive(Default)]
pub struct UpdateState {
    busy: AtomicBool,
    restarting: AtomicBool,
}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl UpdateState {
    fn begin(&self) -> Result<BusyGuard<'_>, UpdateError> {
        if self.busy.swap(true, Ordering::SeqCst) {
            Err(UpdateError::Busy)
        } else {
            Ok(BusyGuard(&self.busy))
        }
    }

    /// True once the installer has started and Clipster is quitting for it.
    pub fn restarting(&self) -> bool {
        self.restarting.load(Ordering::SeqCst)
    }
}

/// Install progress, emitted as `update-progress`. `phase` is `download`, then
/// `install` just before Clipster quits.
#[derive(Clone, Serialize)]
pub struct UpdateProgress {
    phase: &'static str,
    downloaded: u64,
    total: u64,
}

/// Ask GitHub whether a release newer than `current` exists.
pub fn check(current: &str) -> Result<UpdateCheck, UpdateError> {
    let current = parse_version(current).ok_or_else(|| {
        UpdateError::BadRelease(format!("this build's version {current} isn't valid"))
    })?;
    let (release, _token) = latest_release(&Feed::github(), &TOKEN_SOURCES)?;
    Ok(summarize(current, &release, installed_dir().is_ok()))
}

/// Download and verify the newest installer, start it, and quit Clipster so it
/// can replace `clipster.exe`. The installer starts Clipster again.
pub fn install(app: &AppHandle) -> Result<(), UpdateError> {
    let state = app.state::<UpdateState>();
    let _busy = state.begin()?;
    installed_dir()?;
    let current_text = app.package_info().version.to_string();
    let current = parse_version(&current_text).ok_or_else(|| {
        UpdateError::BadRelease(format!("this build's version {current_text} isn't valid"))
    })?;
    let feed = Feed::github();
    let (release, token) = latest_release(&feed, &TOKEN_SOURCES)?;
    if release.version <= current {
        return Err(UpdateError::UpToDate);
    }
    let installer = release.installer.map_err(UpdateError::BadRelease)?;

    let dir = std::env::temp_dir().join("clipster-update");
    // Earlier downloads are no longer needed.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let mut last_emit: Option<Instant> = None;
    let path = download_installer(&feed, &token, &installer, &dir, &mut |done, total| {
        if done >= total || last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
            last_emit = Some(Instant::now());
            let _ = app.emit(
                "update-progress",
                UpdateProgress {
                    phase: "download",
                    downloaded: done,
                    total,
                },
            );
        }
    })?;

    let verified = open_verified(&path, &installer)?;
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            phase: "install",
            downloaded: installer.size,
            total: installer.size,
        },
    );
    Command::new(&path)
        .args(INSTALLER_ARGS)
        .current_dir(&dir)
        .spawn()
        .map_err(|e| UpdateError::Io(format!("the installer didn't start ({e})")))?;
    drop(verified);

    state.restarting.store(true, Ordering::SeqCst);
    // Quit at once, so Clipster exits normally before the installer gets to
    // stop it. The installer stops it anyway if it is still running.
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    const X64_DIGEST: &str = "b2ba8f54800adfe1c7ffed844256900c1d8e58c23d6daf52d942fc7f1b4e8cb8";

    fn release_json(tag: &str, assets: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"{RELEASES_URL}/tag/{tag}","draft":false,"prerelease":false,"assets":[{assets}]}}"#
        )
    }

    fn asset_json(name: &str, size: u64, id: u64, digest: Option<&str>) -> String {
        let digest = digest.map_or("null".to_string(), |d| format!("\"{d}\""));
        format!(
            r#"{{"name":"{name}","size":{size},"url":"{API_BASE}/releases/assets/{id}","digest":{digest}}}"#
        )
    }

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(parse_version("0.5.0"), Some(Version(0, 5, 0)));
        assert_eq!(parse_version("v1.12.3"), Some(Version(1, 12, 3)));
        for bad in ["", "1.2", "1.2.3.4", "1.2.3-beta", "v1.x.3", "latest"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version(0, 5, 1).to_string(), "0.5.1");
        assert_eq!(
            installer_name(Version(0, 6, 0), "arm64"),
            "clipster_0.6.0_arm64-setup.exe"
        );
    }

    #[test]
    fn parses_the_release_for_this_processor() {
        let body = release_json(
            "v0.6.0",
            &[
                asset_json(
                    "clipster_0.6.0_arm64-setup.exe",
                    10,
                    1,
                    Some(&format!("sha256:{}", "a".repeat(64))),
                ),
                asset_json(
                    "clipster_0.6.0_x64-setup.exe",
                    4939664,
                    2,
                    Some(&format!("sha256:{}", X64_DIGEST.to_uppercase())),
                ),
            ]
            .join(","),
        );
        let release = parse_release(&Feed::github(), &body, Some("x64")).unwrap();
        assert_eq!(release.version, Version(0, 6, 0));
        assert_eq!(release.page_url, format!("{RELEASES_URL}/tag/v0.6.0"));
        assert_eq!(
            release.installer,
            Ok(Installer {
                name: "clipster_0.6.0_x64-setup.exe".into(),
                size: 4939664,
                sha256: X64_DIGEST.into(),
                api_url: format!("{API_BASE}/releases/assets/2"),
            })
        );
    }

    #[test]
    fn rejects_unusable_releases() {
        let feed = Feed::github();
        let draft = release_json("v0.6.0", "").replace("\"draft\":false", "\"draft\":true");
        let pre = release_json("v0.6.0", "").replace("\"prerelease\":false", "\"prerelease\":true");
        for body in [draft, pre, release_json("nightly", ""), "<html>".into()] {
            assert!(matches!(
                parse_release(&feed, &body, Some("x64")),
                Err(UpdateError::BadRelease(_))
            ));
        }
    }

    #[test]
    fn an_installer_needs_a_digest_and_the_api_address() {
        let feed = Feed::github();
        let name = "clipster_0.6.0_x64-setup.exe";
        let cases = [
            (release_json("v0.6.0", ""), "has no"),
            (
                release_json("v0.6.0", &asset_json(name, 5, 1, None)),
                "no SHA-256",
            ),
            (
                release_json("v0.6.0", &asset_json(name, 5, 1, Some("md5:abc"))),
                "no SHA-256",
            ),
            (
                release_json(
                    "v0.6.0",
                    &asset_json(name, 0, 1, Some(&format!("sha256:{X64_DIGEST}"))),
                ),
                "empty",
            ),
            (
                release_json(
                    "v0.6.0",
                    &asset_json(name, 5, 1, Some(&format!("sha256:{X64_DIGEST}"))),
                )
                .replace(API_BASE, "https://evil.example/repos/x"),
                "unexpected download address",
            ),
        ];
        for (body, expected) in cases {
            let why = parse_release(&feed, &body, Some("x64"))
                .unwrap()
                .installer
                .unwrap_err();
            assert!(why.contains(expected), "{why}");
        }
        let release = parse_release(&feed, &release_json("v0.6.0", ""), None).unwrap();
        assert!(release.installer.unwrap_err().contains("processor"));
    }

    #[test]
    fn a_foreign_release_page_falls_back_to_the_releases_list() {
        let body = release_json("v0.6.0", "").replace(RELEASES_URL, "https://evil.example");
        let release = parse_release(&Feed::github(), &body, Some("x64")).unwrap();
        assert_eq!(release.page_url, RELEASES_URL);
    }

    #[test]
    fn summarizes_the_check_for_the_settings_dialog() {
        let installer = Installer {
            name: "clipster_0.6.0_x64-setup.exe".into(),
            size: 1,
            sha256: X64_DIGEST.into(),
            api_url: format!("{API_BASE}/releases/assets/2"),
        };
        let release = |installer: Result<Installer, String>| Release {
            version: Version(0, 6, 0),
            page_url: RELEASES_URL.into(),
            installer,
        };

        let newer = summarize(Version(0, 5, 0), &release(Ok(installer.clone())), true);
        assert!(newer.update_available && newer.can_install);
        assert_eq!(newer.install_blocker, None);
        assert_eq!(
            (
                newer.current_version.as_str(),
                newer.latest_version.as_str()
            ),
            ("0.5.0", "0.6.0")
        );

        let same = summarize(Version(0, 6, 0), &release(Err("x".into())), false);
        assert!(!same.update_available && !same.can_install);
        assert_eq!(same.install_blocker, None);

        let newer_local = summarize(Version(0, 7, 0), &release(Ok(installer.clone())), true);
        assert!(!newer_local.update_available && !newer_local.can_install);

        let dev_build = summarize(Version(0, 5, 0), &release(Ok(installer)), false);
        assert!(dev_build.update_available && !dev_build.can_install);
        assert_eq!(
            dev_build.install_blocker,
            Some(UpdateError::NotInstalled.to_string())
        );

        let no_digest = summarize(Version(0, 5, 0), &release(Err("no digest".into())), true);
        assert!(!no_digest.can_install);
        assert!(no_digest
            .install_blocker
            .unwrap()
            .contains("because no digest"));
    }

    #[test]
    fn maps_github_errors() {
        assert_eq!(status_error(401, false, false), UpdateError::SignInRejected);
        assert_eq!(status_error(403, true, false), UpdateError::SsoRequired);
        assert_eq!(status_error(403, false, true), UpdateError::RateLimited);
        assert_eq!(status_error(429, false, false), UpdateError::RateLimited);
        assert_eq!(status_error(403, false, false), UpdateError::NoAccess);
        assert_eq!(status_error(404, false, false), UpdateError::NoAccess);
        assert_eq!(status_error(502, false, false), UpdateError::Http(502));
        assert!(UpdateError::SsoRequired.try_next_sign_in());
        assert!(!UpdateError::RateLimited.try_next_sign_in());
    }

    #[test]
    fn reads_tokens_from_helper_output() {
        assert_eq!(parse_gh_token("gho_abc\r\n"), Some("gho_abc".into()));
        assert_eq!(parse_gh_token("  \n"), None);
        assert_eq!(parse_gh_token("no token here"), None);
        let fill = "protocol=https\nhost=github.com\nusername=me\npassword=gho_xyz\n";
        assert_eq!(parse_credential(fill), Some("gho_xyz".into()));
        assert_eq!(parse_credential("protocol=https\nhost=github.com\n"), None);
        assert_eq!(parse_credential("password=\n"), None);
    }

    #[test]
    fn only_one_update_at_a_time() {
        let state = UpdateState::default();
        let first = state.begin().unwrap();
        assert_eq!(state.begin().err(), Some(UpdateError::Busy));
        drop(first);
        assert!(state.begin().is_ok());
        assert!(!state.restarting());
    }

    #[test]
    fn download_hosts_are_limited_to_github_storage() {
        let feed = Feed::github();
        let ok = |u: &str| feed.is_download_url(&url::Url::parse(u).unwrap());
        assert!(ok(
            "https://release-assets.githubusercontent.com/github-production-release-asset/1?sig=x"
        ));
        assert!(ok("https://objects.githubusercontent.com/x"));
        assert!(!ok("http://objects.githubusercontent.com/x"));
        assert!(!ok("https://objects.githubusercontent.com:8443/x"));
        assert!(!ok("https://objects.githubusercontent.com.evil.example/x"));
        assert!(!ok(
            "https://api.github.com/repos/eapolinario/clipster/releases/assets/1"
        ));
        assert!(feed.is_asset_api_url(&format!("{API_BASE}/releases/assets/123")));
        assert!(!feed.is_asset_api_url(&format!("{API_BASE}/releases/assets/")));
        assert!(!feed.is_asset_api_url(&format!("{API_BASE}/releases/assets/1/../../x")));
    }

    // ---- Loopback HTTP server for the download tests ------------------------

    #[derive(Debug, Clone)]
    struct Seen {
        path: String,
        authorization: Option<String>,
    }

    /// Serves each request with `respond(path, authorization, origin)`, which
    /// returns the full HTTP response, and records what it saw.
    fn serve(
        respond: impl Fn(&str, Option<&str>, &str) -> Vec<u8> + Send + 'static,
    ) -> (Feed, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, server_origin) = (seen.clone(), origin.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(stream, &respond, &server_origin, &log);
            }
        });
        let feed = Feed {
            api_base: format!("{origin}repos/eapolinario/clipster"),
            test_origin: Some(origin),
        };
        (feed, seen)
    }

    fn handle(
        mut stream: TcpStream,
        respond: &impl Fn(&str, Option<&str>, &str) -> Vec<u8>,
        origin: &str,
        log: &Mutex<Vec<Seen>>,
    ) {
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let mut authorization = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("authorization") {
                    authorization = Some(value.trim().to_string());
                }
            }
        }
        log.lock().unwrap().push(Seen {
            path: path.clone(),
            authorization: authorization.clone(),
        });
        let _ = stream.write_all(&respond(&path, authorization.as_deref(), origin));
    }

    fn http(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        to_hex(&Sha256::digest(bytes))
    }

    fn installer_for(feed: &Feed, payload: &[u8]) -> Installer {
        Installer {
            name: "clipster_0.6.0_x64-setup.exe".into(),
            size: payload.len() as u64,
            sha256: sha256_hex(payload),
            api_url: format!("{}/releases/assets/7", feed.api_base),
        }
    }

    /// The asset API redirects to `/blob`, which serves `blob`.
    fn redirecting_server(blob: Vec<u8>) -> (Feed, Arc<Mutex<Vec<Seen>>>) {
        serve(move |path, _, origin| match path {
            "/repos/eapolinario/clipster/releases/assets/7" => http(
                "302 Found",
                &format!("Location: {origin}blob?sig=1\r\n"),
                b"",
            ),
            "/blob?sig=1" => http("200 OK", "", &blob),
            _ => http("404 Not Found", "", b""),
        })
    }

    #[test]
    fn downloads_and_verifies_without_leaking_the_token() {
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (feed, seen) = redirecting_server(payload.clone());
        let installer = installer_for(&feed, &payload);
        let dir = tempfile::tempdir().unwrap();
        let mut progress = Vec::new();

        let path = download_installer(
            &feed,
            "secret-token",
            &installer,
            dir.path(),
            &mut |d, t| progress.push((d, t)),
        )
        .unwrap();

        assert_eq!(path, dir.path().join("clipster_0.6.0_x64-setup.exe"));
        assert_eq!(fs::read(&path).unwrap(), payload);
        assert!(!dir
            .path()
            .join("clipster_0.6.0_x64-setup.exe.part")
            .exists());
        assert_eq!(progress.first(), Some(&(0, payload.len() as u64)));
        assert_eq!(
            progress.last(),
            Some(&(payload.len() as u64, payload.len() as u64))
        );
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0].authorization.as_deref(),
            Some("Bearer secret-token")
        );
        assert_eq!(seen[1].path, "/blob?sig=1");
        assert_eq!(
            seen[1].authorization, None,
            "the token must not follow the redirect"
        );

        let file = open_verified(&path, &installer).unwrap();
        // While Clipster holds it, the verified installer can't be changed.
        #[cfg(windows)]
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(file);
        fs::write(&path, b"tampered").unwrap();
        assert!(matches!(
            open_verified(&path, &installer),
            Err(UpdateError::Integrity(_))
        ));
        assert!(!path.exists(), "a changed installer is deleted");
    }

    #[test]
    fn a_wrong_checksum_or_size_deletes_the_download() {
        let payload = b"real installer".to_vec();
        for served in [
            b"fake installer".to_vec(),
            b"real installer and more".to_vec(),
            b"real".to_vec(),
        ] {
            let (feed, _) = redirecting_server(served);
            let installer = installer_for(&feed, &payload);
            let dir = tempfile::tempdir().unwrap();
            let result = download_installer(&feed, "t", &installer, dir.path(), &mut |_, _| {});
            assert!(
                matches!(result, Err(UpdateError::Integrity(_))),
                "{result:?}"
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn refuses_a_redirect_to_another_host() {
        let (feed, seen) = serve(|_, _, _| {
            http(
                "302 Found",
                "Location: https://evil.example/installer.exe\r\n",
                b"",
            )
        });
        let installer = installer_for(&feed, b"x");
        let dir = tempfile::tempdir().unwrap();
        let result = download_installer(&feed, "t", &installer, dir.path(), &mut |_, _| {});
        assert!(
            matches!(result, Err(UpdateError::BadRelease(_))),
            "{result:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(fs::read_dir(dir.path()).map(|d| d.count()).unwrap_or(0), 0);
    }

    #[test]
    fn falls_back_to_the_next_sign_in_that_github_accepts() {
        let release = release_json("v0.6.0", "");
        let (feed, seen) = serve(move |_, authorization, _| match authorization {
            Some("Bearer good") => http("200 OK", "", release.as_bytes()),
            Some("Bearer sso") => http(
                "403 Forbidden",
                "X-GitHub-SSO: required; url=https://github.com/orgs/example/sso\r\n",
                b"",
            ),
            Some("Bearer broken") => http("500 Internal Server Error", "", b""),
            _ => http("401 Unauthorized", "", b""),
        });

        let (release, token) = latest_release(
            &feed,
            &[|| None, || Some("sso".into()), || Some("good".into())],
        )
        .unwrap();
        assert_eq!(
            (release.version, token.as_str()),
            (Version(0, 6, 0), "good")
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "a missing sign-in makes no request"
        );

        assert_eq!(
            latest_release(&feed, &[|| Some("bad".into())]).unwrap_err(),
            UpdateError::SignInRejected
        );
        assert_eq!(
            latest_release(&feed, &[|| Some("bad".into()), || Some("sso".into())]).unwrap_err(),
            UpdateError::SsoRequired,
            "reports the last sign-in's problem"
        );
        assert_eq!(
            latest_release(&feed, &[|| Some("broken".into()), || Some("good".into())]).unwrap_err(),
            UpdateError::Http(500),
            "a GitHub failure is not a sign-in problem, so it stops"
        );
        assert_eq!(
            latest_release(&feed, &[|| None]).unwrap_err(),
            UpdateError::NoSignIn
        );
    }

    /// The installer must start while `open_verified` keeps it locked against
    /// writes; this runs a copy of a Windows tool the same way.
    #[cfg(windows)]
    #[test]
    fn a_locked_verified_installer_can_still_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.exe");
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        fs::copy(Path::new(&windir).join(r"System32\whoami.exe"), &path).unwrap();
        let bytes = fs::read(&path).unwrap();
        let installer = Installer {
            name: "tool.exe".into(),
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            api_url: String::new(),
        };
        let verified = open_verified(&path, &installer).unwrap();
        let status = Command::new(&path)
            .stdout(Stdio::null())
            .current_dir(dir.path())
            .status()
            .expect("start the locked, verified executable");
        assert!(status.success());
        drop(verified);
    }

    /// Live: reads the real latest release and downloads its installer for this
    /// processor into a temporary folder, with the same checks as an update.
    /// Needs a GitHub sign-in that can see eapolinario/clipster.
    #[test]
    #[ignore]
    fn live_github_release_downloads_and_verifies() {
        let feed = Feed::github();
        let (release, token) =
            latest_release(&feed, &TOKEN_SOURCES).expect("read the latest release");
        let installer = release.installer.expect("an installer for this processor");
        let dir = tempfile::tempdir().unwrap();
        let path = download_installer(&feed, &token, &installer, dir.path(), &mut |_, _| {})
            .expect("download and verify");
        drop(open_verified(&path, &installer).expect("verify again"));
        println!(
            "verified {} ({} bytes) from {}",
            installer.name, installer.size, release.page_url
        );
    }
}
