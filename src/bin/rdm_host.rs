//! Chrome/Edge native-messaging host for the rdm browser extension.
//!
//! Protocol: 4-byte little-endian length prefix + UTF-8 JSON on stdin/stdout.
//! Never write logs to stdout: it would corrupt the frame stream. Use stderr.

use rdm::ipc::{self, IpcMessage};
use serde::Deserialize;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const MAX_MSG: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Msg {
    cmd: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    referer: Option<String>,
    #[serde(default)]
    cookie: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
    #[serde(default)]
    dir: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Config {
    #[serde(default)]
    rdm_exe: String,
    #[serde(default)]
    download_dir: String,
    #[serde(default = "default_conns")]
    connections: u16,
    #[serde(default)]
    allowed_origins: Vec<String>,
}

fn default_conns() -> u16 {
    16
}

fn default_download_dir() -> String {
    let base = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    Path::new(&base)
        .join("Downloads")
        .join("QDM")
        .to_string_lossy()
        .into_owned()
}

fn load_config(path: &Path, home: &Path) -> Config {
    let default_cli = if home.join("qdm.exe").exists() {
        home.join("qdm.exe")
    } else {
        home.join("rdm.exe")
    };
    if let Ok(data) = fs::read(path) {
        if let Ok(mut c) = serde_json::from_slice::<Config>(&data) {
            if c.rdm_exe.is_empty() {
                c.rdm_exe = default_cli.to_string_lossy().into_owned();
            }
            if c.download_dir.is_empty() {
                c.download_dir = default_download_dir();
            }
            if c.connections == 0 {
                c.connections = 16;
            }
            return c;
        }
    }
    Config {
        rdm_exe: default_cli.to_string_lossy().into_owned(),
        download_dir: default_download_dir(),
        connections: 16,
        allowed_origins: Vec::new(),
    }
}

fn save_config(path: &Path, cfg: &Config) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(cfg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(path, data)
}

fn read_msg() -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match io::stdin().read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_MSG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut buf = vec![0u8; n];
    io::stdin().read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_msg(v: &serde_json::Value) -> io::Result<()> {
    let data =
        serde_json::to_vec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut out = io::stdout().lock();
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(&data)?;
    out.flush()
}

fn err(msg: &str) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": msg })
}

fn main() {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rdm-host.exe"));
    let home = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg_path = home.join("host.json");
    let mut cfg = load_config(&cfg_path, &home);

    // Chrome passes the calling extension origin as argv[1]. Reject others.
    if let Some(origin) = std::env::args().nth(1) {
        if !cfg.allowed_origins.is_empty() && !cfg.allowed_origins.iter().any(|o| o == &origin) {
            let _ = write_msg(&err("origin not allowed"));
            std::process::exit(1);
        }
    }

    loop {
        match read_msg() {
            Ok(None) => break,
            Ok(Some(buf)) => {
                let reply = match serde_json::from_slice::<Msg>(&buf) {
                    Ok(msg) => handle(msg, &mut cfg, &cfg_path),
                    Err(e) => err(&format!("bad message: {e}")),
                };
                if write_msg(&reply).is_err() {
                    break;
                }
            }
            Err(e) => {
                eprintln!("rdm-host: read error: {e}");
                break;
            }
        }
    }
}

fn handle(msg: Msg, cfg: &mut Config, cfg_path: &Path) -> serde_json::Value {
    match msg.cmd.as_str() {
        "ping" | "info" => serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "download_dir": cfg.download_dir,
            "connections": cfg.connections
        }),
        "set_dir" => {
            let Some(dir) = msg.dir else {
                return err("missing dir");
            };
            let p = PathBuf::from(&dir);
            if !p.is_absolute() {
                return err("dir must be an absolute path");
            }
            if let Err(e) = fs::create_dir_all(&p) {
                return err(&format!("create dir: {e}"));
            }
            cfg.download_dir = p.to_string_lossy().into_owned();
            if let Err(e) = save_config(cfg_path, cfg) {
                return err(&format!("save config: {e}"));
            }
            serde_json::json!({ "ok": true, "download_dir": cfg.download_dir })
        }
        "download" => download(msg, cfg),
        other => err(&format!("unknown cmd {other}")),
    }
}

fn try_route_to_gui(msg: &Msg, cfg: &Config) -> Option<serde_json::Value> {
    let url = msg.url.as_ref()?.clone();
    let ipc_msg = IpcMessage::AddDownload {
        url,
        filename: msg.filename.clone(),
        dir: Some(cfg.download_dir.clone()),
        referer: msg.referer.clone(),
        cookie: msg.cookie.clone(),
        user_agent: msg.user_agent.clone(),
        connections: Some(cfg.connections),
    };

    let route = || {
        ipc::send_to_running(ipc_msg.clone()).map(|reply| if reply.ok {
            serde_json::json!({
                "ok": true,
                "gui": true,
                "id": reply.id,
                "download_dir": cfg.download_dir
            })
        } else {
            err(reply.error.as_deref().unwrap_or("rdm-gui rejected download"))
        })
    };
    if let Some(reply) = route() {
        return Some(reply);
    }

    // Try launching qdm-gui.exe (or legacy rdm-gui.exe) next to qdm-host.exe
    let gui_exe = Path::new(&cfg.rdm_exe).parent().and_then(|p| {
        let q = p.join("qdm-gui.exe");
        if q.exists() {
            Some(q)
        } else {
            let r = p.join("rdm-gui.exe");
            r.exists().then_some(r)
        }
    })?;

    // Each browser request can arrive in its own host process. Only the
    // host holding this lock may launch the GUI while the others wait for IPC.
    let launch_lock = ipc::try_lock_app_file("gui-launch.lock").ok()?;
    if launch_lock.is_some() {
        if let Some(reply) = route() {
            return Some(reply);
        }
        let mut cmd = Command::new(&gui_exe);
        cmd.arg("--background")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0000_0008 | 0x0000_0200);
        }
        cmd.spawn().ok()?;
    }

    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(reply) = route() {
            return Some(reply);
        }
    }
    None
}

fn download(msg: Msg, cfg: &Config) -> serde_json::Value {
    let Some(url) = msg.url.clone() else {
        return err("missing url");
    };
    let scheme_ok =
        url.starts_with("http://") || url.starts_with("https://") || url.starts_with("ftp://");
    if !scheme_ok {
        return err("unsupported URL scheme (http, https, ftp)");
    }

    // Prefer routing into the desktop GUI so transfers show live progress and queue controls.
    if let Some(resp) = try_route_to_gui(&msg, cfg) {
        return resp;
    }

    let dir = PathBuf::from(&cfg.download_dir);
    if let Err(e) = fs::create_dir_all(&dir) {
        return err(&format!("create download dir: {e}"));
    }

    let mut args: Vec<String> = vec![
        url.clone(),
        "-d".into(),
        dir.to_string_lossy().into_owned(),
        "-c".into(),
        cfg.connections.to_string(),
        "--quiet".into(),
    ];

    // Use the browser's suggested filename, but only its final component.
    if let Some(name) = &msg.filename {
        if let Some(base) = Path::new(name).file_name() {
            let base = base.to_string_lossy().into_owned();
            if !base.is_empty() && base != "." && base != ".." {
                args.push("-o".into());
                args.push(dir.join(&base).to_string_lossy().into_owned());
            }
        }
    }

    let mut header_path: Option<PathBuf> = None;
    let mut lines: Vec<String> = Vec::new();
    if let Some(v) = &msg.referer {
        if !v.is_empty() {
            lines.push(format!("Referer: {v}"));
        }
    }
    if let Some(v) = &msg.cookie {
        if !v.is_empty() {
            lines.push(format!("Cookie: {v}"));
        }
    }
    if let Some(v) = &msg.user_agent {
        if !v.is_empty() {
            lines.push(format!("User-Agent: {v}"));
        }
    }
    if !lines.is_empty() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("rdm-hdr-{}-{stamp}.txt", std::process::id()));
        if let Err(e) = fs::write(&p, lines.join("\n")) {
            return err(&format!("write header file: {e}"));
        }
        args.push("--header-file".into());
        args.push(p.to_string_lossy().into_owned());
        header_path = Some(p);
    }

    let mut cmd = Command::new(&cfg.rdm_exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        // Detach from Chrome's job/console so the transfer survives the browser.
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
    }

    match cmd.spawn() {
        Ok(child) => serde_json::json!({
            "ok": true,
            "pid": child.id(),
            "download_dir": cfg.download_dir
        }),
        Err(e) => {
            if let Some(p) = header_path {
                let _ = fs::remove_file(p);
            }
            err(&format!("spawn rdm: {e}"))
        }
    }
}
