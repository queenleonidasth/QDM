#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rdm::ipc::{self, IpcMessage, IpcReply, IpcServer};
use rdm::manager::{AddDownloadReq, DownloadManager, JobStatus, ProbeReq, Settings};
use rdm::util;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImg, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use wry::WebViewBuilder;
use wry::http::{Response, header::CONTENT_TYPE};

#[cfg(windows)]
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};

static INDEX_HTML: &[u8] = include_bytes!("../../ui/index.html");
static STYLES_CSS: &[u8] = include_bytes!("../../ui/styles.css");
static APP_JS: &[u8] = include_bytes!("../../ui/app.js");
static WIDGET_HTML: &[u8] = include_bytes!("../../ui/widget.html");

enum UserEvent {
    ShowWindow,
    OpenNewModal,
    PushState,
    ForcePushState,
    EvalJs(String),
    ApplyTheme(String),
    WidgetDismiss(u64),
    WidgetHover(bool),
    WidgetResize(f64),
    WinDrag,
    WinMinimize,
    WinMaximize,
    WinClose,
    Quit,
}

struct WidgetEntry {
    expires_at: Option<Instant>,
    dismissed: bool,
}

#[derive(Deserialize)]
struct IpcCmd {
    #[serde(default)]
    req_id: Option<u64>,
    cmd: String,
    #[serde(default)]
    payload: serde_json::Value,
}

/// Generate a crisp anti-aliased 32x32 Sovereign Noir icon (matte obsidian
/// rounded tile with a minimalist 3-peak champagne-gold crown).
fn build_icon_rgba(size: u32) -> Vec<u8> {
    fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
        let vx = bx - ax;
        let vy = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let len2 = (vx * vx + vy * vy).max(1e-6);
        let t = ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0);
        let dx = px - (ax + t * vx);
        let dy = py - (ay + t * vy);
        (dx * dx + dy * dy).sqrt()
    }

    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let half = s * 0.5;
    let radius = s * 0.24;
    let pad = s * 0.05;

    // 3-peak minimalist crown segments in normalized [-1, 1] space
    let crown_segs: [(f32, f32, f32, f32); 7] = [
        (-0.56, 0.30, -0.44, -0.34), // left outer edge
        (-0.44, -0.34, -0.17, -0.02), // left inner valley
        (-0.17, -0.02, 0.00, -0.46), // center peak left
        (0.00, -0.46, 0.17, -0.02),  // center peak right
        (0.17, -0.02, 0.44, -0.34),  // right inner valley
        (0.44, -0.34, 0.56, 0.30),   // right outer edge
        (-0.56, 0.30, 0.56, 0.30),   // crown base
    ];
    let baseline = (-0.48f32, 0.52f32, 0.48f32, 0.52f32);
    let stroke_half = 0.085f32;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let qx = (fx - half).abs() - (half - pad - radius);
            let qy = (fy - half).abs() - (half - pad - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt()
                + qx.max(qy).min(0.0)
                - radius;
            let tile_alpha = (0.5 - outside).clamp(0.0, 1.0);
            if tile_alpha <= 0.0 {
                continue;
            }

            // Matte obsidian gradient (#24221F -> #121214) with subtle warm rim
            let t = (fy / s).clamp(0.0, 1.0);
            let mut r = 36.0 * (1.0 - t) + 18.0 * t;
            let mut g = 34.0 * (1.0 - t) + 18.0 * t;
            let mut b = 31.0 * (1.0 - t) + 20.0 * t;

            if outside > -1.4 {
                // Subtle champagne rim (#3D3730)
                r = r * 0.4 + 66.0 * 0.6;
                g = g * 0.4 + 58.0 * 0.6;
                b = b * 0.4 + 48.0 * 0.6;
            }

            let nx = (fx - half) / (half - pad);
            let ny = (fy - half) / (half - pad);
            let mut d = dist_seg(nx, ny, baseline.0, baseline.1, baseline.2, baseline.3);
            for (ax, ay, bx, by) in crown_segs {
                d = d.min(dist_seg(nx, ny, ax, ay, bx, by));
            }
            let aa = (1.0 / (half - pad)).max(0.05);
            let crown_cov = ((stroke_half + aa * 0.5 - d) / aa).clamp(0.0, 1.0);
            if crown_cov > 0.0 {
                // Champagne gold (#E2C697 -> #C5A676)
                let gr = 226.0 * (1.0 - t) + 197.0 * t;
                let gg = 198.0 * (1.0 - t) + 166.0 * t;
                let gb = 151.0 * (1.0 - t) + 118.0 * t;
                r = r * (1.0 - crown_cov) + gr * crown_cov;
                g = g * (1.0 - crown_cov) + gg * crown_cov;
                b = b * (1.0 - crown_cov) + gb * crown_cov;
            }

            let idx = ((y * size + x) * 4) as usize;
            rgba[idx] = r.round() as u8;
            rgba[idx + 1] = g.round() as u8;
            rgba[idx + 2] = b.round() as u8;
            rgba[idx + 3] = (tile_alpha * 255.0).round() as u8;
        }
    }
    rgba
}

#[cfg(windows)]
fn apply_dwm_theme(hwnd: isize, theme: &str) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    let is_dark: i32 = if theme == "light" { 0 } else { 1 };
    // Native Windows 11 rounded corners (DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_ROUND = 2)
    let corner_round: u32 = 2;
    // COLORREF is 0x00BBGGRR.
    // The champagne title bar is the same in both themes, and DWM paints a 1 px
    // strip of the caption color along the top of this undecorated window, so match
    // it to the bar's top edge (#E1C387) instead of leaving a dark line there.
    let caption_color: u32 = 0x0087_C3E1; // #E1C387 champagne gold
    let border_color: u32 = if theme == "light" {
        0x00C3_D0D8 // #D8D0C3
    } else {
        0x0033_3639 // #393633 subtle obsidian-gold border
    };
    unsafe {
        let h = hwnd as *mut std::ffi::c_void;
        let _ = DwmSetWindowAttribute(
            h,
            20, // DWMWA_USE_IMMERSIVE_DARK_MODE
            &is_dark as *const i32 as *const std::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            h,
            33, // DWMWA_WINDOW_CORNER_PREFERENCE
            &corner_round as *const u32 as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            h,
            35, // DWMWA_CAPTION_COLOR
            &caption_color as *const u32 as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            h,
            34, // DWMWA_BORDER_COLOR
            &border_color as *const u32 as *const std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn apply_dwm_theme(_hwnd: isize, _theme: &str) {}

#[cfg(windows)]
fn launch_browser_extensions_page() {
    // Try Chrome -> Dia -> Edge -> Brave -> default browser
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for env_k in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(env_k) {
            candidates.push(std::path::PathBuf::from(&base).join("Google\\Chrome\\Application\\chrome.exe"));
            candidates.push(std::path::PathBuf::from(&base).join("BraveSoftware\\Brave-Browser\\Application\\brave.exe"));
            candidates.push(std::path::PathBuf::from(&base).join("Microsoft\\Edge\\Application\\msedge.exe"));
        }
    }
    for exe in candidates {
        if exe.exists() {
            let _ = std::process::Command::new(exe).arg("chrome://extensions/").spawn();
            return;
        }
    }
    // Fallback: open via PowerShell checking WindowsApps Dia or default handler
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("powershell")
        .creation_flags(0x0800_0000)
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-Command",
            "$dia = Get-ChildItem 'C:\\Program Files\\WindowsApps\\TheBrowserCompany.Dia_*\\Dia.exe' -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName; if ($dia) { Start-Process $dia 'chrome://extensions/' } else { Start-Process 'msedge' 'edge://extensions/' }",
        ])
        .spawn();
}

#[cfg(not(windows))]
fn launch_browser_extensions_page() {}

#[cfg(windows)]
fn configure_taskbar_widget_hwnd(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };
    unsafe {
        let h = hwnd as *mut std::ffi::c_void;
        let cur = GetWindowLongPtrW(h, GWL_EXSTYLE);
        // Keep WS_EX_TOOLWINDOW | WS_EX_TOPMOST (hidden from Alt+Tab & taskbar),
        // and use SW_SHOWNOACTIVATE / SWP_NOACTIVATE on show instead of locking
        // WS_EX_NOACTIVATE so Chromium WebView2 gets 100% native click & wheel input.
        let next = cur | (WS_EX_TOOLWINDOW | WS_EX_TOPMOST) as isize;
        let _ = SetWindowLongPtrW(h, GWL_EXSTYLE, next);
    }
}

const WIDGET_MIN_WIDTH: f64 = 264.0;
const WIDGET_DEFAULT_WIDTH: f64 = 312.0;
const WIDGET_MAX_WIDTH_CAP: f64 = 440.0;

#[derive(Clone, Copy, PartialEq)]
struct TaskbarWidgetLayout {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    max_logical_w: f64,
    dock_left: bool,
}

#[cfg(windows)]
fn compute_taskbar_widget_layout(logical_w: f64, scale: f64) -> Option<TaskbarWidgetLayout> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, FindWindowW, GetWindowRect};
    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }
    let scale = scale.max(1.0);
    unsafe {
        let tb_cls = wide("Shell_TrayWnd");
        let tb = FindWindowW(tb_cls.as_ptr(), std::ptr::null());
        if tb.is_null() {
            return None;
        }
        let mut tb_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(tb, &mut tb_rect) == 0 {
            return None;
        }
        let tb_w = tb_rect.right - tb_rect.left;
        let tb_h = (tb_rect.bottom - tb_rect.top).max(36);
        let center_x = tb_rect.left + tb_w / 2;

        // Locate system tray on the right
        let tn_cls = wide("TrayNotifyWnd");
        let tn = FindWindowExW(tb, std::ptr::null_mut(), tn_cls.as_ptr(), std::ptr::null());
        let mut tray_left = tb_rect.right - (240.0 * scale).round() as i32;
        if !tn.is_null() {
            let mut tn_rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(tn, &mut tn_rect) != 0 && tn_rect.left > tb_rect.left + 200 {
                tray_left = tn_rect.left;
            }
        }

        // Avoid Q-Tracker if present on the right half
        let qt_cls = wide("QTrackerTaskbarV1");
        let mut qt = FindWindowExW(tb, std::ptr::null_mut(), qt_cls.as_ptr(), std::ptr::null());
        if qt.is_null() {
            qt = FindWindowW(qt_cls.as_ptr(), std::ptr::null());
        }
        let mut dock_left = false;
        if !qt.is_null() {
            let mut qt_rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(qt, &mut qt_rect) != 0 && qt_rect.left >= center_x {
                dock_left = true;
            }
        }

        // Measure Windows 11 centered taskbar icon strip so we NEVER collide with it.
        // On Windows 11 centered taskbar, Start button is the leftmost icon of the
        // symmetric center group, so centered icons span [start.left .. 2*center_x - start.left].
        let mut center_icons_left = center_x - (tb_w / 6);
        let mut center_icons_right = center_x + (tb_w / 6);
        let start_cls = wide("Start");
        let start_hwnd = FindWindowExW(tb, std::ptr::null_mut(), start_cls.as_ptr(), std::ptr::null());
        if !start_hwnd.is_null() {
            let mut sr = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(start_hwnd, &mut sr) != 0 && sr.right > sr.left {
                let left_margin = (120.0 * scale).round() as i32;
                if sr.left > tb_rect.left + left_margin && sr.left < center_x {
                    // Centered taskbar layout
                    center_icons_left = sr.left;
                    center_icons_right = (2 * center_x - sr.left).min(tray_left);
                } else {
                    // Left-aligned taskbar layout: check ReBarWindow32 right edge
                    let rb_cls = wide("ReBarWindow32");
                    let rb = FindWindowExW(tb, std::ptr::null_mut(), rb_cls.as_ptr(), std::ptr::null());
                    if !rb.is_null() {
                        let mut rr = RECT {
                            left: 0,
                            top: 0,
                            right: 0,
                            bottom: 0,
                        };
                        if GetWindowRect(rb, &mut rr) != 0 && rr.right > rr.left {
                            center_icons_right = rr.right.max(center_x);
                        }
                    }
                }
            }
        }

        let gap = (8.0 * scale).round() as i32;
        let icon_safety_margin = (36.0 * scale).round() as i32;

        let avail_px = if dock_left {
            (center_icons_left - icon_safety_margin) - (tb_rect.left + gap + 4)
        } else {
            (tray_left - gap) - (center_icons_right + icon_safety_margin)
        };

        let max_logical_w = ((avail_px as f64) / scale)
            .min(WIDGET_MAX_WIDTH_CAP)
            .max(WIDGET_MIN_WIDTH)
            .floor();
        let clamped_logical_w = logical_w.clamp(WIDGET_MIN_WIDTH, max_logical_w);
        let w = (clamped_logical_w * scale).round() as i32;
        let h = tb_h;

        let x = if dock_left {
            tb_rect.left + gap + 4
        } else {
            (tray_left - gap - w).max(tb_rect.left + gap)
        };

        Some(TaskbarWidgetLayout {
            x,
            y: tb_rect.top,
            w,
            h,
            max_logical_w,
            dock_left,
        })
    }
}

#[cfg(windows)]
fn sync_taskbar_widget_window(
    hwnd: isize,
    logical_w: f64,
    scale: f64,
    was_shown: bool,
    last_rect: &mut Option<(i32, i32, i32, i32)>,
) -> Option<TaskbarWidgetLayout> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GW_HWNDPREV, GetWindow, HWND_TOPMOST, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
    };
    let layout = compute_taskbar_widget_layout(logical_w, scale)?;
    let rect = (layout.x, layout.y, layout.w, layout.h);
    let h_win = hwnd as *mut std::ffi::c_void;
    let moved = *last_rect != Some(rect);
    unsafe {
        if !was_shown || moved {
            let (x, y, w, h) = rect;
            let flags = if !was_shown {
                SWP_NOACTIVATE | SWP_SHOWWINDOW
            } else {
                SWP_NOACTIVATE
            };
            let _ = SetWindowPos(h_win, HWND_TOPMOST, x, y, w, h, flags);
            if !was_shown {
                let _ = ShowWindow(h_win, SW_SHOWNOACTIVATE);
            }
            *last_rect = Some(rect);
            return Some(layout);
        }

        // Only re-raise if Shell_TrayWnd actually moved above our widget in Z-order.
        // Avoids calling SetWindowPos/ShowWindow every tick (which drops WebView2 clicks & frames!).
        let tb_cls: Vec<u16> = OsStr::new("Shell_TrayWnd")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let tb = FindWindowW(tb_cls.as_ptr(), std::ptr::null());
        if !tb.is_null() {
            let mut above = GetWindow(h_win, GW_HWNDPREV);
            while !above.is_null() {
                if above == tb {
                    let _ = SetWindowPos(
                        h_win,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    break;
                }
                above = GetWindow(above, GW_HWNDPREV);
            }
        }
    }
    Some(layout)
}

#[cfg(windows)]
fn hide_taskbar_widget_hwnd(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    unsafe {
        let _ = ShowWindow(hwnd as *mut std::ffi::c_void, SW_HIDE);
    }
}

#[cfg(not(windows))]
fn configure_taskbar_widget_hwnd(_hwnd: isize) {}
#[cfg(not(windows))]
fn sync_taskbar_widget_window(
    _hwnd: isize,
    _logical_w: f64,
    _scale: f64,
    _was_shown: bool,
    _last_rect: &mut Option<(i32, i32, i32, i32)>,
) -> Option<TaskbarWidgetLayout> {
    None
}
#[cfg(not(windows))]
fn hide_taskbar_widget_hwnd(_hwnd: isize) {}

fn js_reply(req_id: Option<u64>, ok: bool, data: serde_json::Value) -> String {
    let Some(id) = req_id else {
        return String::new();
    };
    let payload = serde_json::json!({ "ok": ok, "data": data });
    format!("window.__rdmReply && window.__rdmReply({id}, {payload});")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start_background = args.iter().any(|a| a == "--background");
    let cli_urls: Vec<String> = args
        .iter()
        .filter(|a| a.starts_with("http://") || a.starts_with("https://") || a.starts_with("ftp://"))
        .cloned()
        .collect();

    // Reserve the instance before loading the queue or publishing IPC.
    let mut attempts = 0;
    let _instance_lock = loop {
        let message = if start_background {
            IpcMessage::Ping
        } else {
            IpcMessage::Focus
        };
        if ipc::send_to_running(message).is_some_and(|reply| reply.ok) {
            if !start_background {
                for url in cli_urls {
                    let _ = ipc::send_to_running(IpcMessage::AddDownload {
                        url,
                        filename: None,
                        dir: None,
                        referer: None,
                        cookie: None,
                        user_agent: None,
                        connections: None,
                    });
                }
            }
            return;
        }
        if let Some(lock) = ipc::try_lock_app_file("gui.lock").expect("lock QDM instance") {
            break lock;
        }
        if start_background || attempts == 25 {
            return;
        }
        // A foreground launch can hand off its URLs once the first GUI is ready.
        attempts += 1;
        std::thread::sleep(Duration::from_millis(100));
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("create tokio runtime");
    let mgr = DownloadManager::new(rt.handle().clone());

    for url in cli_urls {
        let _ = mgr.add_job(AddDownloadReq {
            url,
            filename: None,
            dir: None,
            connections: None,
            headers: Vec::new(),
            referer: None,
            cookie: None,
            user_agent: None,
            proxy: None,
            insecure: None,
            start_paused: false,
        });
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Start local authenticated IPC server for single-instance & browser extension handoff
    if let Ok(server) = IpcServer::bind() {
        let mgr_ipc = Arc::clone(&mgr);
        let proxy_ipc = proxy.clone();
        server.spawn(move |msg| match msg {
            IpcMessage::Ping => IpcReply {
                ok: true,
                error: None,
                id: None,
            },
            IpcMessage::Focus => {
                let _ = proxy_ipc.send_event(UserEvent::ShowWindow);
                IpcReply {
                    ok: true,
                    error: None,
                    id: None,
                }
            }
            IpcMessage::AddDownload {
                url,
                filename,
                dir,
                referer,
                cookie,
                user_agent,
                connections,
            } => {
                let res = mgr_ipc.add_job(AddDownloadReq {
                    url,
                    filename,
                    dir,
                    connections,
                    headers: Vec::new(),
                    referer,
                    cookie,
                    user_agent,
                    proxy: None,
                    insecure: None,
                    start_paused: false,
                });
                if !mgr_ipc.taskbar_widget_enabled() {
                    let _ = proxy_ipc.send_event(UserEvent::ShowWindow);
                }
                let _ = proxy_ipc.send_event(UserEvent::PushState);
                match res {
                    Ok(id) => IpcReply {
                        ok: true,
                        error: None,
                        id: Some(id),
                    },
                    Err(e) => IpcReply {
                        ok: false,
                        error: Some(format!("{e:#}")),
                        id: None,
                    },
                }
            }
        });
    }

    // Start loopback HTTP bridge on 127.0.0.1:45821 for effortless Chrome/Dia/Edge/Brave extension connection
    {
        let mgr_http = Arc::clone(&mgr);
        let proxy_http = proxy.clone();
        ipc::spawn_extension_http_bridge(move |_method, path, body| {
            mgr_http.mark_chrome_seen();
            match path {
                "/ping" | "/info" => {
                    let snap = mgr_http.snapshot();
                    let recent: Vec<serde_json::Value> = snap
                        .jobs
                        .iter()
                        .take(4)
                        .map(|j| {
                            serde_json::json!({
                                "id": j.id,
                                "filename": j.filename,
                                "status": j.status,
                                "progress": j.progress,
                                "speed_bps": j.speed_bps,
                                "done": j.done,
                                "total": j.total,
                            })
                        })
                        .collect();
                    let _ = proxy_http.send_event(UserEvent::PushState);
                    (
                        200,
                        serde_json::json!({
                            "ok": true,
                            "version": snap.version,
                            "download_dir": snap.settings.download_dir,
                            "connections": snap.settings.connections,
                            "total_speed_bps": snap.total_speed_bps,
                            "active_count": snap.counts.active,
                            "recent": recent,
                        })
                        .to_string(),
                    )
                }
                "/focus" => {
                    let _ = proxy_http.send_event(UserEvent::ShowWindow);
                    (200, serde_json::json!({ "ok": true }).to_string())
                }
                "/set_dir" => {
                    #[derive(Deserialize)]
                    struct DirReq {
                        dir: String,
                    }
                    match serde_json::from_slice::<DirReq>(body) {
                        Ok(d) => {
                            let mut s = mgr_http.snapshot().settings;
                            s.download_dir = d.dir;
                            match mgr_http.update_settings(s) {
                                Ok(saved) => {
                                    let _ = proxy_http.send_event(UserEvent::PushState);
                                    (
                                        200,
                                        serde_json::json!({ "ok": true, "download_dir": saved.download_dir })
                                            .to_string(),
                                    )
                                }
                                Err(e) => (
                                    400,
                                    serde_json::json!({ "ok": false, "error": format!("{e:#}") })
                                        .to_string(),
                                ),
                            }
                        }
                        Err(e) => (
                            400,
                            serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
                        ),
                    }
                }
                "/download" => {
                    #[derive(Deserialize)]
                    struct ExtDl {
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
                    }
                    match serde_json::from_slice::<ExtDl>(body) {
                        Ok(d) => match mgr_http.add_job(AddDownloadReq {
                            url: d.url,
                            filename: d.filename,
                            dir: d.dir,
                            connections: d.connections,
                            headers: Vec::new(),
                            referer: d.referer,
                            cookie: d.cookie,
                            user_agent: d.user_agent,
                            proxy: None,
                            insecure: None,
                            start_paused: false,
                        }) {
                            Ok(id) => {
                                if !mgr_http.taskbar_widget_enabled() {
                                    let _ = proxy_http.send_event(UserEvent::ShowWindow);
                                }
                                let _ = proxy_http.send_event(UserEvent::PushState);
                                let dir = mgr_http.snapshot().settings.download_dir;
                                (
                                    200,
                                    serde_json::json!({ "ok": true, "id": id, "download_dir": dir })
                                        .to_string(),
                                )
                            }
                            Err(e) => (
                                400,
                                serde_json::json!({ "ok": false, "error": format!("{e:#}") })
                                    .to_string(),
                            ),
                        },
                        Err(e) => (
                            400,
                            serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
                        ),
                    }
                }
                _ => (
                    404,
                    serde_json::json!({ "ok": false, "error": "not found" }).to_string(),
                ),
            }
        });
    }

    let icon_rgba = build_icon_rgba(32);
    let win_icon = WindowIcon::from_rgba(icon_rgba.clone(), 32, 32).ok();

    #[cfg(windows)]
    let window = WindowBuilder::new()
        .with_title("QDM — Queen Download Manager")
        .with_inner_size(LogicalSize::new(396.0, 740.0))
        .with_min_inner_size(LogicalSize::new(340.0, 520.0))
        .with_decorations(false)
        .with_undecorated_shadow(true)
        .with_window_icon(win_icon)
        .with_visible(false)
        .build(&event_loop)
        .expect("create window");

    #[cfg(not(windows))]
    let window = WindowBuilder::new()
        .with_title("QDM — Queen Download Manager")
        .with_inner_size(LogicalSize::new(396.0, 740.0))
        .with_min_inner_size(LogicalSize::new(340.0, 520.0))
        .with_decorations(false)
        .with_window_icon(win_icon)
        .with_visible(false)
        .build(&event_loop)
        .expect("create window");

    #[cfg(windows)]
    {
        apply_dwm_theme(window.hwnd(), &mgr.current_theme());
    }

    // Native Windows 11 Taskbar Widget window (frameless, alpha-transparent, non-activating)
    #[cfg(windows)]
    let widget_win = WindowBuilder::new()
        .with_title("QDM Taskbar Widget")
        .with_inner_size(LogicalSize::new(WIDGET_DEFAULT_WIDTH, 48.0))
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_visible(false)
        .with_skip_taskbar(true)
        .with_undecorated_shadow(false)
        .with_window_classname("QdmTaskbarWidgetV1")
        .build(&event_loop)
        .expect("create taskbar widget window");

    #[cfg(not(windows))]
    let widget_win = WindowBuilder::new()
        .with_title("QDM Taskbar Widget")
        .with_inner_size(LogicalSize::new(WIDGET_DEFAULT_WIDTH, 48.0))
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_visible(false)
        .build(&event_loop)
        .expect("create taskbar widget window");

    #[cfg(windows)]
    {
        configure_taskbar_widget_hwnd(widget_win.hwnd());
    }

    let mgr_w = Arc::clone(&mgr);
    let proxy_w = proxy.clone();
    let widget_webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_custom_protocol("qdmw".into(), |_id, _req| {
            Response::builder()
                .status(200)
                .header(CONTENT_TYPE, "text/html; charset=utf-8")
                .body(std::borrow::Cow::Borrowed(WIDGET_HTML))
                .unwrap()
        })
        .with_ipc_handler(move |req| {
            #[derive(Deserialize)]
            struct WCmd {
                cmd: String,
                #[serde(default)]
                id: Option<u64>,
                #[serde(default)]
                hovering: Option<bool>,
                #[serde(default)]
                width: Option<f64>,
            }
            let Ok(c) = serde_json::from_str::<WCmd>(req.body()) else {
                return;
            };
            match c.cmd.as_str() {
                "open_main" => {
                    let _ = proxy_w.send_event(UserEvent::ShowWindow);
                }
                "pause_job" => {
                    if let Some(id) = c.id {
                        mgr_w.pause_job(id);
                    } else {
                        mgr_w.pause_all();
                    }
                    let _ = proxy_w.send_event(UserEvent::PushState);
                }
                "resume_job" => {
                    if let Some(id) = c.id {
                        mgr_w.resume_job(id);
                    } else {
                        mgr_w.resume_all();
                    }
                    let _ = proxy_w.send_event(UserEvent::PushState);
                }
                "cancel_job" => {
                    if let Some(id) = c.id {
                        mgr_w.remove_job(id, true);
                        let _ = proxy_w.send_event(UserEvent::WidgetDismiss(id));
                    }
                    let _ = proxy_w.send_event(UserEvent::PushState);
                }
                "dismiss_job" => {
                    if let Some(id) = c.id {
                        let _ = proxy_w.send_event(UserEvent::WidgetDismiss(id));
                    }
                    let _ = proxy_w.send_event(UserEvent::PushState);
                }
                "open_file" => {
                    if let Some(id) = c.id {
                        let _ = mgr_w.open_file(id);
                    }
                }
                "reveal_file" => {
                    if let Some(id) = c.id {
                        let _ = mgr_w.reveal_in_explorer(id);
                    }
                }
                "hover" => {
                    let _ = proxy_w.send_event(UserEvent::WidgetHover(c.hovering.unwrap_or(false)));
                }
                "resize_widget" => {
                    if let Some(w) = c.width
                        && w.is_finite()
                    {
                        let _ = proxy_w.send_event(UserEvent::WidgetResize(w));
                    }
                }
                _ => {}
            }
        })
        .with_url("qdmw://localhost/widget.html")
        .build(&widget_win)
        .expect("create taskbar widget webview");

    // System tray menu & icon
    let tray_menu = Menu::new();
    let item_open = MenuItem::new("Open QDM", true, None);
    let item_new = MenuItem::new("New Download...", true, None);
    let item_pause = MenuItem::new("Pause All", true, None);
    let item_resume = MenuItem::new("Resume All", true, None);
    let item_quit = MenuItem::new("Quit QDM", true, None);
    let _ = tray_menu.append_items(&[
        &item_open,
        &item_new,
        &PredefinedMenuItem::separator(),
        &item_pause,
        &item_resume,
        &PredefinedMenuItem::separator(),
        &item_quit,
    ]);

    let id_open = item_open.id().clone();
    let id_new = item_new.id().clone();
    let id_pause = item_pause.id().clone();
    let id_resume = item_resume.id().clone();
    let id_quit = item_quit.id().clone();

    let tray_icon = TrayIconImg::from_rgba(icon_rgba, 32, 32)
        .ok()
        .and_then(|img| {
            TrayIconBuilder::new()
                .with_menu(Box::new(tray_menu))
                .with_tooltip("QDM — Queen Download Manager")
                .with_icon(img)
                .build()
                .ok()
        });

    let proxy_menu = proxy.clone();
    let mgr_menu = Arc::clone(&mgr);
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        if ev.id == id_open {
            let _ = proxy_menu.send_event(UserEvent::ShowWindow);
        } else if ev.id == id_new {
            let _ = proxy_menu.send_event(UserEvent::ShowWindow);
            let _ = proxy_menu.send_event(UserEvent::OpenNewModal);
        } else if ev.id == id_pause {
            mgr_menu.pause_all();
            let _ = proxy_menu.send_event(UserEvent::PushState);
        } else if ev.id == id_resume {
            mgr_menu.resume_all();
            let _ = proxy_menu.send_event(UserEvent::PushState);
        } else if ev.id == id_quit {
            let _ = proxy_menu.send_event(UserEvent::Quit);
        }
    })));

    let proxy_tray = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = ev
        {
            let _ = proxy_tray.send_event(UserEvent::ShowWindow);
        }
    }));

    // WebView2 IPC handler
    let mgr_ipc = Arc::clone(&mgr);
    let proxy_ipc = proxy.clone();

    let initial_bg = if mgr.current_theme() == "light" {
        (248, 246, 241, 255)
    } else {
        (25, 25, 27, 255)
    };

    let webview = WebViewBuilder::new()
        .with_background_color(initial_bg)
        .with_devtools(cfg!(debug_assertions))
        .with_custom_protocol("rdm".into(), |_id, req| {
            let path = req.uri().path();
            let (body, mime): (&[u8], &str) = match path {
                "/" | "/index.html" => (INDEX_HTML, "text/html; charset=utf-8"),
                "/styles.css" => (STYLES_CSS, "text/css; charset=utf-8"),
                "/app.js" => (APP_JS, "application/javascript; charset=utf-8"),
                _ => (b"not found", "text/plain"),
            };
            let status = if mime == "text/plain" { 404 } else { 200 };
            Response::builder()
                .status(status)
                .header(CONTENT_TYPE, mime)
                .body(std::borrow::Cow::Borrowed(body))
                .unwrap()
        })
        .with_ipc_handler(move |req| {
            let Ok(cmd) = serde_json::from_str::<IpcCmd>(req.body()) else {
                return;
            };
            let mgr = Arc::clone(&mgr_ipc);
            let proxy = proxy_ipc.clone();
            let req_id = cmd.req_id;

            match cmd.cmd.as_str() {
                "get_state" => {
                    let _ = proxy.send_event(UserEvent::ForcePushState);
                }
                "add_download" => {
                    match serde_json::from_value::<AddDownloadReq>(cmd.payload) {
                        Ok(r) => match mgr.add_job(r) {
                            Ok(id) => {
                                let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                    req_id,
                                    true,
                                    serde_json::json!({ "id": id }),
                                )));
                                let _ = proxy.send_event(UserEvent::PushState);
                            }
                            Err(e) => {
                                let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                    req_id,
                                    false,
                                    serde_json::json!({ "error": format!("{e:#}") }),
                                )));
                            }
                        },
                        Err(e) => {
                            let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                req_id,
                                false,
                                serde_json::json!({ "error": e.to_string() }),
                            )));
                        }
                    }
                }
                "add_batch" => {
                    if let Ok(reqs) = serde_json::from_value::<Vec<AddDownloadReq>>(cmd.payload) {
                        let mut added = Vec::new();
                        let mut errors = Vec::new();
                        for r in reqs {
                            match mgr.add_job(r) {
                                Ok(id) => added.push(id),
                                Err(e) => errors.push(format!("{e:#}")),
                            }
                        }
                        let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                            req_id,
                            errors.is_empty(),
                            serde_json::json!({ "ids": added, "errors": errors }),
                        )));
                        let _ = proxy.send_event(UserEvent::PushState);
                    }
                }
                "probe_url" => {
                    if let Ok(preq) = serde_json::from_value::<ProbeReq>(cmd.payload) {
                        std::thread::spawn(move || {
                            let js = match mgr.probe_url_async(preq) {
                                Ok(res) => js_reply(
                                    req_id,
                                    true,
                                    serde_json::to_value(res).unwrap_or_default(),
                                ),
                                Err(e) => js_reply(
                                    req_id,
                                    false,
                                    serde_json::json!({ "error": format!("{e:#}") }),
                                ),
                            };
                            let _ = proxy.send_event(UserEvent::EvalJs(js));
                        });
                    }
                }
                "pause_job" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        mgr.pause_job(id);
                        let _ = proxy.send_event(UserEvent::PushState);
                    }
                }
                "resume_job" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        mgr.resume_job(id);
                        let _ = proxy.send_event(UserEvent::PushState);
                    }
                }
                "restart_job" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        mgr.restart_job(id);
                        let _ = proxy.send_event(UserEvent::PushState);
                    }
                }
                "remove_job" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        let delete_files = cmd
                            .payload
                            .get("delete_files")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        mgr.remove_job(id, delete_files);
                        let _ = proxy.send_event(UserEvent::PushState);
                    }
                }
                "pause_all" => {
                    mgr.pause_all();
                    let _ = proxy.send_event(UserEvent::PushState);
                }
                "resume_all" => {
                    mgr.resume_all();
                    let _ = proxy.send_event(UserEvent::PushState);
                }
                "clear_completed" => {
                    mgr.clear_completed();
                    let _ = proxy.send_event(UserEvent::PushState);
                }
                "open_file" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        let res = mgr.open_file(id);
                        let js = match res {
                            Ok(()) => js_reply(req_id, true, serde_json::json!({})),
                            Err(e) => js_reply(
                                req_id,
                                false,
                                serde_json::json!({ "error": format!("{e:#}") }),
                            ),
                        };
                        if !js.is_empty() {
                            let _ = proxy.send_event(UserEvent::EvalJs(js));
                        }
                    }
                }
                "reveal_in_explorer" => {
                    if let Some(id) = cmd.payload.get("id").and_then(|v| v.as_u64()) {
                        let _ = mgr.reveal_in_explorer(id);
                    }
                }
                "open_folder" => {
                    if let Some(path) = cmd.payload.get("path").and_then(|v| v.as_str()) {
                        let _ = mgr.open_folder(path);
                    }
                }
                "open_url" => {
                    if let Some(url) = cmd.payload.get("url").and_then(|v| v.as_str()) {
                        let _ = mgr.open_url_in_browser(url);
                    }
                }
                "pick_folder" => {
                    let initial = cmd
                        .payload
                        .get("initial")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    std::thread::spawn(move || {
                        let mut dlg = rfd::FileDialog::new().set_title("Choose download folder");
                        if let Some(dir) = initial
                            && std::path::Path::new(&dir).exists()
                        {
                            dlg = dlg.set_directory(dir);
                        }
                        let picked = dlg
                            .pick_folder()
                            .map(|p| p.to_string_lossy().into_owned());
                        let js = js_reply(req_id, true, serde_json::json!({ "path": picked }));
                        let _ = proxy.send_event(UserEvent::EvalJs(js));
                    });
                }
                "save_settings" => {
                    match serde_json::from_value::<Settings>(cmd.payload) {
                        Ok(next) => match mgr.update_settings(next) {
                            Ok(saved) => {
                                let _ = proxy.send_event(UserEvent::ApplyTheme(saved.theme.clone()));
                                let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                    req_id,
                                    true,
                                    serde_json::to_value(&saved).unwrap_or_default(),
                                )));
                                let _ = proxy.send_event(UserEvent::PushState);
                            }
                            Err(e) => {
                                let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                    req_id,
                                    false,
                                    serde_json::json!({ "error": format!("{e:#}") }),
                                )));
                            }
                        },
                        Err(e) => {
                            let _ = proxy.send_event(UserEvent::EvalJs(js_reply(
                                req_id,
                                false,
                                serde_json::json!({ "error": e.to_string() }),
                            )));
                        }
                    }
                }
                "set_theme" => {
                    if let Some(theme) = cmd.payload.get("theme").and_then(|v| v.as_str()) {
                        let mut s = mgr.snapshot().settings;
                        s.theme = theme.to_string();
                        if let Ok(saved) = mgr.update_settings(s) {
                            let _ = proxy.send_event(UserEvent::ApplyTheme(saved.theme));
                            let _ = proxy.send_event(UserEvent::PushState);
                        }
                    }
                }
                "open_chrome_extensions" => {
                    let ext_dir = mgr.snapshot().extension_dir;
                    let _ = mgr.open_folder(&ext_dir);
                    launch_browser_extensions_page();
                }
                "win_drag" => {
                    let _ = proxy.send_event(UserEvent::WinDrag);
                }
                "win_minimize" => {
                    let _ = proxy.send_event(UserEvent::WinMinimize);
                }
                "win_maximize" => {
                    let _ = proxy.send_event(UserEvent::WinMaximize);
                }
                "win_close" => {
                    let _ = proxy.send_event(UserEvent::WinClose);
                }
                "quit_app" => {
                    let _ = proxy.send_event(UserEvent::Quit);
                }
                _ => {}
            }
        })
        .with_url("rdm://localhost/index.html")
        .build(&window)
        .expect("create webview");

    // Show main window after webview is attached (unless started silently via --background)
    if !start_background {
        window.set_visible(true);
    }

    // Periodic UI telemetry ticker (~8 Hz for fluid progress animation; idle pushes are deduped)
    let stop_ticker = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_ticker);
    let proxy_tick = proxy.clone();
    std::thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(125));
            if proxy_tick.send_event(UserEvent::PushState).is_err() {
                break;
            }
        }
    });

    let main_win_id = window.id();
    let mut last_tooltip = String::new();
    let mut last_title = String::new();
    let mut last_state_json = String::new();
    let mut widget_entries: HashMap<u64, WidgetEntry> = HashMap::new();
    let mut widget_hovering = false;
    let mut widget_shown = false;
    let mut widget_target_width: f64 = WIDGET_DEFAULT_WIDTH;
    let mut widget_last_rect: Option<(i32, i32, i32, i32)> = None;
    let mut widget_fading = false;
    let mut widget_fade_started: Option<Instant> = None;
    let mut last_widget_json = String::new();
    let mut last_tick_at = Instant::now();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::ShowWindow) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                last_state_json.clear();
                let _ = proxy.send_event(UserEvent::PushState);
            }
            Event::UserEvent(UserEvent::OpenNewModal) => {
                let _ = webview.evaluate_script("window.__rdmOpenNew && window.__rdmOpenNew();");
            }
            Event::UserEvent(UserEvent::ApplyTheme(theme)) => {
                #[cfg(windows)]
                apply_dwm_theme(window.hwnd(), &theme);
                let _ = theme;
            }
            Event::UserEvent(UserEvent::EvalJs(js)) => {
                if !js.is_empty() {
                    let _ = webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::WidgetDismiss(id)) => {
                if let Some(entry) = widget_entries.get_mut(&id) {
                    entry.dismissed = true;
                }
            }
            Event::UserEvent(UserEvent::WidgetHover(h)) => {
                widget_hovering = h;
            }
            Event::UserEvent(UserEvent::WidgetResize(w)) => {
                let clamped = w.clamp(WIDGET_MIN_WIDTH, WIDGET_MAX_WIDTH_CAP);
                if (clamped - widget_target_width).abs() >= 1.0 {
                    widget_target_width = clamped;
                    if widget_shown {
                        #[cfg(windows)]
                        let _ = sync_taskbar_widget_window(
                            widget_win.hwnd(),
                            widget_target_width,
                            widget_win.scale_factor(),
                            widget_shown,
                            &mut widget_last_rect,
                        );
                    }
                }
            }
            Event::UserEvent(UserEvent::ForcePushState) => {
                last_state_json.clear();
                let _ = proxy.send_event(UserEvent::PushState);
            }
            Event::UserEvent(UserEvent::PushState) => {
                let snap = mgr.snapshot();
                let tip = if snap.counts.active > 0 {
                    format!(
                        "QDM — {} active · {}/s",
                        snap.counts.active,
                        util::human(snap.total_speed_bps)
                    )
                } else {
                    "QDM — Queen Download Manager".to_string()
                };
                if tip != last_tooltip {
                    if let Some(ti) = &tray_icon {
                        let _ = ti.set_tooltip(Some(&tip));
                    }
                    last_tooltip = tip.clone();
                }
                let title = if snap.counts.active > 0 {
                    format!("{} — QDM", util::human(snap.total_speed_bps) + "/s")
                } else {
                    "QDM — Queen Download Manager".to_string()
                };
                if title != last_title {
                    window.set_title(&title);
                    last_title = title;
                }
                if window.is_visible()
                    && let Ok(json) = serde_json::to_string(&snap)
                    && json != last_state_json
                {
                    last_state_json = json;
                    let script = format!("window.__rdmState && window.__rdmState({last_state_json});");
                    let _ = webview.evaluate_script(&script);
                }

                // ── Multi-Item Taskbar Widget Lifecycle ─────────────────────
                let now = Instant::now();
                let dt = now.saturating_duration_since(last_tick_at);
                last_tick_at = now;

                // While hovering over the widget, freeze expiry countdowns so it
                // never disappears while the user is reading, scrolling, or clicking.
                if widget_hovering {
                    for entry in widget_entries.values_mut() {
                        if let Some(exp) = &mut entry.expires_at {
                            *exp += dt;
                        }
                    }
                }

                let existing_ids: HashSet<u64> = snap.jobs.iter().map(|j| j.id).collect();
                widget_entries.retain(|id, _| existing_ids.contains(id));

                for j in &snap.jobs {
                    match j.status {
                        JobStatus::Downloading | JobStatus::Probing | JobStatus::Queued => {
                            let e = widget_entries.entry(j.id).or_insert(WidgetEntry {
                                expires_at: None,
                                dismissed: false,
                            });
                            e.expires_at = None;
                            e.dismissed = false;
                        }
                        JobStatus::Paused => {
                            // Keep paused transfers pinned in the widget until resumed or cancelled.
                            if let Some(e) = widget_entries.get_mut(&j.id) {
                                e.expires_at = None;
                            }
                        }
                        JobStatus::Completed => {
                            // Keep completed transfers visible for 60 seconds with Open File / Folder actions.
                            if let Some(e) = widget_entries.get_mut(&j.id)
                                && e.expires_at.is_none()
                            {
                                e.expires_at = Some(now + Duration::from_secs(60));
                            }
                        }
                        JobStatus::Failed => {
                            if let Some(e) = widget_entries.get_mut(&j.id)
                                && e.expires_at.is_none()
                            {
                                e.expires_at = Some(now + Duration::from_secs(30));
                            }
                        }
                    }
                }

                // Prune expired entries
                widget_entries.retain(|_, e| e.expires_at.map(|t| now < t).unwrap_or(true));

                let mut visible_jobs: Vec<&rdm::manager::JobView> = snap
                    .jobs
                    .iter()
                    .filter(|j| {
                        widget_entries
                            .get(&j.id)
                            .map(|e| !e.dismissed && e.expires_at.map(|t| now < t).unwrap_or(true))
                            .unwrap_or(false)
                    })
                    .collect();

                // Order: active/probing -> queued -> paused -> completed -> failed
                visible_jobs.sort_by_key(|j| match j.status {
                    JobStatus::Downloading | JobStatus::Probing => 0u8,
                    JobStatus::Queued => 1,
                    JobStatus::Paused => 2,
                    JobStatus::Completed => 3,
                    JobStatus::Failed => 4,
                });

                let widget_enabled = snap.settings.taskbar_widget;

                if widget_enabled && !visible_jobs.is_empty() {
                    widget_fading = false;
                    widget_fade_started = None;
                    let items: Vec<serde_json::Value> = visible_jobs
                        .iter()
                        .map(|j| {
                            serde_json::json!({
                                "id": j.id,
                                "filename": j.filename,
                                "status": j.status,
                                "progress": (j.progress * 10.0).round() / 10.0,
                                "done": j.done,
                                "total": j.total,
                                "speed_bps": j.speed_bps,
                                "eta_secs": j.eta_secs,
                                "active_conns": j.active_conns,
                            })
                        })
                        .collect();
                    #[cfg(windows)]
                    let layout = sync_taskbar_widget_window(
                        widget_win.hwnd(),
                        widget_target_width,
                        widget_win.scale_factor(),
                        widget_shown,
                        &mut widget_last_rect,
                    );
                    #[cfg(not(windows))]
                    let layout: Option<TaskbarWidgetLayout> = None;
                    let max_w = layout
                        .map(|l| l.max_logical_w)
                        .unwrap_or(WIDGET_MAX_WIDTH_CAP);
                    let dock_side = if layout.map(|l| l.dock_left).unwrap_or(false) {
                        "left"
                    } else {
                        "right"
                    };
                    let payload = serde_json::json!({
                        "visible": true,
                        "theme": snap.settings.theme,
                        "max_width": max_w,
                        "dock": dock_side,
                        "items": items,
                    });
                    widget_shown = true;
                    let pj = payload.to_string();
                    if pj != last_widget_json {
                        last_widget_json = pj;
                        let _ = widget_webview.evaluate_script(&format!(
                            "window.__qdmWidget && window.__qdmWidget({last_widget_json});"
                        ));
                    }
                } else if widget_shown {
                    if !widget_fading {
                        widget_fading = true;
                        widget_fade_started = Some(now);
                        let payload = serde_json::json!({
                            "visible": false,
                            "theme": snap.settings.theme,
                            "items": [],
                        });
                        last_widget_json = payload.to_string();
                        let _ = widget_webview.evaluate_script(&format!(
                            "window.__qdmWidget && window.__qdmWidget({last_widget_json});"
                        ));
                    } else if widget_fade_started
                        .map(|t| now.duration_since(t) >= Duration::from_millis(400))
                        .unwrap_or(true)
                    {
                        #[cfg(windows)]
                        hide_taskbar_widget_hwnd(widget_win.hwnd());
                        widget_shown = false;
                        widget_last_rect = None;
                        widget_fading = false;
                        widget_fade_started = None;
                        widget_hovering = false;
                        last_widget_json.clear();
                    }
                }
            }
            Event::UserEvent(UserEvent::WinDrag) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(UserEvent::WinMinimize) => {
                window.set_minimized(true);
            }
            Event::UserEvent(UserEvent::WinMaximize) => {
                window.set_maximized(!window.is_maximized());
            }
            Event::UserEvent(UserEvent::WinClose) => {
                if mgr.minimize_to_tray() && tray_icon.is_some() {
                    window.set_visible(false);
                } else {
                    stop_ticker.store(true, Ordering::Relaxed);
                    #[cfg(windows)]
                    hide_taskbar_widget_hwnd(widget_win.hwnd());
                    mgr.shutdown_all();
                    ipc::cleanup_ipc_file();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Quit) => {
                stop_ticker.store(true, Ordering::Relaxed);
                #[cfg(windows)]
                hide_taskbar_widget_hwnd(widget_win.hwnd());
                mgr.shutdown_all();
                ipc::cleanup_ipc_file();
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if window_id == main_win_id {
                    if mgr.minimize_to_tray() && tray_icon.is_some() {
                        window.set_visible(false);
                    } else {
                        stop_ticker.store(true, Ordering::Relaxed);
                        #[cfg(windows)]
                        hide_taskbar_widget_hwnd(widget_win.hwnd());
                        mgr.shutdown_all();
                        ipc::cleanup_ipc_file();
                        *control_flow = ControlFlow::Exit;
                    }
                }
            }
            _ => {}
        }
    });
}
