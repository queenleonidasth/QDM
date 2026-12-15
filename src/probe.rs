use anyhow::{Context, Result, bail};
use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode};

#[derive(Debug, Clone)]
pub struct Probe {
    pub url: String,
    pub total: u64,
    pub accepts_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub filename: Option<String>,
}

fn hdr(h: &reqwest::header::HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Ask the server what it supports with a one-byte ranged GET (more reliable
/// than HEAD, which many CDNs answer differently). Falls back to a plain GET
/// if the server rejects Range requests with 400/405/416/501.
/// Retries quickly (5s timeout, up to 3 tries) so a single stalled CDN/origin
/// probe connection never blocks the start of a download for 30s.
pub async fn probe(client: &Client, url: &str) -> Result<Probe> {
    probe_with_cancel(client, url, None).await
}

/// Same as [`probe`], but lets a transfer be cancelled (Pause/Remove) while it
/// is still probing. Two bounded attempts (5 s + 10 s) instead of three, so a
/// tarpitted edge cannot hold a job in "Probing" for half a minute.
pub async fn probe_with_cancel(
    client: &Client,
    url: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Probe> {
    use std::sync::atomic::Ordering as AtomicOrdering;
    let cancelled = || {
        cancel
            .map(|c| c.load(AtomicOrdering::Relaxed))
            .unwrap_or(false)
    };
    let mut last_err = None;
    let mut resp = None;
    for attempt in 0..2u32 {
        if cancelled() {
            bail!("cancelled while probing");
        }
        let timeout_secs = if attempt == 0 { 5 } else { 10 };
        match tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            client.get(url).header(RANGE, "bytes=0-0").send(),
        )
        .await
        {
            Ok(Ok(r)) => {
                resp = Some(r);
                break;
            }
            Ok(Err(e)) => {
                last_err = Some(anyhow::Error::from(e).context(format!("GET {url} failed")));
            }
            Err(_) => {
                last_err = Some(anyhow::anyhow!(
                    "probe GET {url} timed out after {timeout_secs}s"
                ));
            }
        }
        if cancelled() {
            bail!("cancelled while probing");
        }
    }
    let mut resp = match resp {
        Some(r) => r,
        None => return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("GET {url} failed"))),
    };

    if matches!(
        resp.status(),
        StatusCode::BAD_REQUEST
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::RANGE_NOT_SATISFIABLE
            | StatusCode::NOT_IMPLEMENTED
    ) {
        resp = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("GET {url} failed"))?;
    }

    let status = resp.status();
    let final_url = resp.url().to_string();
    let h = resp.headers();
    let etag = hdr(h, ETAG);
    let last_modified = hdr(h, LAST_MODIFIED);
    let content_type = hdr(h, CONTENT_TYPE);
    let cd = hdr(h, CONTENT_DISPOSITION);

    let (mut total, accepts_ranges) = match status {
        StatusCode::PARTIAL_CONTENT => {
            let cr = hdr(h, CONTENT_RANGE).context("206 response without Content-Range")?;
            let total = cr
                .rsplit('/')
                .next()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&n| n > 0)
                .context("cannot parse total size from Content-Range")?;
            (total, true)
        }
        s if s.is_success() => {
            let total = hdr(h, CONTENT_LENGTH)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            (total, false)
        }
        s => {
            if s == StatusCode::FORBIDDEN
                && h.get("cf-mitigated")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.eq_ignore_ascii_case("challenge"))
                    .unwrap_or(false)
            {
                bail!(
                    "blocked by Cloudflare challenge on {} — click the download link in Chrome (extension will catch the resolved CDN URL) or paste the direct file URL",
                    final_url
                );
            }
            bail!("server returned {s} for {url}");
        }
    };

    // Some servers omit Content-Length on GET but supply it on HEAD.
    if total == 0
        && let Ok(r) = client.head(&final_url).send().await
        && r.status().is_success()
    {
        total = r
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
    }

    let filename = cd.as_deref().and_then(parse_content_disposition);

    // Drain the 1-byte 206 body with a short timeout so reqwest returns this warm
    // TLS connection to the pool without ever hanging 30s on a stalled origin.
    if status == StatusCode::PARTIAL_CONTENT {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), resp.bytes()).await;
    }

    Ok(Probe {
        url: final_url,
        total,
        accepts_ranges,
        etag,
        last_modified,
        content_type,
        filename,
    })
}

fn parse_content_disposition(v: &str) -> Option<String> {
    // Prefer RFC 5987 filename*=UTF-8''...
    for part in v.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("filename*=") {
            let rest = rest.trim().trim_matches('"');
            if let Some((_, val)) = rest.split_once("''") {
                return Some(crate::util::percent_decode(val));
            }
            return Some(rest.to_string());
        }
    }
    for part in v.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("filename=") {
            return Some(rest.trim().trim_matches('"').to_string());
        }
    }
    None
}
