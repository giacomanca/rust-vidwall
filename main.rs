use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use windows::core::{w, PCSTR};
#[cfg(windows)]
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
#[cfg(windows)]
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, FindWindowA, FindWindowExW, GetForegroundWindow, GetWindowRect,
    IsIconic, IsWindowVisible, SendMessageTimeoutW, SetParent, SetWindowPos,
    HWND_TOP, SMTO_NORMAL, SWP_NOACTIVATE, SWP_SHOWWINDOW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WS_CHILD, WS_VISIBLE,
};

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default = "default_interval")]
    check_interval_ms: u64,
    #[serde(default)]
    monitors: Vec<MonitorConfig>,
}

#[derive(Debug, Deserialize)]
struct MonitorConfig {
    index: usize,
    video: String,
}

fn default_interval() -> u64 {
    300
}

#[derive(Debug, Clone)]
struct MonitorInfo {
    index: usize,
    rect: RECT,
}

struct ActiveWallpaper {
    hwnd: HWND,
    video_path: String,
    paused: bool,
    // Falls du mpv als Child-Prozess startest, kannst du ihn hier verwalten:
    _player_child: Option<Child>,
}

fn load_config() -> Result<Config> {
    let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    path.set_file_name("wallpaper.toml");

    let content = if path.exists() {
        fs::read_to_string(&path)?
    } else {
        fs::read_to_string("wallpaper.toml")
            .context("Keine wallpaper.toml neben der .exe oder im Arbeitsverzeichnis gefunden")?
    };

    let cfg: Config = toml::from_str(&content)?;
    Ok(cfg)
}

#[cfg(windows)]
fn get_monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _lprc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo).as_bool() {
            let idx = monitors.len();
            monitors.push(MonitorInfo {
                index: idx,
                rect: info.monitorInfo.rcMonitor,
            });
        }
        BOOL(1)
    }

    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_proc),
            LPARAM(&mut list as *mut _ as isize),
        );
    }
    list
}

/// Holt den WorkerW-Container hinter den Desktop-Icons
#[cfg(windows)]
fn get_worker_w() -> Result<HWND> {
    unsafe {
        let progman = FindWindowA(PCSTR(b"Progman\0".as_ptr()), PCSTR::null());
        if progman.0.is_null() {
            anyhow::bail!("Progman-Fenster nicht gefunden");
        }

        let mut result: usize = 0;
        let _ = SendMessageTimeoutW(
            progman,
            0x052C,
            WPARAM(0xD),
            LPARAM(0x1),
            SMTO_NORMAL,
            1000,
            Some(&mut result),
        );

        let mut worker_w = HWND::default();
        let mut current = HWND::default();

        loop {
            current = FindWindowExW(
                HWND::default(),
                current,
                w!("WorkerW"),
                None,
            )
            .unwrap_or_default();

            if current.0.is_null() {
                break;
            }

            let shell_view = FindWindowExW(current, HWND::default(), w!("SHELLDLL_DefView"), None)
                .unwrap_or_default();

            if !shell_view.0.is_null() {
                worker_w = FindWindowExW(HWND::default(), current, w!("WorkerW"), None)
                    .unwrap_or_default();
                break;
            }
        }

        if worker_w.0.is_null() {
            anyhow::bail!("WorkerW-Fenster nicht gefunden");
        }

        Ok(worker_w)
    }
}

#[cfg(windows)]
fn create_wallpaper_window(worker_w: HWND, rect: RECT) -> Result<HWND> {
    unsafe {
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("RustVidWall"),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
            rect.left,
            rect.top,
            width,
            height,
            worker_w,
            None,
            None,
            None,
        )?;

        let _ = SetParent(hwnd, worker_w);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            rect.left,
            rect.top,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        Ok(hwnd)
    }
}

/// Prüft, ob das aktuell aktive Fenster auf diesem Monitor maximiert oder Fullscreen ist
#[cfg(windows)]
fn is_monitor_covered_by_active_window(monitor_rect: RECT) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
            return false;
        }

        let mut win_rect = RECT::default();
        if GetWindowRect(fg, &mut win_rect).is_err() {
            return false;
        }

        // Prüfen, ob sich das Fenster mit diesem Monitor überschneidet
        let overlap_left = win_rect.left.max(monitor_rect.left);
        let overlap_top = win_rect.top.max(monitor_rect.top);
        let overlap_right = win_rect.right.min(monitor_rect.right);
        let overlap_bottom = win_rect.bottom.min(monitor_rect.bottom);

        if overlap_right <= overlap_left || overlap_bottom <= overlap_top {
            return false;
        }

        let overlap_w = (overlap_right - overlap_left) as i64;
        let overlap_h = (overlap_bottom - overlap_top) as i64;
        let mon_w = (monitor_rect.right - monitor_rect.left).max(1) as i64;
        let mon_h = (monitor_rect.bottom - monitor_rect.top).max(1) as i64;

        let overlap_area = overlap_w * overlap_h;
        let mon_area = mon_w * mon_h;

        // Ab >= 95% Monitorabdeckung als Fullscreen / maximiertes Fenster werten
        (overlap_area as f64) / (mon_area as f64) >= 0.95
    }
}

fn spawn_video_player(hwnd: HWND, video_path: &str) -> Option<Child> {
    // Beispiel mit mpv (--wid bindet mpv direkt in das Fenster ein, --loop endlos, --no-audio)
    Command::new("mpv")
        .args([
            "--loop",
            "--no-audio",
            "--really-quiet",
            &format!("--wid={}", hwnd.0 as isize),
            video_path,
        ])
        .spawn()
        .ok()
}

fn set_paused(wp: &mut ActiveWallpaper, pause: bool) {
    if wp.paused == pause {
        return;
    }
    wp.paused = pause;

    // Hier kannst du je nach Player-Anbindung pause/resume triggern
    // (z. B. über mpv IPC-Socket oder deinen eingebetteten Renderer)
    if pause {
        println!("[PAUSE] {}", wp.video_path);
    } else {
        println!("[RESUME] {}", wp.video_path);
    }
}

fn main() -> Result<()> {
    let config = load_config()?;
    let monitors = get_monitors();
    let worker_w = get_worker_w()?;

    let mut active_map: HashMap<usize, ActiveWallpaper> = HashMap::new();

    for m_cfg in config.monitors {
        if let Some(mon) = monitors.iter().find(|m| m.index == m_cfg.index) {
            let hwnd = create_wallpaper_window(worker_w, mon.rect)?;
            let child = spawn_video_player(hwnd, &m_cfg.video);
            active_map.insert(
                mon.index,
                ActiveWallpaper {
                    hwnd,
                    video_path: m_cfg.video,
                    paused: false,
                    _player_child: child,
                },
            );
        }
    }

    loop {
        for mon in &monitors {
            if let Some(wp) = active_map.get_mut(&mon.index) {
                let covered = is_monitor_covered_by_active_window(mon.rect);
                set_paused(wp, covered);
            }
        }
        thread::sleep(Duration::from_millis(config.check_interval_ms));
    }
}
