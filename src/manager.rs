use crate::autostart;
use crate::download::{self, SegmentSpan, TransferControl, TransferOutcome};
use crate::ftp;
use crate::ipc::app_data_dir;
use crate::probe;
use crate::state;
use crate::util;
use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HISTORY_LEN: usize = 60;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn default_download_dir() -> String {
    let base = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    Path::new(&base)
        .join("Downloads")
        .join("QDM")
        .to_string_lossy()
        .into_owned()
}

pub fn categorize_filename(name: &str) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "exe" | "msi" | "msix" | "appx" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "apk"
        | "iso" | "img" => "programs",
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "cab" => "archives",
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "wmv" | "flv" | "m4v" | "ts" => "video",
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" => "audio",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv" | "epub"
        | "json" | "xml" => "documents",
        _ => "other",
    }
    .to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    #[serde(default = "default_download_dir")]
    pub download_dir: String,
    #[serde(default = "default_connections")]
    pub connections: u16,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_min_split")]
    pub min_split: u64,
    #[serde(default)]
    pub chunk_bytes: u64,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub proxy_user: String,
    #[serde(default)]
    pub proxy_pass: String,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub taskbar_widget: bool,
    /// Launch QDM automatically when the user signs in to Windows.
    #[serde(default)]
    pub launch_at_startup: bool,
    /// When launched at startup, stay hidden in the tray (no main window).
    #[serde(default = "default_true")]
    pub startup_minimized: bool,
}

fn default_connections() -> u16 {
    16
}
fn default_max_concurrent() -> usize {
    3
}
fn default_retries() -> u32 {
    5
}
fn default_timeout() -> u64 {
    30
}
fn default_min_split() -> u64 {
    1 << 20
}
fn default_theme() -> String {
    "dark".to_string()
}
fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: default_download_dir(),
            connections: default_connections(),
            max_concurrent: default_max_concurrent(),
            retries: default_retries(),
            timeout_secs: default_timeout(),
            min_split: default_min_split(),
            chunk_bytes: 0,
            proxy: String::new(),
            proxy_user: String::new(),
            proxy_pass: String::new(),
            insecure: false,
            user_agent: String::new(),
            theme: default_theme(),
            minimize_to_tray: true,
            taskbar_widget: true,
            launch_at_startup: false,
            startup_minimized: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub url: String,
    #[serde(default)]
    pub final_url: Option<String>,
    pub filename: String,
    pub dir: String,
    pub path: String,
    pub category: String,
    pub protocol: String,
    pub status: JobStatus,
    pub total: u64,
    pub done: u64,
    pub accepts_ranges: bool,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    pub connections: u16,
    #[serde(default)]
    pub headers: Vec<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub completed_at: Option<u64>,
    #[serde(default)]
    pub elapsed_secs: f64,
    #[serde(default)]
    pub peak_speed_bps: u64,
    /// Ephemeral: a restart was requested while this job was running. The
    /// completion handler performs the reset once the worker closed the file.
    #[serde(skip)]
    pub restart_pending: bool,
    // Ephemeral live metrics (not persisted to disk)
    #[serde(skip)]
    pub speed_bps: u64,
    #[serde(skip)]
    pub eta_secs: Option<u64>,
    #[serde(skip)]
    pub active_conns: usize,
    #[serde(skip)]
    pub conn_limit: usize,
    #[serde(skip)]
    pub rate_limited: bool,
    #[serde(skip)]
    pub speed_history: VecDeque<u64>,
    #[serde(skip)]
    pub spans: Vec<SegmentSpan>,
}

#[derive(Serialize, Clone, Debug)]
pub struct JobView {
    pub id: u64,
    pub url: String,
    pub final_url: Option<String>,
    pub host: String,
    pub filename: String,
    pub dir: String,
    pub path: String,
    pub category: String,
    pub protocol: String,
    pub status: JobStatus,
    pub total: u64,
    pub done: u64,
    pub progress: f64,
    pub accepts_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub connections: u16,
    pub active_conns: usize,
    pub conn_limit: usize,
    pub rate_limited: bool,
    pub speed_bps: u64,
    pub peak_speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub speed_history: Vec<u64>,
    pub spans: Vec<SegmentSpan>,
    pub error: Option<String>,
    pub created_at: u64,
    pub completed_at: Option<u64>,
    pub elapsed_secs: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct UiState {
    pub version: &'static str,
    pub jobs: Vec<JobView>,
    pub settings: Settings,
    pub total_speed_bps: u64,
    pub global_speed_history: Vec<u64>,
    pub total_active_conns: usize,
    pub counts: StatusCounts,
    pub extension_dir: String,
    pub extension_installed: bool,
    pub chrome_connected: bool,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct StatusCounts {
    pub all: usize,
    pub active: usize,
    pub queued: usize,
    pub paused: usize,
    pub completed: usize,
    pub failed: usize,
}

#[derive(Deserialize, Clone, Debug)]
pub struct AddDownloadReq {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub connections: Option<u16>,
    #[serde(default)]
    pub headers: Vec<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub insecure: Option<bool>,
    #[serde(default)]
    pub start_paused: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ProbeReq {
    pub url: String,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProbeResult {
    pub url: String,
    pub filename: String,
    pub total: u64,
    pub accepts_ranges: bool,
    pub protocol: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

struct RunningJob {
    ctrl: Arc<TransferControl>,
    /// Sliding 1.25s window of (timestamp, bytes_received) for rock-steady IDM-like speed display.
    samples: VecDeque<(Instant, u64)>,
    /// Last observed `TransferControl::generation`; a change means the transfer
    /// initialized resume state and the sample window must restart.
    generation: u64,
    started_at: Instant,
    base_elapsed: f64,
}

#[derive(Serialize, Deserialize, Default)]
struct PersistedQueue {
    next_id: u64,
    jobs: Vec<Job>,
}

struct Inner {
    next_id: u64,
    jobs: Vec<Job>,
    running: HashMap<u64, RunningJob>,
    settings: Settings,
    global_speed_history: VecDeque<u64>,
    tick_counter: u64,
    chrome_last_seen: Option<Instant>,
}

pub struct DownloadManager {
    inner: Arc<Mutex<Inner>>,
    rt: tokio::runtime::Handle,
}

fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

fn queue_path() -> PathBuf {
    app_data_dir().join("queue.json")
}

fn extension_dir_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("extension");
        if p.exists() {
            return p;
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let p_qdm = PathBuf::from(&local)
            .join("Programs")
            .join("QDM")
            .join("extension");
        if p_qdm.exists() {
            return p_qdm;
        }
        let p = PathBuf::from(local)
            .join("Programs")
            .join("rdm")
            .join("extension");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("extension")
}

fn atomic_write_json<T: Serialize>(path: &Path, val: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(val)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn load_settings() -> Settings {
    if let Ok(data) = std::fs::read(settings_path())
        && let Ok(mut s) = serde_json::from_slice::<Settings>(&data)
    {
        if s.download_dir.is_empty() {
            s.download_dir = default_download_dir();
        }
        if s.connections == 0 {
            s.connections = 16;
        }
        if s.max_concurrent == 0 {
            s.max_concurrent = 3;
        }
        sync_startup_from_os(&mut s);
        return s;
    }
    let mut s = Settings::default();
    sync_startup_from_os(&mut s);
    s
}

/// The Windows Run key (and Task Manager's Startup toggle) is the source of truth,
/// so the QDM switch stays accurate even if the user changes it elsewhere.
fn sync_startup_from_os(s: &mut Settings) {
    s.launch_at_startup = autostart::is_enabled();
    if let Some(min) = autostart::registered_minimized() {
        s.startup_minimized = min;
    }
}

fn load_queue() -> PersistedQueue {
    if let Ok(data) = std::fs::read(queue_path())
        && let Ok(mut q) = serde_json::from_slice::<PersistedQueue>(&data)
    {
        for j in &mut q.jobs {
            if matches!(j.status, JobStatus::Downloading | JobStatus::Probing) {
                j.status = JobStatus::Paused;
            }
            if j.category.is_empty() {
                j.category = categorize_filename(&j.filename);
            }
            // queue.json is checkpointed only every ~5 s while a transfer runs;
            // after an unclean shutdown the sidecar can be further ahead. Use it
            // for the displayed progress (resume itself re-validates the sidecar
            // against the probe before trusting any bytes).
            if matches!(j.status, JobStatus::Paused | JobStatus::Failed)
                && j.total > 0
                && let Ok(Some(s)) = state::load(&download::state_path(Path::new(&j.path)))
            {
                let url_matches =
                    s.url == j.url || j.final_url.as_deref() == Some(s.url.as_str());
                if url_matches && s.total == j.total {
                    let remaining: u64 = s
                        .segments
                        .iter()
                        .chain(s.inflight.iter())
                        .map(|x| x.end.saturating_sub(x.start))
                        .sum();
                    let done = j.total.saturating_sub(remaining);
                    if done > j.done {
                        j.done = done;
                    }
                }
            }
        }
        if q.next_id == 0 {
            q.next_id = q.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        }
        return q;
    }
    PersistedQueue {
        next_id: 1,
        jobs: Vec::new(),
    }
}

fn sync_host_json(settings: &Settings) {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("host.json"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(&local)
                .join("Programs")
                .join("QDM")
                .join("host.json"),
        );
        candidates.push(
            PathBuf::from(local)
                .join("Programs")
                .join("rdm")
                .join("host.json"),
        );
    }
    for path in candidates {
        if !path.exists() {
            continue;
        }
        if let Ok(data) = std::fs::read(&path)
            && let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&data)
            && let Some(obj) = v.as_object_mut()
        {
            obj.insert(
                "download_dir".into(),
                serde_json::Value::String(settings.download_dir.clone()),
            );
            obj.insert(
                "connections".into(),
                serde_json::Value::Number(settings.connections.into()),
            );
            let _ = atomic_write_json(&path, &v);
        }
    }
}

fn path_is_claimed(cand: &Path, jobs: &[Job], ignore_job_id: Option<u64>) -> bool {
    if cand.exists() || download::state_path(cand).exists() {
        return true;
    }
    let cand_str = cand.to_string_lossy();
    jobs.iter().any(|x| {
        if Some(x.id) == ignore_job_id {
            return false;
        }
        // Any non-completed job (Queued/Probing/Downloading/Paused/Failed) owns its target path
        // exclusively so concurrent or cancelled downloads can never collide or delete each other's file.
        x.status != JobStatus::Completed && x.path.eq_ignore_ascii_case(&cand_str)
    })
}

fn unique_path_for_jobs(path: PathBuf, jobs: &[Job], ignore_job_id: Option<u64>) -> PathBuf {
    if !path_is_claimed(&path, jobs, ignore_job_id) {
        return path;
    }
    let parent = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for i in 1..10_000 {
        let cand = parent.join(format!("{stem} ({i}){ext}"));
        if !path_is_claimed(&cand, jobs, ignore_job_id) {
            return cand;
        }
    }
    path
}

fn build_headers(
    url: &str,
    extra: &[String],
    referer: Option<&str>,
    cookie: Option<&str>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
    if let Some(r) = referer
        && !r.trim().is_empty()
        && let Ok(v) = HeaderValue::from_str(r.trim())
    {
        headers.append(reqwest::header::REFERER, v);
    }
    if let Some(c) = cookie
        && !c.trim().is_empty()
        && let Ok(v) = HeaderValue::from_str(c.trim())
    {
        headers.append(reqwest::header::COOKIE, v);
    }
    for raw in extra {
        if let Some((k, v)) = raw.split_once(':')
            && let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.trim().as_bytes()),
                HeaderValue::from_str(v.trim()),
            )
        {
            headers.append(hn, hv);
        }
    }
    if let Ok(u) = url::Url::parse(url)
        && !u.username().is_empty()
    {
        use base64::Engine as _;
        let pair = format!("{}:{}", u.username(), u.password().unwrap_or(""));
        let token = base64::engine::general_purpose::STANDARD.encode(pair);
        if let Ok(v) = HeaderValue::from_str(&format!("Basic {token}")) {
            headers.append(AUTHORIZATION, v);
        }
    }
    Ok(headers)
}

fn build_client(
    headers: &HeaderMap,
    conns: u16,
    timeout_secs: u64,
    user_agent: Option<&str>,
    proxy: Option<&str>,
    proxy_user: Option<&str>,
    proxy_pass: Option<&str>,
    insecure: bool,
    http1_only: bool,
) -> Result<reqwest::Client> {
    let ua = user_agent
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
        });
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(timeout_secs.max(5)))
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(60))
        .cookie_store(true)
        .danger_accept_invalid_certs(insecure)
        .user_agent(ua)
        .default_headers(headers.clone())
        .pool_max_idle_per_host(conns as usize + 4);
    if http1_only {
        b = b.http1_only();
    }
    if let Some(px) = proxy
        && !px.trim().is_empty()
    {
        let mut p =
            reqwest::Proxy::all(px.trim()).with_context(|| format!("invalid proxy {px}"))?;
        if let Some(u) = proxy_user
            && !u.is_empty()
        {
            p = p.basic_auth(u, proxy_pass.unwrap_or(""));
        }
        b = b.proxy(p);
    }
    b.build().context("build HTTP client")
}

#[cfg(windows)]
fn shell_open(target: &str) -> Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lpoperation: *const u16,
            lpfile: *const u16,
            lpparameters: *const u16,
            lpdirectory: *const u16,
            nshowcmd: i32,
        ) -> isize;
    }
    let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let file: Vec<u16> = OsStr::new(target).encode_wide().chain(Some(0)).collect();
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            5, // SW_SHOW
        )
    };
    if res <= 32 {
        bail!("Windows ShellExecute failed (code {res}) for {target}");
    }
    Ok(())
}

#[cfg(not(windows))]
fn shell_open(_target: &str) -> Result<()> {
    Ok(())
}

impl DownloadManager {
    pub fn new(rt: tokio::runtime::Handle) -> Arc<Self> {
        let settings = load_settings();
        let q = load_queue();
        let mut hist = VecDeque::with_capacity(HISTORY_LEN);
        for _ in 0..HISTORY_LEN {
            hist.push_back(0);
        }
        let mgr = Arc::new(Self {
            inner: Arc::new(Mutex::new(Inner {
                next_id: q.next_id.max(1),
                jobs: q.jobs,
                running: HashMap::new(),
                settings,
                global_speed_history: hist,
                tick_counter: 0,
                chrome_last_seen: None,
            })),
            rt,
        });
        mgr.start_background_loop();
        mgr
    }

    fn start_background_loop(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        self.rt.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                mgr.poll_tick();
            }
        });
    }

    fn persist_locked(inner: &Inner) {
        let q = PersistedQueue {
            next_id: inner.next_id,
            jobs: inner.jobs.clone(),
        };
        let _ = atomic_write_json(&queue_path(), &q);
    }

    fn poll_tick(self: &Arc<Self>) {
        let to_launch: Vec<u64>;
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            inner.tick_counter = inner.tick_counter.wrapping_add(1);
            let push_hist = inner.tick_counter % 2 == 0;
            // Checkpoint live progress into queue.json every ~5 s while transfers run so a
            // crash/kill leaves an accurate `done` (the 1 s sidecar is still the resume
            // source of truth; this keeps the list/percentage correct after restart).
            let persist_progress = inner.tick_counter % 20 == 0;
            let now = Instant::now();
            let mut total_speed: u64 = 0;

            let running_ids: Vec<u64> = inner.running.keys().copied().collect();
            for id in running_ids {
                let mut snap_done = 0u64;
                let mut snap_total = 0u64;
                let mut snap_active = 0usize;
                let mut snap_limit = 0usize;
                let mut snap_rl = false;
                let mut snap_spans = Vec::new();
                let mut snap_speed = 0u64;
                let mut snap_elapsed = 0.0f64;

                if let Some(rj) = inner.running.get_mut(&id) {
                    let done = rj.ctrl.done.load(Ordering::Relaxed);
                    let recv = rj.ctrl.received.load(Ordering::Relaxed).max(done);
                    let total = rj.ctrl.total.load(Ordering::Relaxed);
                    let generation = rj.ctrl.generation.load(Ordering::Relaxed);
                    if generation != rj.generation {
                        rj.generation = generation;
                        rj.samples.clear();
                    }
                    rj.samples.push_back((now, recv));
                    while rj.samples.len() > 2
                        && now.duration_since(rj.samples.front().unwrap().0)
                            > Duration::from_millis(1250)
                    {
                        rj.samples.pop_front();
                    }
                    let bps = if let (Some(&(t0, b0)), Some(&(t1, b1))) =
                        (rj.samples.front(), rj.samples.back())
                    {
                        let dt = t1.duration_since(t0).as_secs_f64();
                        if dt >= 0.15 {
                            (b1.saturating_sub(b0) as f64 / dt).max(0.0) as u64
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                    snap_done = done;
                    snap_total = total;
                    snap_active = rj.ctrl.active.load(Ordering::Relaxed);
                    snap_limit = rj.ctrl.limit.load(Ordering::Relaxed);
                    snap_rl = rj.ctrl.rate_limited.load(Ordering::Relaxed);
                    snap_spans = rj.ctrl.spans_snapshot();
                    snap_speed = bps;
                    snap_elapsed = rj.base_elapsed + now.duration_since(rj.started_at).as_secs_f64();
                }

                if let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) {
                    job.done = snap_done;
                    if snap_total > 0 {
                        job.total = snap_total;
                    }
                    job.active_conns = snap_active;
                    job.conn_limit = snap_limit;
                    job.rate_limited = snap_rl;
                    job.spans = snap_spans;
                    job.speed_bps = snap_speed;
                    if snap_speed > job.peak_speed_bps {
                        job.peak_speed_bps = snap_speed;
                    }
                    job.elapsed_secs = snap_elapsed;
                    job.eta_secs = if job.total > job.done && snap_speed > 0 {
                        Some((job.total - job.done) / snap_speed)
                    } else {
                        None
                    };
                    if push_hist {
                        if job.speed_history.len() >= HISTORY_LEN {
                            job.speed_history.pop_front();
                        }
                        job.speed_history.push_back(snap_speed);
                    }
                    total_speed = total_speed.saturating_add(snap_speed);
                }
            }

            if push_hist {
                if inner.global_speed_history.len() >= HISTORY_LEN {
                    inner.global_speed_history.pop_front();
                }
                inner.global_speed_history.push_back(total_speed);
            }

            if persist_progress && !inner.running.is_empty() {
                Self::persist_locked(&inner);
            }

            let active_now = inner.running.len();
            let slots = inner.settings.max_concurrent.saturating_sub(active_now);
            if slots > 0 {
                to_launch = inner
                    .jobs
                    .iter()
                    .filter(|j| j.status == JobStatus::Queued)
                    .take(slots)
                    .map(|j| j.id)
                    .collect();
            } else {
                to_launch = Vec::new();
            }
        }

        for id in to_launch {
            self.launch_job(id);
        }
    }

    pub fn add_job(self: &Arc<Self>, req: AddDownloadReq) -> Result<u64> {
        let url_trim = req.url.trim().to_string();
        let parsed = url::Url::parse(&url_trim).with_context(|| format!("invalid URL {url_trim}"))?;
        let scheme = parsed.scheme().to_ascii_lowercase();
        if scheme != "http" && scheme != "https" && scheme != "ftp" {
            bail!("unsupported scheme {scheme:?} (expected http, https, or ftp)");
        }

        let id;
        let should_launch;
        {
            let mut inner = self.inner.lock().map_err(|_| anyhow::anyhow!("lock poisoned"))?;
            let dir = req
                .dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| inner.settings.download_dir.clone());
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("create download directory {dir}"))?;

            let raw_name = req
                .filename
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(util::sanitize)
                .unwrap_or_else(|| util::url_filename(&url_trim));
            let path = unique_path_for_jobs(PathBuf::from(&dir).join(&raw_name), &inner.jobs, None);
            let final_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&raw_name)
                .to_string();
            let category = categorize_filename(&final_name);
            let protocol = match scheme.as_str() {
                "https" => "HTTPS",
                "http" => "HTTP",
                "ftp" => "FTP",
                _ => "HTTP",
            }
            .to_string();

            id = inner.next_id;
            inner.next_id += 1;

            let conns = req
                .connections
                .filter(|&c| c > 0)
                .unwrap_or(inner.settings.connections)
                .clamp(1, 64);

            let job = Job {
                id,
                url: url_trim,
                final_url: None,
                filename: final_name,
                dir,
                path: path.to_string_lossy().into_owned(),
                category,
                protocol,
                status: if req.start_paused {
                    JobStatus::Paused
                } else {
                    JobStatus::Queued
                },
                total: 0,
                done: 0,
                accepts_ranges: false,
                etag: None,
                last_modified: None,
                content_type: None,
                connections: conns,
                headers: req.headers,
                referer: req.referer.filter(|s| !s.trim().is_empty()),
                cookie: req.cookie.filter(|s| !s.trim().is_empty()),
                user_agent: req.user_agent.filter(|s| !s.trim().is_empty()),
                proxy: req.proxy.filter(|s| !s.trim().is_empty()),
                insecure: req.insecure.unwrap_or(inner.settings.insecure),
                error: None,
                created_at: now_unix(),
                completed_at: None,
                elapsed_secs: 0.0,
                peak_speed_bps: 0,
                restart_pending: false,
                speed_bps: 0,
                eta_secs: None,
                active_conns: 0,
                conn_limit: conns as usize,
                rate_limited: false,
                speed_history: VecDeque::from(vec![0; HISTORY_LEN]),
                spans: Vec::new(),
            };
            inner.jobs.insert(0, job);
            Self::persist_locked(&inner);
            should_launch = !req.start_paused && inner.running.len() < inner.settings.max_concurrent;
        }

        if should_launch {
            self.launch_job(id);
        }
        Ok(id)
    }

    pub fn probe_url_async(&self, req: ProbeReq) -> Result<ProbeResult> {
        let settings = self
            .inner
            .lock()
            .map(|g| g.settings.clone())
            .unwrap_or_default();
        self.rt.block_on(async move {
            let url_trim = req.url.trim().to_string();
            let u = url::Url::parse(&url_trim).with_context(|| format!("invalid URL {url_trim}"))?;
            let scheme = u.scheme().to_ascii_lowercase();
            if scheme == "ftp" {
                return Ok(ProbeResult {
                    url: url_trim.clone(),
                    filename: util::url_filename(&url_trim),
                    total: 0,
                    accepts_ranges: true,
                    protocol: "FTP".into(),
                    content_type: None,
                    etag: None,
                    last_modified: None,
                });
            }
            if scheme != "http" && scheme != "https" {
                bail!("unsupported scheme {scheme:?}");
            }
            let headers = build_headers(
                &url_trim,
                &[],
                req.referer.as_deref(),
                req.cookie.as_deref(),
            )?;
            let proxy = req
                .proxy
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    if settings.proxy.trim().is_empty() {
                        None
                    } else {
                        Some(settings.proxy.as_str())
                    }
                });
            let ua = req
                .user_agent
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    if settings.user_agent.trim().is_empty() {
                        None
                    } else {
                        Some(settings.user_agent.as_str())
                    }
                });
            let insecure = req.insecure || settings.insecure;
            let c1 = build_client(
                &headers,
                2,
                15,
                ua,
                proxy,
                Some(&settings.proxy_user),
                Some(&settings.proxy_pass),
                insecure,
                true,
            )?;
            let (p, h2) = match probe::probe(&c1, &url_trim).await {
                Ok(p) => (p, false),
                Err(_) => {
                    let c2 = build_client(
                        &headers,
                        2,
                        15,
                        ua,
                        proxy,
                        Some(&settings.proxy_user),
                        Some(&settings.proxy_pass),
                        insecure,
                        false,
                    )?;
                    (probe::probe(&c2, &url_trim).await?, true)
                }
            };
            let protocol = if h2 {
                "H2".to_string()
            } else if p.url.starts_with("https://") {
                "HTTPS".to_string()
            } else {
                "HTTP".to_string()
            };
            Ok(ProbeResult {
                filename: util::filename_for(&p),
                url: p.url,
                total: p.total,
                accepts_ranges: p.accepts_ranges,
                protocol,
                content_type: p.content_type,
                etag: p.etag,
                last_modified: p.last_modified,
            })
        })
    }

    fn launch_job(self: &Arc<Self>, id: u64) {
        let (job_snap, settings, ctrl);
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if inner.running.contains_key(&id) {
                return;
            }
            let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) else {
                return;
            };
            if matches!(
                job.status,
                JobStatus::Completed | JobStatus::Downloading | JobStatus::Probing
            ) {
                return;
            }
            job.status = JobStatus::Probing;
            job.error = None;
            job.rate_limited = false;
            job_snap = job.clone();
            let c = Arc::new(TransferControl::new(
                job_snap.total,
                job_snap.connections as usize,
            ));
            c.received.store(job_snap.done, Ordering::Relaxed);
            c.done.store(job_snap.done, Ordering::Relaxed);
            let now = Instant::now();
            let mut samples = VecDeque::with_capacity(8);
            samples.push_back((now, job_snap.done));
            inner.running.insert(
                id,
                RunningJob {
                    ctrl: c.clone(),
                    samples,
                    generation: 0,
                    started_at: now,
                    base_elapsed: job_snap.elapsed_secs,
                },
            );
            settings = inner.settings.clone();
            ctrl = c;
            Self::persist_locked(&inner);
        }

        let mgr = Arc::clone(self);
        self.rt.spawn(async move {
            let result = mgr.run_job_task(job_snap, settings, ctrl.clone()).await;
            let Ok(mut inner) = mgr.inner.lock() else {
                return;
            };
            let elapsed = inner
                .running
                .remove(&id)
                .map(|r| r.base_elapsed + r.started_at.elapsed().as_secs_f64());

            // A Restart clicked while the job was running is deferred to this
            // point: the worker has now exited and closed the file handle, so the
            // reset/delete can safely run and the job can actually relaunch. The
            // job.path may be shared with another (completed) entry, in which
            // case restart gets a fresh name instead of deleting that file.
            let restart_pending = inner
                .jobs
                .iter()
                .find(|j| j.id == id)
                .map(|j| j.restart_pending)
                .unwrap_or(false);
            let mut replacement_path: Option<PathBuf> = None;
            if restart_pending
                && let Some(j) = inner.jobs.iter().find(|j| j.id == id)
            {
                let path_str = j.path.clone();
                let p = PathBuf::from(&path_str);
                let shared = inner
                    .jobs
                    .iter()
                    .any(|x| x.id != id && x.path.eq_ignore_ascii_case(&path_str));
                if shared {
                    replacement_path = Some(unique_path_for_jobs(p, &inner.jobs, Some(id)));
                } else {
                    let _ = std::fs::remove_file(download::state_path(&p));
                    let _ = std::fs::remove_file(&p);
                }
            }

            let mut relaunch = false;
            if let Some(job) = inner.jobs.iter_mut().find(|j| j.id == id) {
                job.active_conns = 0;
                job.speed_bps = 0;
                job.eta_secs = None;
                if let Some(el) = elapsed {
                    job.elapsed_secs = el;
                }
                if restart_pending {
                    job.restart_pending = false;
                    if let Some(new_p) = replacement_path {
                        if let Some(name) = new_p.file_name().and_then(|s| s.to_str()) {
                            job.filename = name.to_string();
                        }
                        job.path = new_p.to_string_lossy().into_owned();
                    }
                    job.done = 0;
                    job.elapsed_secs = 0.0;
                    job.peak_speed_bps = 0;
                    job.error = None;
                    job.completed_at = None;
                    job.spans.clear();
                    job.speed_history = VecDeque::from(vec![0; HISTORY_LEN]);
                    job.status = JobStatus::Queued;
                    relaunch = true;
                } else {
                    match result {
                        Ok(TransferOutcome::Completed) => {
                            if !Path::new(&job.path).exists() {
                                job.status = JobStatus::Failed;
                                job.error = Some(format!(
                                    "Output file missing after completion: {}",
                                    job.path
                                ));
                            } else {
                                job.status = JobStatus::Completed;
                                if job.total > 0 {
                                    job.done = job.total;
                                } else {
                                    job.done = ctrl.done.load(Ordering::Relaxed);
                                    job.total = job.done;
                                }
                                job.spans.clear();
                                job.error = None;
                                job.completed_at = Some(now_unix());
                            }
                        }
                        Ok(TransferOutcome::Paused) => {
                            job.status = JobStatus::Paused;
                            job.done = ctrl.done.load(Ordering::Relaxed);
                        }
                        Err(e) => {
                            if ctrl.is_cancelled() && !ctrl.rate_limited.load(Ordering::Relaxed) {
                                job.status = JobStatus::Paused;
                            } else {
                                job.status = JobStatus::Failed;
                                job.error = Some(format!("{e:#}"));
                            }
                            job.done = ctrl.done.load(Ordering::Relaxed);
                        }
                    }
                }
            }
            let can_relaunch = relaunch && inner.running.len() < inner.settings.max_concurrent;
            Self::persist_locked(&inner);
            drop(inner);
            if can_relaunch {
                mgr.launch_job(id);
            }
        });
    }

    async fn run_job_task(
        self: &Arc<Self>,
        job: Job,
        settings: Settings,
        ctrl: Arc<TransferControl>,
    ) -> Result<TransferOutcome> {
        std::fs::create_dir_all(&job.dir)?;

        let parsed = url::Url::parse(&job.url)?;
        if parsed.scheme().eq_ignore_ascii_case("ftp") {
            {
                if let Ok(mut inner) = self.inner.lock()
                    && let Some(j) = inner.jobs.iter_mut().find(|x| x.id == job.id)
                {
                    j.status = JobStatus::Downloading;
                }
            }
            return ftp::download_with_control(&job.url, Path::new(&job.path), true, Some(ctrl))
                .await;
        }

        let headers = build_headers(
            &job.url,
            &job.headers,
            job.referer.as_deref(),
            job.cookie.as_deref(),
        )?;
        let proxy = job
            .proxy
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if settings.proxy.trim().is_empty() {
                    None
                } else {
                    Some(settings.proxy.as_str())
                }
            });
        let ua = job
            .user_agent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if settings.user_agent.trim().is_empty() {
                    None
                } else {
                    Some(settings.user_agent.as_str())
                }
            });
        let insecure = job.insecure || settings.insecure;

        let c1 = build_client(
            &headers,
            job.connections,
            settings.timeout_secs,
            ua,
            proxy,
            Some(&settings.proxy_user),
            Some(&settings.proxy_pass),
            insecure,
            true,
        )?;
        let c2 = build_client(
            &headers,
            job.connections,
            settings.timeout_secs,
            ua,
            proxy,
            Some(&settings.proxy_user),
            Some(&settings.proxy_pass),
            insecure,
            false,
        )?;

        if ctrl.is_cancelled() {
            return Ok(TransferOutcome::Paused);
        }

        let (client, p, is_h2) =
            match probe::probe_with_cancel(&c1, &job.url, Some(&ctrl.cancel)).await {
                Ok(p) => (c1, p, false),
                Err(_) => {
                    let p =
                        probe::probe_with_cancel(&c2, &job.url, Some(&ctrl.cancel)).await?;
                    (c2, p, true)
                }
            };

        if ctrl.is_cancelled() {
            return Ok(TransferOutcome::Paused);
        }

        // Resolve final filename/path if not already partially downloaded
        let out_path: PathBuf;
        let existing_state: Option<state::Sidecar>;
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("lock poisoned"))?;
            let existing_path = PathBuf::from(&job.path);
            let other_owns_existing = inner.jobs.iter().any(|x| {
                x.id != job.id
                    && x.status != JobStatus::Completed
                    && x.path.eq_ignore_ascii_case(&job.path)
            });
            // Only resume an existing .rdm-state sidecar if this job genuinely owns that path
            // (never hijack another paused/active job's partial file!). The sidecar is
            // validated against the probe response, so persisted `job.done` must not gate
            // resume: after an unclean shutdown/kill queue.json still says done=0 while the
            // sidecar holds the real progress, and gating on it silently restarted from 0.
            let existing_sidecar = if !other_owns_existing {
                state::load(&download::state_path(&existing_path))
                    .ok()
                    .flatten()
                    .filter(|s| state::matches(s, &p))
            } else {
                None
            };

            // Reuse this job's own partial path when it already has a file or a
            // sidecar: that is its previous attempt, so resuming/restarting it in
            // place is correct. Allocating a "(N)" name here strands the partial
            // and silently downloads the whole file again.
            let owns_existing_path = !other_owns_existing
                && (existing_path.exists() || download::state_path(&existing_path).exists());
            let chosen = if existing_sidecar.is_some() || owns_existing_path {
                existing_path
            } else {
                let server_name = util::filename_for(&p);
                let use_name = if job.filename == util::url_filename(&job.url)
                    && !server_name.is_empty()
                    && server_name != "download"
                {
                    server_name
                } else {
                    job.filename.clone()
                };
                let candidate = PathBuf::from(&job.dir).join(&use_name);
                unique_path_for_jobs(candidate, &inner.jobs, Some(job.id))
            };

            let final_name = chosen
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&job.filename)
                .to_string();

            if let Some(j) = inner.jobs.iter_mut().find(|x| x.id == job.id) {
                j.final_url = Some(p.url.clone());
                j.filename = final_name.clone();
                j.path = chosen.to_string_lossy().into_owned();
                j.category = categorize_filename(&final_name);
                j.total = p.total;
                j.accepts_ranges = p.accepts_ranges;
                j.etag = p.etag.clone();
                j.last_modified = p.last_modified.clone();
                j.content_type = p.content_type.clone();
                j.protocol = if is_h2 {
                    "H2".into()
                } else if p.url.starts_with("https://") {
                    "HTTPS".into()
                } else {
                    "HTTP".into()
                };
                j.status = JobStatus::Downloading;
            }
            Self::persist_locked(&inner);
            out_path = chosen;
            existing_state = existing_sidecar;
        }

        if p.total == 0 || !p.accepts_ranges || p.total <= settings.min_split {
            return download::single_with_control(&client, &p, &out_path, Some(ctrl), true).await;
        }

        // 0 = continuous full-segment streams with dynamic mid-flight work stealing.
        let chunk = settings.chunk_bytes;

        let opts = download::Options {
            connections: job.connections as usize,
            chunk,
            min_split: settings.min_split,
            retries: settings.retries,
        };

        download::segmented_with_control(
            &client,
            &p,
            &out_path,
            existing_state,
            opts,
            true,
            Some(ctrl),
            false,
        )
        .await
    }

    pub fn pause_job(&self, id: u64) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(r) = inner.running.get(&id) {
                r.ctrl.request_cancel();
            } else if let Some(j) = inner.jobs.iter_mut().find(|x| x.id == id)
                && j.status == JobStatus::Queued
            {
                j.status = JobStatus::Paused;
                Self::persist_locked(&inner);
            }
        }
    }

    pub fn resume_job(self: &Arc<Self>, id: u64) {
        let launch_now;
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if inner.running.contains_key(&id) {
                return;
            }
            let Some(j) = inner.jobs.iter_mut().find(|x| x.id == id) else {
                return;
            };
            if matches!(j.status, JobStatus::Paused | JobStatus::Failed) {
                j.status = JobStatus::Queued;
                j.error = None;
                Self::persist_locked(&inner);
                launch_now = inner.running.len() < inner.settings.max_concurrent;
            } else {
                launch_now = false;
            }
        }
        if launch_now {
            self.launch_job(id);
        }
    }

    pub fn restart_job(self: &Arc<Self>, id: u64) {
        let launch_now;
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if let Some(r) = inner.running.get(&id) {
                // The worker holds the output with FILE_SHARE_READ: deleting it
                // now fails and the exit handler would overwrite the Queued
                // state with Paused. Defer the full reset to that exit path.
                r.ctrl.request_cancel();
                if let Some(j) = inner.jobs.iter_mut().find(|x| x.id == id) {
                    j.restart_pending = true;
                }
                return;
            }
            if let Some(pos) = inner.jobs.iter().position(|x| x.id == id) {
                let path_str = inner.jobs[pos].path.clone();
                let p = PathBuf::from(&path_str);
                let shared_with_other = inner
                    .jobs
                    .iter()
                    .any(|x| x.id != id && x.path.eq_ignore_ascii_case(&path_str));
                let replacement_path = if !shared_with_other {
                    let _ = std::fs::remove_file(download::state_path(&p));
                    let _ = std::fs::remove_file(&p);
                    None
                } else {
                    Some(unique_path_for_jobs(p, &inner.jobs, Some(id)))
                };
                let j = &mut inner.jobs[pos];
                if let Some(new_p) = replacement_path {
                    if let Some(name) = new_p.file_name().and_then(|s| s.to_str()) {
                        j.filename = name.to_string();
                    }
                    j.path = new_p.to_string_lossy().into_owned();
                }
                j.done = 0;
                j.elapsed_secs = 0.0;
                j.peak_speed_bps = 0;
                j.error = None;
                j.completed_at = None;
                j.spans.clear();
                j.speed_history = VecDeque::from(vec![0; HISTORY_LEN]);
                j.status = JobStatus::Queued;
                Self::persist_locked(&inner);
                launch_now = !inner.running.contains_key(&id)
                    && inner.running.len() < inner.settings.max_concurrent;
            } else {
                launch_now = false;
            }
        }
        if launch_now {
            self.launch_job(id);
        }
    }

    pub fn remove_job(&self, id: u64, delete_files: bool) {
        let path_to_delete: Option<PathBuf>;
        {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            if let Some(r) = inner.running.get(&id) {
                r.ctrl.request_cancel();
            }
            if let Some(pos) = inner.jobs.iter().position(|x| x.id == id) {
                let removed = inner.jobs.remove(pos);
                let still_referenced = inner
                    .jobs
                    .iter()
                    .any(|x| x.path.eq_ignore_ascii_case(&removed.path));
                path_to_delete = if delete_files && !still_referenced {
                    Some(PathBuf::from(removed.path))
                } else {
                    None
                };
                Self::persist_locked(&inner);
            } else {
                path_to_delete = None;
            }
        }
        if let Some(p) = path_to_delete {
            let inner_arc = Arc::clone(&self.inner);
            self.rt.spawn(async move {
                // Wait until the cancelled job's worker task has actually exited and closed its file handle.
                for _ in 0..40 {
                    let still_running = inner_arc
                        .lock()
                        .map(|g| g.running.contains_key(&id))
                        .unwrap_or(false);
                    if !still_running {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                // Re-verify no other job claimed this path before deleting from disk.
                let p_str = p.to_string_lossy().into_owned();
                let still_referenced = inner_arc
                    .lock()
                    .map(|g| g.jobs.iter().any(|x| x.path.eq_ignore_ascii_case(&p_str)))
                    .unwrap_or(true);
                if !still_referenced {
                    let _ = std::fs::remove_file(download::state_path(&p));
                    let _ = std::fs::remove_file(&p);
                }
            });
        }
    }

    pub fn pause_all(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            for r in inner.running.values() {
                r.ctrl.request_cancel();
            }
            for j in &mut inner.jobs {
                if j.status == JobStatus::Queued {
                    j.status = JobStatus::Paused;
                }
            }
            Self::persist_locked(&inner);
        }
    }

    pub fn resume_all(self: &Arc<Self>) {
        if let Ok(mut inner) = self.inner.lock() {
            for j in &mut inner.jobs {
                if matches!(j.status, JobStatus::Paused | JobStatus::Failed) {
                    j.status = JobStatus::Queued;
                    j.error = None;
                }
            }
            Self::persist_locked(&inner);
        }
        self.poll_tick();
    }

    pub fn clear_completed(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.jobs.retain(|j| j.status != JobStatus::Completed);
            Self::persist_locked(&inner);
        }
    }

    pub fn mark_chrome_seen(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.chrome_last_seen = Some(Instant::now());
        }
    }

    pub fn update_settings(&self, mut next: Settings) -> Result<Settings> {
        if next.download_dir.trim().is_empty() {
            next.download_dir = default_download_dir();
        }
        next.connections = next.connections.clamp(1, 64);
        next.max_concurrent = next.max_concurrent.clamp(1, 16);
        next.timeout_secs = next.timeout_secs.clamp(5, 300);
        next.retries = next.retries.clamp(1, 30);
        if next.theme != "light" && next.theme != "dark" {
            next.theme = "dark".into();
        }
        std::fs::create_dir_all(&next.download_dir)
            .with_context(|| format!("create {}", next.download_dir))?;

        // Only touch the registry when the startup options actually changed, so
        // unrelated saves (theme, folder) never override a Task Manager choice.
        let (prev_launch, prev_min) = self
            .inner
            .lock()
            .map(|g| (g.settings.launch_at_startup, g.settings.startup_minimized))
            .unwrap_or((!next.launch_at_startup, !next.startup_minimized));
        if prev_launch != next.launch_at_startup
            || (next.launch_at_startup && prev_min != next.startup_minimized)
        {
            autostart::apply(next.launch_at_startup, next.startup_minimized)
                .context("update Windows startup entry")?;
        }

        atomic_write_json(&settings_path(), &next)?;
        sync_host_json(&next);
        if let Ok(mut inner) = self.inner.lock() {
            inner.settings = next.clone();
        }
        Ok(next)
    }

    pub fn current_theme(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.settings.theme.clone())
            .unwrap_or_else(|_| "dark".into())
    }

    pub fn minimize_to_tray(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.settings.minimize_to_tray)
            .unwrap_or(true)
    }

    pub fn taskbar_widget_enabled(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.settings.taskbar_widget)
            .unwrap_or(true)
    }

    pub fn open_file(&self, id: u64) -> Result<()> {
        let path = self
            .inner
            .lock()
            .ok()
            .and_then(|g| g.jobs.iter().find(|j| j.id == id).map(|j| j.path.clone()))
            .context("download not found")?;
        if !Path::new(&path).exists() {
            bail!("file does not exist: {path}");
        }
        shell_open(&path)
    }

    pub fn reveal_in_explorer(&self, id: u64) -> Result<()> {
        let (path, dir) = self
            .inner
            .lock()
            .ok()
            .and_then(|g| {
                g.jobs
                    .iter()
                    .find(|j| j.id == id)
                    .map(|j| (j.path.clone(), j.dir.clone()))
            })
            .context("download not found")?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if Path::new(&path).exists() {
                // Explorer parses its command line itself. The switch and path must be a
                // single raw argument and only the path may be quoted: passing
                // `/select,<path>` through `arg()` lets std quote the *whole* token when
                // the filename contains a space, and Explorer then fails to parse the
                // switch and falls back to its default folder.
                std::process::Command::new("explorer")
                    .raw_arg(format!("/select,\"{path}\""))
                    .spawn()?;
            } else {
                std::process::Command::new("explorer").arg(&dir).spawn()?;
            }
        }
        Ok(())
    }

    pub fn open_folder(&self, path: &str) -> Result<()> {
        if !Path::new(path).exists() {
            std::fs::create_dir_all(path)?;
        }
        #[cfg(windows)]
        {
            std::process::Command::new("explorer").arg(path).spawn()?;
        }
        Ok(())
    }

    pub fn open_url_in_browser(&self, url: &str) -> Result<()> {
        let u = url::Url::parse(url).with_context(|| format!("invalid URL {url}"))?;
        let s = u.scheme().to_ascii_lowercase();
        if s != "http" && s != "https" {
            bail!("only http/https URLs can be opened in browser");
        }
        shell_open(u.as_str())
    }

    pub fn shutdown_all(&self) {
        self.pause_all();
        // Wait briefly for in-flight workers to flush checkpoints
        for _ in 0..20 {
            let empty = self
                .inner
                .lock()
                .map(|g| g.running.is_empty())
                .unwrap_or(true);
            if empty {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn snapshot(&self) -> UiState {
        let Ok(inner) = self.inner.lock() else {
            return UiState {
                version: env!("CARGO_PKG_VERSION"),
                jobs: Vec::new(),
                settings: Settings::default(),
                total_speed_bps: 0,
                global_speed_history: vec![0; HISTORY_LEN],
                total_active_conns: 0,
                counts: StatusCounts::default(),
                extension_dir: extension_dir_path().to_string_lossy().into_owned(),
                extension_installed: extension_dir_path().join("manifest.json").exists(),
                chrome_connected: false,
            };
        };

        let mut counts = StatusCounts::default();
        let mut total_speed_bps = 0u64;
        let mut total_active_conns = 0usize;
        let mut views = Vec::with_capacity(inner.jobs.len());

        for j in &inner.jobs {
            counts.all += 1;
            match j.status {
                JobStatus::Downloading | JobStatus::Probing => counts.active += 1,
                JobStatus::Queued => counts.queued += 1,
                JobStatus::Paused => counts.paused += 1,
                JobStatus::Completed => counts.completed += 1,
                JobStatus::Failed => counts.failed += 1,
            }
            total_speed_bps = total_speed_bps.saturating_add(j.speed_bps);
            total_active_conns += j.active_conns;

            let host = url::Url::parse(j.final_url.as_deref().unwrap_or(&j.url))
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_string()))
                .unwrap_or_default();

            let progress = if j.status == JobStatus::Completed {
                100.0
            } else if j.total > 0 {
                ((j.done as f64 / j.total as f64) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };

            views.push(JobView {
                id: j.id,
                url: j.url.clone(),
                final_url: j.final_url.clone(),
                host,
                filename: j.filename.clone(),
                dir: j.dir.clone(),
                path: j.path.clone(),
                category: j.category.clone(),
                protocol: j.protocol.clone(),
                status: j.status,
                total: j.total,
                done: j.done,
                progress,
                accepts_ranges: j.accepts_ranges,
                etag: j.etag.clone(),
                last_modified: j.last_modified.clone(),
                content_type: j.content_type.clone(),
                connections: j.connections,
                active_conns: j.active_conns,
                conn_limit: j.conn_limit,
                rate_limited: j.rate_limited,
                speed_bps: j.speed_bps,
                peak_speed_bps: j.peak_speed_bps,
                eta_secs: j.eta_secs,
                speed_history: j.speed_history.iter().copied().collect(),
                spans: j.spans.clone(),
                error: j.error.clone(),
                created_at: j.created_at,
                completed_at: j.completed_at,
                elapsed_secs: j.elapsed_secs,
            });
        }

        let ext_dir = extension_dir_path();
        let chrome_connected = inner
            .chrome_last_seen
            .map(|t| t.elapsed() < Duration::from_secs(75))
            .unwrap_or(false);
        UiState {
            version: env!("CARGO_PKG_VERSION"),
            jobs: views,
            settings: inner.settings.clone(),
            total_speed_bps,
            global_speed_history: inner.global_speed_history.iter().copied().collect(),
            total_active_conns,
            counts,
            extension_installed: ext_dir.join("manifest.json").exists(),
            extension_dir: ext_dir.to_string_lossy().into_owned(),
            chrome_connected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_job(id: u64, path: &Path, status: JobStatus) -> Job {
        Job {
            id,
            url: "https://example.com/file.dat".into(),
            final_url: None,
            filename: path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file.dat")
                .into(),
            dir: path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_string_lossy()
                .into_owned(),
            path: path.to_string_lossy().into_owned(),
            category: "other".into(),
            protocol: "HTTPS".into(),
            status,
            total: 0,
            done: 0,
            accepts_ranges: false,
            etag: None,
            last_modified: None,
            content_type: None,
            connections: 8,
            headers: Vec::new(),
            referer: None,
            cookie: None,
            user_agent: None,
            proxy: None,
            insecure: false,
            error: None,
            created_at: 0,
            completed_at: None,
            elapsed_secs: 0.0,
            peak_speed_bps: 0,
            restart_pending: false,
            speed_bps: 0,
            eta_secs: None,
            active_conns: 0,
            conn_limit: 8,
            rate_limited: false,
            speed_history: VecDeque::new(),
            spans: Vec::new(),
        }
    }

    #[test]
    fn unique_path_never_collides_with_active_or_paused_jobs() {
        let dir = std::env::temp_dir().join(format!("qdm_uniq_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("testfile.dat");

        // Even when file does not exist on disk yet, a Paused/Queued job reserves its path!
        let jobs = vec![dummy_job(1, &base, JobStatus::Paused)];
        let next = unique_path_for_jobs(base.clone(), &jobs, None);
        assert_eq!(next, dir.join("testfile (1).dat"));

        // A third job gets (2) when (1) is Downloading
        let jobs2 = vec![
            dummy_job(1, &base, JobStatus::Paused),
            dummy_job(2, &next, JobStatus::Downloading),
        ];
        let third = unique_path_for_jobs(base.clone(), &jobs2, None);
        assert_eq!(third, dir.join("testfile (2).dat"));

        // A Completed job whose file was removed from disk does NOT block reusing the clean name
        let jobs_done = vec![dummy_job(3, &base, JobStatus::Completed)];
        let reused = unique_path_for_jobs(base.clone(), &jobs_done, None);
        assert_eq!(reused, base);

        // If a .rdm-state sidecar exists on disk, never collide with it
        std::fs::write(download::state_path(&base), b"{}").unwrap();
        let sidecar_avoided = unique_path_for_jobs(base.clone(), &[], None);
        assert_eq!(sidecar_avoided, dir.join("testfile (1).dat"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
