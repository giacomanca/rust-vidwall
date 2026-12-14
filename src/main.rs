use anyhow::{Context, Result};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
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
    CreateWindowExW, FindWindowA, FindWindowExW, GetForegroundWindow, GetWindowRect, IsIconic,
    IsWindowVisible, SendMessageTimeoutW, SetParent, SetWindowPos, HWND_TOP, SMTO_NORMAL,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_VISIBLE,
};

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Config {
    #[serde(default = "default_interval")]
    check_interval_ms: u64,
    #[serde(default = "default_true")]
    loop_video: bool,
    #[serde(default)]
    monitors: Vec<MonitorConfig>,
}

fn default_true() -> bool {
    true
}

fn default_interval() -> u64 {
    250
}

impl Default for Config {
    fn default() -> Self {
        Self {
            check_interval_ms: default_interval(),
            loop_video: true,
            monitors: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct MonitorConfig {
    index: usize,
    video: String,
}

#[derive(Debug, Clone)]
struct MonitorInfo {
    index: usize,
    label: String,
    rect: RECT,
}

#[cfg(windows)]
struct ActiveWallpaper {
    hwnd: HWND,
    video_path: String,
    paused: bool,
    player_child: Option<Child>,
}

fn config_file_path() -> PathBuf {
    let mut path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    path.set_file_name("wallpaper.toml");
    path
}

fn load_config() -> Config {
    let exe_cfg = config_file_path();
    let content = if exe_cfg.exists() {
        fs::read_to_string(&exe_cfg).ok()
    } else if Path::new("wallpaper.toml").exists() {
        fs::read_to_string("wallpaper.toml").ok()
    } else {
        None
    };

    content
        .and_then(|c| toml::from_str::<Config>(&c).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &Config) -> Result<()> {
    let serialized = toml::to_string_pretty(cfg)?;
    fs::write(config_file_path(), serialized)?;
    Ok(())
}

fn find_mpv_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local_mpv = dir.join("mpv.exe");
            if local_mpv.exists() {
                return local_mpv;
            }
        }
    }

    let common_paths = [
        r"C:\Program Files\mpv\mpv.exe",
        r"C:\Program Files (x86)\mpv\mpv.exe",
    ];
    for p in common_paths {
        let path = PathBuf::from(p);
        if path.exists() {
            return path;
        }
    }

    PathBuf::from("mpv")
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
            let w = info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left;
            let h = info.monitorInfo.rcMonitor.bottom - info.monitorInfo.rcMonitor.top;
            monitors.push(MonitorInfo {
                index: idx,
                label: format!("Monitor {}  •  {}×{}", idx, w, h),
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

#[cfg(not(windows))]
fn get_monitors() -> Vec<MonitorInfo> {
    vec![MonitorInfo {
        index: 0,
        label: "Monitor 0".to_string(),
        rect: RECT::default(),
    }]
}

#[cfg(windows)]
fn get_worker_w() -> Result<HWND> {
    unsafe {
        let progman = FindWindowA(PCSTR(b"Progman\0".as_ptr()), PCSTR::null())
            .context("Progman-Fenster nicht gefunden")?;
        if progman.0.is_null() {
            anyhow::bail!("Progman-Fenster ist null");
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

        let mut first_worker_w = HWND::default();
        let mut current = HWND::default();

        loop {
            current = FindWindowExW(HWND::default(), current, w!("WorkerW"), None)
                .unwrap_or_default();

            if current.0.is_null() {
                break;
            }

            if first_worker_w.0.is_null() {
                first_worker_w = current;
            }

            let shell_view =
                FindWindowExW(current, HWND::default(), w!("SHELLDLL_DefView"), None)
                    .unwrap_or_default();

            if !shell_view.0.is_null() {
                let next_worker = FindWindowExW(HWND::default(), current, w!("WorkerW"), None)
                    .unwrap_or_default();
                if !next_worker.0.is_null() {
                    return Ok(next_worker);
                }
                return Ok(current);
            }
        }

        if !first_worker_w.0.is_null() {
            return Ok(first_worker_w);
        }

        Ok(progman)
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

        (overlap_area as f64) / (mon_area as f64) >= 0.95
    }
}

#[cfg(windows)]
fn spawn_video_player(hwnd: HWND, video_path: &str, loop_video: bool) -> Option<Child> {
    let mpv_bin = find_mpv_binary();
    let mut cmd = Command::new(mpv_bin);
    cmd.args([
        "--no-audio",
        "--really-quiet",
        "--panscan=1.0",
        &format!("--wid={}", hwnd.0 as isize),
    ]);
    if loop_video {
        cmd.arg("--loop-file=inf");
    }
    cmd.arg(video_path);
    cmd.spawn().ok()
}

#[cfg(windows)]
fn run_headless(config: Config) -> Result<()> {
    let monitors = get_monitors();
    let worker_w = get_worker_w()?;
    let mut active_map: HashMap<usize, ActiveWallpaper> = HashMap::new();

    for m_cfg in &config.monitors {
        if let Some(mon) = monitors.iter().find(|m| m.index == m_cfg.index) {
            let hwnd = create_wallpaper_window(worker_w, mon.rect)?;
            let child = spawn_video_player(hwnd, &m_cfg.video, config.loop_video);
            active_map.insert(
                mon.index,
                ActiveWallpaper {
                    hwnd,
                    video_path: m_cfg.video.clone(),
                    paused: false,
                    player_child: child,
                },
            );
        }
    }

    loop {
        for mon in &monitors {
            if let Some(wp) = active_map.get_mut(&mon.index) {
                let covered = is_monitor_covered_by_active_window(mon.rect);
                if wp.paused != covered {
                    wp.paused = covered;
                    if covered {
                        if let Some(mut child) = wp.player_child.take() {
                            let _ = child.kill();
                        }
                    } else if wp.player_child.is_none() {
                        wp.player_child =
                            spawn_video_player(wp.hwnd, &wp.video_path, config.loop_video);
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(config.check_interval_ms));
    }
}

struct VidWallApp {
    config: Config,
    monitors: Vec<MonitorInfo>,
    selected_monitor: usize,
    status_msg: String,
    #[cfg(windows)]
    worker_w: Option<HWND>,
    #[cfg(windows)]
    active_map: HashMap<usize, ActiveWallpaper>,
}

impl VidWallApp {
    fn new() -> Self {
        let config = load_config();
        let monitors = get_monitors();
        let selected_monitor = monitors.first().map(|m| m.index).unwrap_or(0);

        #[cfg(windows)]
        let worker_w = get_worker_w().ok();

        let mut app = Self {
            config,
            monitors,
            selected_monitor,
            status_msg: "Bereit – Video auf Monitor ziehen.".to_string(),
            #[cfg(windows)]
            worker_w,
            #[cfg(windows)]
            active_map: HashMap::new(),
        };

        #[cfg(windows)]
        app.apply_config_to_monitors();

        app
    }

    #[cfg(windows)]
    fn apply_config_to_monitors(&mut self) {
        let Some(worker_w) = self.worker_w else {
            self.status_msg = "Konnte Desktop-Layer nicht finden.".to_string();
            return;
        };

        for m_cfg in &self.config.monitors {
            if let Some(mon) = self.monitors.iter().find(|m| m.index == m_cfg.index) {
                if let Some(existing) = self.active_map.get_mut(&mon.index) {
                    if let Some(mut child) = existing.player_child.take() {
                        let _ = child.kill();
                    }
                    existing.video_path = m_cfg.video.clone();
                    existing.paused = false;
                    existing.player_child =
                        spawn_video_player(existing.hwnd, &m_cfg.video, self.config.loop_video);
                } else if let Ok(hwnd) = create_wallpaper_window(worker_w, mon.rect) {
                    let child = spawn_video_player(hwnd, &m_cfg.video, self.config.loop_video);
                    self.active_map.insert(
                        mon.index,
                        ActiveWallpaper {
                            hwnd,
                            video_path: m_cfg.video.clone(),
                            paused: false,
                            player_child: child,
                        },
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    fn update_pause_states(&mut self) {
        for mon in &self.monitors {
            if let Some(wp) = self.active_map.get_mut(&mon.index) {
                let covered = is_monitor_covered_by_active_window(mon.rect);
                if covered && !wp.paused {
                    wp.paused = true;
                    if let Some(mut child) = wp.player_child.take() {
                        let _ = child.kill();
                    }
                } else if !covered && wp.paused {
                    wp.paused = false;
                    if wp.player_child.is_none() {
                        wp.player_child =
                            spawn_video_player(wp.hwnd, &wp.video_path, self.config.loop_video);
                    }
                }
            }
        }
    }

    fn assign_video(&mut self, monitor_idx: usize, path: PathBuf) {
        let video_str = path.to_string_lossy().to_string();
        if let Some(entry) = self.config.monitors.iter_mut().find(|m| m.index == monitor_idx) {
            entry.video = video_str.clone();
        } else {
            self.config.monitors.push(MonitorConfig {
                index: monitor_idx,
                video: video_str.clone(),
            });
        }

        if let Err(e) = save_config(&self.config) {
            self.status_msg = format!("Speichern fehlgeschlagen: {e}");
            return;
        }

        #[cfg(windows)]
        self.apply_config_to_monitors();

        self.status_msg = format!("Aktiv auf Monitor {monitor_idx}: {video_str}");
    }

    fn toggle_autostart(&mut self) {
        #[cfg(windows)]
        {
            if let Ok(exe_path) = std::env::current_exe() {
                if let Ok(appdata) = std::env::var("APPDATA") {
                    let startup_bat = PathBuf::from(appdata)
                        .join(r"Microsoft\Windows\Start Menu\Programs\Startup\rust-vidwall.bat");
                    if startup_bat.exists() {
                        let _ = fs::remove_file(&startup_bat);
                        self.status_msg = "Autostart entfernt.".to_string();
                    } else {
                        let content = format!(
                            "@echo off\r\nstart \"\" \"{}\" --headless\r\n",
                            exe_path.display()
                        );
                        match fs::write(&startup_bat, content) {
                            Ok(_) => {
                                self.status_msg =
                                    "Autostart aktiviert (startet direkt --headless ohne UI)."
                                        .to_string()
                            }
                            Err(e) => self.status_msg = format!("Autostart-Fehler: {e}"),
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for VidWallApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.update_pause_states();

        let dropped_files = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped_files.is_empty() {
            if let Some(first) = dropped_files.into_iter().find_map(|f| f.path) {
                self.assign_video(self.selected_monitor, first);
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.visuals_mut().dark_mode = true;

            ui.horizontal(|ui| {
                ui.heading("VidWall");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Autostart --headless").clicked() {
                        self.toggle_autostart();
                    }
                });
            });

            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.label("Monitor:");
                for mon in &self.monitors {
                    ui.selectable_value(&mut self.selected_monitor, mon.index, &mon.label);
                }
            });

            ui.add_space(10.0);

            let (drop_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 125.0),
                egui::Sense::hover(),
            );
            let bg_color = egui::Color32::from_rgb(28, 32, 42);
            let border_color = egui::Color32::from_rgb(88, 130, 235);
            ui.painter().rect_filled(drop_rect, 12.0, bg_color);
            ui.painter().rect_stroke(
                drop_rect,
                12.0,
                egui::Stroke::new(1.5_f32, border_color),
            );
            ui.painter().text(
                drop_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!(
                    "Video hier reinziehen\nMonitor {}  •  Endlos-Loop",
                    self.selected_monitor
                ),
                egui::FontId::proportional(16.0),
                egui::Color32::from_rgb(235, 240, 250),
            );

            ui.add_space(10.0);
            ui.label(egui::RichText::new(&self.status_msg).size(12.5));

            ui.add_space(6.0);
            ui.separator();

            for m in &self.config.monitors {
                ui.label(
                    egui::RichText::new(format!("Monitor {}: {}", m.index, m.video))
                        .size(12.0)
                        .color(egui::Color32::from_gray(180)),
                );
            }
        });

        ctx.request_repaint_after(Duration::from_millis(self.config.check_interval_ms));
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless" || a == "--autostart");

    #[cfg(windows)]
    if headless {
        let config = load_config();
        return run_headless(config);
    }

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 310.0])
            .with_min_inner_size([420.0, 260.0]),
        ..Default::default()
    };

    eframe::run_native(
        "VidWall",
        native_options,
        Box::new(|_cc| {
            let app = VidWallApp::new();
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("UI-Fehler: {e}"))?;

    Ok(())
}

            ui.add_space(10.0);
            ui.label(egui::RichText::new(&self.status_msg).size(12.5));

            ui.add_space(6.0);
            ui.separator();

            for m in &self.config.monitors {
                ui.label(
                    egui::RichText::new(format!("Monitor {}: {}", m.index, m.video))
                        .size(12.0)
                        .color(egui::Color32::from_gray(180)),
                );
            }
        });

        ctx.request_repaint_after(Duration::from_millis(self.config.check_interval_ms));
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless" || a == "--autostart");

    #[cfg(windows)]
    if headless {
        let config = load_config();
        return run_headless(config);
    }

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 310.0])
            .with_min_inner_size([420.0, 260.0]),
        ..Default::default()
    };

    eframe::run_native(
        "VidWall",
        native_options,
        Box::new(|_cc| {
            let app = VidWallApp::new();
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("UI-Fehler: {e}"))?;

    Ok(())


}
