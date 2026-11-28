//! Looks for a newer nuntio release on GitHub. Release packages can also
//! download and install it (`install`); nuntio built from source only
//! tells. The last answer is cached, so the check runs at most once a day,
//! even across restarts.

use std::cmp::Ordering;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use nuntio_config::UpdateChannel;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use winit::event_loop::EventLoopProxy;

use crate::event::UserEvent;
use crate::ticker::Ticker;

#[path = "update_install.rs"]
pub(crate) mod install;

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// Tag characters kept as they are in a URL path.
const TAG: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'+');

/// This build's version: `NUNTIO_VERSION` (dev builds, set by CI), else Cargo.toml's.
pub(crate) const CURRENT: &str = match option_env!("NUNTIO_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
/// The tag of the rolling development build, recreated on every publish.
const DEV_TAG: &str = "dev";
/// The start of a release title; the dev build's version follows it.
const DEV_TITLE: &str = "nuntio ";

/// The repository's address without a trailing slash.
fn repository() -> &'static str {
    REPOSITORY.trim_end_matches('/')
}

/// An agent for GitHub's pages and API: names nuntio and its version, and
/// reads error statuses as answers. Callers set the timeouts.
fn agent_builder() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        .user_agent(format!("nuntio/{CURRENT}"))
        .http_status_as_error(false)
}

const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// After a failed check (offline, rate limit), try again sooner.
const RETRY: Duration = Duration::from_secs(60 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);

/// How this binary was built. `cargo xtask package` sets `NUNTIO_BUILD`;
/// anything else is a build from a source checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    Release,
    Source,
}

impl Build {
    pub fn current() -> Self {
        Self::from_env(option_env!("NUNTIO_BUILD"))
    }

    fn from_env(value: Option<&str>) -> Self {
        match value {
            Some("release") => Self::Release,
            _ => Self::Source,
        }
    }
}

/// The stage of a version; the declaration order is the ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    /// `-dev.N`: a development build before the release.
    Dev(u64),
    Final,
}

/// A version like `0.1.6` or `0.3.11-dev.42`. A `v` prefix and build
/// metadata are ignored, and so are pre-release suffixes other than `dev.N`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    core: (u64, u64, u64),
    stage: Stage,
}

impl Version {
    fn parse(s: &str) -> Option<Self> {
        let s = s.trim().trim_start_matches('v');
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (s, None),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let core = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() {
            return None;
        }
        let stage = match pre.and_then(|p| p.strip_prefix("dev.")) {
            Some(n) => Stage::Dev(n.parse().ok()?),
            None => Stage::Final,
        };
        Some(Self { core, stage })
    }
}

/// The latest release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Release {
    pub tag: String,
    /// Its version without the `v`; for `dev` it comes from the release title.
    #[serde(default)]
    pub version: String,
    /// The file names of its assets.
    #[serde(default)]
    pub assets: Vec<String>,
}

impl Release {
    /// The tag's release page, built here: the cache file is not trusted.
    fn page_url(&self) -> String {
        let releases = format!("{}/releases/", repository());
        format!("{releases}tag/{}", utf8_percent_encode(&self.tag, TAG))
    }
}

/// `<repository>/releases/download/<tag>/<name>`, built here like
/// [`Release::page_url`].
fn download_url(tag: &str, name: &str) -> String {
    format!(
        "{}/releases/download/{}/{}",
        repository(),
        utf8_percent_encode(tag, TAG),
        utf8_percent_encode(name, TAG)
    )
}

/// The fields of GitHub's answer we need.
#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
}

impl From<GitHubRelease> for Release {
    fn from(release: GitHubRelease) -> Self {
        let version = if release.tag_name == DEV_TAG {
            release
                .name
                .as_deref()
                .and_then(|n| n.strip_prefix(DEV_TITLE))
                .unwrap_or_default()
                .to_owned()
        } else {
            release.tag_name.trim_start_matches('v').to_owned()
        };
        Self {
            tag: release.tag_name,
            version,
            assets: release.assets.into_iter().map(|a| a.name).collect(),
        }
    }
}

/// The newest release in GitHub's list, skipping drafts and prereleases
/// other than the dev build.
fn newest(releases: Vec<GitHubRelease>) -> Option<Release> {
    releases
        .into_iter()
        .filter(|r| !r.draft && (!r.prerelease || r.tag_name == DEV_TAG))
        .map(Release::from)
        .filter_map(|r| Some((Version::parse(&r.version)?, r)))
        .max_by_key(|(version, _)| *version)
        .map(|(_, release)| release)
}

/// A release newer than this binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    /// Without the `v`, e.g. `0.1.6`.
    pub version: String,
    pub url: String,
    pub build: Build,
    pub release: Release,
}

impl Update {
    fn against(release: &Release, current: &str, build: Build) -> Option<Self> {
        let latest = Version::parse(&release.version)?;
        let current = Version::parse(current)?;
        (latest.cmp(&current) == Ordering::Greater).then(|| Self {
            version: release.version.clone(),
            url: release.page_url(),
            build,
            release: release.clone(),
        })
    }

    fn message_for(version: &str, current: &str, build: Build) -> String {
        match build {
            Build::Release => format!(
                "nuntio {version} is available (you have {current}). Click for the release notes"
            ),
            Build::Source => format!(
                "nuntio {version} is available; your checkout is at {current}: git pull and rebuild"
            ),
        }
    }
}

/// The message for a manual check that found nothing newer.
pub fn up_to_date() -> String {
    format!("nuntio {CURRENT} is the latest version")
}

/// The result of a check, for the main thread.
#[derive(Debug)]
pub struct Checked {
    pub result: Result<Release, String>,
    /// Asked for by the user (`check_for_updates`), not the daily check.
    pub manual: bool,
    /// The user closed the banner for this release before.
    pub dismissed: bool,
}

/// What the main thread does with a check's answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A late answer of the daily check that was just turned off.
    Ignore,
    /// A failed daily check without the banner indicator: only logged.
    Silent { error: String },
    /// A failed check: a warning banner (replacing the current banner if `manual`).
    Failed { error: String, manual: bool },
    /// A release was found: show `notice` (if any) and remember `update`
    /// (badge, status bar item). `manual` banners replace the current one.
    /// `install`: start downloading and installing it now.
    Found {
        update: Option<Update>,
        notice: Option<Notice>,
        manual: bool,
        install: bool,
    },
}

/// What this binary does with a newer release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    /// Point to the release page (`git pull` for source builds).
    Tell,
    /// Offer to download and install it.
    Offer,
    /// Download and install it right away (`updates.install`).
    Install,
}

/// What a click on the update banner does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Click {
    None,
    Open(String),
    Install,
}

/// The text of an update banner.
#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
    pub message: String,
    pub click: Click,
}

/// A download and install that is running or done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// `manual`: the user asked for it, so it reports with banners.
    Installing {
        version: String,
        manual: bool,
    },
    Installed {
        version: String,
        manual: bool,
    },
}

impl Progress {
    /// The release being installed, without the `v`.
    pub fn version(&self) -> &str {
        let (Self::Installing { version, .. } | Self::Installed { version, .. }) = self;
        version
    }

    /// The user asked for the install.
    pub fn manual(&self) -> bool {
        let (Self::Installing { manual, .. } | Self::Installed { manual, .. }) = self;
        *manual
    }

    pub fn is_installing(&self) -> bool {
        matches!(self, Self::Installing { .. })
    }

    pub fn is_installed(&self) -> bool {
        matches!(self, Self::Installed { .. })
    }

    /// `version` is installed, waiting for the restart.
    pub fn is_installed_for(&self, version: &str) -> bool {
        matches!(self, Self::Installed { version: v, .. } if v == version)
    }
}

pub fn decide(
    checked: Checked,
    checker_running: bool,
    banner_enabled: bool,
    build: Build,
    reaction: Reaction,
) -> Outcome {
    decide_against(
        checked,
        checker_running,
        banner_enabled,
        build,
        reaction,
        CURRENT,
    )
}

fn decide_against(
    checked: Checked,
    checker_running: bool,
    banner_enabled: bool,
    build: Build,
    reaction: Reaction,
    current: &str,
) -> Outcome {
    if !checked.manual && !checker_running {
        return Outcome::Ignore;
    }
    // Without the banner indicator, only a manual check speaks up.
    let show_banner = checked.manual || banner_enabled;
    let release = match checked.result {
        Ok(release) => release,
        Err(error) if show_banner => {
            return Outcome::Failed {
                error,
                manual: checked.manual,
            };
        }
        Err(error) => return Outcome::Silent { error },
    };
    let update = Update::against(&release, current, build);
    let install = update.is_some() && reaction == Reaction::Install;
    let notice = match &update {
        // The install reports with its own banners.
        Some(_) if install => None,
        Some(u) if checked.manual || (show_banner && !checked.dismissed) => Some(match reaction {
            Reaction::Tell => Notice {
                message: Update::message_for(&u.version, current, u.build),
                click: Click::Open(u.url.clone()),
            },
            Reaction::Offer | Reaction::Install => Notice {
                message: format!(
                    "nuntio {} is available (you have {current}). Click to download and install",
                    u.version
                ),
                click: Click::Install,
            },
        }),
        None if checked.manual => Some(Notice {
            message: up_to_date(),
            click: Click::None,
        }),
        _ => None,
    };
    Outcome::Found {
        update,
        notice,
        manual: checked.manual,
        install,
    }
}

/// What is kept between runs, in the cache directory.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
struct State {
    /// The channel `latest` and `etag` belong to.
    channel: Option<UpdateChannel>,
    /// Unix time of the last successful check.
    last_check: u64,
    /// Lets GitHub answer "not modified", which doesn't count against
    /// its rate limit.
    etag: Option<String>,
    /// Version of the release whose banner was closed.
    dismissed: Option<String>,
    latest: Option<Release>,
}

impl State {
    fn path() -> Option<PathBuf> {
        Some(nuntio_config::cache_dir()?.join("update.toml"))
    }

    /// The saved state; none (or an unusable one, with a warning) gives an
    /// empty one.
    fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                tracing::warn!("ignoring the update check state: {err}");
                return Self::default();
            }
        };
        toml::from_str(&text).unwrap_or_else(|err| {
            tracing::warn!("ignoring the update check state: {err}");
            Self::default()
        })
    }

    fn save(&self) {
        let saved = Self::path().context("no cache directory").and_then(|path| {
            nuntio_config::write_atomically(&path, &toml::to_string(self)?)?;
            Ok(())
        });
        if let Err(err) = saved {
            tracing::warn!("cannot save the update check state: {err:#}");
        }
    }

    /// `self` with the dismissal found on disk, if any: the user may have
    /// closed the banner while a check was running.
    fn with_dismissal_of(mut self, on_disk: &State) -> State {
        if on_disk.dismissed.is_some() {
            self.dismissed.clone_from(&on_disk.dismissed);
        }
        self
    }

    /// Save without losing a dismissal made since this state was loaded.
    fn save_refreshed(&mut self) {
        *self = std::mem::take(self).with_dismissal_of(&State::load());
        self.save();
    }

    /// `self` if it belongs to `channel`, else an empty state for `channel`
    /// that keeps the dismissal: a check is due at once, without the other
    /// channel's ETag and release.
    fn for_channel(self, channel: UpdateChannel) -> State {
        if self.channel == Some(channel) {
            return self;
        }
        State {
            channel: Some(channel),
            dismissed: self.dismissed,
            ..State::default()
        }
    }

    /// Time until the next check is due; zero if it is.
    fn wait(&self, now: u64) -> Duration {
        let next = self.last_check.saturating_add(INTERVAL.as_secs());
        if self.latest.is_none() || self.last_check > now {
            return Duration::ZERO;
        }
        Duration::from_secs(next.saturating_sub(now))
    }

    fn is_dismissed(&self, release: &Release) -> bool {
        let dismissed = self.dismissed.as_deref().and_then(Version::parse);
        dismissed.is_some() && dismissed == Version::parse(&release.version)
    }

    /// `other` if it was checked later: the state this thread remembers
    /// when the file couldn't be saved.
    fn newer(self, other: Option<&State>) -> State {
        match other {
            Some(other) if other.last_check > self.last_check => other.clone(),
            _ => self,
        }
    }

    /// Ask GitHub, and remember the answer.
    fn refresh(&mut self, now: u64) -> Result<Release> {
        // An ETag without the release it belongs to is useless, and a cache
        // from before assets were recorded is fetched again.
        let etag = self
            .latest
            .as_ref()
            .filter(|r| !r.assets.is_empty())
            .and(self.etag.as_deref());
        let release = match fetch(self.channel.unwrap_or_default(), etag)? {
            Fetched::NotModified => self.latest.clone().context("no cached release")?,
            Fetched::Release(release, etag) => {
                self.etag = etag;
                release
            }
        };
        self.latest = Some(release.clone());
        self.last_check = now;
        Ok(release)
    }
}

/// Don't show the banner for the release `version` again.
pub fn dismiss(version: &str) {
    let mut state = State::load();
    state.dismissed = Some(version.to_owned());
    state.save();
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

enum Fetched {
    NotModified,
    Release(Release, Option<String>),
}

/// `https://api.github.com/repos/<owner>/<repo>/releases/latest` for
/// releases; for the dev channel the newest releases, among which `dev`
/// always is, since it is recreated on every publish.
fn api_url(channel: UpdateChannel) -> String {
    let repo = repository().trim_start_matches("https://github.com/");
    let releases = format!("https://api.github.com/repos/{repo}/releases");
    match channel {
        UpdateChannel::Stable => format!("{releases}/latest"),
        UpdateChannel::Dev => format!("{releases}?per_page=10"),
    }
}

fn fetch(channel: UpdateChannel, etag: Option<&str>) -> Result<Fetched> {
    let agent: ureq::Agent = agent_builder().timeout_global(Some(TIMEOUT)).build().into();
    let mut request = agent
        .get(api_url(channel))
        .header("Accept", "application/vnd.github+json");
    if let Some(etag) = etag {
        request = request.header("If-None-Match", etag);
    }
    let mut response = request.call().context("cannot reach GitHub")?;
    match response.status().as_u16() {
        200 => {
            let etag = response
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = response.body_mut();
            let unexpected = "unexpected answer from GitHub";
            let release = match channel {
                UpdateChannel::Stable => body
                    .read_json::<GitHubRelease>()
                    .context(unexpected)?
                    .into(),
                UpdateChannel::Dev => newest(body.read_json().context(unexpected)?)
                    .context("no release found on GitHub")?,
            };
            Ok(Fetched::Release(release, etag))
        }
        304 => Ok(Fetched::NotModified),
        404 => bail!("no release found on GitHub"),
        403 | 429 => bail!("GitHub's rate limit is reached, try again later"),
        status => bail!("GitHub answered with status {status}"),
    }
}

/// What the check thread tells the main thread: a fresh answer, else the
/// cached release if it wasn't reported yet (offline start, or another
/// instance found a newer one).
fn to_report(
    fresh: Option<Release>,
    cached: Option<&Release>,
    reported: Option<&Release>,
) -> Option<Release> {
    fresh.or_else(|| cached.filter(|c| Some(*c) != reported).cloned())
}

/// How long the thread sleeps after looking at the clock: at most `RETRY`,
/// since the monotonic timeout doesn't count time in suspend, and a full
/// `RETRY` after a check (which failed or has just succeeded).
fn sleep_after(wait: Duration) -> Duration {
    if wait.is_zero() {
        RETRY
    } else {
        wait.min(RETRY)
    }
}

/// The daily check; it stops when this is dropped.
pub struct Checker {
    _ticker: Ticker,
}

impl Checker {
    /// Check now if the last check is a day old (else report the cached
    /// release), then once a day, by the wall clock (checked at least hourly).
    pub fn start(proxy: EventLoopProxy<UserEvent>, channel: UpdateChannel) -> Self {
        let ticker = Ticker::start(
            "update-check",
            "cannot start the update check",
            "update check stopped",
            move || {
                // The release the main thread was last told about.
                let mut reported: Option<Release> = None;
                // The last successful check, in case the file can't be saved.
                let mut remembered: Option<State> = None;
                move || {
                    let mut state = State::load()
                        .newer(remembered.as_ref())
                        .for_channel(channel);
                    let now = now();
                    let wait = state.wait(now);
                    let fresh = if wait.is_zero() {
                        match state.refresh(now) {
                            Ok(release) => {
                                state.save_refreshed();
                                remembered = Some(state.clone());
                                Some(release)
                            }
                            Err(err) => {
                                tracing::warn!("update check failed: {err:#}");
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(release) =
                        to_report(fresh, state.latest.as_ref(), reported.as_ref())
                    {
                        tracing::debug!(tag = release.tag, "latest release");
                        let checked = Checked {
                            dismissed: state.is_dismissed(&release),
                            result: Ok(release.clone()),
                            manual: false,
                        };
                        if proxy.send_event(UserEvent::Update(checked)).is_err() {
                            return None;
                        }
                        reported = Some(release);
                    }
                    Some(sleep_after(wait))
                }
            },
        );
        Self { _ticker: ticker }
    }
}

/// Check once, right away, and report the result either way.
pub fn check_now(proxy: EventLoopProxy<UserEvent>, channel: UpdateChannel) {
    let spawned = thread::Builder::new()
        .name("update-check-now".into())
        .spawn(move || {
            let mut state = State::load().for_channel(channel);
            let result = state.refresh(now());
            if result.is_ok() {
                state.save_refreshed();
            }
            let dismissed = result.as_ref().is_ok_and(|r| state.is_dismissed(r));
            let checked = Checked {
                result: result.map_err(|err| format!("{err:#}")),
                manual: true,
                dismissed,
            };
            let _ = proxy.send_event(UserEvent::Update(checked));
        });
    if let Err(err) = spawned {
        tracing::warn!("cannot start the update check: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> Release {
        Release {
            tag: tag.into(),
            version: tag.trim_start_matches('v').into(),
            assets: Vec::new(),
        }
    }

    fn dev(version: &str) -> Release {
        Release {
            tag: DEV_TAG.into(),
            version: version.into(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn parses_versions() {
        let v = |core, stage| Some(Version { core, stage });
        assert_eq!(Version::parse("v0.1.6"), v((0, 1, 6), Stage::Final));
        assert_eq!(Version::parse("1.20.3"), v((1, 20, 3), Stage::Final));
        assert_eq!(Version::parse("v1.0.0-rc.1"), v((1, 0, 0), Stage::Final));
        assert_eq!(
            Version::parse("0.3.11-dev.42"),
            v((0, 3, 11), Stage::Dev(42))
        );
        assert_eq!(Version::parse("1.2.3+build.7"), v((1, 2, 3), Stage::Final));
        assert_eq!(Version::parse("1.2.3-dev.x"), None);
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(Version::parse("1.2.3.4"), None);
        assert_eq!(Version::parse("nightly"), None);
        let parse = |s| Version::parse(s).unwrap();
        assert!(parse("0.10.0") > parse("0.9.9"), "numeric, not text");
        let ordered = [
            "0.3.10",
            "0.3.11-dev.1",
            "0.3.11-dev.2",
            "0.3.11-dev.10",
            "0.3.11",
        ];
        for pair in ordered.windows(2) {
            assert!(parse(pair[0]) < parse(pair[1]), "{pair:?}");
        }
    }

    #[test]
    fn only_newer_releases_are_updates() {
        let newer = Update::against(&release("v0.1.6"), "0.1.5", Build::Release).unwrap();
        assert_eq!(newer.version, "0.1.6");
        assert_eq!(
            newer.url,
            "https://github.com/cebor/nuntio/releases/tag/v0.1.6"
        );
        assert_eq!(
            Update::against(&release("v0.1.5"), "0.1.5", Build::Release),
            None
        );
        assert_eq!(
            Update::against(&release("v0.1.4"), "0.1.5", Build::Source),
            None
        );
        assert_eq!(
            Update::against(&release("junk"), "0.1.5", Build::Source),
            None
        );
        let newer_dev = Update::against(&dev("0.3.11-dev.5"), "0.3.11-dev.4", Build::Release);
        assert_eq!(newer_dev.unwrap().version, "0.3.11-dev.5");
        assert_eq!(
            Update::against(&dev("0.3.11-dev.5"), "0.3.11", Build::Release),
            None
        );
    }

    #[test]
    fn release_pages_are_built_from_the_tag() {
        assert_eq!(
            release("v0.1.6-../../x?y").page_url(),
            "https://github.com/cebor/nuntio/releases/tag/v0.1.6-..%2F..%2Fx%3Fy"
        );
        assert_eq!(
            download_url("v0.3.2", "nuntio-0.3.2-x86_64-linux.tar.gz"),
            "https://github.com/cebor/nuntio/releases/download/v0.3.2/nuntio-0.3.2-x86_64-linux.tar.gz"
        );
        assert_eq!(
            download_url("v1/..", "../x"),
            "https://github.com/cebor/nuntio/releases/download/v1%2F../..%2Fx"
        );
    }

    #[test]
    fn source_builds_suggest_pulling() {
        let release = Update::message_for("0.1.6", "0.1.5", Build::Release);
        assert!(release.contains("release notes"), "{release}");
        let source = Update::message_for("0.1.6", "0.1.3", Build::Source);
        assert!(source.contains("git pull"), "{source}");
        assert!(source.contains("0.1.3"));
    }

    #[test]
    fn build_kind_comes_from_the_environment() {
        assert_eq!(Build::from_env(Some("release")), Build::Release);
        assert_eq!(Build::from_env(Some("debug")), Build::Source);
        assert_eq!(Build::from_env(None), Build::Source);
    }

    #[test]
    fn reads_github_answers() {
        let json = r#"{
            "url": "https://api.github.com/repos/cebor/nuntio/releases/1",
            "html_url": "https://github.com/cebor/nuntio/releases/tag/v0.1.6",
            "tag_name": "v0.1.6",
            "draft": false,
            "assets": [{"name": "SHA256SUMS", "size": 10}, {"name": "nuntio_0.1.6-1_amd64.deb"}]
        }"#;
        let parsed: GitHubRelease = serde_json::from_str(json).unwrap();
        let mut expected = release("v0.1.6");
        expected.assets = vec!["SHA256SUMS".into(), "nuntio_0.1.6-1_amd64.deb".into()];
        assert_eq!(Release::from(parsed), expected);
    }

    fn github_releases(json: &str) -> Vec<GitHubRelease> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn newest_picks_dev_or_a_newer_release() {
        let dev_release = r#"{"tag_name": "dev", "name": "nuntio 0.3.11-dev.5", "prerelease": true,
            "assets": [{"name": "nuntio-0.3.11-dev.5-x86_64-linux.tar.gz"}]}"#;
        let stable = r#"{"tag_name": "v0.3.10", "name": "nuntio v0.3.10"}"#;
        let rc = r#"{"tag_name": "v0.4.0-rc.1", "name": "nuntio v0.4.0-rc.1", "prerelease": true}"#;
        let draft = r#"{"tag_name": "v9.9.9", "draft": true}"#;
        let found = newest(github_releases(&format!(
            "[{dev_release}, {stable}, {rc}, {draft}]"
        )))
        .unwrap();
        assert_eq!(found.tag, "dev");
        assert_eq!(found.version, "0.3.11-dev.5");
        assert_eq!(found.assets, ["nuntio-0.3.11-dev.5-x86_64-linux.tar.gz"]);

        let older_dev = r#"{"tag_name": "dev", "name": "nuntio 0.3.10-dev.3", "prerelease": true}"#;
        let found = newest(github_releases(&format!("[{older_dev}, {stable}]"))).unwrap();
        assert_eq!(found, release("v0.3.10"));

        assert_eq!(newest(github_releases(&format!("[{rc}]"))), None);
    }

    #[test]
    fn api_url_points_at_the_repository() {
        assert_eq!(
            api_url(UpdateChannel::Stable),
            "https://api.github.com/repos/cebor/nuntio/releases/latest"
        );
        assert_eq!(
            api_url(UpdateChannel::Dev),
            "https://api.github.com/repos/cebor/nuntio/releases?per_page=10"
        );
    }

    #[test]
    fn checks_are_due_once_a_day() {
        let day = INTERVAL.as_secs();
        let mut state = State::default();
        assert_eq!(state.wait(1000), Duration::ZERO, "never checked");
        state.last_check = 1000;
        state.latest = Some(release("v0.1.6"));
        assert_eq!(state.wait(1000 + 60), Duration::from_secs(day - 60));
        assert_eq!(state.wait(1000 + day), Duration::ZERO);
        assert_eq!(state.wait(10), Duration::ZERO, "clock went back");
        state.latest = None;
        assert_eq!(state.wait(1000 + 60), Duration::ZERO, "nothing cached");
    }

    #[test]
    fn state_survives_a_round_trip() {
        let state = State {
            channel: Some(UpdateChannel::Dev),
            last_check: 1_700_000_000,
            etag: Some("W/\"abc\"".into()),
            dismissed: Some("0.1.6".into()),
            latest: Some(release("v0.1.6")),
        };
        let text = toml::to_string(&state).unwrap();
        assert_eq!(toml::from_str::<State>(&text).unwrap(), state);
        assert!(state.is_dismissed(&release("v0.1.6")));
        assert!(!state.is_dismissed(&release("v0.1.7")));
        assert!(!State::default().is_dismissed(&release("v0.1.7")));
        assert_eq!(toml::from_str::<State>("").unwrap(), State::default());
    }

    #[test]
    fn switching_channels_drops_the_cache_but_keeps_the_dismissal() {
        let now = 1_000_000;
        let stable = State {
            channel: Some(UpdateChannel::Stable),
            last_check: now,
            etag: Some("e".into()),
            dismissed: Some("0.1.6".into()),
            latest: Some(release("v0.1.6")),
        };
        assert_eq!(stable.clone().for_channel(UpdateChannel::Stable), stable);
        let switched = stable.clone().for_channel(UpdateChannel::Dev);
        assert_eq!(switched.channel, Some(UpdateChannel::Dev));
        assert_eq!(switched.latest, None);
        assert_eq!(switched.etag, None);
        assert_eq!(switched.dismissed, stable.dismissed);
        assert_eq!(switched.wait(now), Duration::ZERO);
        // A cache from before channels were recorded is checked again.
        let old = State {
            channel: None,
            ..stable.clone()
        };
        assert_eq!(old.for_channel(UpdateChannel::Stable).latest, None);
    }

    #[test]
    fn a_refresh_keeps_a_dismissal_made_meanwhile() {
        let on_disk = State {
            dismissed: Some("0.1.7".into()),
            ..State::default()
        };
        let refreshed = State {
            last_check: 5,
            etag: Some("e".into()),
            latest: Some(release("v0.1.7")),
            ..State::default()
        };
        let merged = refreshed.clone().with_dismissal_of(&on_disk);
        assert_eq!(merged.dismissed.as_deref(), Some("0.1.7"));
        assert_eq!(merged.last_check, 5);
        assert_eq!(merged.etag, refreshed.etag);
        assert!(merged.is_dismissed(&release("v0.1.7")));
        // Nothing dismissed on disk: ours stays.
        let ours = State {
            dismissed: Some("0.1.6".into()),
            ..State::default()
        };
        assert_eq!(
            ours.clone().with_dismissal_of(&State::default()).dismissed,
            ours.dismissed
        );
    }

    #[test]
    fn reports_the_cached_release_once() {
        let (v1, v2) = (release("v0.1.6"), release("v0.1.7"));
        // A due check that fresh-succeeds always reports.
        assert_eq!(
            to_report(Some(v2.clone()), Some(&v1), Some(&v1)),
            Some(v2.clone())
        );
        // Offline start with a cached newer release: report it.
        assert_eq!(to_report(None, Some(&v1), None), Some(v1.clone()));
        // The hourly wake-ups don't repeat it.
        assert_eq!(to_report(None, Some(&v1), Some(&v1)), None);
        // Another instance cached a newer one.
        assert_eq!(to_report(None, Some(&v2), Some(&v1)), Some(v2));
        assert_eq!(to_report(None, None, None), None);
    }

    #[test]
    fn the_check_thread_wakes_at_least_hourly() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(sleep_after(Duration::ZERO), RETRY); // due: retry in an hour
        assert_eq!(sleep_after(INTERVAL), RETRY);
        assert_eq!(sleep_after(minutes(10)), minutes(10));
        assert_eq!(sleep_after(RETRY), RETRY);
        // The wall clock decides when a check is due, whatever the sleeps add up to.
        let state = State {
            last_check: 1_000,
            latest: Some(release("v0.1.6")),
            ..State::default()
        };
        assert_eq!(state.wait(1_000 + INTERVAL.as_secs() + 5), Duration::ZERO);
    }

    #[test]
    fn a_check_that_could_not_be_saved_is_remembered() {
        let now = 1_000_000;
        let checked = State {
            last_check: now,
            latest: Some(release("v0.1.6")),
            ..State::default()
        };
        assert!(State::default().newer(Some(&checked)).wait(now) > Duration::ZERO);
        let older = State {
            last_check: now - 10,
            ..checked.clone()
        };
        assert_eq!(checked.clone().newer(Some(&older)), checked);
        assert_eq!(checked.clone().newer(None), checked);
    }

    fn answer(result: Result<Release, String>, manual: bool, dismissed: bool) -> Checked {
        Checked {
            result,
            manual,
            dismissed,
        }
    }

    const RUNNING: bool = true;

    #[test]
    fn late_daily_answers_are_ignored_but_manual_ones_answer() {
        let found = || answer(Ok(release("v0.1.6")), false, false);
        assert_eq!(
            decide_against(
                found(),
                !RUNNING,
                true,
                Build::Release,
                Reaction::Tell,
                "0.1.5"
            ),
            Outcome::Ignore
        );
        let manual = answer(Ok(release("v0.1.5")), true, false);
        let outcome = decide_against(
            manual,
            !RUNNING,
            false,
            Build::Release,
            Reaction::Offer,
            "0.1.5",
        );
        assert_eq!(
            outcome,
            Outcome::Found {
                notice: Some(Notice {
                    message: up_to_date(),
                    click: Click::None
                }),
                update: None,
                manual: true,
                install: false,
            }
        );
    }

    #[test]
    fn a_dismissed_release_never_comes_back_by_itself() {
        let daily = decide_against(
            answer(Ok(release("v0.1.6")), false, true),
            RUNNING,
            true,
            Build::Release,
            Reaction::Tell,
            "0.1.5",
        );
        // Still known (badge, status item), but no banner.
        assert!(matches!(
            daily,
            Outcome::Found {
                update: Some(_),
                notice: None,
                manual: false,
                install: false,
            }
        ));
        // A manual check shows it anyway.
        let manual = decide_against(
            answer(Ok(release("v0.1.6")), true, true),
            RUNNING,
            false,
            Build::Release,
            Reaction::Tell,
            "0.1.5",
        );
        assert!(matches!(
            manual,
            Outcome::Found {
                notice: Some(Notice {
                    click: Click::Open(_),
                    ..
                }),
                manual: true,
                ..
            }
        ));
    }

    #[test]
    fn the_daily_banner_follows_the_banner_setting_and_newness() {
        let daily = |tag: &str, banner| {
            decide_against(
                answer(Ok(release(tag)), false, false),
                RUNNING,
                banner,
                Build::Release,
                Reaction::Tell,
                "0.1.5",
            )
        };
        assert!(matches!(
            daily("v0.1.6", true),
            Outcome::Found {
                update: Some(_),
                notice: Some(_),
                ..
            }
        ));
        assert!(matches!(
            daily("v0.1.6", false),
            Outcome::Found {
                update: Some(_),
                notice: None,
                ..
            }
        ));
        assert!(matches!(
            daily("v0.1.5", true),
            Outcome::Found {
                update: None,
                notice: None,
                ..
            }
        ));
    }

    #[test]
    fn errors_are_quiet_without_the_banner_indicator() {
        let fail = |manual, banner| {
            decide_against(
                answer(Err("offline".into()), manual, false),
                RUNNING,
                banner,
                Build::Release,
                Reaction::Tell,
                "0.1.5",
            )
        };
        assert_eq!(
            fail(false, false),
            Outcome::Silent {
                error: "offline".into()
            }
        );
        assert_eq!(
            fail(false, true),
            Outcome::Failed {
                error: "offline".into(),
                manual: false
            }
        );
        assert_eq!(
            fail(true, false),
            Outcome::Failed {
                error: "offline".into(),
                manual: true
            }
        );
    }

    #[test]
    fn release_packages_offer_or_install_the_update() {
        let found = |reaction, dismissed| {
            decide_against(
                answer(Ok(release("v0.1.6")), false, dismissed),
                RUNNING,
                true,
                Build::Release,
                reaction,
                "0.1.5",
            )
        };
        let Outcome::Found {
            notice: Some(notice),
            install: false,
            ..
        } = found(Reaction::Offer, false)
        else {
            panic!("an offer");
        };
        assert_eq!(notice.click, Click::Install);
        assert!(
            notice.message.ends_with("Click to download and install"),
            "{}",
            notice.message
        );
        // Installing right away has its own banners, even for a dismissed release.
        for dismissed in [false, true] {
            assert!(matches!(
                found(Reaction::Install, dismissed),
                Outcome::Found {
                    update: Some(_),
                    notice: None,
                    install: true,
                    ..
                }
            ));
        }
        // Nothing newer: nothing to install.
        let current = decide_against(
            answer(Ok(release("v0.1.5")), false, false),
            RUNNING,
            true,
            Build::Release,
            Reaction::Install,
            "0.1.5",
        );
        assert!(matches!(
            current,
            Outcome::Found {
                update: None,
                install: false,
                ..
            }
        ));
    }
}
