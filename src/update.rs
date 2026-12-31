//! Looks for a newer version on the website. A worker thread checks once a day and keeps
//! running while the window is hidden, when egui does not. Nothing is downloaded or
//! installed, and the request carries no information about the user or this version.
use std::{
    fs,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

use semver::Version;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Networking::WinHttp::*;

use crate::{config, platform::wide};

/// The only page the app opens for an update. The website's version file cannot change it.
pub const DOWNLOAD_URL: &str = "https://rust-screen.fujin365.cc/#download";
const HOST: &str = "rust-screen.fujin365.cc";
const PATH: &str = "/latest.json";

const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Leaves the network alone while Windows is still signing in.
const FIRST_CHECK: Duration = Duration::from_secs(30);
/// How often to see whether a check is due. Waiting a whole day at once would drift
/// when the computer sleeps. Also the delay before retrying a failed check.
const TICK: Duration = Duration::from_secs(60 * 60);
const CHECK_INTERVAL_SECONDS: i64 = 24 * 60 * 60;
const TIMEOUT_MS: i32 = 10_000;
const SIZE_LIMIT: usize = 64 * 1024;
const NOTE_LIMIT: usize = 20;
const NOTE_LENGTH: usize = 300;

/// `latest.json` on the website, written by `tools/update-site.ps1`. Unknown fields are
/// ignored, so later versions can add some.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// `update.json` beside the settings. Kept apart from `settings.json` because the worker
/// also writes it, at any time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    /// Unix time of the last successful check.
    checked_at: i64,
    latest: Option<Release>,
    /// The version the user has already been told about.
    notified: String,
    /// The version the user does not want to hear about again.
    skipped: String,
}

/// The state of a check the user asked for. Automatic checks fail silently.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    Idle,
    Running,
    Finished,
    Failed(String),
}

struct Shared {
    enabled: bool,
    check: Check,
    record: Record,
    path: PathBuf,
}

impl Shared {
    fn newer(&self) -> Option<&Release> {
        let latest = self.record.latest.as_ref();
        latest.filter(|release| is_newer(&release.version, CURRENT))
    }

    fn offered(&self) -> Option<&Release> {
        self.newer()
            .filter(|release| release.version != self.record.skipped)
    }

    /// Losing this file only means one more check or notification, so failures are ignored.
    fn save(&self) {
        let Ok(bytes) = serde_json::to_vec_pretty(&self.record) else {
            return;
        };
        let temp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        let _ = self.path.parent().map(fs::create_dir_all);
        let _ = fs::write(&temp, bytes).and_then(|()| fs::rename(&temp, &self.path));
    }
}

pub struct UpdateService {
    shared: Arc<Mutex<Shared>>,
    /// Dropping it ends the worker. Nobody waits for that: a request may take a while.
    wake: Sender<()>,
}

impl UpdateService {
    /// `notify` tells the user about a version while the window is out of sight, and
    /// returns whether it did. It runs on the worker thread.
    pub fn new(
        ctx: eframe::egui::Context,
        enabled: bool,
        notify: impl Fn(&Release) -> bool + Send + 'static,
    ) -> Self {
        let path = config::settings_path().with_file_name("update.json");
        Self::start(path, enabled, FIRST_CHECK, fetch_latest, move |event| {
            match event {
                Event::Changed => ctx.request_repaint(),
                Event::Found(release) => return notify(release),
            }
            true
        })
    }

    fn start(
        path: PathBuf,
        enabled: bool,
        first_check: Duration,
        fetch: impl Fn() -> Result<Release, String> + Send + 'static,
        report: impl Fn(Event) -> bool + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            enabled,
            check: Check::Idle,
            record: load(&path),
            path,
        }));
        let (wake, receiver) = mpsc::channel();
        let state = Arc::clone(&shared);
        thread::spawn(move || run(&state, &receiver, first_check, fetch, report));
        Self { shared, wake }
    }

    /// The newer version to point out in the main window, unless the user skipped it.
    pub fn offered(&self) -> Option<Release> {
        lock(&self.shared).offered().cloned()
    }

    /// The newer version, even if skipped: for when the user asks.
    pub fn newer(&self) -> Option<Release> {
        lock(&self.shared).newer().cloned()
    }

    pub fn check(&self) -> Check {
        lock(&self.shared).check.clone()
    }

    pub fn check_now(&self) {
        lock(&self.shared).check = Check::Running;
        let _ = self.wake.send(());
    }

    /// Forgets the result of an earlier `check_now`.
    pub fn clear_check(&self) {
        let mut shared = lock(&self.shared);
        if shared.check != Check::Running {
            shared.check = Check::Idle;
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        lock(&self.shared).enabled = enabled;
        if enabled {
            let _ = self.wake.send(());
        }
    }

    /// The user has seen this version in the window, so it needs no notification.
    pub fn seen(&self, version: &str) {
        let mut shared = lock(&self.shared);
        if shared.record.notified != version {
            shared.record.notified = version.to_owned();
            shared.save();
        }
    }

    pub fn skip(&self, version: &str) {
        let mut shared = lock(&self.shared);
        shared.record.skipped = version.to_owned();
        shared.save();
    }
}

enum Event<'a> {
    Changed,
    Found(&'a Release),
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn load(path: &Path) -> Record {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn run(
    shared: &Mutex<Shared>,
    wake: &Receiver<()>,
    first_check: Duration,
    fetch: impl Fn() -> Result<Release, String>,
    report: impl Fn(Event) -> bool,
) {
    let mut wait = first_check;
    while !matches!(wake.recv_timeout(wait), Err(RecvTimeoutError::Disconnected)) {
        wait = TICK;
        let now = chrono::Utc::now().timestamp();
        let (requested, due) = {
            let shared = lock(shared);
            (
                shared.check == Check::Running,
                shared.enabled && is_due(shared.record.checked_at, now),
            )
        };
        if requested || due {
            // The lock is not held meanwhile: the window reads this state on every frame.
            let result = fetch();
            let mut shared = lock(shared);
            // The user may have asked while an automatic check was already on its way.
            let requested = shared.check == Check::Running;
            match result {
                Ok(release) => {
                    shared.record.latest = Some(release);
                    shared.record.checked_at = now;
                    shared.save();
                    if requested {
                        shared.check = Check::Finished;
                    }
                }
                Err(error) if requested => shared.check = Check::Failed(error),
                Err(_) => {}
            }
            drop(shared);
            report(Event::Changed);
        }
        let found = {
            let shared = lock(shared);
            let offered = shared.offered().filter(|_| shared.enabled);
            offered
                .filter(|release| release.version != shared.record.notified)
                .cloned()
        };
        if let Some(release) = found
            && report(Event::Found(&release))
        {
            let mut shared = lock(shared);
            shared.record.notified = release.version;
            shared.save();
        }
    }
}

/// A time in the future means the clock was set back since, so check again.
fn is_due(checked_at: i64, now: i64) -> bool {
    !(0..CHECK_INTERVAL_SECONDS).contains(&now.saturating_sub(checked_at))
}

/// Pre-releases are offered only to users who already run one.
fn is_newer(candidate: &str, current: &str) -> bool {
    let (Ok(candidate), Ok(current)) = (Version::parse(candidate), Version::parse(current)) else {
        return false;
    };
    candidate.cmp_precedence(&current).is_gt()
        && (candidate.pre.is_empty() || !current.pre.is_empty())
}

fn parse(bytes: &[u8]) -> Result<Release, String> {
    let invalid = |error: String| format!("官網的版本資訊格式錯誤：{error}");
    let release: Release =
        serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?;
    let version = Version::parse(&release.version).map_err(|error| invalid(error.to_string()))?;
    let clean = |text: &str, limit: usize| {
        let text = text.chars().filter(|ch| !ch.is_control()).take(limit);
        text.collect::<String>().trim().to_owned()
    };
    Ok(Release {
        version: version.to_string(),
        date: clean(&release.date, 20),
        notes: release
            .notes
            .iter()
            .map(|note| clean(note, NOTE_LENGTH))
            .filter(|note| !note.is_empty())
            .take(NOTE_LIMIT)
            .collect(),
    })
}

fn fetch_latest() -> Result<Release, String> {
    // Lets a debug build use a local copy of the website, such as 127.0.0.1:5180.
    #[cfg(debug_assertions)]
    if let Ok(server) = std::env::var("RUST_SCREEN_UPDATE_SERVER") {
        let (host, port) = server.split_once(':').unwrap_or((&server, "80"));
        let port = port.parse().map_err(|_| "連接埠格式錯誤".to_owned())?;
        return parse(&download(host, port, false)?);
    }
    parse(&download(HOST, 443, true)?)
}

struct Handle(*mut std::ffi::c_void);

impl Handle {
    fn new(handle: *mut std::ffi::c_void) -> Result<Self, String> {
        if handle.is_null() {
            return Err(network_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this WinHTTP handle is owned here and closed once.
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Describes the last WinHTTP error of this thread.
fn network_error() -> String {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
    match code {
        ERROR_WINHTTP_NAME_NOT_RESOLVED
        | ERROR_WINHTTP_CANNOT_CONNECT
        | ERROR_WINHTTP_CONNECTION_ERROR
        | ERROR_WINHTTP_TIMEOUT => "無法連線到官網，請確認網路後再試一次".into(),
        ERROR_WINHTTP_SECURE_FAILURE => "無法與官網建立安全連線，請確認電腦的日期與網路設定".into(),
        _ => format!("連線到官網失敗（錯誤 {code}）"),
    }
}

/// Uses the proxy settings of Windows. WinHTTP refuses redirects from HTTPS to HTTP.
fn download(host: &str, port: u16, secure: bool) -> Result<Vec<u8>, String> {
    let check = |ok: i32| {
        if ok == 0 {
            Err(network_error())
        } else {
            Ok(())
        }
    };
    let (agent, host, verb, path) = (wide("RustScreen"), wide(host), wide("GET"), wide(PATH));
    // SAFETY: strings are NUL-terminated and outlive the calls, buffers are passed with
    // their sizes, and every handle is closed after the ones created from it.
    unsafe {
        let session = Handle::new(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        check(WinHttpSetTimeouts(
            session.0, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS,
        ))?;
        let connection = Handle::new(WinHttpConnect(session.0, host.as_ptr(), port, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            if secure { WINHTTP_FLAG_SECURE } else { 0 },
        ))?;
        check(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        check(WinHttpReceiveResponse(request.0, null_mut()))?;
        let mut status = 0_u32;
        let mut size = size_of::<u32>() as u32;
        check(WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &raw mut size,
            null_mut(),
        ))?;
        if status != 200 {
            return Err(format!("官網暫時無法提供版本資訊（HTTP {status}）"));
        }
        let mut body = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            let mut read = 0;
            check(WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &raw mut read,
            ))?;
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&buffer[..read as usize]);
            if body.len() > SIZE_LIMIT {
                return Err("官網的版本資訊過大".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Instant,
    };

    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            date: "2099-01-01".into(),
            notes: vec!["新功能".into()],
        }
    }

    #[test]
    fn stable_versions_are_not_offered_pre_releases() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(is_newer("1.10.0", "1.9.0"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("0.12.0", "1.0.0"));
        assert!(!is_newer("1.0.0+rebuilt", "1.0.0"));
        assert!(!is_newer("1.1.0-beta", "1.0.0"));
        assert!(is_newer("1.1.0-beta.2", "1.1.0-beta"));
        assert!(is_newer("1.1.0", "1.1.0-beta"));
        assert!(!is_newer("latest", "1.0.0"));
    }

    #[test]
    fn checks_are_due_daily_and_after_the_clock_was_set_back() {
        let now = 1_800_000_000;
        assert!(is_due(0, now));
        assert!(!is_due(now, now));
        assert!(!is_due(now - CHECK_INTERVAL_SECONDS + 1, now));
        assert!(is_due(now - CHECK_INTERVAL_SECONDS, now));
        assert!(is_due(now + 60, now));
    }

    #[test]
    fn version_file_is_validated_and_trimmed() {
        let parsed = parse(
            r#"{"version":"1.2.0","date":"2027-01-05","notes":[" a\nb ",""," "],"future":{"x":1}}"#
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.version, "1.2.0");
        assert_eq!(parsed.notes, ["ab"]);
        assert_eq!(parse(br#"{"version":"1.2.0"}"#).unwrap().notes.len(), 0);
        let long = serde_json::to_vec(&Release {
            notes: vec!["長".repeat(5000); 100],
            ..release("1.2.0")
        });
        let long = parse(&long.unwrap()).unwrap();
        assert_eq!(long.notes.len(), NOTE_LIMIT);
        assert_eq!(long.notes[0].chars().count(), NOTE_LENGTH);
        for invalid in ["", "<html>", "{}", r#"{"version":"v1.2"}"#] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
    }

    /// Answers one request on a local port with the given status line and body.
    fn serve(status: &'static str, body: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let length = stream.read(&mut request).unwrap();
            assert!(request[..length].starts_with(b"GET /latest.json HTTP/1.1\r\n"));
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        });
        port
    }

    #[test]
    fn downloads_the_version_file_and_reports_failures() {
        let body = serde_json::to_vec(&release("1.2.0")).unwrap();
        let port = serve("200 OK", body.clone());
        assert_eq!(download("127.0.0.1", port, false), Ok(body));
        let port = serve("404 Not Found", b"{}".to_vec());
        let error = download("127.0.0.1", port, false).unwrap_err();
        assert!(error.contains("404"), "{error}");
        let port = serve("200 OK", vec![b' '; SIZE_LIMIT + 1]);
        let error = download("127.0.0.1", port, false).unwrap_err();
        assert!(error.contains("過大"), "{error}");
        // Nothing listens on this port any more.
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        let error = download("127.0.0.1", port, false).unwrap_err();
        assert!(error.contains("無法連線"), "{error}");
    }

    fn wait_until(done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(5), "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn notifies_once_per_version_and_remembers_skipped_versions() {
        let folder =
            std::env::temp_dir().join(format!("rust-screen-update-{}", std::process::id()));
        let path = folder.join("update.json");
        let start = |enabled, first_check, result: Result<Release, String>| {
            let (sender, found) = mpsc::channel();
            let service = UpdateService::start(
                path.clone(),
                enabled,
                first_check,
                move || result.clone(),
                move |event| {
                    if let Event::Found(release) = event {
                        sender.send(release.version.clone()).unwrap();
                    }
                    true
                },
            );
            (service, found)
        };
        let soon = Duration::ZERO;
        let never = Duration::from_secs(600);
        let second = Duration::from_secs(5);
        let quiet = Duration::from_millis(200);

        // Switched off: no check, unless the user asks. Asking shows no notification.
        let (service, found) = start(false, soon, Ok(release("99.0.0")));
        assert!(found.recv_timeout(quiet).is_err());
        assert_eq!(service.offered(), None);
        service.check_now();
        wait_until(|| service.check() == Check::Finished);
        assert_eq!(service.offered(), Some(release("99.0.0")));
        assert!(found.recv_timeout(quiet).is_err());
        service.clear_check();
        assert_eq!(service.check(), Check::Idle);
        // Switched on: the version found earlier is announced, once.
        service.set_enabled(true);
        assert_eq!(found.recv_timeout(second).unwrap(), "99.0.0");
        wait_until(|| load(&path).notified == "99.0.0");
        drop(service);

        // The next start remembers it, and does not check again on the same day.
        let (service, found) = start(true, soon, Ok(release("99.1.0")));
        assert!(found.recv_timeout(quiet).is_err());
        assert_eq!(service.offered().unwrap().version, "99.0.0");
        service.skip("99.0.0");
        assert_eq!(service.offered(), None);
        assert_eq!(service.newer().unwrap().version, "99.0.0");
        // A later version is offered again.
        service.check_now();
        assert_eq!(found.recv_timeout(second).unwrap(), "99.1.0");
        assert_eq!(service.offered().unwrap().version, "99.1.0");
        drop(service);

        // A failed check keeps what is known and is reported only to a user who asked.
        let (service, found) = start(true, never, Err("離線".into()));
        service.seen("99.1.0");
        service.check_now();
        wait_until(|| service.check() == Check::Failed("離線".into()));
        assert_eq!(service.offered().unwrap().version, "99.1.0");
        assert!(found.recv_timeout(quiet).is_err());
        drop(service);
        fs::remove_dir_all(folder).unwrap();
    }
}
