//! The daily check for a newer release of the plugin.
//!
//! About once a day the plugin asks GitHub for the project's latest release. A newer one lights a
//! dot on the SETUP gear, and SETUP shows it with a DOWNLOAD button that opens the release page in
//! the browser. The plugin never downloads or installs anything. The request carries only a generic
//! User-Agent, and the check runs on its own thread, so neither the GUI nor the audio thread waits
//! for the network. A failed check is simply tried again in a later session.
//!
//! The setting (DAILY or OFF) and the last answer are kept in `update.txt` in the application
//! support folder (see [`config::app_support_dir`]).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config;

/// GitHub's latest-release endpoint for this project.
const LATEST_URL: &str = "https://api.github.com/repos/zerosize-audio/vxt/releases/latest";
/// A check runs at most this often; the answer is kept on disk in between.
const CHECK_EVERY: Duration = Duration::from_hours(24);
/// The file under `config::app_support_dir()` that holds the setting and the last answer.
const FILE: &str = "update.txt";
/// How long a check may take before it counts as failed.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long connecting to GitHub may take, within [`TIMEOUT`]. A connect in progress is the one
/// step [`shutdown`] cannot cut short, so this also bounds how long the last plugin instance's
/// drop can wait for a check (a host-name lookup in progress aside).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A published release of the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Release {
    pub version: [u32; 3],
    pub tag: String,
    pub url: String,
}

/// What the SETUP row shows about updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Status {
    /// No check has been made yet.
    #[default]
    Idle,
    /// The daily check is turned off.
    Off,
    /// A check is running.
    Checking,
    /// The latest release is this build or older.
    UpToDate,
    /// A newer release is out.
    Available(Release),
    /// The last check could not reach GitHub or read its answer.
    Failed,
}

/// The status shown in SETUP and the dot on the gear. Shared by every editor in the process.
static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
/// Whether [`start`] has run: the check starts once per process, however many plugins there are.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Whether a check thread is running, so that a second one is never started alongside it.
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Serialises the record's read-modify-write between the check thread and [`set_enabled`].
static FILE_LOCK: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `"v0.1.2"` or `"0.1.2"` -> `[0, 1, 2]`; anything else (pre-release suffixes included) -> None.
#[must_use]
pub(crate) fn parse_version(s: &str) -> Option<[u32; 3]> {
    let digits = s.strip_prefix('v').unwrap_or(s);
    let mut parts = digits.split('.');
    let mut version = [0; 3];
    for slot in &mut version {
        *slot = parse_part(parts.next()?)?;
    }
    parts.next().is_none().then_some(version)
}

fn parse_part(part: &str) -> Option<u32> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

/// This build's version, from `env!("CARGO_PKG_VERSION")`.
#[must_use]
pub(crate) fn current() -> [u32; 3] {
    parse_version(env!("CARGO_PKG_VERSION")).unwrap_or([0, 0, 0])
}

/// A release from its tag and page address. The address must be an https one, since the plugin
/// opens it in the browser.
fn release_from(tag: &str, url: &str) -> Option<Release> {
    let version = parse_version(tag)?;
    url.starts_with("https://").then(|| Release { version, tag: tag.to_owned(), url: url.to_owned() })
}

/// `tag_name` and `html_url` from GitHub's JSON; None when either is missing, `draft` or
/// `prerelease` is true, or the tag does not parse.
#[must_use]
pub(crate) fn parse_release(json: &str) -> Option<Release> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let flag = |key: &str| value.get(key).and_then(serde_json::Value::as_bool).unwrap_or(false);
    if flag("draft") || flag("prerelease") {
        return None;
    }
    release_from(value.get("tag_name")?.as_str()?, value.get("html_url")?.as_str()?)
}

/// The on-disk record: `enabled = true|false`, `checked = <unix seconds>`, `tag = v0.1.2`,
/// `url = https://...`, one per line, `#` comments allowed, unknown lines ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub enabled: bool,
    pub checked: u64,
    pub latest: Option<Release>,
}

impl Default for Record {
    fn default() -> Self {
        Self { enabled: true, checked: 0, latest: None }
    }
}

/// Parse a record. Missing or unreadable lines keep their defaults.
#[must_use]
pub(crate) fn parse_record(text: &str) -> Record {
    let mut record = Record::default();
    let mut tag = None;
    let mut url = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "enabled" => {
                if let Ok(on) = value.parse::<bool>() {
                    record.enabled = on;
                }
            }
            "checked" => {
                if let Ok(secs) = value.parse::<u64>() {
                    record.checked = secs;
                }
            }
            "tag" => tag = Some(value),
            "url" => url = Some(value),
            _ => {}
        }
    }
    record.latest = tag.zip(url).and_then(|(tag, url)| release_from(tag, url));
    record
}

/// The record's text, as [`parse_record`] reads it.
#[must_use]
pub(crate) fn format_record(record: &Record) -> String {
    let latest = record.latest.as_ref().map(|r| format!("tag = {}\nurl = {}\n", r.tag, r.url)).unwrap_or_default();
    format!(
        "# VXT Emulator update check. Deleting this file resets it.\nenabled = {}\nchecked = {}\n{latest}",
        record.enabled, record.checked
    )
}

/// Whether a new check is due at `now` (unix seconds): enabled and `now - checked >= CHECK_EVERY`,
/// or `checked` lies in the future (a clock change).
#[must_use]
pub(crate) fn due(record: &Record, now: u64) -> bool {
    record.enabled && (record.checked > now || now - record.checked >= CHECK_EVERY.as_secs())
}

/// The status a record shows for this build: Off when disabled, `Available` when its `latest` is
/// newer than `current()`, `UpToDate` when it has a latest that is not newer, Idle otherwise.
#[must_use]
pub(crate) fn status_of(record: &Record) -> Status {
    if !record.enabled {
        return Status::Off;
    }
    match &record.latest {
        Some(latest) if latest.version > current() => Status::Available(latest.clone()),
        Some(_) => Status::UpToDate,
        None => Status::Idle,
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn record_path() -> Option<PathBuf> {
    config::app_support_dir().map(|dir| dir.join(FILE))
}

/// The saved record, or the default when there is none or it cannot be read.
fn read_record() -> Record {
    record_path()
        .and_then(|path| fs::read_to_string(path).ok())
        .map_or_else(Record::default, |text| parse_record(&text))
}

/// Save the record through a temp file, so a reader never sees half of it. Errors are logged.
fn write_record(record: &Record) {
    let Some(path) = record_path() else {
        return;
    };
    let temp = path.with_file_name(format!("{FILE}.tmp"));
    let result = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&temp, format_record(record)))
        .and_then(|()| fs::rename(&temp, &path));
    if let Err(e) = result {
        log::warn!("VXT Emulator: could not save the update check: {e}");
    }
}

fn set_status(status: Status) {
    *lock(&STATUS) = status;
}

/// The current status (a clone).
#[must_use]
pub(crate) fn status() -> Status {
    lock(&STATUS).clone()
}

/// Start once per process: read the record and show its status, and check when one is due. The
/// read is a small file; the network is only touched on the check thread.
pub(crate) fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    settle(&read_record());
}

/// Turn the daily check on or off and save that. Turning it on checks at once when one is due,
/// even if [`start`] has already run.
pub(crate) fn set_enabled(on: bool) {
    let record = {
        let _guard = lock(&FILE_LOCK);
        let mut record = read_record();
        record.enabled = on;
        write_record(&record);
        record
    };
    settle(&record);
}

/// Show the status `record` gives, and start a check when one is due and none is running.
fn settle(record: &Record) {
    if !record.enabled {
        set_status(Status::Off);
    } else if IN_FLIGHT.load(Ordering::SeqCst) {
        set_status(Status::Checking);
    } else {
        set_status(status_of(record));
        if due(record, now_secs()) {
            begin_check();
        }
    }
}

/// Check threads that have not finished their last instruction yet (tests only).
#[cfg(test)]
static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A check started: its thread, its agent, and its cancel flag, through which [`shutdown`] cuts the
/// transfer short (see `cancel_tcp`).
struct Check {
    thread: JoinHandle<()>,
    agent: ureq::Agent,
    cancel: Arc<AtomicBool>,
}

/// The last check started, kept until the next check or the shutdown joins its thread.
static CHECK: Mutex<Option<Check>> = Mutex::new(None);

/// Stop the check when the last plugin instance is dropped, before the host may unload the
/// library: a check in flight has its connection shut down and is joined, so its thread never runs
/// on in unloaded code. Returns at once when no check runs. A later instance in the same process
/// checks again when its editor opens.
pub(crate) fn shutdown() {
    // Joined under the lock, so a second caller returns only once the check is gone too. The check
    // thread never takes this lock.
    let mut check = lock(&CHECK);
    if let Some(Check { thread, agent, cancel }) = check.take() {
        // The flag ends a wait within 10 ms on every OS; the agent's shutdown also closes the socket.
        cancel.store(true, Ordering::Release);
        agent.shutdown();
        let _ = thread.join();
    }
    STARTED.store(false, Ordering::SeqCst);
}

/// Start the check thread, unless one is already running.
fn begin_check() {
    begin_check_at(LATEST_URL.to_owned());
}

fn begin_check_at(url: String) {
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    set_status(Status::Checking);
    let cancel = Arc::new(AtomicBool::new(false));
    let agent = agent(Arc::clone(&cancel));
    let mut slot = lock(&CHECK);
    // The previous check has finished (it cleared `IN_FLIGHT` as its last step): join it.
    if let Some(previous) = slot.take() {
        let _ = previous.thread.join();
    }
    #[cfg(test)]
    LIVE.fetch_add(1, Ordering::SeqCst);
    let for_thread = agent.clone();
    let spawned = std::thread::Builder::new().name("vxt-update".into()).spawn(move || {
        check(&for_thread, &url);
        #[cfg(test)]
        LIVE.fetch_sub(1, Ordering::SeqCst);
    });
    match spawned {
        Ok(thread) => *slot = Some(Check { thread, agent, cancel }),
        Err(e) => {
            #[cfg(test)]
            LIVE.fetch_sub(1, Ordering::SeqCst);
            log::warn!("VXT Emulator: could not start the update check: {e}");
            set_status(Status::Failed);
            IN_FLIGHT.store(false, Ordering::SeqCst);
        }
    }
}

/// The check thread's work: fetch, then record the answer (a failed fetch leaves `checked` alone,
/// so the next session tries again) and set the status. The record is read again after the fetch,
/// so a change made meanwhile (the setting turned off) is kept.
fn check(agent: &ureq::Agent, url: &str) {
    let answer = fetch(agent, url);
    let record = {
        let _guard = lock(&FILE_LOCK);
        let mut record = read_record();
        if let Some(latest) = &answer {
            record.checked = now_secs();
            record.latest = Some(latest.clone());
            write_record(&record);
        }
        record
    };
    let status = if !record.enabled {
        Status::Off
    } else if answer.is_some() {
        status_of(&record)
    } else {
        Status::Failed
    };
    set_status(status);
    IN_FLIGHT.store(false, Ordering::SeqCst);
}

/// The latest release from GitHub, or None when it cannot be reached or its answer is not a
/// usable release. Errors are logged, never raised.
fn fetch(agent: &ureq::Agent, url: &str) -> Option<Release> {
    match fetch_json(agent, url) {
        Ok(json) => {
            let release = parse_release(&json);
            if release.is_none() {
                log::warn!("VXT Emulator: the update check got no usable release");
            }
            release
        }
        Err(e) => {
            log::warn!("VXT Emulator: the update check failed: {e}");
            None
        }
    }
}

fn fetch_json(agent: &ureq::Agent, url: &str) -> Result<String, ureq::Error> {
    let mut response = agent.get(url).call()?;
    response.body_mut().read_to_string()
}

/// The agent for one check: the whole check within [`TIMEOUT`], the connection within
/// [`CONNECT_TIMEOUT`], host names resolved on the check thread itself (see [`ResolveHere`]), and
/// its socket waits ended within 10 ms once `cancel` is set (see `cancel_tcp`).
///
/// The connectors are ureq's default chain for this build (CONNECT proxy, TCP, rustls), with the
/// TCP step replaced by the cancellable one.
fn agent(cancel: Arc<AtomicBool>) -> ureq::Agent {
    use ureq::unversioned::transport::{ConnectProxyConnector, Connector as _, RustlsConnector};

    let config = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .user_agent(format!("VXT-Emulator/{}", env!("CARGO_PKG_VERSION")))
        .build();
    let connector = ()
        .chain(ConnectProxyConnector::default())
        .chain(crate::cancel_tcp::CancellableTcp::new(cancel))
        .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, ResolveHere::default())
}

/// Resolves host names on the calling thread. ureq's own resolver, when a timeout applies, looks
/// the name up on a thread of its own that it never joins; that thread could still be inside the
/// system resolver when the host unloads the plugin, and return into unmapped code. Here the
/// lookup runs on the check thread, which [`shutdown`] joins. It is bounded by the system
/// resolver's own timeout.
#[derive(Debug, Default)]
struct ResolveHere(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for ResolveHere {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        // With no timeout the default resolver looks the name up right here, on this thread.
        self.0.resolve(uri, config, ureq::unversioned::transport::NextTimeout::default())
    }
}

/// Set the status directly, for the editor's preview renders.
#[cfg(test)]
pub(crate) fn set_status_for_preview(status: Status) {
    set_status(status);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed "now" for the tests, in unix seconds.
    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 60 * 60;

    fn tag_of(version: [u32; 3]) -> String {
        format!("v{}.{}.{}", version[0], version[1], version[2])
    }

    fn release(tag: &str) -> Release {
        release_from(tag, "https://github.com/zerosize-audio/vxt/releases/tag/example").expect("a valid release")
    }

    /// The running build's version with the patch number one up.
    fn newer_tag() -> String {
        let [major, minor, patch] = current();
        format!("v{major}.{minor}.{}", patch + 1)
    }

    #[test]
    fn versions_parse_with_or_without_the_v() {
        assert_eq!(parse_version("v0.1.2"), Some([0, 1, 2]));
        assert_eq!(parse_version("0.1.2"), Some([0, 1, 2]));
        assert_eq!(parse_version("v1.10.0"), Some([1, 10, 0]));
    }

    #[test]
    fn anything_else_is_not_a_version() {
        for text in ["v0.1", "v0.1.2-beta", "", "x", "v0.1.2.3", "v0..2"] {
            assert_eq!(parse_version(text), None, "{text:?}");
        }
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        assert!([0, 1, 10] > [0, 1, 9]);
    }

    #[test]
    fn a_release_json_with_a_tag_and_page_is_read() {
        let json = r#"{"tag_name":"v0.1.2","html_url":"https://github.com/zerosize-audio/vxt/releases/tag/v0.1.2","draft":false,"prerelease":false}"#;
        let parsed = parse_release(json).expect("a release");
        assert_eq!(parsed.tag, "v0.1.2");
        assert_eq!(parsed.version, [0, 1, 2]);
    }

    #[test]
    fn prereleases_drafts_and_incomplete_answers_are_not_releases() {
        let pre = r#"{"tag_name":"v0.1.2","html_url":"https://github.com/x","draft":false,"prerelease":true}"#;
        assert_eq!(parse_release(pre), None);
        let draft = r#"{"tag_name":"v0.1.2","html_url":"https://github.com/x","draft":true}"#;
        assert_eq!(parse_release(draft), None);
        let no_page = r#"{"tag_name":"v0.1.2","draft":false,"prerelease":false}"#;
        assert_eq!(parse_release(no_page), None);
        assert_eq!(parse_release("not json"), None);
    }

    #[test]
    fn a_page_address_that_is_not_https_is_refused() {
        let http = r#"{"tag_name":"v0.1.2","html_url":"http://example.test/x"}"#;
        assert_eq!(parse_release(http), None);
    }

    #[test]
    fn a_record_with_a_release_round_trips() {
        let record = Record { enabled: false, checked: 42, latest: Some(release("v0.1.2")) };
        assert_eq!(parse_record(&format_record(&record)), record);
    }

    #[test]
    fn a_record_without_a_release_round_trips() {
        let record = Record { enabled: true, checked: 7, latest: None };
        assert_eq!(parse_record(&format_record(&record)), record);
    }

    #[test]
    fn an_empty_record_is_the_default() {
        assert_eq!(parse_record(""), Record::default());
        assert!(Record::default().enabled);
    }

    #[test]
    fn a_disabled_record_parses_and_unknown_lines_are_ignored() {
        let record = parse_record("# a comment\nenabled = false\nmood = fine\nchecked = 9 # seconds\n");
        assert!(!record.enabled);
        assert_eq!(record.checked, 9);
        assert_eq!(record.latest, None);
    }

    #[test]
    fn a_check_is_due_once_a_day_and_after_a_clock_change() {
        let never = Record::default();
        assert!(due(&never, NOW));

        let hour_ago = Record { checked: NOW - 3600, ..Record::default() };
        assert!(!due(&hour_ago, NOW));

        let day_and_hour_ago = Record { checked: NOW - DAY - 3600, ..Record::default() };
        assert!(due(&day_and_hour_ago, NOW));

        let off = Record { enabled: false, checked: 0, latest: None };
        assert!(!due(&off, NOW));

        let future = Record { checked: NOW + DAY, ..Record::default() };
        assert!(due(&future, NOW));
    }

    #[test]
    fn the_status_follows_the_record() {
        let off = Record { enabled: false, checked: NOW, latest: Some(release(&newer_tag())) };
        assert_eq!(status_of(&off), Status::Off);

        let available = Record { enabled: true, checked: NOW, latest: Some(release(&newer_tag())) };
        assert!(matches!(status_of(&available), Status::Available(r) if r.tag == newer_tag()));

        let same = Record { enabled: true, checked: NOW, latest: Some(release(&tag_of(current()))) };
        assert_eq!(status_of(&same), Status::UpToDate);

        let unknown = Record { enabled: true, checked: NOW, latest: None };
        assert_eq!(status_of(&unknown), Status::Idle);
    }

    /// A check whose server accepts the connection and never answers is cut short and joined at
    /// once by `shutdown` (the last plugin instance dropped), not left to its timeouts.
    #[test]
    fn shutdown_cancels_and_joins_a_check_in_flight() {
        use std::io::Read as _;
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        // A live instance, so that another test dropping the last one does not shut this check
        // down first.
        let instance = crate::VxtEmulator::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let url = format!("http://{}/releases/latest", listener.local_addr().expect("local address"));
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::Builder::new()
            .name("vxt-test-silent-server".into())
            .spawn(move || {
                let (mut conn, _) = listener.accept().expect("accept the check");
                accepted_tx.send(()).expect("signal");
                // Read the request and say nothing, until the test is done.
                let mut request = [0u8; 1024];
                let _ = conn.read(&mut request);
                let _ = done_rx.recv_timeout(Duration::from_secs(30));
            })
            .expect("spawn the silent server");

        begin_check_at(url);
        accepted_rx.recv_timeout(Duration::from_secs(5)).expect("the check connected");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(LIVE.load(Ordering::SeqCst), 1, "the check is waiting for its answer");

        let started = Instant::now();
        shutdown();
        let took = started.elapsed();
        eprintln!("update check: shutdown took {took:?}");
        assert_eq!(LIVE.load(Ordering::SeqCst), 0, "the check thread outlived the shutdown");
        assert!(took < Duration::from_secs(1), "the shutdown took {took:?}");
        assert!(!IN_FLIGHT.load(Ordering::SeqCst));
        done_tx.send(()).expect("release the server");
        server.join().expect("server");
        drop(instance);
    }

    /// A local server that sends `answer` in two parts, `gap` apart, after reading the request.
    fn serve_once(answer: &'static str, gap: Duration) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let url = format!("http://{}/releases/latest", listener.local_addr().expect("local address"));
        let server = std::thread::Builder::new()
            .name("vxt-test-update-server".into())
            .spawn(move || {
                let (mut conn, _) = listener.accept().expect("accept the check");
                let mut request = [0u8; 2048];
                let _ = conn.read(&mut request);
                let (head, tail) = answer.split_at(answer.len() / 2);
                conn.write_all(head.as_bytes()).expect("send the first part");
                std::thread::sleep(gap);
                conn.write_all(tail.as_bytes()).expect("send the rest");
            })
            .expect("spawn the server");
        (url, server)
    }

    /// The cancellable transport carries a whole exchange, including a reply that arrives in two
    /// parts with a pause between them (the reads wait and resume).
    #[test]
    fn the_check_transport_reads_an_answer_that_arrives_in_parts() {
        let body = r#"{"tag_name":"v9.9.9","html_url":"https://github.com/zerosize-audio/vxt/releases/tag/v9.9.9"}"#;
        let answer: &'static str = Box::leak(
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                .into_boxed_str(),
        );
        let (url, server) = serve_once(answer, Duration::from_millis(150));
        let json = fetch_json(&agent(Arc::default()), &url).expect("the check reads the answer");
        assert_eq!(json, body);
        assert_eq!(parse_release(&json).map(|r| r.version), Some([9, 9, 9]));
        server.join().expect("server");
    }

    /// The cancel flag alone ends a check waiting for its answer within a slice, without the
    /// agent's socket shutdown (which does not wake a blocked read on Windows).
    #[test]
    fn the_cancel_flag_alone_ends_a_waiting_check() {
        use std::time::Instant;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let url = format!("http://{}/releases/latest", listener.local_addr().expect("local address"));
        let cancel = Arc::new(AtomicBool::new(false));
        let agent = agent(Arc::clone(&cancel));
        let check = std::thread::Builder::new()
            .name("vxt-test-check".into())
            .spawn(move || fetch_json(&agent, &url))
            .expect("spawn the check");
        // Accepted and never answered: the check waits for the response.
        let (_conn, _) = listener.accept().expect("accept the check");
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let outcome = check.join().expect("the check thread");
        let took = started.elapsed();
        eprintln!("update check: cancel flag ended the wait in {took:?}");
        assert!(outcome.is_err(), "a cancelled check returned an answer");
        assert!(took < Duration::from_millis(100), "the cancel took {took:?}");
    }

    /// A connect that gets no answer (an address nothing routes back from) is capped at
    /// `CONNECT_TIMEOUT`: the one step a shutdown waits out.
    #[test]
    fn a_connect_that_hangs_is_capped() {
        use std::time::Instant;

        let started = Instant::now();
        let outcome = fetch_json(&agent(Arc::default()), "http://10.255.255.1:81/releases/latest");
        let took = started.elapsed();
        eprintln!("update check: an unanswered connect ended after {took:?} ({outcome:?})");
        assert!(outcome.is_err());
        assert!(took < CONNECT_TIMEOUT + Duration::from_millis(500), "the connect took {took:?}");
    }

    /// Real network access. Run by hand: `cargo test --lib live_check -- --ignored --nocapture`.
    #[test]
    #[ignore = "reaches GitHub: run by hand"]
    fn live_check_reads_the_latest_release() {
        let json = fetch_json(&agent(Arc::default()), LATEST_URL).expect("GitHub answers");
        let release = parse_release(&json);
        println!("{release:?}");
        assert!(release.is_some());
    }
}
