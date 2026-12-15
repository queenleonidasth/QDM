use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::fs::{File, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IpcInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IpcEnvelope {
    pub token: String,
    pub msg: IpcMessage,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcMessage {
    Ping,
    Focus,
    AddDownload {
        url: String,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        dir: Option<String>,
        #[serde(default)]
        referer: Option<String>,
        #[serde(default)]
        cookie: Option<String>,
        #[serde(default)]
        user_agent: Option<String>,
        #[serde(default)]
        connections: Option<u16>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct IpcReply {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub id: Option<u64>,
}

pub fn app_data_dir() -> PathBuf {
    let (dir, legacy) = if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.is_empty()
    {
        (PathBuf::from(&local).join("QDM"), Some(PathBuf::from(local).join("rdm")))
    } else if let Ok(home) = std::env::var("USERPROFILE")
        && !home.is_empty()
    {
        (PathBuf::from(&home).join(".qdm"), Some(PathBuf::from(home).join(".rdm")))
    } else {
        (PathBuf::from(".qdm"), None)
    };

    // Seamless one-time migration from legacy rdm data folder so user keeps settings & history.
    if let Some(old) = legacy
        && old.exists()
    {
        let _ = std::fs::create_dir_all(&dir);
        for fname in ["settings.json", "queue.json"] {
            let src = old.join(fname);
            let dst = dir.join(fname);
            if src.exists() && !dst.exists() {
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
    dir
}

pub fn ipc_info_path() -> PathBuf {
    app_data_dir().join("ipc.json")
}

/// Keep the returned file open for as long as the caller owns the lock.
pub fn try_lock_app_file(name: &str) -> std::io::Result<Option<File>> {
    let dir = app_data_dir();
    std::fs::create_dir_all(&dir)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

fn gen_token() -> String {
    let mut out = String::with_capacity(32);
    for _ in 0..2 {
        let s = RandomState::new();
        let mut h = s.build_hasher();
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

pub fn send_to_running(msg: IpcMessage) -> Option<IpcReply> {
    let data = std::fs::read(ipc_info_path()).ok()?;
    let info: IpcInfo = serde_json::from_slice(&data).ok()?;
    let addr = SocketAddr::from(([127, 0, 0, 1], info.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(350)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let env = IpcEnvelope {
        token: info.token,
        msg,
    };
    let line = serde_json::to_string(&env).ok()?;
    stream.write_all(line.as_bytes()).ok()?;
    stream.write_all(b"\n").ok()?;
    stream.flush().ok()?;

    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).ok()?;
    serde_json::from_str::<IpcReply>(resp.trim()).ok()
}

pub struct IpcServer {
    pub info: IpcInfo,
    listener: TcpListener,
}

impl IpcServer {
    pub fn bind() -> Result<Self> {
        let dir = app_data_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind local IPC listener")?;
        let port = listener.local_addr()?.port();
        let info = IpcInfo {
            port,
            token: gen_token(),
            pid: std::process::id(),
        };
        let path = ipc_info_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&info)?)?;
        let _ = std::fs::rename(&tmp, &path);
        Ok(Self { info, listener })
    }

    pub fn spawn<F>(self, handler: F)
    where
        F: Fn(IpcMessage) -> IpcReply + Send + Sync + 'static,
    {
        let token = self.info.token.clone();
        std::thread::spawn(move || {
            for incoming in self.listener.incoming() {
                let Ok(stream) = incoming else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(match stream.try_clone() {
                    Ok(s) => s,
                    Err(_) => continue,
                });
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let reply = match serde_json::from_str::<IpcEnvelope>(line.trim()) {
                    Ok(env) if env.token == token => handler(env.msg),
                    Ok(_) => IpcReply {
                        ok: false,
                        error: Some("unauthorized".into()),
                        id: None,
                    },
                    Err(e) => IpcReply {
                        ok: false,
                        error: Some(format!("invalid ipc message: {e}")),
                        id: None,
                    },
                };
                if let Ok(json) = serde_json::to_string(&reply) {
                    let mut w = stream;
                    let _ = w.write_all(json.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                }
            }
        });
    }
}

pub const EXT_BRIDGE_PORT: u16 = 45821;

pub fn cleanup_ipc_file() {
    if let Ok(data) = std::fs::read(ipc_info_path())
        && let Ok(info) = serde_json::from_slice::<IpcInfo>(&data)
        && info.pid == std::process::id()
    {
        let _ = std::fs::remove_file(ipc_info_path());
    }
}

/// Lightweight loopback-only HTTP bridge on 127.0.0.1:45821 for Chromium
/// browser extensions (Chrome, Dia, Edge, Brave, Arc, Vivaldi) so connecting
/// requires zero manual Native Messaging registry troubleshooting.
///
/// Security: strictly rejects any non-extension web `Origin` header so normal
/// websites cannot invoke it.
pub fn spawn_extension_http_bridge<F>(handler: F)
where
    F: Fn(&str, &str, &[u8]) -> (u16, String) + Send + Sync + 'static,
{
    let handler = std::sync::Arc::new(handler);
    std::thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", EXT_BRIDGE_PORT)) else {
            return;
        };
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { continue };
            let h = std::sync::Arc::clone(&handler);
            std::thread::spawn(move || handle_http_conn(stream, &*h));
        }
    });
}

fn handle_http_conn<F>(mut stream: TcpStream, handler: &F)
where
    F: Fn(&str, &str, &[u8]) -> (u16, String),
{
    use std::io::Read;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 2048];
    let mut header_end = None;
    let mut content_len = 0usize;

    while raw.len() < 256 * 1024 {
        let Ok(n) = stream.read(&mut buf) else { break };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let hdr_str = String::from_utf8_lossy(&raw[..pos]);
            for line in hdr_str.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && raw.len() >= end + content_len
        {
            break;
        }
    }

    let Some(end) = header_end else { return };
    let hdr_str = String::from_utf8_lossy(&raw[..end - 4]);
    let mut lines = hdr_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/");

    let mut origin: Option<String> = None;
    let mut has_ext_hdr = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kt = k.trim();
            let vt = v.trim();
            if kt.eq_ignore_ascii_case("origin") {
                origin = Some(vt.to_string());
            } else if kt.eq_ignore_ascii_case("x-rdm-ext") && vt == "1" {
                has_ext_hdr = true;
            }
        }
    }

    let origin_allowed = match &origin {
        Some(o) => {
            o.starts_with("chrome-extension://")
                || o.starts_with("extension://")
                || o.starts_with("moz-extension://")
        }
        None => has_ext_hdr || method == "GET",
    };

    if !origin_allowed {
        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 26\r\nConnection: close\r\n\r\n{\"ok\":false,\"error\":\"403\"}";
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let cors_origin = origin.as_deref().unwrap_or("*");
    if method == "OPTIONS" {
        let resp = format!(
            "HTTP/1.1 204 No Content\r\n\
             Access-Control-Allow-Origin: {cors_origin}\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Content-Type, X-Rdm-Ext\r\n\
             Access-Control-Max-Age: 600\r\n\
             Connection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let body = if raw.len() >= end {
        let take = (raw.len() - end).min(content_len);
        &raw[end..end + take]
    } else {
        &[]
    };

    let (status, json_body) = handler(method, path, body);
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Access-Control-Allow-Origin: {cors_origin}\r\n\
         Access-Control-Allow-Headers: Content-Type, X-Rdm-Ext\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    let _ = stream.write_all(resp.as_bytes());
}
