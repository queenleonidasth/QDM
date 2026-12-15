use rdm::{download, ftp, probe, state, util};

use anyhow::{Context, Result, bail};
use clap::Parser;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "qdm",
    version,
    about = "QDM (Queen Download Manager) — High-performance multi-connection download manager"
)]
struct Cli {
    /// URLs to download (http/https/ftp). Multiple URLs are fetched sequentially.
    #[arg(required = true, num_args = 1..)]
    urls: Vec<String>,

    /// Output file path (single URL only)
    #[arg(short = 'o', long)]
    output: Option<PathBuf>,

    /// Output directory (filename derived from the server/URL)
    #[arg(short = 'd', long)]
    dir: Option<PathBuf>,

    /// Maximum parallel connections
    #[arg(short = 'c', long, default_value_t = 8)]
    connections: u16,

    /// Bytes per scheduled chunk (default: adaptive)
    #[arg(long)]
    chunk: Option<u64>,

    /// Minimum file size worth splitting at all
    #[arg(long, default_value_t = 1 << 20)]
    min_split: u64,

    /// Retries per chunk
    #[arg(long, default_value_t = 5)]
    retries: u32,

    /// Per-read timeout in seconds
    #[arg(long, default_value_t = 30)]
    timeout: u64,

    /// Ignore any saved resume state
    #[arg(long)]
    no_resume: bool,

    /// HTTP User-Agent
    #[arg(long)]
    user_agent: Option<String>,

    /// Extra request header, given as "Name: value" (repeatable)
    #[arg(short = 'H', long = "header")]
    headers: Vec<String>,

    /// Read extra headers from a file (one "Name: value" per line); file is removed after use
    #[arg(long)]
    header_file: Option<PathBuf>,

    /// HTTP/SOCKS proxy URL (credentials may be embedded)
    #[arg(long)]
    proxy: Option<String>,

    /// Proxy username (with --proxy)
    #[arg(long)]
    proxy_user: Option<String>,

    /// Proxy password (with --proxy)
    #[arg(long)]
    proxy_pass: Option<String>,

    /// Do not draw the progress bar
    #[arg(long)]
    quiet: bool,

    /// Accept invalid/self-signed TLS certificates
    #[arg(long)]
    insecure: bool,
}

fn state_path(out: &Path) -> PathBuf {
    let mut p = out.as_os_str().to_owned();
    p.push(".rdm-state");
    PathBuf::from(p)
}

fn unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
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
        if !cand.exists() {
            return cand;
        }
    }
    path
}

fn out_path(cli: &Cli, p: &probe::Probe, multi: bool) -> PathBuf {
    if let Some(file) = &cli.output {
        return file.clone();
    }
    let name = util::filename_for(p);
    let path = match &cli.dir {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    };
    if multi { unique_path(path) } else { path }
}

fn out_for_url(cli: &Cli, url: &str, multi: bool) -> PathBuf {
    if let Some(file) = &cli.output {
        return file.clone();
    }
    let name = util::url_filename(url);
    let path = match &cli.dir {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    };
    if multi { unique_path(path) } else { path }
}

fn base_headers(cli: &Cli) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    for raw in &cli.headers {
        let (k, v) = raw
            .split_once(':')
            .with_context(|| format!("header must be \"Name: value\", got {raw:?}"))?;
        headers.append(
            HeaderName::from_bytes(k.trim().as_bytes())
                .with_context(|| format!("invalid header name {k:?}"))?,
            HeaderValue::from_str(v.trim())
                .with_context(|| format!("invalid header value {v:?}"))?,
        );
    }
    if let Some(path) = &cli.header_file {
        let data = std::fs::read_to_string(path)
            .with_context(|| format!("read header file {}", path.display()))?;
        for line in data.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line
                .split_once(':')
                .with_context(|| format!("header file line must be \"Name: value\": {line:?}"))?;
            headers.append(
                HeaderName::from_bytes(k.trim().as_bytes())
                    .with_context(|| format!("invalid header name {k:?}"))?,
                HeaderValue::from_str(v.trim())
                    .with_context(|| format!("invalid header value {v:?}"))?,
            );
        }
        // The file may contain cookies; do not leave it behind.
        let _ = std::fs::remove_file(path);
    }
    Ok(headers)
}

fn add_auth(url: &str, headers: &mut HeaderMap) -> Result<()> {
    let u = url::Url::parse(url).with_context(|| format!("invalid url {url}"))?;
    if !u.username().is_empty() {
        use base64::Engine as _;
        let pair = format!("{}:{}", u.username(), u.password().unwrap_or(""));
        let token = base64::engine::general_purpose::STANDARD.encode(pair);
        headers.append(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Basic {token}"))?,
        );
    }
    Ok(())
}

fn make_client(cli: &Cli, headers: &HeaderMap, http1: bool) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        // Per-operation timeouts: a total request timeout would kill a large
        // range on a slow link, while read_timeout catches genuinely stalled bodies.
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(cli.timeout))
        .tcp_nodelay(true)
        .pool_idle_timeout(Duration::from_secs(60))
        // Keep Set-Cookie from the probe/redirect and resend it on range requests.
        .cookie_store(true)
        .danger_accept_invalid_certs(cli.insecure)
        .user_agent(
            cli.user_agent.clone().unwrap_or_else(|| {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string()
            }),
        )
        .default_headers(headers.clone())
        .pool_max_idle_per_host(cli.connections as usize + 4);
    if http1 {
        // Bulk data plane: independent HTTP/1.1 connections avoid HTTP/2's
        // single shared congestion window and server stream caps.
        b = b.http1_only();
    }
    if let Some(proxy) = &cli.proxy {
        let mut p = reqwest::Proxy::all(proxy.as_str())
            .with_context(|| format!("invalid proxy {proxy}"))?;
        if let Some(user) = &cli.proxy_user {
            p = p.basic_auth(user.as_str(), cli.proxy_pass.as_deref().unwrap_or(""));
        }
        b = b.proxy(p);
    }
    b.build().context("build HTTP client")
}

async fn download_one(cli: &Cli, base: &HeaderMap, url: &str, multi: bool) -> Result<()> {
    let scheme = url::Url::parse(url)
        .ok()
        .map(|u| u.scheme().to_string())
        .unwrap_or_default();

    let mut headers = base.clone();
    add_auth(url, &mut headers)?;

    if scheme == "ftp" {
        let out = out_for_url(cli, url, multi);
        println!("URL      : {url}");
        println!("File     : {}", out.display());
        println!("Mode     : ftp");
        ftp::download(url, &out, cli.quiet).await?;
        println!("Done.");
        return Ok(());
    }
    if scheme != "http" && scheme != "https" {
        bail!("unsupported URL scheme {scheme:?} (supported: http, https, ftp)");
    }

    let data = make_client(cli, &headers, true)?;
    let alt = make_client(cli, &headers, false)?;

    // Prefer HTTP/1.1; fall back to a negotiating client for h2-only hosts.
    let (client, p) = match probe::probe(&data, url).await {
        Ok(p) => (data, p),
        Err(e) => {
            eprintln!("HTTP/1.1 probe failed: {e}");
            eprintln!("retrying with HTTP/2 negotiation...");
            let p = probe::probe(&alt, url).await?;
            (alt, p)
        }
    };

    let out = out_path(cli, &p, multi);

    println!("URL      : {}", p.url);
    println!("File     : {}", out.display());
    println!(
        "Size     : {}",
        if p.total > 0 {
            util::human(p.total)
        } else {
            "unknown".to_string()
        }
    );
    println!("Ranges   : {}", if p.accepts_ranges { "yes" } else { "no" });
    if let Some(et) = &p.etag {
        println!("ETag     : {et}");
    }
    if let Some(lm) = &p.last_modified {
        println!("Modified : {lm}");
    }
    if let Some(ct) = &p.content_type {
        println!("Type     : {ct}");
    }

    if p.total == 0 || !p.accepts_ranges || p.total <= cli.min_split {
        println!("Mode     : single connection");
        download::single(&client, &p, &out).await?;
        println!("Done.");
        return Ok(());
    }

    let chunk = cli.chunk.unwrap_or(0);
    if chunk > 0 {
        println!(
            "Mode     : segmented ({} connections, {} chunks)",
            cli.connections,
            util::human(chunk)
        );
    } else {
        println!(
            "Mode     : segmented ({} connections, dynamic work-stealing)",
            cli.connections
        );
    }

    let opts = download::Options {
        connections: cli.connections as usize,
        chunk,
        min_split: cli.min_split,
        retries: cli.retries,
    };

    let existing = if cli.no_resume {
        None
    } else {
        state::load(&state_path(&out)).ok().flatten()
    }
    .filter(|s| state::matches(s, &p));
    if existing.is_some() {
        println!("Resume   : yes");
    }

    let started = std::time::Instant::now();
    download::segmented(&client, &p, &out, existing, opts, cli.quiet).await?;
    let secs = started.elapsed().as_secs_f64();
    let rate = if secs > 0.0 {
        (p.total as f64 / secs) as u64
    } else {
        0
    };
    println!("Done in {secs:.1}s ({}/s)", util::human(rate));
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.connections == 0 {
        bail!("--connections must be at least 1");
    }
    if cli.urls.len() > 1 && cli.output.is_some() {
        bail!("--output can only be used with a single URL");
    }
    if cli.proxy_user.is_some() && cli.proxy.is_none() {
        bail!("--proxy-user requires --proxy");
    }
    if let Some(dir) = &cli.dir {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create output directory {}", dir.display()))?;
    }
    if let Some(file) = &cli.output
        && let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }

    let base = base_headers(&cli)?;
    let multi = cli.urls.len() > 1;
    let mut failed = 0usize;
    for (i, url) in cli.urls.iter().enumerate() {
        if multi {
            println!("=== [{}/{}] {url}", i + 1, cli.urls.len());
        }
        if let Err(e) = download_one(&cli, &base, url, multi).await {
            failed += 1;
            eprintln!("ERROR: {url}: {e:#}");
        }
        if multi {
            println!();
        }
    }
    if failed > 0 {
        bail!("{failed} of {} downloads failed", cli.urls.len());
    }
    Ok(())
}
