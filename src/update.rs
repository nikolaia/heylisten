//! In-app update checks for the menu bar app: GitHub Releases (stable or Nightly),
//! install-method detection, and applying a direct zip upgrade. Meeting data never
//! leaves the machine; this only talks to GitHub when checking or downloading an update
//! (see docs/adr/0004).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::{self, Config};

pub const REPO: &str = "nikolaia/heylisten";
const API: &str = "https://api.github.com";
const ZIP: &str = "heyListen-macos-arm64.zip";
const SUMS: &str = "SHA256SUMS";
const USER_AGENT: &str = concat!("heyListen/", env!("CARGO_PKG_VERSION"), " (+https://github.com/nikolaia/heylisten)");
/// How often the tray auto-checks when `update_check` is on.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Where this copy of heyListen came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Homebrew,
    Direct,
    Dev,
}

impl InstallMethod {
    pub fn label(self) -> &'static str {
        match self {
            InstallMethod::Homebrew => "Homebrew",
            InstallMethod::Direct => "Direct download",
            InstallMethod::Dev => "Development build",
        }
    }
}

/// Which Homebrew cask owns this install (`nikolaia/tap/heylisten` or `…/heylisten@nightly`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrewCask {
    Stable,
    Nightly,
}

impl BrewCask {
    pub fn token(self) -> &'static str {
        match self {
            BrewCask::Stable => "heylisten",
            BrewCask::Nightly => "heylisten@nightly",
        }
    }

    pub fn channel(self) -> Channel {
        match self {
            BrewCask::Stable => Channel::Stable,
            BrewCask::Nightly => Channel::Nightly,
        }
    }

    /// Shell command to upgrade this cask in place (Nightly needs `--greedy` because version stays `nightly`).
    pub fn upgrade_command(self) -> &'static str {
        match self {
            BrewCask::Stable => "brew upgrade --cask heylisten",
            BrewCask::Nightly => "brew upgrade --cask --greedy heylisten@nightly",
        }
    }

    pub fn upgrade_args(self) -> &'static [&'static str] {
        match self {
            BrewCask::Stable => &["upgrade", "--cask", "heylisten"],
            BrewCask::Nightly => &["upgrade", "--cask", "--greedy", "heylisten@nightly"],
        }
    }

    /// Switch from the other cask to this one (they `conflicts_with` each other).
    pub fn switch_from_command(self) -> String {
        match self {
            BrewCask::Stable => {
                "brew uninstall --cask heylisten@nightly && brew install --cask nikolaia/tap/heylisten".into()
            }
            BrewCask::Nightly => {
                "brew uninstall --cask heylisten && brew install --cask nikolaia/tap/heylisten@nightly".into()
            }
        }
    }
}

/// Which GitHub release stream to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Stable,
    Nightly,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Channel::Stable => "Stable",
            Channel::Nightly => "Nightly",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Nightly => "nightly",
        }
    }
}

/// A newer build the tray can offer.
#[derive(Debug, Clone)]
pub struct Available {
    pub channel: Channel,
    /// Tag (`v0.1.5`) or the nightly commit SHA.
    pub id: String,
    /// Short line for the menu / dialog title.
    pub title: String,
    /// Release notes body (may be long; UI truncates).
    pub notes: String,
    pub html_url: String,
    pub zip_url: String,
    pub sums_url: String,
    /// Peeled commit for Nightly; `None` on Stable.
    pub commit: Option<String>,
}

/// Last check result kept under the data dir (not the user-edited config).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct StateFile {
    last_check_unix: u64,
    /// Cached offer so the menu can show it without waiting for the network.
    available: Option<CachedOffer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedOffer {
    channel: Channel,
    id: String,
    title: String,
    notes: String,
    html_url: String,
    zip_url: String,
    sums_url: String,
    commit: Option<String>,
}

impl From<&Available> for CachedOffer {
    fn from(a: &Available) -> Self {
        CachedOffer {
            channel: a.channel,
            id: a.id.clone(),
            title: a.title.clone(),
            notes: a.notes.clone(),
            html_url: a.html_url.clone(),
            zip_url: a.zip_url.clone(),
            sums_url: a.sums_url.clone(),
            commit: a.commit.clone(),
        }
    }
}

impl From<CachedOffer> for Available {
    fn from(c: CachedOffer) -> Self {
        Available {
            channel: c.channel,
            id: c.id,
            title: c.title,
            notes: c.notes,
            html_url: c.html_url,
            zip_url: c.zip_url,
            sums_url: c.sums_url,
            commit: c.commit,
        }
    }
}

/// Version / commit / channel / method for About.
#[derive(Debug, Clone)]
pub struct AboutInfo {
    pub version: String,
    pub commit: String,
    pub commit_short: String,
    pub channel: Channel,
    pub method: InstallMethod,
}

pub fn about_info(config: &Config) -> AboutInfo {
    let commit = git_sha().to_string();
    let commit_short = short_sha(&commit);
    AboutInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit,
        commit_short,
        channel: config.update_channel,
        method: detect_install_method(),
    }
}

/// Git commit embedded at build time (`HEYLISTEN_GIT_SHA`), or `"unknown"`.
pub fn git_sha() -> &'static str {
    option_env!("HEYLISTEN_GIT_SHA").unwrap_or("unknown")
}

pub fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Resolves the `.app` bundle that contains `exe`, if any.
pub fn app_bundle(exe: &Path) -> Option<PathBuf> {
    let mut cur = exe.to_path_buf();
    loop {
        if cur.extension().is_some_and(|e| e == "app") {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// How this binary was installed. Path heuristics first; `brew` only to confirm a cask.
pub fn detect_install_method() -> InstallMethod {
    if detect_brew_cask().is_some() {
        return InstallMethod::Homebrew;
    }
    detect_install_method_for(
        std::env::current_exe().ok().as_deref(),
        None,
        false,
    )
}

/// Which cask is installed, if this looks like a Homebrew install.
pub fn detect_brew_cask() -> Option<BrewCask> {
    detect_brew_cask_for(
        std::env::current_exe().ok().as_deref(),
        brew_caskroom(BrewCask::Nightly).as_deref(),
        brew_caskroom(BrewCask::Stable).as_deref(),
        brew_lists(BrewCask::Nightly),
        brew_lists(BrewCask::Stable),
    )
}

fn detect_install_method_for(
    exe: Option<&Path>,
    caskroom: Option<&Path>,
    brew_lists: bool,
) -> InstallMethod {
    let Some(exe) = exe else {
        return InstallMethod::Direct;
    };
    let path = exe.to_string_lossy();
    if path.contains("/target/") && (path.contains("/debug/") || path.contains("/release/")) {
        return InstallMethod::Dev;
    }
    if caskroom_token_in_path(&path).is_some() {
        return InstallMethod::Homebrew;
    }
    if let Some(app) = app_bundle(exe) {
        let app_s = app.to_string_lossy();
        if caskroom_token_in_path(&app_s).is_some() {
            return InstallMethod::Homebrew;
        }
        // Brew often places the runnable app in /Applications while keeping Caskroom metadata.
        // `caskroom` is already `Some` only when that directory exists (see brew_caskroom).
        if caskroom.is_some() && brew_lists {
            return InstallMethod::Homebrew;
        }
    } else if caskroom.is_some() && brew_lists {
        return InstallMethod::Homebrew;
    }
    InstallMethod::Direct
}

fn detect_brew_cask_for(
    exe: Option<&Path>,
    nightly_caskroom: Option<&Path>,
    stable_caskroom: Option<&Path>,
    brew_lists_nightly: bool,
    brew_lists_stable: bool,
) -> Option<BrewCask> {
    if let Some(exe) = exe {
        let path = exe.to_string_lossy();
        if let Some(cask) = caskroom_token_in_path(&path) {
            return Some(cask);
        }
        if let Some(app) = app_bundle(exe) {
            if let Some(cask) = caskroom_token_in_path(&app.to_string_lossy()) {
                return Some(cask);
            }
        }
    }
    // Prefer Nightly when both somehow exist (they conflict_with, so this is defensive).
    if nightly_caskroom.is_some() && brew_lists_nightly {
        return Some(BrewCask::Nightly);
    }
    if stable_caskroom.is_some() && brew_lists_stable {
        return Some(BrewCask::Stable);
    }
    if brew_lists_nightly {
        return Some(BrewCask::Nightly);
    }
    if brew_lists_stable {
        return Some(BrewCask::Stable);
    }
    None
}

/// `/Caskroom/heylisten@nightly/` or `/Caskroom/heylisten/<ver>/` (not a prefix of the other).
fn caskroom_token_in_path(path: &str) -> Option<BrewCask> {
    if path.contains("/Caskroom/heylisten@nightly/") {
        return Some(BrewCask::Nightly);
    }
    if path.contains("/Caskroom/heylisten/") {
        return Some(BrewCask::Stable);
    }
    None
}

fn brew_caskroom(cask: BrewCask) -> Option<PathBuf> {
    let prefix = brew_prefix()?;
    let dir = prefix.join("Caskroom").join(cask.token());
    dir.is_dir().then_some(dir)
}

fn brew_prefix() -> Option<PathBuf> {
    for candidate in ["/opt/homebrew", "/usr/local"] {
        let p = PathBuf::from(candidate);
        if p.join("bin").join("brew").is_file() {
            return Some(p);
        }
    }
    let out = Command::new("brew").arg("--prefix").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let p = PathBuf::from(s.trim());
    p.exists().then_some(p)
}

fn brew_lists(cask: BrewCask) -> bool {
    Command::new("brew")
        .args(["list", "--cask", cask.token()])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Whether enough time has passed since the last successful check.
pub fn due_for_check(now: SystemTime) -> bool {
    let state = load_state();
    let last = UNIX_EPOCH + Duration::from_secs(state.last_check_unix);
    now.duration_since(last).unwrap_or(CHECK_EVERY) >= CHECK_EVERY
}

/// Cached offer from the last check, if still relevant for this config.
pub fn cached_available(config: &Config) -> Option<Available> {
    let state = load_state();
    let offer = Available::from(state.available?);
    if offer.channel != config.update_channel {
        return None;
    }
    if is_skipped(config, &offer.id) {
        return None;
    }
    if !is_newer(config, &offer) {
        return None;
    }
    Some(offer)
}

/// Queries GitHub Releases for the configured channel. Updates the on-disk cache.
pub fn check(config: &Config) -> Result<Option<Available>> {
    let offer = match config.update_channel {
        Channel::Stable => check_stable()?,
        Channel::Nightly => check_nightly()?,
    };
    let mut state = load_state();
    state.last_check_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    state.available = offer.as_ref().map(CachedOffer::from);
    save_state(&state)?;
    Ok(offer.filter(|a| !is_skipped(config, &a.id)).filter(|a| is_newer(config, a)))
}

fn is_skipped(config: &Config, id: &str) -> bool {
    config.update_skip.as_deref() == Some(id)
}

fn is_newer(config: &Config, offer: &Available) -> bool {
    match offer.channel {
        Channel::Stable => {
            let remote = offer.id.strip_prefix('v').unwrap_or(&offer.id);
            version_greater(remote, env!("CARGO_PKG_VERSION"))
        }
        Channel::Nightly => {
            let Some(remote) = offer.commit.as_deref().or(Some(offer.id.as_str())) else {
                return false;
            };
            let ours = git_sha();
            if ours == "unknown" {
                // Dev / unmarked builds: treat any nightly tip as newer so Check now still works.
                return true;
            }
            !sha_equal(ours, remote) && config.update_channel == Channel::Nightly
        }
    }
}

fn sha_equal(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

/// True if `remote` is a greater semver than `local` (digits only, ignore suffixes).
pub fn version_greater(remote: &str, local: &str) -> bool {
    parse_version(remote) > parse_version(local)
}

fn parse_version(s: &str) -> (u64, u64, u64) {
    let mut parts = s.trim().trim_start_matches('v').split('.');
    let mut num = || {
        parts
            .next()
            .unwrap_or("0")
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0)
    };
    (num(), num(), num())
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: String,
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GhRef {
    object: GhObject,
}

#[derive(Debug, Deserialize)]
struct GhObject {
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Deserialize)]
struct GhTag {
    object: GhObject,
}

fn check_stable() -> Result<Option<Available>> {
    let release: GhRelease = api_get(&format!("{API}/repos/{REPO}/releases/latest"))?;
    if release.prerelease_like() {
        return Ok(None);
    }
    let (zip_url, sums_url) = asset_urls(&release)?;
    Ok(Some(Available {
        channel: Channel::Stable,
        id: release.tag_name.clone(),
        title: release.name.unwrap_or_else(|| release.tag_name.clone()),
        notes: release.body.unwrap_or_default(),
        html_url: release.html_url,
        zip_url,
        sums_url,
        commit: None,
    }))
}

fn check_nightly() -> Result<Option<Available>> {
    let release: GhRelease = api_get(&format!("{API}/repos/{REPO}/releases/tags/nightly"))?;
    let commit = peel_tag_commit("nightly").or_else(|| commit_from_notes(release.body.as_deref()));
    let (zip_url, sums_url) = asset_urls(&release)?;
    let id = commit.clone().unwrap_or_else(|| "nightly".into());
    Ok(Some(Available {
        channel: Channel::Nightly,
        id,
        title: release.name.unwrap_or_else(|| "Nightly".into()),
        notes: release.body.unwrap_or_default(),
        html_url: release.html_url,
        zip_url,
        sums_url,
        commit,
    }))
}

impl GhRelease {
    fn prerelease_like(&self) -> bool {
        self.tag_name.eq_ignore_ascii_case("nightly")
    }
}

fn asset_urls(release: &GhRelease) -> Result<(String, String)> {
    let zip = release
        .assets
        .iter()
        .find(|a| a.name == ZIP)
        .with_context(|| format!("release {} has no {ZIP}", release.tag_name))?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == SUMS)
        .with_context(|| format!("release {} has no {SUMS}", release.tag_name))?;
    Ok((zip.browser_download_url.clone(), sums.browser_download_url.clone()))
}

fn peel_tag_commit(tag: &str) -> Option<String> {
    let r: GhRef = api_get(&format!("{API}/repos/{REPO}/git/ref/tags/{tag}")).ok()?;
    if r.object.kind == "commit" {
        return Some(r.object.sha);
    }
    if r.object.kind == "tag" {
        let t: GhTag = api_get(&format!("{API}/repos/{REPO}/git/tags/{}", r.object.sha)).ok()?;
        if t.object.kind == "commit" {
            return Some(t.object.sha);
        }
    }
    None
}

/// `Nightly build of \`abc123…\`` from the workflow's notes.
fn commit_from_notes(body: Option<&str>) -> Option<String> {
    let body = body?;
    let key = "Nightly build of `";
    let start = body.find(key)? + key.len();
    let rest = &body[start..];
    let end = rest.find('`')?;
    let sha = rest[..end].trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

fn api_get<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .https_only(true)
        .build()
        .into();
    let mut response = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("can't reach {url}"))?;
    let body = response.body_mut().read_to_string().with_context(|| format!("bad body from {url}"))?;
    serde_json::from_str(&body).with_context(|| format!("unexpected JSON from {url}"))
}

/// Downloads, verifies and replaces the app, then returns the path to open.
/// Caller must ensure nothing is recording. Homebrew installs never use this — they upgrade via brew.
pub fn apply_direct(offer: &Available, app: &Path, progress: impl FnMut(u64, u64)) -> Result<PathBuf> {
    if detect_install_method() == InstallMethod::Homebrew {
        bail!("this copy was installed with Homebrew; use brew upgrade, not a zip replace");
    }
    let dir = config::data_dir().join("updates");
    fs::create_dir_all(&dir)?;
    let zip_path = dir.join(ZIP);
    let sums_path = dir.join(SUMS);

    download_file(&offer.sums_url, &sums_path)?;
    let expected = checksum_for_zip(&fs::read_to_string(&sums_path)?)?;
    download_and_verify(&offer.zip_url, &expected, &zip_path, progress)?;

    let staging = dir.join("staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let status = Command::new("ditto")
        .args(["-x", "-k"])
        .arg(&zip_path)
        .arg(&staging)
        .status()
        .context("couldn't unzip the update (ditto)")?;
    if !status.success() {
        bail!("couldn't unzip the update");
    }
    let new_app = find_app(&staging).context("update zip didn't contain heyListen.app")?;
    // Replace the installed bundle in place.
    if app.exists() {
        let status = Command::new("ditto").arg(&new_app).arg(app).status().context("couldn't replace heyListen.app")?;
        if !status.success() {
            bail!("couldn't replace {}", app.display());
        }
    } else {
        fs::create_dir_all(app.parent().unwrap_or_else(|| Path::new("/")))?;
        let status = Command::new("ditto").arg(&new_app).arg(app).status()?;
        if !status.success() {
            bail!("couldn't install {}", app.display());
        }
    }
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_file(&zip_path);
    Ok(app.to_path_buf())
}

fn find_app(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("heyListen.app");
    if direct.is_dir() {
        return Some(direct);
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "app") {
            return Some(p);
        }
    }
    None
}

fn download_file(url: &str, dest: &Path) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(None).https_only(true).build().into();
    let mut response = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .with_context(|| format!("can't download {url}"))?;
    let mut body = response.body_mut().with_config().limit(u64::MAX).reader();
    let mut file = fs::File::create(dest)?;
    std::io::copy(&mut body, &mut file)?;
    Ok(())
}

fn download_and_verify(url: &str, sha256: &str, dest: &Path, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    use sha2::{Digest, Sha256};

    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(None).https_only(true).build().into();
    let mut response = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .with_context(|| format!("can't download {url}"))?;
    let total = response.body().content_length().unwrap_or(0);
    let mut body = response.body_mut().with_config().limit(u64::MAX).reader();
    let mut file = fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut have = 0u64;
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        have += n as u64;
        progress(have, total.max(have));
    }
    let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != sha256 {
        let _ = fs::remove_file(dest);
        bail!("{url} downloaded with the wrong checksum ({got}); it was deleted, try again");
    }
    Ok(())
}

/// Parses the zip's hex digest from a `SHA256SUMS` file (`shasum -a 256` format).
pub fn checksum_for_zip(sums: &str) -> Result<String> {
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("").trim_start_matches('*');
        if name.ends_with(ZIP) || name == ZIP {
            if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Ok(hash.to_ascii_lowercase());
            }
            bail!("bad checksum line for {ZIP}");
        }
    }
    bail!("{SUMS} has no entry for {ZIP}")
}

fn state_path() -> PathBuf {
    config::data_dir().join("update-state.json")
}

fn load_state() -> StateFile {
    fs::read_to_string(state_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(state: &StateFile) -> Result<()> {
    fs::create_dir_all(config::data_dir())?;
    fs::write(state_path(), serde_json::to_string_pretty(state)?)?;
    Ok(())
}

/// Short notes for a dialog (first ~12 non-empty lines, capped).
pub fn truncate_notes(notes: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for line in notes.lines().filter(|l| !l.trim().is_empty()).take(12) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line.trim_end());
        if out.len() >= max_chars {
            out.truncate(max_chars);
            out.push('…');
            return out;
        }
    }
    if out.is_empty() {
        "A newer heyListen is available.".into()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_greater_orders_semver() {
        assert!(version_greater("0.1.5", "0.1.4"));
        assert!(version_greater("v0.2.0", "0.1.9"));
        assert!(!version_greater("0.1.4", "0.1.4"));
        assert!(!version_greater("0.1.3", "0.1.4"));
    }

    #[test]
    fn sha_equal_allows_prefix() {
        assert!(sha_equal("abcdef0", "abcdef012345"));
        assert!(sha_equal("ABCDEF0", "abcdef0"));
        assert!(!sha_equal("deadbeef", "abcdef0"));
    }

    #[test]
    fn checksum_for_zip_parses_shasum() {
        let sums = "\
aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899  heyListen-macos-arm64.zip\n";
        assert_eq!(
            checksum_for_zip(sums).unwrap(),
            "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
        );
    }

    #[test]
    fn commit_from_notes_reads_workflow_body() {
        let body = "Nightly build of `abc123def456` (2026-12-01 01:00 UTC).\n\n### Changes\n- hi\n";
        assert_eq!(commit_from_notes(Some(body)).as_deref(), Some("abc123def456"));
    }

    #[test]
    fn detect_caskroom_path_as_homebrew() {
        let exe = Path::new("/opt/homebrew/Caskroom/heylisten/0.1.4/heyListen.app/Contents/MacOS/heylisten-tray");
        assert_eq!(detect_install_method_for(Some(exe), None, false), InstallMethod::Homebrew);
        assert_eq!(
            detect_brew_cask_for(Some(exe), None, None, false, false),
            Some(BrewCask::Stable)
        );
    }

    #[test]
    fn detect_nightly_caskroom_path() {
        let exe = Path::new(
            "/opt/homebrew/Caskroom/heylisten@nightly/nightly/heyListen.app/Contents/MacOS/heylisten-tray",
        );
        assert_eq!(detect_install_method_for(Some(exe), None, false), InstallMethod::Homebrew);
        assert_eq!(
            detect_brew_cask_for(Some(exe), None, None, false, false),
            Some(BrewCask::Nightly)
        );
    }

    #[test]
    fn detect_target_path_as_dev() {
        let exe = Path::new("/Users/me/heylisten/target/release/heylisten-tray");
        assert_eq!(detect_install_method_for(Some(exe), None, false), InstallMethod::Dev);
    }

    #[test]
    fn detect_applications_with_caskroom_as_homebrew() {
        let exe = Path::new("/Applications/heyListen.app/Contents/MacOS/heylisten-tray");
        let caskroom = Path::new("/opt/homebrew/Caskroom/heylisten");
        assert_eq!(
            detect_install_method_for(Some(exe), Some(caskroom), true),
            InstallMethod::Homebrew
        );
        assert_eq!(
            detect_brew_cask_for(Some(exe), None, Some(caskroom), false, true),
            Some(BrewCask::Stable)
        );
    }

    #[test]
    fn detect_applications_without_brew_as_direct() {
        let exe = Path::new("/Applications/heyListen.app/Contents/MacOS/heylisten-tray");
        assert_eq!(detect_install_method_for(Some(exe), None, false), InstallMethod::Direct);
        assert_eq!(detect_brew_cask_for(Some(exe), None, None, false, false), None);
    }

    #[test]
    fn app_bundle_walks_up() {
        let exe = Path::new("/Applications/heyListen.app/Contents/MacOS/heylisten-tray");
        assert_eq!(app_bundle(exe).unwrap(), PathBuf::from("/Applications/heyListen.app"));
    }

    #[test]
    fn truncate_notes_falls_back() {
        assert_eq!(truncate_notes("  \n\n  ", 100), "A newer heyListen is available.");
    }
}
