use crate::download::{TransferControl, TransferOutcome};
use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use suppaftp::types::FileType;
use suppaftp::{FtpStream, Mode};

/// Plain FTP (PORT/PASV, binary, REST-based resume). Runs on the blocking pool
/// because suppaftp is synchronous.
pub async fn download(url: &str, out: &Path, quiet: bool) -> Result<()> {
    let _ = download_with_control(url, out, quiet, None).await?;
    Ok(())
}

pub async fn download_with_control(
    url: &str,
    out: &Path,
    quiet: bool,
    ctrl: Option<Arc<TransferControl>>,
) -> Result<TransferOutcome> {
    let url = url.to_string();
    let out = out.to_path_buf();
    match tokio::task::spawn_blocking(move || run(&url, &out, quiet, ctrl)).await {
        Ok(r) => r,
        Err(e) => Err(anyhow::anyhow!("ftp worker panicked: {e}")),
    }
}

fn run(
    url: &str,
    out: &Path,
    quiet: bool,
    ctrl: Option<Arc<TransferControl>>,
) -> Result<TransferOutcome> {
    let u = url::Url::parse(url).with_context(|| format!("invalid url {url}"))?;
    let host = u.host_str().context("ftp url has no host")?.to_string();
    let port = u.port().unwrap_or(21);
    let user = if u.username().is_empty() {
        "anonymous".to_string()
    } else {
        u.username().to_string()
    };
    let pass = match u.password() {
        Some(p) => p.to_string(),
        None if u.username().is_empty() => "anonymous@".to_string(),
        None => String::new(),
    };
    let path = crate::util::percent_decode(u.path());
    if path.is_empty() || path == "/" {
        bail!("ftp url has no file path");
    }

    if let Some(c) = &ctrl {
        c.active.store(1, Ordering::Relaxed);
        c.limit.store(1, Ordering::Relaxed);
    }

    let mut ftp = FtpStream::connect((host.as_str(), port))
        .with_context(|| format!("connect {host}:{port}"))?;
    ftp.login(user.as_str(), pass.as_str())
        .with_context(|| format!("ftp login as {user:?} failed"))?;
    // EPSV works through NAT/CDNs better than PASV (which can hand back an
    // unroutable address); fall back to PASV only if the server rejects it.
    ftp.set_mode(Mode::ExtendedPassive);
    ftp.set_passive_nat_workaround(true);
    ftp.transfer_type(FileType::Binary)
        .context("TYPE I failed")?;

    let remote = ftp.size(path.as_str()).ok();
    if let (Some(c), Some(rs)) = (&ctrl, remote) {
        c.total.store(rs as u64, Ordering::Relaxed);
    }
    // Only resume when the remote size is known and the local prefix fits.
    // If SIZE is unsupported, restart rather than append to an unknown object.
    let existing = match remote {
        Some(rs) => {
            let local = if out.exists() {
                std::fs::metadata(out)?.len()
            } else {
                0
            };
            if local <= rs as u64 { local } else { 0 }
        }
        None => 0,
    };

    if let Some(c) = &ctrl {
        c.done.store(existing, Ordering::Relaxed);
    }

    if existing == 0 {
        std::fs::File::create(out)?;
    } else {
        std::fs::OpenOptions::new().append(true).open(out)?;
    }

    let pb = if quiet {
        None
    } else {
        let p = ProgressBar::new(remote.unwrap_or(0) as u64);
        if let Ok(st) = ProgressStyle::with_template(
            "{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec})",
        ) {
            p.set_style(st.progress_chars("=>-"));
        }
        p.set_position(existing);
        Some(p)
    };

    if existing > 0 {
        ftp.resume_transfer(existing as usize)
            .with_context(|| format!("REST {existing} failed"))?;
    }

    let mut stream = match ftp.retr_as_stream(path.as_str()) {
        Ok(s) => s,
        Err(e) => {
            // Older servers may reject EPSV; retry the transfer over PASV.
            eprintln!("EPSV transfer failed ({e}); retrying with PASV");
            ftp.set_mode(Mode::Passive);
            if existing > 0 {
                ftp.resume_transfer(existing as usize)
                    .with_context(|| format!("REST {existing} failed"))?;
            }
            ftp.retr_as_stream(path.as_str())
                .with_context(|| format!("RETR {path} failed (EPSV error: {e})"))?
        }
    };
    let mut file = std::fs::OpenOptions::new().write(true).open(out)?;
    file.seek(SeekFrom::Start(existing))?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut cancelled = false;
    loop {
        if let Some(c) = &ctrl
            && c.is_cancelled()
        {
            cancelled = true;
            break;
        }
        let n = stream.read(&mut buf).context("ftp read failed")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        if let Some(c) = &ctrl {
            c.done.fetch_add(n as u64, Ordering::Relaxed);
        }
        if let Some(p) = &pb {
            p.inc(n as u64);
        }
    }
    file.flush()?;
    if let Some(c) = &ctrl {
        c.active.store(0, Ordering::Relaxed);
    }
    if cancelled {
        drop(stream);
        let _ = ftp.quit();
        if let Some(p) = &pb {
            p.finish_and_clear();
        }
        return Ok(TransferOutcome::Paused);
    }
    ftp.finalize_retr_stream(stream)
        .context("ftp finalize failed")?;
    let _ = ftp.quit();
    if let Some(p) = &pb {
        p.finish_and_clear();
    }

    if let Some(rs) = remote {
        let got = std::fs::metadata(out)?.len();
        if got < rs as u64 {
            bail!("ftp incomplete: {got} of {rs} bytes; rerun to resume");
        }
    }
    Ok(TransferOutcome::Completed)
}
