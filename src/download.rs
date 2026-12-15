use crate::probe::Probe;
use crate::state::{self, Seg, Sidecar};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::header::{CONTENT_RANGE, ETAG, IF_RANGE, RANGE, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

/// Coalesce network reads into 512 KiB positioned writes (L2-cache friendly,
/// ~220 syscalls/s at 115 MB/s with smooth progress and low tail latency).
const WRITE_BATCH: usize = 512 * 1024;
/// Minimum remaining bytes in an in-flight segment before a free worker steals its tail.
#[allow(dead_code)]
const MIN_STEAL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, serde::Serialize)]
pub struct SegmentSpan {
    pub start: u64,
    pub end: u64,
    pub state: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOutcome {
    Completed,
    Paused,
}

/// Shared real-time telemetry and cancellation handle between a running transfer
/// and an observer (such as the GUI manager).
pub struct TransferControl {
    pub cancel: AtomicBool,
    /// Bytes received from the network (updated on every TCP read for smooth live speed).
    pub received: AtomicU64,
    /// Bytes written to disk (used for exact progress & checkpoint durability).
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub active: AtomicUsize,
    pub limit: AtomicUsize,
    pub rate_limited: AtomicBool,
    /// Bumped when a transfer initializes from resume state. Observers use it to
    /// reset their speed-sample window instead of reporting the baseline jump
    /// (e.g. 0 -> 2.7 GB already on disk) as an impossible bandwidth spike.
    pub generation: AtomicU64,
    pub spans: std::sync::Mutex<Vec<SegmentSpan>>,
}

impl TransferControl {
    pub fn new(total: u64, conns: usize) -> Self {
        Self {
            cancel: AtomicBool::new(false),
            received: AtomicU64::new(0),
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
            active: AtomicUsize::new(0),
            limit: AtomicUsize::new(conns.max(1)),
            rate_limited: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            spans: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn spans_snapshot(&self) -> Vec<SegmentSpan> {
        self.spans.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

pub struct Options {
    pub connections: usize,
    /// Explicit chunk cap in bytes; 0 enables continuous full-segment streams
    /// with dynamic mid-flight work stealing (IDM-style).
    pub chunk: u64,
    pub min_split: u64,
    pub retries: u32,
}

/// Sentinel error: the server answered a Range request with 200, i.e. it no
/// longer honors partial content. The whole job must restart as one stream.
#[derive(Debug)]
struct RangeIgnored;

impl std::fmt::Display for RangeIgnored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server stopped honoring Range")
    }
}

impl std::error::Error for RangeIgnored {}

/// Sentinel: the response body ended before the requested range. Progress made
/// is kept; the worker should immediately request the remainder instead of
/// paying the normal failure backoff.
#[derive(Debug)]
struct ShortBody;

impl std::fmt::Display for ShortBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "response body ended before the requested range")
    }
}

impl std::error::Error for ShortBody {}

/// Sentinel: one Range request was answered with 200 OK. Retried a couple of
/// times before concluding the server really stopped honoring Range, so a
/// single proxy/edge hiccup cannot throw away a large partial download.
#[derive(Debug)]
struct TransientRange;

impl std::fmt::Display for TransientRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Range request answered with 200 (retrying)")
    }
}

impl std::error::Error for TransientRange {}

/// Sentinel error: the server rejected this extra connection due to a per-IP
/// concurrent-connection cap or rate limit (e.g. Pixeldrain HTTP 403
/// `max_concurrent_downloads`, Nginx 503 `limit_conn`, or HTTP 429).
/// The worker returns its segment to `remaining`, releases its slot, and lets
/// the lowered concurrency limit take effect cleanly.
#[derive(Debug)]
struct ConnLimitHit {
    wait: Duration,
}

impl std::fmt::Display for ConnLimitHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "server concurrent connection or rate limit reached")
    }
}

impl std::error::Error for ConnLimitHit {}

/// Sentinel error: this individual TCP connection stalled or degraded to a tiny
/// fraction of peer stream speed while the server is otherwise fast. Drop the
/// degraded socket and reconnect immediately from `*start` on a fresh socket.
#[derive(Debug)]
struct StragglerReconnect;

impl std::fmt::Display for StragglerReconnect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reconnecting slow or stalled tail stream")
    }
}

impl std::error::Error for StragglerReconnect {}

struct StreamGuard<'a>(&'a Shared);

impl Drop for StreamGuard<'_> {
    fn drop(&mut self) {
        self.0.streaming_now.fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse_content_range(resp: &reqwest::Response) -> Option<(u64, u64, u64)> {
    let v = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?.trim();
    let rest = v.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    Some((
        a.trim().parse().ok()?,
        b.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

fn retry_after(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Lock-free active segment descriptor. `cur` advances atomically after each
/// write, while `end` may be shrunk atomically by a work-stealing thief or
/// extended in-place when a fast stream swallows a slow adjacent segment.
struct InflightSeg {
    id: u64,
    cur: AtomicU64,
    end: AtomicU64,
    /// Recent throughput (bytes/sec) of this connection for ETA-weighted stealing.
    speed_bps: AtomicU64,
    /// Milliseconds since transfer start when this stream last received bytes.
    last_rx_ms: AtomicU64,
    /// Set when an adjacent fast golden pipe takes over this segment's remaining range.
    evicted: AtomicBool,
    /// Set briefly while this segment is taking over an adjacent slow segment.
    extending: AtomicBool,
    /// Number of workers concurrently racing this segment (`1` normally, up to `4` in tail).
    racers: AtomicUsize,
    /// Serializes disk flushes on this segment so an evictor/racer observes the exact `cur`.
    write_lock: Mutex<()>,
}

struct Shared {
    client: Client,
    url: String,
    total: u64,
    file: Arc<File>,
    started_at: std::time::Instant,
    /// Ranges not started yet.
    remaining: Mutex<Vec<Seg>>,
    /// Active ranges keyed by segment id; cursors/bounds are updated atomically
    /// without taking this mutex on the hot write path.
    inflight: Mutex<HashMap<u64, Arc<InflightSeg>>>,
    /// Ranges abandoned after exhausting retries; persisted for a later resume.
    failed: Mutex<Vec<Seg>>,
    next_id: AtomicU64,
    /// Shared real-time telemetry and cancellation handle.
    ctrl: Arc<TransferControl>,
    /// Set when a chunk got 200 instead of 206; forces a single-stream restart.
    range_unsupported: AtomicBool,
    /// Number of Range requests answered with 200 during this transfer.
    range_200_count: AtomicU32,
    /// Milliseconds since `started_at` of the last 429/503/403 rejection.
    last_reject_ms: AtomicU64,
    success: AtomicU64,
    /// Number of workers currently streaming an accepted 206 response body.
    streaming_now: AtomicUsize,
    /// Highest simultaneous 206 streams observed during this transfer.
    max_streaming: AtomicUsize,
    /// Total accepted 206 responses during this transfer.
    total_206: AtomicU64,
    /// Peak sustained per-stream throughput (bytes/sec) observed on this transfer.
    peak_stream_bps: AtomicU64,
    /// Rolling aggregate throughput (bytes/sec) across all workers (updated every 250ms).
    agg_speed_bps: AtomicU64,
    /// Fired immediately when `ctrl.done` reaches `total` so completion never waits on hung sockets.
    done_notify: tokio::sync::Notify,
    /// Asks the periodic sidecar saver to stop and lets the driver await it.
    saver_stop: tokio::sync::Notify,
    /// Total mid-flight work steals performed (bounded so we never flood CDN WAFs).
    steals_done: AtomicUsize,
    /// True once `remaining` is drained (tail phase where straggler replacement helps).
    in_tail: AtomicBool,
    /// Timestamp (ms since transfer start) of the last straggler reconnect to pace reconnects.
    last_straggler_ms: AtomicU64,
    /// Locked once the host enforces a hard concurrent-connection ceiling.
    conn_cap_locked: AtomicBool,
    /// Consecutive global rate-limit / 403 rejections while zero streams are active.
    consecutive_rl: AtomicU32,
    /// When set, workers pause until this instant (after a global 429/503).
    cooldown_until: Mutex<Option<std::time::Instant>>,
    etag: Option<String>,
    last_modified: Option<String>,
    opts: Options,
    pb: Option<ProgressBar>,
}

fn progress(total: u64) -> ProgressBar {
    let pb = ProgressBar::new(total);
    let style = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, eta {eta})",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar())
    .progress_chars("=>-");
    pb.set_style(style);
    pb
}

#[cfg(windows)]
fn set_ntfs_sparse(file: &File, sparse: bool) {
    use std::os::windows::io::AsRawHandle;
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[repr(C)]
    struct FileSetSparseBuffer {
        set_sparse: u8,
    }
    unsafe extern "system" {
        fn DeviceIoControl(
            hdevice: *mut std::ffi::c_void,
            dwio_control_code: u32,
            lpin_buffer: *const std::ffi::c_void,
            nin_buffer_size: u32,
            lpout_buffer: *mut std::ffi::c_void,
            nout_buffer_size: u32,
            lpbytes_returned: *mut u32,
            lpoverlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    let buf = FileSetSparseBuffer {
        set_sparse: if sparse { 1 } else { 0 },
    };
    let mut returned: u32 = 0;
    unsafe {
        let _ = DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            &buf as *const FileSetSparseBuffer as *const std::ffi::c_void,
            std::mem::size_of::<FileSetSparseBuffer>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn set_ntfs_sparse(_file: &File, _sparse: bool) {}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut written = 0usize;
    while written < buf.len() {
        let n = file.seek_write(&buf[written..], off + written as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "seek_write returned 0",
            ));
        }
        written += n;
    }
    Ok(())
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, off)
}

pub fn state_path(out: &Path) -> PathBuf {
    let mut p = out.as_os_str().to_owned();
    p.push(".rdm-state");
    PathBuf::from(p)
}

/// Single-connection fallback for servers that ignore Range or report no size.
pub async fn single(client: &Client, probe: &Probe, out: &Path) -> Result<()> {
    let _ = single_with_control(client, probe, out, None, false).await?;
    Ok(())
}

pub async fn single_with_control(
    client: &Client,
    probe: &Probe,
    out: &Path,
    ctrl: Option<Arc<TransferControl>>,
    quiet: bool,
) -> Result<TransferOutcome> {
    if let Some(c) = &ctrl {
        c.total.store(probe.total, Ordering::Relaxed);
        c.active.store(1, Ordering::Relaxed);
        c.limit.store(1, Ordering::Relaxed);
    }
    let resp = client.get(&probe.url).send().await?;
    if !resp.status().is_success() {
        if let Some(c) = &ctrl {
            c.active.store(0, Ordering::Relaxed);
        }
        bail!("server returned {}", resp.status());
    }
    let mut single_opts = OpenOptions::new();
    single_opts.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        single_opts.share_mode(1);
    }
    let mut file = single_opts.open(out)?;
    let pb = if !quiet && probe.total > 0 {
        Some(progress(probe.total))
    } else {
        None
    };
    let mut stream = resp.bytes_stream();
    let mut written = 0u64;
    let mut cancelled = false;
    while let Some(chunk) = stream.next().await {
        if let Some(c) = &ctrl
            && c.is_cancelled()
        {
            cancelled = true;
            break;
        }
        let b = chunk?;
        std::io::Write::write_all(&mut file, &b)?;
        written += b.len() as u64;
        if let Some(c) = &ctrl {
            c.received.store(written, Ordering::Relaxed);
            c.done.store(written, Ordering::Relaxed);
        }
        if let Some(p) = &pb {
            p.set_position(written);
        }
    }
    let _ = file.sync_data();
    if let Some(c) = &ctrl {
        c.active.store(0, Ordering::Relaxed);
    }
    if let Some(p) = &pb {
        p.finish_and_clear();
    }
    // A clean stream end is not proof the whole body arrived: short/truncated
    // responses must fail the job instead of reporting a corrupt file as 100%.
    if !cancelled && probe.total > 0 && written < probe.total {
        bail!(
            "incomplete: wrote {} of {} bytes (connection ended early)",
            written,
            probe.total
        );
    }
    if cancelled {
        Ok(TransferOutcome::Paused)
    } else {
        Ok(TransferOutcome::Completed)
    }
}

pub async fn segmented(
    client: &Client,
    probe: &Probe,
    out: &Path,
    existing: Option<Sidecar>,
    opts: Options,
    quiet: bool,
) -> Result<()> {
    let _ = segmented_with_control(client, probe, out, existing, opts, quiet, None, true).await?;
    Ok(())
}

pub async fn segmented_with_control(
    client: &Client,
    probe: &Probe,
    out: &Path,
    existing: Option<Sidecar>,
    opts: Options,
    quiet: bool,
    external_ctrl: Option<Arc<TransferControl>>,
    install_ctrlc: bool,
) -> Result<TransferOutcome> {
    // Never trust resume state when the preallocated target is missing or shorter than
    // the expected file: the ranges considered "already done" would remain as holes and
    // the final file would be silently corrupt. Re-download from byte 0 instead.
    // (Checked before set_len(), which would otherwise mask a missing/short file.)
    let existing = existing.filter(|_| {
        std::fs::metadata(out)
            .map(|m| m.len() >= probe.total)
            .unwrap_or(false)
    });

    let mut open_opts = OpenOptions::new();
    open_opts
        .read(true)
        .write(true)
        .create(true)
        // Resume: never truncate an existing partial file; segments overwrite it.
        .truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ only: prevents any other process or concurrent task from
        // deleting/overwriting this file while QDM is actively writing to it.
        open_opts.share_mode(1);
    }
    let file = open_opts.open(out)?;
    // Marking the file sparse on Windows NTFS eliminates the synchronous
    // ValidDataLength zero-fill stall when high-offset workers write first.
    if probe.total >= 16 * 1024 * 1024 {
        set_ntfs_sparse(&file, true);
    }
    file.set_len(probe.total)?;
    let file = Arc::new(file);

    let (remaining, done, next_id) = match existing {
        Some(s) => {
            let mut rem = s.segments;
            rem.extend(s.inflight);
            rem.retain(|x| x.start < x.end);
            rem.sort_by_key(|x| x.start);
            let next = rem.iter().map(|x| x.id).max().unwrap_or(0) + 1;
            let sum: u64 = rem.iter().map(|x| x.end - x.start).sum();
            (rem, probe.total.saturating_sub(sum), next)
        }
        None => {
            let rem = initial_segments(probe.total, opts.connections, opts.min_split);
            let next = rem.iter().map(|x| x.id).max().unwrap_or(0) + 1;
            (rem, 0, next)
        }
    };

    let pb = if quiet {
        None
    } else {
        let p = progress(probe.total);
        p.set_position(done);
        Some(p)
    };

    let conns = opts.connections.max(1);
    let ctrl = external_ctrl.unwrap_or_else(|| Arc::new(TransferControl::new(probe.total, conns)));
    ctrl.total.store(probe.total, Ordering::Relaxed);
    ctrl.received.store(done, Ordering::Relaxed);
    ctrl.done.store(done, Ordering::Relaxed);
    ctrl.limit.store(conns, Ordering::Relaxed);
    ctrl.active.store(0, Ordering::Relaxed);
    ctrl.rate_limited.store(false, Ordering::Relaxed);
    if done > 0 {
        // Resume baseline appeared at once (not on the wire): tell observers to
        // restart their speed window rather than report it as a traffic spike.
        ctrl.generation.fetch_add(1, Ordering::Relaxed);
    }

    let shared = Arc::new(Shared {
        client: client.clone(),
        url: probe.url.clone(),
        total: probe.total,
        file,
        started_at: std::time::Instant::now(),
        remaining: Mutex::new(remaining),
        inflight: Mutex::new(HashMap::new()),
        failed: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(next_id),
        ctrl: ctrl.clone(),
        range_unsupported: AtomicBool::new(false),
        range_200_count: AtomicU32::new(0),
        last_reject_ms: AtomicU64::new(0),
        success: AtomicU64::new(0),
        streaming_now: AtomicUsize::new(0),
        max_streaming: AtomicUsize::new(0),
        total_206: AtomicU64::new(0),
        peak_stream_bps: AtomicU64::new(0),
        agg_speed_bps: AtomicU64::new(0),
        done_notify: tokio::sync::Notify::new(),
        saver_stop: tokio::sync::Notify::new(),
        steals_done: AtomicUsize::new(0),
        in_tail: AtomicBool::new(false),
        last_straggler_ms: AtomicU64::new(0),
        conn_cap_locked: AtomicBool::new(false),
        consecutive_rl: AtomicU32::new(0),
        cooldown_until: Mutex::new(None),
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        opts,
        pb: pb.clone(),
    });

    update_telemetry_spans(&shared).await;
    let state_file = state_path(out);

    let saver = {
        let s = shared.clone();
        let p = state_file.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut count: u32 = 0;
            let mut prev_rx = s.ctrl.received.load(Ordering::Relaxed);
            let mut prev_t = std::time::Instant::now();
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = s.saver_stop.notified() => break,
                }
                if s.ctrl.is_cancelled() {
                    break;
                }
                let now_t = std::time::Instant::now();
                let dt = now_t.duration_since(prev_t).as_secs_f64();
                if dt >= 0.2 {
                    let cur_rx = s.ctrl.received.load(Ordering::Relaxed);
                    let inst_bps = (cur_rx.saturating_sub(prev_rx) as f64 / dt) as u64;
                    let old_agg = s.agg_speed_bps.load(Ordering::Relaxed);
                    let smoothed = if old_agg == 0 {
                        inst_bps
                    } else {
                        (old_agg * 2 + inst_bps * 2) / 4
                    };
                    s.agg_speed_bps.store(smoothed, Ordering::Relaxed);
                    prev_rx = cur_rx;
                    prev_t = now_t;
                }
                update_telemetry_spans(&s).await;
                count = count.wrapping_add(1);
                // Persist lightweight JSON sidecar every 1s without stalling
                // NTFS write-behind cache with FlushFileBuffers mid-transfer.
                if count % 4 == 0 {
                    let snap = snapshot(&s).await;
                    let p_clone = p.clone();
                    let _ = tokio::task::spawn_blocking(move || state::save(&p_clone, &snap)).await;
                }
            }
        })
    };

    let ctrlc_handle = if install_ctrlc {
        let s = shared.clone();
        Some(tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                s.ctrl.request_cancel();
            }
        }))
    } else {
        None
    };

    let mut set = tokio::task::JoinSet::new();
    for i in 0..conns {
        let s = shared.clone();
        set.spawn(async move {
            // Smooth IDM-style connection ramp-up: launch first 4 immediately,
            // stagger remaining workers by 15ms so we never SYN-flood CDN WAFs.
            if i >= 4 {
                let delay = Duration::from_millis(((i - 3) as u64) * 15);
                tokio::time::sleep(delay).await;
            }
            worker(s).await;
        });
    }
    loop {
        if set.is_empty() {
            break;
        }
        tokio::select! {
            res = set.join_next() => {
                match res {
                    Some(Ok(())) => {}
                    Some(Err(e)) if e.is_cancelled() => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                }
            }
            _ = shared.done_notify.notified() => {
                if !shared.ctrl.is_cancelled()
                    && !shared.range_unsupported.load(Ordering::Relaxed)
                    && shared.ctrl.done.load(Ordering::Acquire) >= probe.total
                    && shared.remaining.lock().await.is_empty()
                {
                    let all_finished = {
                        let inf = shared.inflight.lock().await;
                        inf.values().all(|seg| {
                            seg.cur.load(Ordering::Acquire) >= seg.end.load(Ordering::Acquire)
                        })
                    };
                    if all_finished {
                        // Every byte is durably written to disk: abort any redundant tail
                        // racers / idle sockets immediately so 100% never pauses for teardown.
                        set.abort_all();
                    }
                }
            }
        }
    }
    shared.ctrl.active.store(0, Ordering::Relaxed);
    // Stop the periodic saver cooperatively instead of aborting it: aborting an
    // in-flight spawn_blocking save lets that write finish later and race the
    // final save (or recreate the sidecar after completion).
    shared.saver_stop.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(2), saver).await;
    if let Some(h) = ctrlc_handle {
        h.abort();
    }

    if shared.range_unsupported.load(Ordering::Relaxed) {
        let fallback_ctrl = shared.ctrl.clone();
        drop(shared);
        let _ = std::fs::remove_file(&state_file);
        if let Some(p) = &pb {
            p.finish_and_clear();
        }
        fallback_ctrl.cancel.store(false, Ordering::Relaxed);
        fallback_ctrl.done.store(0, Ordering::Relaxed);
        if let Ok(mut g) = fallback_ctrl.spans.lock() {
            g.clear();
        }
        eprintln!("server ignored Range mid-download; restarting as a single stream");
        return single_with_control(client, probe, out, Some(fallback_ctrl), quiet).await;
    }

    update_telemetry_spans(&shared).await;

    let cancelled = shared.ctrl.is_cancelled();
    let wrote = shared.ctrl.done.load(Ordering::Relaxed);
    let snap = snapshot(&shared).await;
    let complete =
        !cancelled && wrote >= probe.total && snap.segments.is_empty() && snap.inflight.is_empty();

    // On normal completion let the OS write-behind cache flush asynchronously
    // (like IDM/browsers) instead of blocking ~500ms on FlushFileBuffers().
    // On pause/incomplete, flush durably before writing the final resume sidecar.
    if !complete {
        let f_sync = shared.file.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = f_sync.sync_data();
        })
        .await;
    }

    if complete {
        let _ = std::fs::remove_file(&state_file);
    } else {
        state::save(&state_file, &snap)?;
    }
    if let Some(p) = &pb {
        p.finish_and_clear();
    }

    if shared.ctrl.rate_limited.load(Ordering::Relaxed) {
        bail!(
            "server is rate-limiting (429/503); progress saved to {} — rerun later to resume",
            state_file.display()
        );
    }

    if cancelled {
        if install_ctrlc {
            eprintln!(
                "Interrupted. Resume state saved to {}",
                state_file.display()
            );
        }
        return Ok(TransferOutcome::Paused);
    }
    if wrote < probe.total {
        bail!(
            "incomplete: wrote {} of {} bytes; rerun the same command to resume",
            wrote,
            probe.total
        );
    }
    Ok(TransferOutcome::Completed)
}

fn initial_segments(total: u64, conns: usize, min_split: u64) -> Vec<Seg> {
    if total == 0 {
        return Vec::new();
    }
    let min_seg = min_split.max(256 * 1024);
    let n = (total / min_seg).clamp(1, conns.max(1) as u64);
    let step = ((total / n) + 65535) & !65535u64;
    let mut out = Vec::with_capacity(n as usize);
    let mut start = 0u64;
    let mut id = 1u64;
    while start < total {
        let end = if id == n { total } else { (start + step).min(total) };
        out.push(Seg { id, start, end });
        start = end;
        id += 1;
    }
    out
}

/// Adaptive full-segment sizing (IDM-style): divide the file cleanly across all
/// workers into continuous long-lived Range streams so CDNs/origins only see `N`
/// HTTP requests instead of hundreds of 32 MiB re-requests, then rely on bounded
/// half-splitting (`take_work`) as fast workers finish.
fn adaptive_chunk_size(total_rem: u64, conns: usize, min_split: u64, explicit_chunk: u64) -> u64 {
    if explicit_chunk > 0 {
        return explicit_chunk;
    }
    let workers = conns.max(1) as u64;
    let fair = total_rem / workers;
    let raw = fair.max(min_split.max(256 * 1024));
    // Align to 64 KiB for clean NTFS/page-cache writes.
    ((raw + 65535) & !65535u64).max(65536)
}

/// True only during the actual tail of the transfer (last <=10% and <=64 MiB),
/// so straggler socket replacement never fires mid-transfer on full-segment streams.
fn is_in_tail(s: &Shared) -> bool {
    let done = s.ctrl.done.load(Ordering::Relaxed);
    let rem = s.total.saturating_sub(done);
    let tail_window = (s.total / 10).min(64 * 1024 * 1024).max(4 * 1024 * 1024);
    rem <= tail_window
}

async fn take_work(s: &Shared) -> Option<Arc<InflightSeg>> {
    // 1. Prefer unclaimed ranges in `remaining`. For explicit `--chunk` we carve
    //    fixed chunks; for default IDM-style continuous streams we take each
    //    pre-balanced segment whole (and only split if fewer segments remain than
    //    idle workers, e.g. when resuming a partial download).
    {
        let mut rem = s.remaining.lock().await;
        if !rem.is_empty() {
            let idx = rem
                .iter()
                .enumerate()
                .max_by_key(|(_, x)| x.end - x.start)
                .map(|(i, _)| i)?;
            let len = rem[idx].end - rem[idx].start;
            let active_cap = s.ctrl.limit.load(Ordering::Relaxed).clamp(1, s.opts.connections.max(1));
            let work = if s.opts.chunk > 0 {
                let take = s.opts.chunk;
                if len > take.saturating_add(take / 4) {
                    let seg = &mut rem[idx];
                    let w = Seg {
                        id: s.next_id.fetch_add(1, Ordering::Relaxed),
                        start: seg.start,
                        end: seg.start + take,
                    };
                    seg.start += take;
                    w
                } else {
                    rem.remove(idx)
                }
            } else if rem.len() < active_cap {
                let total_rem: u64 = rem.iter().map(|x| x.end.saturating_sub(x.start)).sum();
                let inflight_n = s.inflight.lock().await.len();
                let slots = active_cap.saturating_sub(inflight_n).max(1);
                let take = adaptive_chunk_size(total_rem, slots, s.opts.min_split, 0);
                if slots > 1 && len > take.saturating_add(take / 4) {
                    let seg = &mut rem[idx];
                    let w = Seg {
                        id: s.next_id.fetch_add(1, Ordering::Relaxed),
                        start: seg.start,
                        end: seg.start + take,
                    };
                    seg.start += take;
                    w
                } else {
                    rem.remove(idx)
                }
            } else {
                rem.remove(idx)
            };
            let now_ms = s.started_at.elapsed().as_millis() as u64;
            let inf = Arc::new(InflightSeg {
                id: work.id,
                cur: AtomicU64::new(work.start),
                end: AtomicU64::new(work.end),
                speed_bps: AtomicU64::new(0),
                last_rx_ms: AtomicU64::new(now_ms),
                evicted: AtomicBool::new(false),
                extending: AtomicBool::new(false),
                racers: AtomicUsize::new(1),
                write_lock: Mutex::new(()),
            });
            // Insert into `inflight` BEFORE releasing `remaining`: a sidecar
            // snapshot taken between the two locks would otherwise see this
            // range in neither list and checkpoint un-downloaded bytes as done.
            s.inflight.lock().await.insert(work.id, inf.clone());
            let drained = rem.is_empty();
            drop(rem);
            if drained {
                s.in_tail.store(true, Ordering::Release);
            }
            return Some(inf);
        }
    }

    // 2. IDM-style dynamic half-splitting: rescue stalled/tarpitted segments, or
    //    split huge long-running segments (`>= 32 MiB` and `ETA >= 10s`).
    //    CRITICAL: Never chop up a healthy fast golden pipe (`>= 1 MiB/s`, `< 10s` ETA)
    //    near the end of the file — letting proven fast pipes glide to 100% avoids
    //    firing new tail Range requests that risk CDN/Cloudflare per-request tarpits!
    let steals_cap = (s.opts.connections.saturating_mul(3)).max(16);
    let over_steal_cap = s.steals_done.load(Ordering::Relaxed) >= steals_cap;
    let total_rem_now = s.total.saturating_sub(s.ctrl.done.load(Ordering::Relaxed));
    let near_finish = total_rem_now <= 256 * 1024 * 1024;
    let healthy_min_steal = (32 * 1024 * 1024u64).max(s.opts.min_split.saturating_mul(2));
    let stall_min_steal = if near_finish {
        512 * 1024
    } else {
        (2 * 1024 * 1024u64).max(s.opts.min_split)
    };
    for _ in 0..3 {
        let now_ms = s.started_at.elapsed().as_millis() as u64;
        let mut inf_map = s.inflight.lock().await;
        let mut best: Option<(Arc<InflightSeg>, u64, u64)> = None;
        let mut best_score = 0u64;

        for seg in inf_map.values() {
            if seg.evicted.load(Ordering::Acquire) || seg.racers.load(Ordering::Acquire) > 1 {
                continue;
            }
            let cur = seg.cur.load(Ordering::Acquire);
            let end = seg.end.load(Ordering::Acquire);
            let rem = end.saturating_sub(cur);
            if rem < stall_min_steal {
                continue;
            }
            let spd = seg.speed_bps.load(Ordering::Relaxed);
            let idle_ms = now_ms.saturating_sub(seg.last_rx_ms.load(Ordering::Relaxed));
            let eta_ms = if spd > 0 {
                rem.saturating_mul(1000) / spd.max(16 * 1024)
            } else if idle_ms >= 2000 {
                99_999
            } else {
                // Newly opened stream (<2s old, first 1s speed window not sampled yet):
                // give it 2s to establish before judging it slow.
                0
            };
            let is_stalled_or_tarpitted =
                idle_ms >= 2500 || (spd > 0 && spd < 1_048_576 && eta_ms >= 3500);
            if over_steal_cap && !is_stalled_or_tarpitted {
                continue;
            }
            if !is_stalled_or_tarpitted {
                // Healthy fast stream (>= 1 MiB/s): only split if it still has >= 32 MiB
                // AND >= 10s of work left. Otherwise let the fast pipe finish undisturbed!
                if rem < healthy_min_steal || eta_ms < 10_000 {
                    continue;
                }
            }
            let score = eta_ms
                .saturating_add(idle_ms.saturating_mul(4))
                .saturating_add(rem / 65536)
                .max(1);
            if score > best_score {
                best_score = score;
                best = Some((seg.clone(), cur, end));
            }
        }

        let Some((donor, cur, old_end)) = best else {
            break;
        };
        if donor.evicted.load(Ordering::Acquire) || donor.racers.load(Ordering::Acquire) > 1 {
            continue;
        }

        // Align midpoint to 64 KiB and keep at least WRITE_BATCH + 64 KiB ahead
        // of donor.cur so any in-progress write_at cannot possibly reach `split_at`.
        let raw_mid = cur + (old_end - cur) / 2;
        let mid = raw_mid & !65535u64;
        let safe_floor = cur.saturating_add(WRITE_BATCH as u64 + 65536);
        let aligned_floor = (safe_floor + 65535) & !65535u64;
        let split_at = mid.max(aligned_floor);
        if split_at >= safe_floor && split_at < old_end && old_end - split_at >= 65536 {
            if donor
                .end
                .compare_exchange(old_end, split_at, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                s.steals_done.fetch_add(1, Ordering::Relaxed);
                let id = s.next_id.fetch_add(1, Ordering::Relaxed);
                let stolen = Arc::new(InflightSeg {
                    id,
                    cur: AtomicU64::new(split_at),
                    end: AtomicU64::new(old_end),
                    speed_bps: AtomicU64::new(0),
                    last_rx_ms: AtomicU64::new(now_ms),
                    evicted: AtomicBool::new(false),
                    extending: AtomicBool::new(false),
                    racers: AtomicUsize::new(1),
                    write_lock: Mutex::new(()),
                });
                inf_map.insert(id, stolen.clone());
                return Some(stolen);
            }
            // Harmless CAS contention with donor/peer: retry cleanly.
            continue;
        }
        break;
    }

    // 3. Hedged Tail Racing ("Tail at Scale"): when only a few small un-splittable
    //    tail segments remain (`is_in_tail`), put idle worker slots to work racing
    //    any stalled or slow final segment in parallel (up to 12 racers on the very
    //    last segment) so 99.9% -> 100.0% finishes in <1s with zero hang.
    if is_in_tail(s) && !s.conn_cap_locked.load(Ordering::Acquire) {
        let now_ms = s.started_at.elapsed().as_millis() as u64;
        let total_rem = s.total.saturating_sub(s.ctrl.done.load(Ordering::Relaxed));
        let final_sprint = total_rem <= 16 * 1024 * 1024;
        let active_cap = s.ctrl.limit.load(Ordering::Relaxed).clamp(1, s.opts.connections.max(1));
        let inf_map = s.inflight.lock().await;
        let unresolved = inf_map
            .values()
            .filter(|x| {
                !x.evicted.load(Ordering::Relaxed)
                    && x.end.load(Ordering::Relaxed) > x.cur.load(Ordering::Relaxed)
            })
            .count()
            .max(1);
        let max_racers = if final_sprint {
            (active_cap / unresolved).clamp(4, 12)
        } else {
            3
        };
        let mut best_race: Option<(Arc<InflightSeg>, usize, u64)> = None;
        for seg in inf_map.values() {
            if seg.evicted.load(Ordering::Acquire) || seg.extending.load(Ordering::Acquire) {
                continue;
            }
            let r = seg.racers.load(Ordering::Acquire);
            if r >= max_racers {
                continue;
            }
            let cur = seg.cur.load(Ordering::Acquire);
            let end = seg.end.load(Ordering::Acquire);
            let rem = end.saturating_sub(cur);
            if rem == 0 || rem > 8 * 1024 * 1024 {
                continue;
            }
            let spd = seg.speed_bps.load(Ordering::Relaxed);
            let idle_ms = now_ms.saturating_sub(seg.last_rx_ms.load(Ordering::Relaxed));
            let eta_ms = if spd > 0 {
                rem.saturating_mul(1000) / spd.max(8 * 1024)
            } else {
                9999
            };
            let should_race = if final_sprint {
                // Final <=16 MiB (99.7%+): race any segment not already flying at >= 2 MiB/s!
                idle_ms >= 350 || spd < 2 * 1024 * 1024 || eta_ms >= 1000
            } else {
                idle_ms >= 1200 || (spd > 0 && spd < 512 * 1024 && eta_ms >= 2500)
            };
            if !should_race {
                continue;
            }
            let score = idle_ms
                .saturating_mul(4)
                .saturating_add(eta_ms)
                .saturating_sub((r as u64) * 500)
                .max(1);
            if best_race.as_ref().map_or(true, |(_, _, bs)| score > *bs) {
                best_race = Some((seg.clone(), r, score));
            }
        }
        if let Some((target, r, _)) = best_race
            && !target.evicted.load(Ordering::Acquire)
            && !target.extending.load(Ordering::Acquire)
            && target
                .racers
                .compare_exchange(r, r + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Some(target);
        }
    }
    None
}

/// When a fast continuous stream reaches its `seg.end` boundary while its HTTP
/// response body is still open to EOF, swallow an immediately-adjacent slow or
/// stalled segment (`gap <= 20 MiB`) so the golden fast pipe keeps streaming at
/// full wire speed without re-rolling a new origin Range request.
async fn try_extend_contiguous(
    s: &Shared,
    seg: &Arc<InflightSeg>,
    boundary: u64,
    my_bps: u64,
) -> Option<u64> {
    if my_bps < 1_048_576
        || seg.evicted.load(Ordering::Acquire)
        || seg.racers.load(Ordering::Acquire) > 1
    {
        return None;
    }
    // 1. Check unclaimed `remaining` for a contiguous/near-contiguous segment first.
    {
        let mut rem = s.remaining.lock().await;
        if let Some((idx, _)) = rem
            .iter()
            .enumerate()
            .filter(|(_, x)| x.end > boundary && x.start >= boundary && x.start - boundary <= 8 * 1024 * 1024)
            .min_by_key(|(_, x)| x.start)
        {
            let next_seg = rem.remove(idx);
            if seg.evicted.load(Ordering::Acquire) {
                rem.push(next_seg);
                drop(rem);
                return None;
            }
            // Extend while still holding `remaining`: a snapshot taken between
            // the removal and the end-store would see this range in neither
            // list and checkpoint its bytes as done.
            seg.end.store(next_seg.end, Ordering::Release);
            drop(rem);
            return Some(next_seg.start);
        }
    }

    // 2. Check `inflight` for an adjacent slow/stalled segment right ahead of `boundary`.
    let victim = {
        let now_ms = s.started_at.elapsed().as_millis() as u64;
        let inf = s.inflight.lock().await;
        if seg.evicted.load(Ordering::Acquire) {
            return None;
        }
        let mut chosen: Option<(Arc<InflightSeg>, u64)> = None;
        for other in inf.values() {
            if other.id == seg.id
                || other.evicted.load(Ordering::Acquire)
                || other.extending.load(Ordering::Acquire)
                || other.racers.load(Ordering::Acquire) > 1
            {
                continue;
            }
            let o_cur = other.cur.load(Ordering::Acquire);
            let o_end = other.end.load(Ordering::Acquire);
            if o_end <= o_cur || o_cur < boundary {
                continue;
            }
            let gap = o_cur - boundary;
            if gap > 20 * 1024 * 1024 {
                continue;
            }
            let o_rem = o_end - o_cur;
            if o_rem < 256 * 1024 {
                continue;
            }
            let o_bps = other.speed_bps.load(Ordering::Relaxed);
            let o_idle_ms = now_ms.saturating_sub(other.last_rx_ms.load(Ordering::Relaxed));
            let stalled = o_idle_ms >= 1200;
            let much_faster = my_bps >= o_bps.saturating_mul(2);
            if !stalled && !much_faster {
                continue;
            }
            let my_time = (gap + o_rem) as f64 / (my_bps as f64) + 0.15;
            let their_time = if stalled && o_bps == 0 {
                999.0
            } else {
                o_rem as f64 / (o_bps.max(16 * 1024) as f64)
            };
            if my_time >= their_time {
                continue;
            }
            if chosen.as_ref().map_or(true, |(_, best_gap)| gap < *best_gap) {
                chosen = Some((other.clone(), gap));
            }
        }
        let Some((v, _)) = chosen else {
            return None;
        };
        if v.evicted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        seg.extending.store(true, Ordering::Release);
        v
    };

    // Wait for any in-progress disk flush on `victim` to finish so `v_cur` is exact.
    let _vwg = victim.write_lock.lock().await;
    let v_cur = victim.cur.load(Ordering::Acquire);
    let v_end = victim.end.load(Ordering::Acquire);
    if seg.evicted.load(Ordering::Acquire)
        || v_end <= v_cur
        || v_cur < boundary
        || v_cur - boundary > 24 * 1024 * 1024
    {
        victim.evicted.store(false, Ordering::Release);
        seg.extending.store(false, Ordering::Release);
        return None;
    }
    victim.end.store(v_cur, Ordering::Release);
    seg.end.store(v_end, Ordering::Release);
    seg.extending.store(false, Ordering::Release);
    Some(v_cur)
}

/// Wait for a slot under the current adaptive concurrency cap and any
/// server-imposed cooldown (429/503).
async fn acquire(s: &Shared) -> bool {
    loop {
        if s.ctrl.is_cancelled() {
            return false;
        }

        let until = *s.cooldown_until.lock().await;
        if let Some(t) = until {
            let now = std::time::Instant::now();
            if t > now {
                let d = (t - now).min(Duration::from_millis(250));
                tokio::time::sleep(d).await;
                continue;
            }
            *s.cooldown_until.lock().await = None;
        }

        let limit = s.ctrl.limit.load(Ordering::Relaxed).max(1);
        let mut cur = s.ctrl.active.load(Ordering::Relaxed);
        loop {
            if cur >= limit {
                break;
            }
            match s
                .ctrl
                .active
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(c) => cur = c,
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn release(s: &Shared) {
    s.ctrl.active.fetch_sub(1, Ordering::AcqRel);
}

async fn worker(s: Arc<Shared>) {
    loop {
        if s.ctrl.is_cancelled() {
            break;
        }
        if !acquire(&s).await {
            break;
        }
        let Some(seg) = take_work(&s).await else {
            release(&s);
            // Keep idle workers alive down to the final byte (`> 0`) so Hedged Tail
            // Racing can immediately back up any stalled <256 KiB straggler at 99.9%.
            let has_active_inflight = {
                let inf = s.inflight.lock().await;
                inf.values().any(|x| {
                    if x.evicted.load(Ordering::Relaxed) {
                        return false;
                    }
                    let c = x.cur.load(Ordering::Relaxed);
                    let e = x.end.load(Ordering::Relaxed);
                    e > c
                })
            };
            let has_rem = !s.remaining.lock().await.is_empty();
            if has_rem || has_active_inflight {
                let wait_ms = if is_in_tail(&s) { 120 } else { 250 };
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                continue;
            }
            break;
        };
        let mut start = seg.cur.load(Ordering::Acquire);
        let mut attempt = 0u32;
        let mut straggler_reconnects = 0u32;
        let mut requeue_wait: Option<Duration> = None;
        loop {
            if s.ctrl.is_cancelled() || seg.evicted.load(Ordering::Acquire) {
                break;
            }
            start = start.max(seg.cur.load(Ordering::Acquire));
            let cur_end = seg.end.load(Ordering::Acquire);
            if start >= cur_end {
                break;
            }
            let before_start = start;
            match download_range(&s, &seg, &mut start).await {
                Ok(()) => break,
                Err(e) => {
                    if e.downcast_ref::<RangeIgnored>().is_some() {
                        s.range_unsupported.store(true, Ordering::Relaxed);
                        s.ctrl.request_cancel();
                        break;
                    }
                    if let Some(hit) = e.downcast_ref::<ConnLimitHit>() {
                        // Return segment to `remaining` and release our slot so
                        // `acquire()` cleanly enforces the lowered connection cap.
                        requeue_wait = Some(hit.wait);
                        break;
                    }
                    if s.ctrl.is_cancelled() || seg.evicted.load(Ordering::Acquire) {
                        break;
                    }
                    // A capped/short 206 body with forward progress is a normal
                    // continuation, not a failure: re-request the remainder at
                    // once instead of sleeping 600 ms+ per capped response.
                    if e.downcast_ref::<ShortBody>().is_some()
                        || e.downcast_ref::<TransientRange>().is_some()
                    {
                        if start > before_start
                            || e.downcast_ref::<TransientRange>().is_some()
                        {
                            attempt = 0;
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            continue;
                        }
                    }
                    if e.downcast_ref::<StragglerReconnect>().is_some() {
                        if start.saturating_sub(before_start) >= 2 * 1024 * 1024 {
                            straggler_reconnects = 0;
                        }
                        straggler_reconnects += 1;
                        if straggler_reconnects <= 12 {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            continue;
                        }
                    }
                    // Any forward progress resets the retry counter so long transfers
                    // survive occasional transient TCP drops cleanly.
                    if start > before_start {
                        attempt = 0;
                    }
                    attempt += 1;
                    if attempt > s.opts.retries {
                        let end_now = seg.end.load(Ordering::Acquire);
                        eprintln!(
                            "chunk {}-{} failed after {} tries: {e}",
                            start, end_now, attempt
                        );
                        break;
                    }
                    let backoff =
                        Duration::from_millis(300u64.saturating_mul(1u64 << attempt.min(5)));
                    tokio::time::sleep(backoff).await;
                }
            }
        }

        let prev_racers = seg.racers.fetch_sub(1, Ordering::AcqRel);
        if prev_racers > 1 {
            // Another hedged racer is still active (or already completed `seg`).
            release(&s);
            continue;
        }

        let is_evicted = seg.evicted.load(Ordering::Acquire);
        if is_evicted {
            s.inflight.lock().await.remove(&seg.id);
            release(&s);
            continue;
        }

        let cur_now = seg.cur.load(Ordering::Acquire);
        let final_end = seg.end.load(Ordering::Acquire);
        if let Some(wait) = requeue_wait {
            // Push back into `remaining` BEFORE removing from `inflight` so no
            // peer worker ever observes an artificially empty work queue.
            if cur_now < final_end {
                s.remaining.lock().await.push(Seg {
                    id: seg.id,
                    start: cur_now,
                    end: final_end,
                });
            }
            s.inflight.lock().await.remove(&seg.id);
            release(&s);
            let mut slept = Duration::ZERO;
            while slept < wait && !s.ctrl.is_cancelled() {
                let step = (wait - slept).min(Duration::from_millis(150));
                tokio::time::sleep(step).await;
                slept += step;
            }
            continue;
        }

        // Anything still outstanding in this segment is parked for a later run.
        if cur_now < final_end {
            s.failed.lock().await.push(Seg {
                id: seg.id,
                start: cur_now,
                end: final_end,
            });
        }
        s.inflight.lock().await.remove(&seg.id);
        release(&s);

        // After sustained success, creep back toward the configured cap unless
        // the server explicitly locked us to a hard concurrent-connection limit.
        if cur_now >= final_end && !s.conn_cap_locked.load(Ordering::Acquire) {
            let n = s.success.fetch_add(1, Ordering::Relaxed) + 1;
            if n % 16 == 0 {
                let l = s.ctrl.limit.load(Ordering::Relaxed);
                if l < s.opts.connections {
                    let _ = s
                        .ctrl
                        .limit
                        .compare_exchange(l, l + 1, Ordering::AcqRel, Ordering::Relaxed);
                }
            }
        }
    }
}

async fn download_range(s: &Shared, seg: &Arc<InflightSeg>, start: &mut u64) -> Result<()> {
    *start = (*start).max(seg.cur.load(Ordering::Acquire));
    let req_end = seg.end.load(Ordering::Acquire);
    if *start >= req_end || seg.evicted.load(Ordering::Acquire) {
        return Ok(());
    }
    let is_hedged = seg.racers.load(Ordering::Acquire) > 1;
    // In default continuous-stream mode (`chunk == 0`), request through EOF so a fast
    // golden pipe can seamlessly swallow adjacent slow/tarpitted segments past `seg.end`.
    // For hedged tail racers (`is_hedged`), request only the exact small tail slice `[start..req_end)`!
    let http_req_end = if s.opts.chunk > 0 || is_hedged {
        req_end
    } else {
        s.total.max(req_end)
    };
    let range = format!("bytes={}-{}", *start, http_req_end - 1);

    if s.ctrl.is_cancelled() {
        bail!("cancelled");
    }
    let mut req = s.client.get(&s.url).header(RANGE, range.as_str());
    if let Some(et) = &s.etag {
        let trimmed = et.trim_start();
        // RFC 9110 §13.1.5: If-Range requires a strong validator (never weak W/"...").
        if !trimmed.starts_with("W/") && !trimmed.starts_with("w/") {
            req = req.header(IF_RANGE, et.as_str());
        } else if let Some(lm) = &s.last_modified {
            req = req.header(IF_RANGE, lm.as_str());
        }
    } else if let Some(lm) = &s.last_modified {
        req = req.header(IF_RANGE, lm.as_str());
    }
    let hdr_timeout = if is_hedged {
        Duration::from_millis(2500)
    } else if is_in_tail(s) {
        Duration::from_secs(6)
    } else {
        Duration::from_secs(15)
    };
    let send_fut = req.send();
    tokio::pin!(send_fut);
    let deadline = tokio::time::Instant::now() + hdr_timeout;
    let resp = loop {
        tokio::select! {
            res = &mut send_fut => {
                match res {
                    Ok(r) => break r,
                    Err(e) => return Err(e.into()),
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(80)) => {
                if s.ctrl.is_cancelled() {
                    bail!("cancelled");
                }
                if seg.evicted.load(Ordering::Acquire)
                    || seg.cur.load(Ordering::Acquire) >= seg.end.load(Ordering::Acquire)
                    || *start >= seg.end.load(Ordering::Acquire)
                    || s.ctrl.done.load(Ordering::Acquire) >= s.total
                {
                    return Ok(());
                }
                if tokio::time::Instant::now() >= deadline {
                    if s.total_206.load(Ordering::Relaxed) >= 2 {
                        return Err(anyhow::Error::new(StragglerReconnect));
                    }
                    bail!("response headers timed out after {:?}", hdr_timeout);
                }
            }
        }
    };
    let status = resp.status();

    // Handle 429 / 503 / 509 (Bandwidth Limit) by lowering concurrency, returning
    // this segment to `remaining`, and releasing our slot back to `acquire()`.
    if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::SERVICE_UNAVAILABLE
        || status.as_u16() == 509
    {
        let live = s.streaming_now.load(Ordering::Acquire);
        let peak = s.max_streaming.load(Ordering::Acquire);
        let cur_lim = s.ctrl.limit.load(Ordering::Acquire).max(1);
        // Do not derive the cap from a single low instantaneous `live` sample:
        // during ramp-up only 1-2 streams have headers, so one transient 429
        // would pin the whole job to that count. Use the observed high-water
        // mark when meaningful, otherwise halve.
        let observed = live.max(peak);
        let new_limit = if observed >= 2 && observed < cur_lim {
            observed
        } else {
            (cur_lim / 2).max(1)
        };
        s.ctrl.limit.fetch_min(new_limit, Ordering::AcqRel);
        s.last_reject_ms
            .store(s.started_at.elapsed().as_millis() as u64, Ordering::Relaxed);

        let wait_secs = retry_after(&resp)
            .unwrap_or_else(|| {
                let n = s.consecutive_rl.load(Ordering::Relaxed);
                (1u64 << n.min(4)).min(30)
            })
            .clamp(1, 30);

        if live == 0 {
            let now = std::time::Instant::now();
            let mut cd = s.cooldown_until.lock().await;
            // A whole burst of rejections (one per worker) hits this branch at
            // once. Only the first one starts a new cooldown round; counting
            // every response would abort the job after 13 parallel 429s even
            // though only one wait period actually elapsed.
            let already_cooling = cd.map(|t| t > now).unwrap_or(false);
            *cd = Some(now + Duration::from_secs(wait_secs));
            drop(cd);
            if !already_cooling {
                let rl_count = s.consecutive_rl.fetch_add(1, Ordering::AcqRel) + 1;
                if rl_count > 12 {
                    s.ctrl.rate_limited.store(true, Ordering::Relaxed);
                    s.ctrl.request_cancel();
                    bail!("rate limited ({status}); stopping to keep progress");
                }
            }
        }
        eprintln!("server busy ({status}); concurrency -> {new_limit}, waiting {wait_secs}s");
        return Err(anyhow::Error::new(ConnLimitHit {
            wait: Duration::from_secs(wait_secs),
        }));
    }

    // Many file hosts (e.g. Pixeldrain: 403 `max_concurrent_downloads`) enforce
    // a per-IP open-connection cap with HTTP 403 instead of 429/503. Detect both
    // explicit error payloads and 403s that arrive while peer 206 streams succeed.
    if status == StatusCode::FORBIDDEN {
        let live = s.streaming_now.load(Ordering::Acquire);
        let peak = s.max_streaming.load(Ordering::Acquire);
        let had_206 = s.total_206.load(Ordering::Relaxed) > 0;
        // Read at most 512 bytes under a hard 1.5 s deadline: a trickling or
        // huge WAF/challenge body must never block a worker for the whole
        // per-read timeout on every rejected connection.
        let mut body_bytes: Vec<u8> = Vec::with_capacity(512);
        let mut body_stream = resp.bytes_stream();
        let body_deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while body_bytes.len() < 512 {
            let left = body_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, body_stream.next()).await {
                Ok(Some(Ok(b))) => {
                    let take = (512 - body_bytes.len()).min(b.len());
                    body_bytes.extend_from_slice(&b[..take]);
                }
                _ => break,
            }
        }
        let body_lc = String::from_utf8_lossy(&body_bytes).to_ascii_lowercase();
        let body_is_conn_limit = body_lc.contains("concurrent")
            || body_lc.contains("too many")
            || body_lc.contains("max_conn")
            || body_lc.contains("connection limit")
            || body_lc.contains("open download")
            || body_lc.contains("rate limit")
            || body_lc.contains("ratelimit");

        if body_is_conn_limit || live > 0 || had_206 {
            let cur_lim = s.ctrl.limit.load(Ordering::Acquire).max(1);
            let observed = live.max(peak);
            let new_limit = if observed >= 2 && observed < cur_lim {
                observed
            } else {
                (cur_lim / 2).max(1)
            };
            s.ctrl.limit.fetch_min(new_limit, Ordering::AcqRel);
            s.last_reject_ms
                .store(s.started_at.elapsed().as_millis() as u64, Ordering::Relaxed);
            if observed >= 2 {
                s.conn_cap_locked.store(true, Ordering::Release);
            }
            if live == 0 && !body_is_conn_limit {
                let rl = s.consecutive_rl.fetch_add(1, Ordering::AcqRel) + 1;
                if rl > 8 {
                    bail!("unexpected status {status}");
                }
            }
            eprintln!("connection limit ({status}); concurrency -> {new_limit}");
            return Err(anyhow::Error::new(ConnLimitHit {
                wait: Duration::from_millis(if live > 0 { 400 } else { 700 }),
            }));
        }
        bail!("unexpected status {status}");
    }

    let expected_end = if status == StatusCode::PARTIAL_CONTENT {
        let (ca, cb, ct) =
            parse_content_range(&resp).context("206 response without a parseable Content-Range")?;
        if ca != *start || cb < *start || cb >= http_req_end || ct != s.total {
            bail!(
                "server returned Content-Range {ca}-{cb}/{ct}, expected {}-{}/{}",
                *start,
                http_req_end - 1,
                s.total
            );
        }
        if let Some(expected) = &s.etag
            && let Some(got) = resp.headers().get(ETAG).and_then(|v| v.to_str().ok())
            && got != expected
        {
            bail!("ETag changed mid-download: {got} != {expected}");
        }
        cb + 1
    } else if status == StatusCode::OK {
        // Some proxies/CDN edges occasionally answer one Range request with 200.
        // Only conclude the server stopped honoring Range after several, so a
        // single hiccup does not discard a large partial download.
        let n = s.range_200_count.fetch_add(1, Ordering::AcqRel) + 1;
        if n >= 3 {
            return Err(anyhow::Error::new(RangeIgnored));
        }
        return Err(anyhow::Error::new(TransientRange));
    } else {
        bail!("unexpected status {status}");
    };

    s.total_206.fetch_add(1, Ordering::Relaxed);
    s.consecutive_rl.store(0, Ordering::Relaxed);
    let live = s.streaming_now.fetch_add(1, Ordering::AcqRel) + 1;
    let _stream_guard = StreamGuard(s);
    s.max_streaming.fetch_max(live, Ordering::AcqRel);
    // Do not let every accepted stream undo server throttling: restore the cap
    // only after 10 s with no rejection and only if no hard 403 cap was learned.
    let now_ms = s.started_at.elapsed().as_millis() as u64;
    let since_reject = now_ms.saturating_sub(s.last_reject_ms.load(Ordering::Relaxed));
    if since_reject >= 10_000 && !s.conn_cap_locked.load(Ordering::Acquire) {
        s.ctrl
            .limit
            .fetch_max(live.min(s.opts.connections), Ordering::AcqRel);
    }

    let mut stream = resp.bytes_stream();
    let mut batch: Vec<u8> = Vec::with_capacity(WRITE_BATCH);
    let mut stream_pos: u64 = *start;
    let stream_started = std::time::Instant::now();
    let mut last_rx = stream_started;
    let mut win_started = stream_started;
    let mut win_bytes: u64 = 0;
    let mut stream_bytes: u64 = 0;
    let mut slow_strikes: u32 = 0;

    loop {
        let next_item = match tokio::time::timeout(Duration::from_millis(500), stream.next()).await
        {
            Ok(item) => item,
            Err(_) => {
                if s.ctrl.is_cancelled() {
                    bail!("cancelled");
                }
                if seg.evicted.load(Ordering::Acquire) {
                    if !batch.is_empty() {
                        s.ctrl
                            .received
                            .fetch_sub(batch.len() as u64, Ordering::Relaxed);
                        batch.clear();
                    }
                    return Ok(());
                }
                if *start >= seg.end.load(Ordering::Acquire)
                    || (batch.is_empty()
                        && seg.cur.load(Ordering::Acquire) >= seg.end.load(Ordering::Acquire))
                {
                    return Ok(());
                }
                // Decay reported speed on silent ticks so work-stealing prioritizes this stream.
                let prev_spd = seg.speed_bps.load(Ordering::Relaxed);
                seg.speed_bps.store(prev_spd / 2, Ordering::Relaxed);

                // Watchdog for silent 0 B/s freezes. Hedged racers cut silent pipes in 1.5s!
                let agg = s.agg_speed_bps.load(Ordering::Relaxed);
                let uncongested = agg > 0 && agg < 65 * 1024 * 1024;
                let stall_limit = if seg.racers.load(Ordering::Relaxed) > 1 {
                    Duration::from_millis(1500)
                } else if is_in_tail(s) || uncongested {
                    Duration::from_millis(3500)
                } else {
                    Duration::from_secs(6)
                };
                if s.total_206.load(Ordering::Relaxed) >= 2
                    && s.peak_stream_bps.load(Ordering::Relaxed) >= 512 * 1024
                    && last_rx.elapsed() >= stall_limit
                {
                    let now_ms = s.started_at.elapsed().as_millis() as u64;
                    let prev_ms = s.last_straggler_ms.load(Ordering::Relaxed);
                    if now_ms.saturating_sub(prev_ms) >= 200
                        && s.last_straggler_ms
                            .compare_exchange(prev_ms, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                            .is_ok()
                    {
                        if !batch.is_empty() {
                            flush_batch(s, seg, start, &mut batch).await?;
                        }
                        return Err(anyhow::Error::new(StragglerReconnect));
                    }
                }
                continue;
            }
        };

        let Some(item) = next_item else {
            break;
        };
        let bytes = item?;
        if bytes.is_empty() {
            continue;
        }
        if s.ctrl.is_cancelled() {
            bail!("cancelled");
        }
        if seg.evicted.load(Ordering::Acquire) {
            if !batch.is_empty() {
                s.ctrl
                    .received
                    .fetch_sub(batch.len() as u64, Ordering::Relaxed);
                batch.clear();
            }
            return Ok(());
        }
        let now = std::time::Instant::now();
        last_rx = now;
        seg.last_rx_ms
            .store(s.started_at.elapsed().as_millis() as u64, Ordering::Relaxed);
        let blen = bytes.len() as u64;
        win_bytes += blen;
        stream_bytes += blen;

        let mut rem_slice: &[u8] = &bytes;
        let mut hit_expected_end = false;
        while !rem_slice.is_empty() {
            if seg.evicted.load(Ordering::Acquire) {
                if !batch.is_empty() {
                    s.ctrl
                        .received
                        .fetch_sub(batch.len() as u64, Ordering::Relaxed);
                    batch.clear();
                }
                return Ok(());
            }
            // Skip any prefix already written to disk by an evicted adjacent segment.
            if stream_pos < *start {
                let skip = ((*start - stream_pos) as usize).min(rem_slice.len());
                stream_pos += skip as u64;
                rem_slice = &rem_slice[skip..];
                if rem_slice.is_empty() {
                    break;
                }
            }

            let cur_end = seg.end.load(Ordering::Acquire).min(expected_end);
            let buffered_end = *start + batch.len() as u64;
            if buffered_end < cur_end {
                let room_to_end = (cur_end - buffered_end) as usize;
                let room_to_batch = WRITE_BATCH.saturating_sub(batch.len()).max(1);
                let take_n = rem_slice.len().min(room_to_end).min(room_to_batch);
                batch.extend_from_slice(&rem_slice[..take_n]);
                stream_pos += take_n as u64;
                s.ctrl.received.fetch_add(take_n as u64, Ordering::Relaxed);
                rem_slice = &rem_slice[take_n..];
            }

            if batch.len() >= WRITE_BATCH || *start + batch.len() as u64 >= cur_end {
                flush_batch(s, seg, start, &mut batch).await?;
                if *start >= seg.end.load(Ordering::Acquire) {
                    if *start < expected_end && stream_pos == *start {
                        let elapsed_s = stream_started.elapsed().as_secs_f64().max(0.05);
                        let my_bps = seg
                            .speed_bps
                            .load(Ordering::Relaxed)
                            .max((stream_bytes as f64 / elapsed_s) as u64);
                        if let Some(skip_until) =
                            try_extend_contiguous(s, seg, *start, my_bps).await
                        {
                            *start = skip_until;
                            seg.cur.store(skip_until, Ordering::Release);
                            slow_strikes = 0;
                            continue;
                        }
                    }
                    if *start >= expected_end {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(100), stream.next()).await;
                    }
                    let elapsed_s = stream_started.elapsed().as_secs_f64();
                    if stream_bytes >= 256 * 1024 && elapsed_s >= 0.08 {
                        let avg_bps = (stream_bytes as f64 / elapsed_s) as u64;
                        s.peak_stream_bps.fetch_max(avg_bps, Ordering::Relaxed);
                    }
                    return Ok(());
                }
                if *start >= expected_end {
                    let _ = tokio::time::timeout(Duration::from_millis(100), stream.next()).await;
                    hit_expected_end = true;
                    break;
                }
            }
        }
        if hit_expected_end {
            break;
        }

        // Update per-stream rolling throughput & recycle tarpitted pipes.
        let win_dt = now.duration_since(win_started).as_secs_f64();
        if win_dt >= 1.0 {
            let cur_bps = (win_bytes as f64 / win_dt) as u64;
            seg.speed_bps.store(cur_bps, Ordering::Relaxed);
            if stream_bytes >= 256 * 1024 && stream_started.elapsed() >= Duration::from_millis(350)
            {
                s.peak_stream_bps.fetch_max(cur_bps, Ordering::Relaxed);
            }
            // Aggregate-speed-aware watchdog (plus fast 1s re-roll on hedged tail racers):
            let is_hedged_now = seg.racers.load(Ordering::Relaxed) > 1;
            if is_hedged_now {
                let rem = seg.end.load(Ordering::Acquire).saturating_sub(*start);
                let eta_secs = rem as f64 / (cur_bps.max(1) as f64);
                if cur_bps < 1_048_576 && eta_secs > 0.8 {
                    if !batch.is_empty() {
                        flush_batch(s, seg, start, &mut batch).await?;
                    }
                    return Err(anyhow::Error::new(StragglerReconnect));
                }
            }
            // - While aggregate bandwidth >= 65 MiB/s (link saturated), only kill truly
            //   dead <128 KiB/s streams so TCP congestion oscillations don't churn sockets.
            // - When aggregate bandwidth drops < 65 MiB/s (e.g. fast segments finished and
            //   medium-slow 200-500 KB/s tarpitted pipes remain) or in the tail, raise
            //   `slow_cap` up to 640 KiB/s so tarpitted pipes get recycled quickly into fast pipes.
            let in_tail = is_in_tail(s);
            let agg = s.agg_speed_bps.load(Ordering::Relaxed);
            let uncongested = agg > 0 && agg < 65 * 1024 * 1024;
            let min_age = if in_tail {
                Duration::from_secs(2)
            } else if uncongested {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(6)
            };
            if stream_started.elapsed() >= min_age {
                let live_now = s.streaming_now.load(Ordering::Relaxed);
                let reference = if live_now <= 1 {
                    s.peak_stream_bps.load(Ordering::Relaxed)
                } else {
                    let peer_max = {
                        let inf = s.inflight.lock().await;
                        inf.values()
                            .filter(|other| other.id != seg.id && !other.evicted.load(Ordering::Relaxed))
                            .map(|other| other.speed_bps.load(Ordering::Relaxed))
                            .max()
                            .unwrap_or(0)
                    };
                    if uncongested || in_tail {
                        peer_max.max(s.peak_stream_bps.load(Ordering::Relaxed) / 2)
                    } else {
                        peer_max
                    }
                };
                let rem = seg.end.load(Ordering::Acquire).saturating_sub(*start);
                let slow_cap = if in_tail || uncongested {
                    (reference / 5).clamp(128 * 1024, 640 * 1024)
                } else {
                    (reference / 20).clamp(64 * 1024, 128 * 1024)
                };
                let min_eta = if in_tail || uncongested { 2.5 } else { 8.0 };
                let eta_secs = rem as f64 / (cur_bps.max(1) as f64);
                if reference >= 1_048_576 && cur_bps < slow_cap && eta_secs > min_eta {
                    slow_strikes += 1;
                    let needed_strikes = if in_tail { 1 } else { 2 };
                    if slow_strikes >= needed_strikes {
                        let now_ms = s.started_at.elapsed().as_millis() as u64;
                        let prev_ms = s.last_straggler_ms.load(Ordering::Relaxed);
                        if now_ms.saturating_sub(prev_ms) >= 200
                            && s.last_straggler_ms
                                .compare_exchange(prev_ms, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                                .is_ok()
                        {
                            if !batch.is_empty() {
                                flush_batch(s, seg, start, &mut batch).await?;
                            }
                            return Err(anyhow::Error::new(StragglerReconnect));
                        }
                    }
                } else {
                    slow_strikes = 0;
                }
            }
            win_started = now;
            win_bytes = 0;
        }
    }
    if !batch.is_empty() {
        flush_batch(s, seg, start, &mut batch).await?;
    }
    let elapsed_s = stream_started.elapsed().as_secs_f64();
    if stream_bytes >= 256 * 1024 && elapsed_s >= 0.08 {
        let avg_bps = (stream_bytes as f64 / elapsed_s) as u64;
        s.peak_stream_bps.fetch_max(avg_bps, Ordering::Relaxed);
    }
    let final_end = seg.end.load(Ordering::Acquire);
    // A short body (or capped Range response) is transient: let the worker continue from `*start`.
    let shared_cur = seg.cur.load(Ordering::Acquire);
    *start = (*start).max(shared_cur);
    if !seg.evicted.load(Ordering::Acquire) && *start < final_end {
        return Err(anyhow::Error::new(ShortBody));
    }
    Ok(())
}

async fn flush_batch(
    s: &Shared,
    seg: &Arc<InflightSeg>,
    start: &mut u64,
    batch: &mut Vec<u8>,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let _wg = seg.write_lock.lock().await;
    if seg.evicted.load(Ordering::Acquire) {
        s.ctrl
            .received
            .fetch_sub(batch.len() as u64, Ordering::Relaxed);
        batch.clear();
        return Ok(());
    }
    let shared_cur = seg.cur.load(Ordering::Acquire);
    if *start < shared_cur {
        let already = shared_cur - *start;
        if already >= batch.len() as u64 {
            s.ctrl
                .received
                .fetch_sub(batch.len() as u64, Ordering::Relaxed);
            batch.clear();
            *start = shared_cur;
            return Ok(());
        }
        s.ctrl.received.fetch_sub(already, Ordering::Relaxed);
        batch.drain(..already as usize);
        *start = shared_cur;
    }
    let off = *start;
    let cur_end = seg.end.load(Ordering::Acquire);
    if off >= cur_end {
        s.ctrl
            .received
            .fetch_sub(batch.len() as u64, Ordering::Relaxed);
        batch.clear();
        return Ok(());
    }
    // Defensive: never write past this segment's (possibly shrunk) boundary.
    let allowed = (cur_end - off) as usize;
    if batch.len() > allowed {
        let dropped = (batch.len() - allowed) as u64;
        s.ctrl.received.fetch_sub(dropped, Ordering::Relaxed);
        batch.truncate(allowed);
    }
    let n = batch.len() as u64;
    let mut to_write = std::mem::take(batch);
    let file = s.file.clone();
    to_write = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        write_at(&file, &to_write, off).with_context(|| format!("write at {off}"))?;
        to_write.clear();
        Ok(to_write)
    })
    .await
    .context("write worker panicked")??;
    *batch = to_write;
    *start += n;
    seg.cur.store(*start, Ordering::Release);
    let total_done = s.ctrl.done.fetch_add(n, Ordering::Relaxed) + n;
    if let Some(p) = &s.pb {
        p.set_position(total_done);
    }
    if total_done >= s.total {
        // notify_one stores a permit if the driver is between select iterations;
        // notify_waiters would drop that wakeup and completion could wait on a
        // worker parked in a retry/backoff sleep.
        s.done_notify.notify_one();
    }
    Ok(())
}

async fn update_telemetry_spans(s: &Shared) {
    let mut spans = Vec::new();
    for seg in s.remaining.lock().await.iter() {
        if seg.start < seg.end {
            spans.push(SegmentSpan {
                start: seg.start,
                end: seg.end,
                state: "remaining",
            });
        }
    }
    for seg in s.inflight.lock().await.values() {
        let a = seg.cur.load(Ordering::Acquire);
        let b = seg.end.load(Ordering::Acquire);
        if a < b {
            spans.push(SegmentSpan {
                start: a,
                end: b,
                state: "inflight",
            });
        }
    }
    for seg in s.failed.lock().await.iter() {
        if seg.start < seg.end {
            spans.push(SegmentSpan {
                start: seg.start,
                end: seg.end,
                state: "failed",
            });
        }
    }
    spans.sort_by_key(|x| x.start);
    if let Ok(mut g) = s.ctrl.spans.lock() {
        *g = spans;
    }
}

async fn snapshot(s: &Shared) -> Sidecar {
    let mut segments = s.remaining.lock().await.clone();
    segments.extend(s.failed.lock().await.iter().cloned());
    let mut inflight: Vec<Seg> = s
        .inflight
        .lock()
        .await
        .values()
        .filter_map(|seg| {
            let a = seg.cur.load(Ordering::Acquire);
            let b = seg.end.load(Ordering::Acquire);
            (a < b).then_some(Seg {
                id: seg.id,
                start: a,
                end: b,
            })
        })
        .collect();
    segments.sort_by_key(|x| x.start);
    inflight.sort_by_key(|x| x.start);
    Sidecar {
        version: 1,
        url: s.url.clone(),
        total: s.total,
        etag: s.etag.clone(),
        last_modified: s.last_modified.clone(),
        done: s.ctrl.done.load(Ordering::Relaxed),
        segments,
        inflight,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Mimics Pixeldrain's exact 4-connection cap (`HTTP 403 max_concurrent_downloads`)
    /// while QDM attempts a 32-connection download.
    #[tokio::test]
    async fn pixeldrain_403_max_concurrent_downloads_completes_cleanly() {
        let payload_len = 8 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let open_streams = Arc::new(AtomicUsize::new(0));
        let payload_srv = Arc::clone(&payload);
        let open_srv = Arc::clone(&open_streams);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload_srv);
                let open = Arc::clone(&open_srv);
                tokio::spawn(async move {
                    loop {
                        let mut buf = [0u8; 2048];
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        let req_str = String::from_utf8_lossy(&buf[..n]);
                        let mut range_bounds: Option<(usize, usize)> = None;
                        for line in req_str.lines() {
                            if let Some(rest) = line
                                .strip_prefix("Range: bytes=")
                                .or_else(|| line.strip_prefix("range: bytes="))
                                && let Some((a, b)) = rest.trim().split_once('-')
                                && let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>())
                            {
                                range_bounds = Some((s, e));
                            }
                        }

                        // Enforce strict 4 simultaneous active downloads (Pixeldrain rule)
                        let prev = open.fetch_add(1, Ordering::AcqRel);
                        if prev >= 4 {
                            open.fetch_sub(1, Ordering::AcqRel);
                            let body = r#"{"success":false,"value":"max_concurrent_downloads","message":"You have reached the maximum number of open download connections"}"#;
                            let resp = format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            break;
                        }

                        let (a, b) = range_bounds.unwrap_or((0, data.len() - 1));
                        let slice = &data[a..=b];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        if sock.write_all(hdr.as_bytes()).await.is_ok() {
                            // Stream in small paced slices so all 32 workers collide concurrently
                            for chunk in slice.chunks(64 * 1024) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(6)).await;
                            }
                        }
                        open.fetch_sub(1, Ordering::AcqRel);
                        break;
                    }
                });
            }
        });

        let url = format!("http://{addr}/api/file/test?download");
        let probe = Probe {
            url: url.clone(),
            total: payload_len as u64,
            accepts_ranges: true,
            etag: None,
            last_modified: Some("Sat, 14 Nov 2026 09:11:31 GMT".into()),
            filename: Some("test.bin".into()),
            content_type: Some("application/octet-stream".into()),
        };
        let out_path = std::env::temp_dir().join(format!("qdm_pd_test_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(state_path(&out_path));

        let client = Client::builder().http1_only().build().unwrap();
        let ctrl = Arc::new(TransferControl::new(payload_len as u64, 32));
        let opts = Options {
            connections: 32,
            chunk: 0,
            min_split: 128 * 1024,
            retries: 5,
        };
        let outcome = segmented_with_control(
            &client,
            &probe,
            &out_path,
            None,
            opts,
            true,
            Some(ctrl.clone()),
            false,
        )
        .await
        .expect("segmented download must complete despite 403 max_concurrent_downloads");

        server.abort();
        assert_eq!(outcome, TransferOutcome::Completed);
        assert!(
            ctrl.limit.load(Ordering::Relaxed) <= 4,
            "concurrency cap should converge to <= 4, got {}",
            ctrl.limit.load(Ordering::Relaxed)
        );
        assert!(!state_path(&out_path).exists());
        let got = std::fs::read(&out_path).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, *payload);
        let _ = std::fs::remove_file(&out_path);
    }

    /// Simulates a CDN where one tail connection degrades to ~32 KB/s while peer
    /// connections stream at full speed. QDM must detect the slow straggler,
    /// reconnect on a fresh socket, and finish quickly instead of stalling.
    #[tokio::test]
    async fn slow_tail_straggler_reconnects_and_finishes_fast() {
        let payload_len = 8 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xFF) as u8)
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_counter = Arc::new(AtomicUsize::new(0));
        let payload_srv = Arc::clone(&payload);
        let counter_srv = Arc::clone(&req_counter);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload_srv);
                let ctr = Arc::clone(&counter_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let mut range_bounds: Option<(usize, usize)> = None;
                    for line in req_str.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Range: bytes=")
                            .or_else(|| line.strip_prefix("range: bytes="))
                            && let Some((a, b)) = rest.trim().split_once('-')
                            && let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>())
                        {
                            range_bounds = Some((s, e));
                        }
                    }
                    let seq = ctr.fetch_add(1, Ordering::AcqRel);
                    let (a, b) = range_bounds.unwrap_or((0, data.len() - 1));
                    let slice = &data[a..=b];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    if seq == 0 {
                        // Throttle the very first connection to ~32 KB/s (would take >30s alone!)
                        for chunk in slice.chunks(8 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    } else {
                        // Healthy peer streams deliver ~2 MiB/s so peak_stream_bps > 1 MiB/s
                        for chunk in slice.chunks(128 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(45)).await;
                        }
                    }
                });
            }
        });

        let url = format!("http://{addr}/tail-test.bin");
        let probe = Probe {
            url,
            total: payload_len as u64,
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            filename: Some("tail-test.bin".into()),
            content_type: Some("application/octet-stream".into()),
        };
        let out_path =
            std::env::temp_dir().join(format!("qdm_tail_test_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(state_path(&out_path));

        let client = Client::builder().http1_only().build().unwrap();
        let opts = Options {
            connections: 8,
            chunk: 0,
            min_split: 256 * 1024,
            retries: 5,
        };
        let t0 = std::time::Instant::now();
        let outcome = segmented_with_control(
            &client,
            &probe,
            &out_path,
            None,
            opts,
            true,
            None,
            false,
        )
        .await
        .expect("download should finish quickly via straggler reconnect");
        let elapsed = t0.elapsed();
        server.abort();

        assert_eq!(outcome, TransferOutcome::Completed);
        assert!(
            elapsed < Duration::from_secs(7),
            "straggler should have been replaced quickly, took {:?}",
            elapsed
        );
        let got = std::fs::read(&out_path).unwrap();
        assert_eq!(got, *payload);
        let _ = std::fs::remove_file(&out_path);
    }

    /// Simulates the exact 70% Cloudflare `DYNAMIC` slowdown: half of all HTTP Range
    /// requests get tarpitted at ~200 KB/s (above naive low-speed thresholds), while
    /// the other half stream at >30 MB/s. Fast golden pipes must seamlessly swallow
    /// adjacent tarpitted segments without losing or corrupting a single byte.
    #[tokio::test]
    async fn golden_pipe_swallows_adjacent_tarpit_stream_without_corruption() {
        let payload_len = 24 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i.wrapping_mul(73) ^ (i >> 9) ^ (i >> 15)) & 0xFF) as u8)
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_counter = Arc::new(AtomicUsize::new(0));
        let payload_srv = Arc::clone(&payload);
        let counter_srv = Arc::clone(&req_counter);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload_srv);
                let ctr = Arc::clone(&counter_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let mut range_bounds: Option<(usize, usize)> = None;
                    for line in req_str.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Range: bytes=")
                            .or_else(|| line.strip_prefix("range: bytes="))
                            && let Some((a, b)) = rest.trim().split_once('-')
                            && let Ok(s) = a.parse::<usize>()
                        {
                            let e = b.parse::<usize>().unwrap_or(data.len() - 1).min(data.len() - 1);
                            range_bounds = Some((s, e));
                        }
                    }
                    let seq = ctr.fetch_add(1, Ordering::AcqRel);
                    let (a, b) = range_bounds.unwrap_or((0, data.len() - 1));
                    let slice = &data[a..=b];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    // Odd requests crawl at ~200 KB/s (would take ~30s for 6 MiB alone!);
                    // even requests fly at ~64 MB/s and swallow their slow neighbors.
                    if seq % 2 == 1 {
                        for chunk in slice.chunks(16 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(80)).await;
                        }
                    } else {
                        for chunk in slice.chunks(256 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(4)).await;
                        }
                    }
                });
            }
        });

        let url = format!("http://{addr}/golden-pipe.bin");
        let probe = Probe {
            url,
            total: payload_len as u64,
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            filename: Some("golden-pipe.bin".into()),
            content_type: Some("application/octet-stream".into()),
        };
        let out_path =
            std::env::temp_dir().join(format!("qdm_golden_test_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(state_path(&out_path));

        let client = Client::builder().http1_only().build().unwrap();
        let opts = Options {
            connections: 8,
            chunk: 0,
            min_split: 256 * 1024,
            retries: 5,
        };
        let t0 = std::time::Instant::now();
        let outcome = segmented_with_control(
            &client,
            &probe,
            &out_path,
            None,
            opts,
            true,
            None,
            false,
        )
        .await
        .expect("golden-pipe takeover download must succeed");
        let elapsed = t0.elapsed();
        server.abort();

        assert_eq!(outcome, TransferOutcome::Completed);
        assert!(
            elapsed < Duration::from_secs(5),
            "golden pipes should swallow 200 KB/s tarpit neighbors in <5s, took {:?}",
            elapsed
        );
        let got = std::fs::read(&out_path).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, *payload, "byte-for-byte integrity check failed");
        let _ = std::fs::remove_file(&out_path);
    }

    /// Simulates the 99.9% ("100%" UI) hang where the final un-splittable tail segment
    /// hits a socket that freezes for 25s before/after headers. Hedged Tail Racing +
    /// `done_notify` instant abort must complete 100% in <2.5s with exact byte integrity.
    #[tokio::test]
    async fn tail_hedged_racers_finish_100_percent_instantly_without_corruption() {
        let payload_len = 8 * 1024 * 1024usize;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..payload_len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 6) ^ (i >> 13)) & 0xFF) as u8)
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_counter = Arc::new(AtomicUsize::new(0));
        let payload_srv = Arc::clone(&payload);
        let counter_srv = Arc::clone(&req_counter);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload_srv);
                let ctr = Arc::clone(&counter_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let mut range_bounds: Option<(usize, usize)> = None;
                    for line in req_str.lines() {
                        if let Some(rest) = line
                            .strip_prefix("Range: bytes=")
                            .or_else(|| line.strip_prefix("range: bytes="))
                            && let Some((a, b)) = rest.trim().split_once('-')
                            && let Ok(s) = a.parse::<usize>()
                        {
                            let e = b.parse::<usize>().unwrap_or(data.len() - 1).min(data.len() - 1);
                            range_bounds = Some((s, e));
                        }
                    }
                    let seq = ctr.fetch_add(1, Ordering::AcqRel);
                    let (a, b) = range_bounds.unwrap_or((0, data.len() - 1));
                    // Freeze the last initial segment (at the very end of the file, where no
                    // predecessor behind it hasn't already exited if it's the tail) for 25s!
                    if seq == 7 {
                        tokio::time::sleep(Duration::from_secs(25)).await;
                        return;
                    }
                    let slice = &data[a..=b];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    if sock.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = sock.write_all(slice).await;
                    }
                });
            }
        });

        let url = format!("http://{addr}/hedged-tail.bin");
        let probe = Probe {
            url,
            total: payload_len as u64,
            accepts_ranges: true,
            etag: None,
            last_modified: None,
            filename: Some("hedged-tail.bin".into()),
            content_type: Some("application/octet-stream".into()),
        };
        let out_path =
            std::env::temp_dir().join(format!("qdm_hedged_test_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(state_path(&out_path));

        let client = Client::builder().http1_only().build().unwrap();
        let opts = Options {
            connections: 8,
            chunk: 0,
            min_split: 512 * 1024,
            retries: 5,
        };
        let t0 = std::time::Instant::now();
        let outcome = segmented_with_control(
            &client,
            &probe,
            &out_path,
            None,
            opts,
            true,
            None,
            false,
        )
        .await
        .expect("hedged tail racing must succeed without waiting 25s");
        let elapsed = t0.elapsed();
        server.abort();

        assert_eq!(outcome, TransferOutcome::Completed);
        assert!(
            elapsed < Duration::from_millis(2500),
            "hedged tail racing + instant abort should finish in <2.5s (not 25s!), took {:?}",
            elapsed
        );
        let got = std::fs::read(&out_path).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, *payload, "byte-for-byte integrity check failed");
        let _ = std::fs::remove_file(&out_path);
    }
}
