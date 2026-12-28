#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use framepacer_the_freak::analyzer::{
    AutoState, CeilingTracker, PacingAction, PacingAnalyzer, compute_late_frame_stats,
    trimmed_mean_fps,
};
use framepacer_the_freak::config::{AppConfig, PacingMode};
use framepacer_the_freak::etw::{EtwTraceSession, get_global_recorder, set_target_pid};
use framepacer_the_freak::hotkey::check_toggle_hotkey;
use framepacer_the_freak::ipc::FramepacerIpc;
use framepacer_the_freak::logger::{
    init_logger, is_process_elevated, log_error, log_info, log_warn,
};
use framepacer_the_freak::logparse::LogLine;
use framepacer_the_freak::logtail::LogTailer;
use framepacer_the_freak::telemetry::{HardwareLoad, HardwareMonitor};
use framepacer_the_freak::ui::{UiCommand, UiTelemetry, run_gui};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetForegroundWindow, GetWindow, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};
use windows::core::BOOL;

fn get_process_exe_path_by_pid(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if res.is_ok() && len > 0 {
            Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
        } else {
            None
        }
    }
}

fn get_process_name_by_pid(pid: u32) -> Option<String> {
    get_process_exe_path_by_pid(pid)?
        .file_name()?
        .to_str()
        .map(|s| s.to_string())
}

struct WindowSearchState {
    target_pid: u32,
    visible_top_windows: u32,
    non_iconic_windows: u32,
}

unsafe extern "system" fn enum_proc_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut WindowSearchState) };
    let mut win_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
    }
    if win_pid != state.target_pid {
        return BOOL(1);
    }
    unsafe {
        let visible = IsWindowVisible(hwnd).as_bool();
        let unowned = GetWindow(hwnd, GW_OWNER).unwrap_or_default().is_invalid();
        if visible && unowned {
            state.visible_top_windows += 1;
            if !IsIconic(hwnd).as_bool() {
                state.non_iconic_windows += 1;
            }
        }
    }
    BOOL(1)
}

fn is_foreground_process(pid: u32) -> bool {
    if pid <= 4 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            return fg_pid == pid;
        }
    }
    false
}

fn enum_process_minimized(pid: u32) -> bool {
    if pid <= 4 {
        return false;
    }
    unsafe {
        let mut state = WindowSearchState {
            target_pid: pid,
            visible_top_windows: 0,
            non_iconic_windows: 0,
        };
        let _ = EnumWindows(
            Some(enum_proc_windows_cb),
            LPARAM((&mut state as *mut WindowSearchState) as isize),
        );
        state.visible_top_windows > 0 && state.non_iconic_windows == 0
    }
}

fn slice_ipc_after_window(
    samples: &[f64],
    widx: u32,
    start_widx: u32,
    skip_head: usize,
) -> Vec<f64> {
    if widx == 0 || samples.is_empty() {
        return Vec::new();
    }
    if start_widx > 0 {
        let new_count = (widx.wrapping_sub(start_widx) as usize).min(samples.len());
        if new_count > skip_head + 1 {
            samples[samples.len() - new_count + skip_head..].to_vec()
        } else {
            Vec::new()
        }
    } else {
        samples.to_vec()
    }
}

fn fmt_opt_pct(val: Option<f64>) -> String {
    match val {
        Some(v) => format!("{:.0}%", v),
        None => "n/a".to_string(),
    }
}

struct ActiveGame {
    process_name: String,
    pid: u32,
    attached_at: Instant,
    initial_cap: u32,
    initial_limiter_enabled: bool,
    current_cap: u32,
    limiter_enabled: bool,
    state: AutoState,
    in_drop_state: bool,
    is_backgrounded: bool,
    fg_mode: &'static str,
    fg_off_candidate_since: Option<Instant>,
}

struct EngineController {
    config: AppConfig,
    analyzer: PacingAnalyzer,
    tailer: LogTailer,
    etw: Option<EtwTraceSession>,
    etw_error: Option<String>,
    is_elevated: bool,
    ipc: FramepacerIpc,
    hw_monitor: HardwareMonitor,
    last_hw_load: HardwareLoad,
    ceiling: CeilingTracker,
    auto_enabled: bool,
    active_game: Option<ActiveGame>,
    telemetry: Arc<Mutex<UiTelemetry>>,
    cmd_rx: Receiver<UiCommand>,
    hotkey_was_down: bool,
    last_ipc_retry: Instant,
    last_etw_flush: Instant,
    last_status_log: Instant,
    last_ipc_ft_idx: u32,
    last_ipc_ft_change: Instant,
    window_start_widx: u32,
    probe_start_widx: u32,
    logged_ipc_fallback: bool,
    last_minimize_check: Instant,
    cached_minimized: bool,
}

impl EngineController {
    fn new(
        config_path: PathBuf,
        telemetry: Arc<Mutex<UiTelemetry>>,
        cmd_rx: Receiver<UiCommand>,
    ) -> Self {
        let is_elevated = is_process_elevated();
        let config = AppConfig::load_or_default(&config_path);
        let auto_enabled = config.auto_enabled_at_startup;
        let analyzer = PacingAnalyzer::new(config.clone());
        let tailer = LogTailer::new(&config.framepacer_log_path, true);
        let hw_monitor = HardwareMonitor::new();
        let pdh_ok = hw_monitor.pdh_available();

        log_info(format!(
            "[CONFIG] mode={:?} fps={}..{} step={} gpu_scale_up={:.0}% gpu_hold={:.0}% cpu_max={:.0}%",
            config.pacing_mode,
            config.min_fps,
            config.max_fps,
            config.step_fps,
            config.scale_up_gpu_util_pct,
            config.hold_gpu_util_pct,
            config.max_cpu_thread_util_pct
        ));

        let (etw, etw_error) = match EtwTraceSession::start("FramePacerCompanionETW") {
            Ok(s) => {
                log_info("ETW realtime session started (DXGI + D3D9).");
                (Some(s), None)
            }
            Err(e) => {
                log_warn(format!(
                    "ETW session start failed (elevated={}): {}",
                    is_elevated, e
                ));
                (None, Some(e))
            }
        };

        log_info(format!(
            "Telemetry ready: pacing_mode={:?}, pdh_gpu_counters={}",
            config.pacing_mode, pdh_ok
        ));

        let mut ipc = FramepacerIpc::new();
        match ipc.connect() {
            Ok(()) => log_info(format!(
                "Connected to FramePacer IPC (v{}).",
                ipc.protocol_version()
            )),
            Err(e) => log_info(format!("Waiting for FramePacer IPC: {}", e)),
        }

        let now = Instant::now();
        let mut controller = Self {
            config,
            analyzer,
            tailer,
            etw,
            etw_error,
            is_elevated,
            ipc,
            hw_monitor,
            last_hw_load: HardwareLoad {
                pdh_available: pdh_ok,
                ..Default::default()
            },
            ceiling: CeilingTracker::default(),
            auto_enabled,
            active_game: None,
            telemetry,
            cmd_rx,
            hotkey_was_down: false,
            last_ipc_retry: now,
            last_etw_flush: now,
            last_status_log: now,
            last_ipc_ft_idx: 0,
            last_ipc_ft_change: now,
            window_start_widx: 0,
            probe_start_widx: 0,
            logged_ipc_fallback: false,
            last_minimize_check: now - Duration::from_secs(10),
            cached_minimized: false,
        };
        controller.sync_framepacer_log_path();
        controller
    }

    #[cfg(test)]
    fn new_for_test(
        config: AppConfig,
        ipc: FramepacerIpc,
        telemetry: Arc<Mutex<UiTelemetry>>,
        cmd_rx: Receiver<UiCommand>,
    ) -> Self {
        let now = Instant::now();
        let auto_enabled = config.auto_enabled_at_startup;
        let analyzer = PacingAnalyzer::new(config.clone());
        let tailer = LogTailer::new(&config.framepacer_log_path, false);
        let hw_monitor = HardwareMonitor::new();
        Self {
            config,
            analyzer,
            tailer,
            etw: None,
            etw_error: None,
            is_elevated: false,
            ipc,
            hw_monitor,
            last_hw_load: HardwareLoad::default(),
            ceiling: CeilingTracker::default(),
            auto_enabled,
            active_game: None,
            telemetry,
            cmd_rx,
            hotkey_was_down: false,
            last_ipc_retry: now,
            last_etw_flush: now,
            last_status_log: now,
            last_ipc_ft_idx: 0,
            last_ipc_ft_change: now,
            window_start_widx: 0,
            probe_start_widx: 0,
            logged_ipc_fallback: false,
            last_minimize_check: now - Duration::from_secs(10),
            cached_minimized: false,
        }
    }

    fn mark_ipc_window_start(&mut self) {
        self.window_start_widx = self
            .ipc
            .read_frametime_ring(1)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
    }

    fn sync_framepacer_log_path(&mut self) {
        if !self.tailer.path().exists()
            && self.ipc.is_alive()
            && let Ok(Some(owner_pid)) = self.ipc.get_owner_pid()
            && let Some(exe_path) = get_process_exe_path_by_pid(owner_pid)
            && let Some(dir) = exe_path.parent()
        {
            let candidate = dir.join("framepacer.log");
            if candidate != self.tailer.path() {
                self.tailer.set_path(candidate.clone(), true);
                log_info(format!(
                    "[LOG] Auto-detected FramePacer log path: {}",
                    candidate.display()
                ));
            }
        }
    }

    fn attach_game(
        &mut self,
        proc_name: String,
        pid: u32,
        fallback_cap: u32,
        fallback_enabled: bool,
        now: Instant,
    ) {
        self.last_ipc_ft_idx = 0;
        self.last_ipc_ft_change = now;
        self.window_start_widx = 0;
        self.probe_start_widx = 0;
        self.logged_ipc_fallback = false;
        self.last_status_log = now;
        self.cached_minimized = false;
        self.last_minimize_check = now - Duration::from_secs(10);
        self.hw_monitor.reset();
        self.ceiling.clear();
        set_target_pid(pid);
        self.last_hw_load = HardwareLoad {
            pdh_available: self.hw_monitor.pdh_available(),
            ..Default::default()
        };

        let (live_enabled, live_fps) = if self.ipc.is_alive() {
            self.ipc
                .get_state()
                .unwrap_or((fallback_enabled, fallback_cap))
        } else {
            (fallback_enabled, fallback_cap)
        };

        let mut entered_measuring_native = false;
        let (state, current_cap, limiter_enabled) = if !self.auto_enabled {
            log_info(format!(
                "[ATTACH] {} (PID {}), auto=OFF, cap={} FPS, limiter={}",
                proc_name, pid, live_fps, live_enabled
            ));
            (AutoState::Idle, live_fps, live_enabled)
        } else if live_fps > 0 {
            let _ = self.ipc.set_limiter_enabled(true);
            log_info(format!(
                "[ATTACH] {} (PID {}), auto=ON, mode={:?}, active cap={} FPS -> settling",
                proc_name, pid, self.config.pacing_mode, live_fps
            ));
            (
                AutoState::Settling {
                    cap_fps: live_fps,
                    settle_until: now + Duration::from_millis(1500),
                    in_drop_state: false,
                },
                live_fps,
                true,
            )
        } else if self.config.pacing_mode == PacingMode::NeverOff {
            let start_cap = 60u32.clamp(self.config.min_fps, self.config.max_fps);
            let _ = self.ipc.set_target_fps(start_cap);
            let _ = self.ipc.set_limiter_enabled(true);
            log_info(format!(
                "[ATTACH] {} (PID {}), auto=ON, mode=NeverOff, no initial cap -> starting at {} FPS",
                proc_name, pid, start_cap
            ));
            (
                AutoState::Settling {
                    cap_fps: start_cap,
                    settle_until: now + Duration::from_millis(1200),
                    in_drop_state: false,
                },
                start_cap,
                true,
            )
        } else {
            if let Ok(mut rec) = get_global_recorder().lock() {
                rec.clear_pid(pid);
            }
            let _ = self.ipc.set_limiter_enabled(false);
            entered_measuring_native = true;
            log_info(format!(
                "[ATTACH] {} (PID {}), auto=ON, mode=Pulse, no initial cap (0) -> measuring native FPS",
                proc_name, pid
            ));
            (
                AutoState::MeasuringNative {
                    started_at: now,
                    previous_cap: 0,
                },
                0,
                false,
            )
        };

        if entered_measuring_native {
            self.mark_ipc_window_start();
        }

        self.active_game = Some(ActiveGame {
            process_name: proc_name,
            pid,
            attached_at: now,
            initial_cap: live_fps,
            initial_limiter_enabled: live_enabled,
            current_cap,
            limiter_enabled,
            state,
            in_drop_state: false,
            is_backgrounded: false,
            fg_mode: "off",
            fg_off_candidate_since: None,
        });
    }

    fn clear_active_game(&mut self, reason: &str) {
        self.last_ipc_ft_idx = 0;
        self.window_start_widx = 0;
        self.probe_start_widx = 0;
        self.logged_ipc_fallback = false;
        self.cached_minimized = false;
        self.hw_monitor.reset();
        self.ceiling.clear();
        self.last_hw_load = HardwareLoad {
            pdh_available: self.hw_monitor.pdh_available(),
            ..Default::default()
        };
        if let Some(game) = self.active_game.take() {
            log_info(format!(
                "[DETACH] {} (PID {}): {}",
                game.process_name, game.pid, reason
            ));
        }
        set_target_pid(0);
    }

    fn read_ipc_frametime_ring_fresh(
        &mut self,
        pid: u32,
        max_samples: usize,
        now: Instant,
    ) -> (u32, Vec<f64>) {
        if !self.ipc.is_alive() {
            return (0, Vec::new());
        }
        if let Ok((widx, samples)) = self.ipc.read_frametime_ring(max_samples) {
            if widx != self.last_ipc_ft_idx {
                self.last_ipc_ft_idx = widx;
                self.last_ipc_ft_change = now;
            }
            if widx > 0
                && now.duration_since(self.last_ipc_ft_change) <= Duration::from_secs(2)
                && !samples.is_empty()
            {
                if !self.logged_ipc_fallback {
                    self.logged_ipc_fallback = true;
                    log_info(format!(
                        "[METRICS] FramePacer IPC frametime ring active for PID {}",
                        pid
                    ));
                }
                return (widx, samples);
            }
        }
        (0, Vec::new())
    }

    fn get_live_intervals(
        &mut self,
        pid: u32,
        window: Duration,
        now: Instant,
    ) -> (Vec<f64>, &'static str) {
        // When IPC ring is live, never fall back to ETW (ETW miscounts Frame-Gen / proxy presents).
        let max_ring_samples = if self
            .active_game
            .as_ref()
            .is_some_and(|g| g.fg_mode != "off")
        {
            90
        } else {
            120
        };
        let (widx, samples) = self.read_ipc_frametime_ring_fresh(pid, max_ring_samples, now);
        if widx > 0 && !samples.is_empty() {
            let ipc_intervals = slice_ipc_after_window(&samples, widx, self.window_start_widx, 1);
            if ipc_intervals.len() >= 5 {
                return (ipc_intervals, "ipc");
            }
            return (Vec::new(), "none");
        }

        let etw_intervals = if let Ok(rec) = get_global_recorder().lock() {
            rec.get_frame_intervals_recent(pid, window)
        } else {
            Vec::new()
        };
        if etw_intervals.len() >= 5 {
            (etw_intervals, "etw")
        } else {
            (Vec::new(), "none")
        }
    }

    fn get_probe_intervals(
        &mut self,
        pid: u32,
        window: Duration,
        now: Instant,
    ) -> (Vec<f64>, &'static str) {
        let (widx, samples) = self.read_ipc_frametime_ring_fresh(pid, 120, now);
        if widx > 0 && !samples.is_empty() {
            let ipc_intervals = if self.probe_start_widx > 0 {
                slice_ipc_after_window(&samples, widx, self.probe_start_widx, 2)
            } else {
                let take = samples.len().min(20);
                samples[samples.len() - take..].to_vec()
            };
            if ipc_intervals.len() >= 5 {
                return (ipc_intervals, "ipc");
            }
            return (Vec::new(), "none");
        }

        let etw_intervals = if let Ok(rec) = get_global_recorder().lock() {
            rec.get_frame_intervals_recent(pid, window)
        } else {
            Vec::new()
        };
        if etw_intervals.len() >= 5 {
            (etw_intervals, "etw")
        } else {
            (Vec::new(), "none")
        }
    }

    fn get_live_fps(
        &mut self,
        pid: u32,
        window: Duration,
        warmup: Duration,
        trimmed: bool,
        now: Instant,
    ) -> Option<f64> {
        // Prefer FramePacer's direct IPC frametime ring when active, falling back to ETW.
        let (widx, samples) = self.read_ipc_frametime_ring_fresh(pid, 120, now);
        if widx > 0 && !samples.is_empty() {
            if trimmed {
                let slice = slice_ipc_after_window(&samples, widx, self.window_start_widx, 1);
                if slice.len() > 20
                    && let Some(fps) = trimmed_mean_fps(&slice[15..])
                {
                    return Some(fps);
                }
            } else if samples.len() >= 3 {
                let total_ms: f64 = samples.iter().sum();
                if total_ms > 0.0 {
                    return Some(1000.0 / (total_ms / samples.len() as f64));
                }
            }
        }

        get_global_recorder().lock().ok().and_then(|rec| {
            if trimmed {
                rec.get_trimmed_fps_recent(pid, window, warmup)
            } else {
                rec.get_current_fps_recent(pid, window)
            }
        })
    }

    fn toggle_auto(&mut self) {
        self.auto_enabled = !self.auto_enabled;
        log_info(format!(
            "Auto mode toggled: {}",
            if self.auto_enabled { "ON" } else { "OFF" }
        ));

        let now = Instant::now();
        let mut entered_measuring = false;
        if !self.auto_enabled {
            if let Some(game) = self.active_game.as_mut() {
                if game.initial_cap > 0 && game.current_cap != game.initial_cap {
                    log_info(format!(
                        "Restoring initial cap {} FPS for {}",
                        game.initial_cap, game.process_name
                    ));
                    let _ = self.ipc.set_target_fps(game.initial_cap);
                }
                let _ = self.ipc.set_limiter_enabled(game.initial_limiter_enabled);
                game.current_cap = game.initial_cap;
                game.limiter_enabled = game.initial_limiter_enabled;
                game.state = AutoState::Idle;
                self.ceiling.clear();
            }
        } else if let Some(game) = self.active_game.as_mut() {
            if game.current_cap > 0 {
                let _ = self.ipc.set_limiter_enabled(true);
                game.limiter_enabled = true;
                game.state = AutoState::Settling {
                    cap_fps: game.current_cap,
                    settle_until: now + Duration::from_millis(1000),
                    in_drop_state: game.in_drop_state,
                };
            } else if self.config.pacing_mode == PacingMode::NeverOff {
                let start_cap = 60u32.clamp(self.config.min_fps, self.config.max_fps);
                let _ = self.ipc.set_target_fps(start_cap);
                let _ = self.ipc.set_limiter_enabled(true);
                game.current_cap = start_cap;
                game.limiter_enabled = true;
                game.state = AutoState::Settling {
                    cap_fps: start_cap,
                    settle_until: now + Duration::from_millis(1200),
                    in_drop_state: false,
                };
            } else {
                if let Ok(mut rec) = get_global_recorder().lock() {
                    rec.clear_pid(game.pid);
                }
                let _ = self.ipc.set_limiter_enabled(false);
                game.limiter_enabled = false;
                entered_measuring = true;
                game.state = AutoState::MeasuringNative {
                    started_at: now,
                    previous_cap: 0,
                };
            }
        }
        if entered_measuring {
            self.mark_ipc_window_start();
        }
    }

    fn poll_inputs(&mut self) {
        if check_toggle_hotkey(&mut self.hotkey_was_down) {
            self.toggle_auto();
        }
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                UiCommand::ToggleAuto => self.toggle_auto(),
            }
        }
    }

    fn sync_ipc_connection_and_game(&mut self, now: Instant) {
        if self.ipc.is_connected() && !self.ipc.is_alive() {
            log_warn("[IPC] FramePacer section closed/restarted; disconnecting.");
            self.ipc.disconnect();
            self.clear_active_game("IPC section closed");
        }

        if !self.ipc.is_connected()
            && now.duration_since(self.last_ipc_retry) >= Duration::from_millis(1000)
        {
            self.last_ipc_retry = now;
            if self.ipc.connect().is_ok() {
                log_info(format!(
                    "[IPC] Connected to FramePacer shared memory (v{}).",
                    self.ipc.protocol_version()
                ));
                self.sync_framepacer_log_path();
            }
        }

        if !self.ipc.is_alive() {
            return;
        }

        let live_pid = self.ipc.get_attached_pid().ok().flatten();
        if let (Some(game), Some(new_pid)) = (self.active_game.as_ref(), live_pid)
            && new_pid != game.pid
        {
            self.clear_active_game("switched to new target PID");
        }

        if self.active_game.is_none() {
            if let Some(pid) = live_pid {
                let proc_name =
                    get_process_name_by_pid(pid).unwrap_or_else(|| format!("GameProcess_{}", pid));
                let is_excluded = self
                    .config
                    .exclude_processes
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(&proc_name));

                if !is_excluded {
                    self.attach_game(proc_name, pid, 0, false, now);
                }
            }
        } else if let Some(game) = self.active_game.as_ref()
            && (self.ipc.is_dll_attached().ok() == Some(false)
                || (live_pid.is_none()
                    && now.duration_since(game.attached_at) > Duration::from_secs(1)))
        {
            self.clear_active_game("DLL detached via IPC");
        }

        if let Some(game) = self.active_game.as_mut()
            && live_pid == Some(game.pid)
            && !matches!(
                game.state,
                AutoState::MeasuringNative { .. } | AutoState::ProbingUp { .. }
            )
            && let Ok(live_fps) = self.ipc.get_target_fps()
            && live_fps > 0
            && live_fps != game.current_cap
        {
            log_info(format!(
                "[MANUAL SYNC] External cap change in FramePacer: {} -> {} FPS",
                game.current_cap, live_fps
            ));
            game.current_cap = live_fps;
            game.initial_cap = live_fps;
            game.in_drop_state = false;
            self.ceiling.clear();
            game.state = if self.auto_enabled {
                AutoState::Settling {
                    cap_fps: live_fps,
                    settle_until: now + Duration::from_millis(1500),
                    in_drop_state: false,
                }
            } else {
                AutoState::Idle
            };
        }
    }

    fn apply_log_event(&mut self, ev: &LogLine, now: Instant) {
        match ev.event.as_str() {
            "ipc.ready" => match self.ipc.connect() {
                Ok(()) => {
                    log_info(format!(
                        "[LOG] FramePacer ipc.ready detected, connected shared memory (v{}).",
                        self.ipc.protocol_version()
                    ));
                    self.sync_framepacer_log_path();
                }
                Err(e) => {
                    log_warn(format!(
                        "[LOG] FramePacer ipc.ready detected, but IPC connect failed: {}",
                        e
                    ));
                }
            },
            "ipc.shutdown" => {
                log_info("[LOG] FramePacer ipc.shutdown detected.");
                self.ipc.disconnect();
                self.clear_active_game("FramePacer shutdown");
            }
            "limiter.attached" | "limiter.pacing_started" if self.active_game.is_none() => {
                let target = ev.get("target").unwrap_or("").to_string();
                let pid = ev.get_u32("target_pid").unwrap_or(0);
                let cap = ev.get_u32("target_fps").unwrap_or(0);
                let enabled = ev.get_bool("enabled").unwrap_or(false);

                if !target.is_empty()
                    && pid > 0
                    && !self
                        .config
                        .exclude_processes
                        .iter()
                        .any(|ex| ex.eq_ignore_ascii_case(&target))
                {
                    let _ = self.ipc.ensure_connected();
                    self.attach_game(target, pid, cap, enabled, now);
                }
            }
            "limiter.setting_changed" => {
                if let Some(game) = self.active_game.as_mut()
                    && !matches!(
                        game.state,
                        AutoState::MeasuringNative { .. } | AutoState::ProbingUp { .. }
                    )
                {
                    if let Some(target_fps) = ev.get_u32("target_fps")
                        && target_fps > 0
                        && target_fps != game.current_cap
                    {
                        game.current_cap = target_fps;
                        game.initial_cap = target_fps;
                        game.in_drop_state = false;
                        self.ceiling.clear();
                        game.state = if self.auto_enabled {
                            AutoState::Settling {
                                cap_fps: target_fps,
                                settle_until: now + Duration::from_millis(1500),
                                in_drop_state: false,
                            }
                        } else {
                            AutoState::Idle
                        };
                    }
                    if let Some(en) = ev.get_bool("enabled") {
                        game.limiter_enabled = en;
                    }
                }
            }
            "limiter.detached" | "game.process_exited" => {
                let target = ev.get("target").unwrap_or("");
                let matches_active = self
                    .active_game
                    .as_ref()
                    .map(|g| target.is_empty() || g.process_name.eq_ignore_ascii_case(target))
                    .unwrap_or(false);
                if matches_active {
                    self.clear_active_game("log event");
                }
            }
            "pacing.state" => {
                let ipc_alive = self.ipc.is_alive();
                let mut reset_ipc_window = false;
                if let Some(game) = self.active_game.as_mut() {
                    let new_fg = if ev.get("fsr_fg") == Some("detected") {
                        "fsr"
                    } else if ev.get("dlss_fg") == Some("detected") {
                        "dlss"
                    } else if ev.get("xess_fg") == Some("detected") {
                        "xess"
                    } else if ev.get("smooth_motion") == Some("detected") {
                        "smooth_motion"
                    } else if ev.get("mode") == Some("frame_gen") {
                        "fg"
                    } else {
                        "off"
                    };
                    if new_fg != "off" {
                        game.fg_off_candidate_since = None;
                        if new_fg != game.fg_mode {
                            log_info(format!(
                                "[MODE] Frame generation changed: {} -> {}",
                                game.fg_mode, new_fg
                            ));
                            game.fg_mode = new_fg;
                            reset_ipc_window = true;
                        }
                    } else if game.fg_mode != "off" {
                        let since = *game.fg_off_candidate_since.get_or_insert(now);
                        if now.duration_since(since) >= Duration::from_secs(2) {
                            log_info(format!(
                                "[MODE] Frame generation changed: {} -> off",
                                game.fg_mode
                            ));
                            game.fg_mode = "off";
                            game.fg_off_candidate_since = None;
                            reset_ipc_window = true;
                        }
                    }
                    if !ipc_alive
                        && !matches!(
                            game.state,
                            AutoState::MeasuringNative { .. } | AutoState::ProbingUp { .. }
                        )
                    {
                        if let Some(fps) = ev.get_u32("target_fps")
                            && fps > 0
                        {
                            game.current_cap = fps;
                        }
                        if let Some(en) = ev.get_bool("enabled") {
                            game.limiter_enabled = en;
                        }
                    }
                }
                if reset_ipc_window {
                    self.mark_ipc_window_start();
                }
            }
            _ => {}
        }
    }

    fn handle_log_events(&mut self, now: Instant) {
        let events = self.tailer.poll_log_events();
        for ev in events {
            self.apply_log_event(&ev, now);
        }
    }

    fn is_game_minimized_throttled(&mut self, pid: u32, now: Instant) -> bool {
        if is_foreground_process(pid) {
            self.cached_minimized = false;
            return false;
        }
        if now.duration_since(self.last_minimize_check) >= Duration::from_millis(500) {
            self.last_minimize_check = now;
            self.cached_minimized = enum_process_minimized(pid);
        }
        self.cached_minimized
    }

    fn apply_background_state(&mut self, backgrounded: bool, now: Instant) -> bool {
        let Some(game) = self.active_game.as_mut() else {
            return false;
        };
        if backgrounded {
            if !game.is_backgrounded {
                log_info(format!(
                    "[BACKGROUND] {} inactive/minimized -> pausing cap adjustments at {} FPS",
                    game.process_name, game.current_cap
                ));
            }
            game.is_backgrounded = true;
            match game.state {
                AutoState::ProbingUp { previous_cap, .. } if previous_cap > 0 => {
                    let _ = self.ipc.set_target_fps(previous_cap);
                    game.current_cap = previous_cap;
                }
                AutoState::MeasuringNative { previous_cap, .. } if previous_cap > 0 => {
                    let _ = self.ipc.set_target_fps(previous_cap);
                    let _ = self.ipc.set_limiter_enabled(true);
                    game.current_cap = previous_cap;
                    game.limiter_enabled = true;
                }
                _ => {}
            }
            if !matches!(game.state, AutoState::Idle) {
                game.state = AutoState::Settling {
                    cap_fps: game.current_cap,
                    settle_until: now + Duration::from_millis(1200),
                    in_drop_state: game.in_drop_state,
                };
            }
            true
        } else {
            if game.is_backgrounded {
                game.is_backgrounded = false;
                log_info(format!(
                    "[FOREGROUND] {} resumed -> settling at {} FPS",
                    game.process_name, game.current_cap
                ));
                if !matches!(game.state, AutoState::Idle) {
                    game.state = AutoState::Settling {
                        cap_fps: game.current_cap,
                        settle_until: now + Duration::from_millis(1200),
                        in_drop_state: game.in_drop_state,
                    };
                }
            }
            false
        }
    }

    fn poll_hardware_and_background(&mut self, now: Instant) -> bool {
        let Some(pid) = self.active_game.as_ref().map(|g| g.pid) else {
            return false;
        };
        self.last_hw_load = self.hw_monitor.sample(pid, now);
        if self
            .active_game
            .as_ref()
            .is_some_and(|g| matches!(g.state, AutoState::PacingActive { .. }))
            && let Some(cleared) = self.ceiling.maybe_clear_on_load_drop(
                self.last_hw_load.gpu_util_pct,
                self.last_hw_load.max_cpu_thread_pct,
                self.config.max_cpu_thread_util_pct,
                now,
            )
        {
            log_info(format!(
                "[CEILING CLEAR] Load dropped (gpu={}, cpu_thr={}) -> unblocked {} FPS",
                fmt_opt_pct(self.last_hw_load.gpu_util_pct),
                fmt_opt_pct(self.last_hw_load.max_cpu_thread_pct),
                cleared
            ));
        }

        if now.duration_since(self.last_etw_flush) >= Duration::from_millis(250)
            && let Some(etw) = self.etw.as_ref()
        {
            etw.flush();
            self.last_etw_flush = now;
        }

        let ipc_inactive =
            self.ipc.is_alive() && self.ipc.is_process_active().ok() == Some(false);
        let minimized = self.is_game_minimized_throttled(pid, now);
        self.apply_background_state(ipc_inactive || minimized, now)
    }

    fn step_state_machine(&mut self, now: Instant) {
        let mut next_state: Option<AutoState> = None;

        if let Some(game) = self.active_game.as_mut() {
            match game.state {
                AutoState::Idle => {
                    if game.current_cap > 0 {
                        let _ = self.ipc.set_limiter_enabled(true);
                        game.limiter_enabled = true;
                        next_state = Some(AutoState::Settling {
                            cap_fps: game.current_cap,
                            settle_until: now + Duration::from_millis(1500),
                            in_drop_state: game.in_drop_state,
                        });
                    } else if self.config.pacing_mode == PacingMode::NeverOff {
                        let start_cap = 60u32.clamp(self.config.min_fps, self.config.max_fps);
                        let _ = self.ipc.set_target_fps(start_cap);
                        let _ = self.ipc.set_limiter_enabled(true);
                        game.current_cap = start_cap;
                        game.limiter_enabled = true;
                        next_state = Some(AutoState::Settling {
                            cap_fps: start_cap,
                            settle_until: now + Duration::from_millis(1200),
                            in_drop_state: false,
                        });
                    } else {
                        if let Ok(mut rec) = get_global_recorder().lock() {
                            rec.clear_pid(game.pid);
                        }
                        let _ = self.ipc.set_limiter_enabled(false);
                        game.limiter_enabled = false;
                        next_state = Some(AutoState::MeasuringNative {
                            started_at: now,
                            previous_cap: 0,
                        });
                    }
                }
                AutoState::Settling {
                    cap_fps,
                    settle_until,
                    in_drop_state,
                } => {
                    if now >= settle_until {
                        if let Ok(mut rec) = get_global_recorder().lock() {
                            rec.clear_pid(game.pid);
                        }
                        if cap_fps == 0 {
                            let _ = self.ipc.set_limiter_enabled(false);
                            game.limiter_enabled = false;
                            next_state = Some(AutoState::MeasuringNative {
                                started_at: now,
                                previous_cap: 0,
                            });
                        } else {
                            next_state = Some(AutoState::PacingActive {
                                cap_fps,
                                stable_since: now,
                                in_drop_state,
                            });
                        }
                    }
                }
                AutoState::PacingActive {
                    cap_fps,
                    stable_since,
                    in_drop_state,
                } => {
                    let pid = game.pid;
                    let (intervals, interval_src) =
                        self.get_live_intervals(pid, Duration::from_secs_f64(2.5), now);
                    let hw = self.last_hw_load.clone();

                    let action = match self.config.pacing_mode {
                        PacingMode::NeverOff => self.analyzer.evaluate_never_off(
                            cap_fps,
                            &intervals,
                            &hw,
                            &self.ceiling,
                            now,
                            stable_since,
                            in_drop_state,
                        ),
                        PacingMode::Pulse => self.analyzer.evaluate_intervals(
                            cap_fps,
                            &intervals,
                            now,
                            stable_since,
                            in_drop_state,
                        ),
                    };

                    let game = self.active_game.as_mut().unwrap();
                    match action {
                        PacingAction::KeepCap => {
                            if now.duration_since(stable_since) >= Duration::from_secs(6)
                                && intervals.len() >= 15
                                && self.analyzer.is_cap_achieved(cap_fps, &intervals)
                            {
                                self.ceiling.note_achieved_cap(cap_fps);
                            }
                        }
                        PacingAction::StepDown { from_fps, to_fps } => {
                            let avg_fps =
                                PacingAnalyzer::summarize_intervals(&intervals).unwrap_or(0.0);
                            let med_fps = trimmed_mean_fps(&intervals).unwrap_or(avg_fps);
                            let late = compute_late_frame_stats(from_fps, &intervals, &self.config);
                            let hw_pegged = hw
                                .gpu_util_pct
                                .is_some_and(|g| g >= self.config.hold_gpu_util_pct)
                                || hw
                                    .max_cpu_thread_pct
                                    .is_some_and(|c| c >= self.config.max_cpu_thread_util_pct);
                            let still_in_drop = to_fps <= 35
                                || (game.in_drop_state && to_fps <= 65 && !hw_pegged);
                            let _ = self.ipc.set_target_fps(to_fps);
                            if still_in_drop && !hw_pegged {
                                self.ceiling.on_step_down(to_fps);
                            } else {
                                self.ceiling.record_step_down_ceiling(
                                    from_fps,
                                    to_fps,
                                    hw.gpu_util_pct,
                                    hw.max_cpu_thread_pct,
                                    self.config.max_cpu_thread_util_pct,
                                    now,
                                );
                            }
                            let shortfall_margin = ((from_fps as f64) * 0.02).clamp(1.5, 3.0);
                            let is_shortfall = med_fps < (from_fps as f64 - shortfall_margin);
                            let min_late_streak =
                                ((from_fps as f64) * 0.12).round().clamp(5.0, 20.0) as usize;
                            let effective_late_ratio =
                                self.config.late_frame_threshold_ratio.max(0.08);
                            let is_late = late.max_consecutive_late >= min_late_streak
                                || (late.late_ratio > effective_late_ratio
                                    && (late.max_consecutive_late >= 3 || late.late_ratio >= 0.20));
                            let why = match (is_shortfall, is_late) {
                                (true, true) => "shortfall+late",
                                (true, false) => "shortfall",
                                (false, true) => {
                                    if late.max_consecutive_late >= min_late_streak {
                                        "late_streak"
                                    } else {
                                        "late_ratio"
                                    }
                                }
                                (false, false) => "jitter",
                            };
                            log_info(format!(
                                "[STEP] Pacing struggling ({}) -> lowering cap {} -> {} FPS (avg_fps={:.1}, med_fps={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, gpu={}, cpu_thr={}, backoff={:.0}s)",
                                why,
                                from_fps,
                                to_fps,
                                avg_fps,
                                med_fps,
                                late.late_ratio * 100.0,
                                late.max_consecutive_late,
                                late.max_ms,
                                intervals.len(),
                                interval_src,
                                game.fg_mode,
                                fmt_opt_pct(hw.gpu_util_pct),
                                fmt_opt_pct(hw.max_cpu_thread_pct),
                                self.ceiling.backoff_secs
                            ));
                            game.current_cap = to_fps;
                            game.in_drop_state = still_in_drop;
                            next_state = Some(AutoState::Settling {
                                cap_fps: to_fps,
                                settle_until: now + Duration::from_millis(1500),
                                in_drop_state: still_in_drop,
                            });
                        }
                        PacingAction::JumpTo { from_fps, to_fps } => {
                            let avg_fps =
                                PacingAnalyzer::summarize_intervals(&intervals).unwrap_or(0.0);
                            let late = compute_late_frame_stats(from_fps, &intervals, &self.config);
                            let hw_pegged = hw
                                .gpu_util_pct
                                .is_some_and(|g| g >= self.config.hold_gpu_util_pct)
                                || hw
                                    .max_cpu_thread_pct
                                    .is_some_and(|c| c >= self.config.max_cpu_thread_util_pct);
                            let is_cutscene = !hw_pegged
                                && (to_fps <= 35
                                    || (to_fps <= 65 && self.ceiling.session_high_cap > to_fps));
                            if is_cutscene {
                                log_info(format!(
                                    "[CUTSCENE] Cutscene drop -> snapping cap {} -> {} FPS (avg_fps={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, gpu={}, cpu_thr={})",
                                    from_fps,
                                    to_fps,
                                    avg_fps,
                                    late.late_ratio * 100.0,
                                    late.max_consecutive_late,
                                    late.max_ms,
                                    intervals.len(),
                                    interval_src,
                                    game.fg_mode,
                                    fmt_opt_pct(hw.gpu_util_pct),
                                    fmt_opt_pct(hw.max_cpu_thread_pct)
                                ));
                            } else {
                                log_info(format!(
                                    "[SNAP] Heavy load drop -> snapping cap {} -> {} FPS (avg_fps={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, gpu={}, cpu_thr={})",
                                    from_fps,
                                    to_fps,
                                    avg_fps,
                                    late.late_ratio * 100.0,
                                    late.max_consecutive_late,
                                    late.max_ms,
                                    intervals.len(),
                                    interval_src,
                                    game.fg_mode,
                                    fmt_opt_pct(hw.gpu_util_pct),
                                    fmt_opt_pct(hw.max_cpu_thread_pct)
                                ));
                            }
                            let _ = self.ipc.set_target_fps(to_fps);
                            if is_cutscene {
                                self.ceiling.on_step_down(to_fps);
                            } else {
                                self.ceiling.record_step_down_ceiling(
                                    from_fps,
                                    to_fps,
                                    hw.gpu_util_pct,
                                    hw.max_cpu_thread_pct,
                                    self.config.max_cpu_thread_util_pct,
                                    now,
                                );
                            }
                            game.current_cap = to_fps;
                            let enter_drop = is_cutscene;
                            game.in_drop_state = enter_drop;
                            next_state = Some(AutoState::Settling {
                                cap_fps: to_fps,
                                settle_until: now + Duration::from_millis(1500),
                                in_drop_state: enter_drop,
                            });
                        }
                        PacingAction::ScaleUp {
                            from_fps,
                            to_fps,
                            reason,
                        } => {
                            if now.duration_since(stable_since) >= Duration::from_secs(6) {
                                self.ceiling.note_achieved_cap(from_fps);
                            }
                            let blocked_str = self
                                .ceiling
                                .blocked_cap
                                .map(|b| format!("{b}"))
                                .unwrap_or_else(|| "none".to_string());
                            log_info(format!(
                                "[SCALE UP] ({}) {} -> {} FPS (fg={}, stable={:.1}s, blocked={}, gpu={}, cpu_thr={})",
                                reason,
                                from_fps,
                                to_fps,
                                game.fg_mode,
                                now.duration_since(stable_since).as_secs_f64(),
                                blocked_str,
                                fmt_opt_pct(hw.gpu_util_pct),
                                fmt_opt_pct(hw.max_cpu_thread_pct)
                            ));
                            let _ = self.ipc.set_target_fps(to_fps);
                            let _ = self.ipc.set_limiter_enabled(true);
                            game.current_cap = to_fps;
                            game.limiter_enabled = true;
                            if let Ok(mut rec) = get_global_recorder().lock() {
                                rec.clear_pid(pid);
                            }
                            let start_widx = self
                                .ipc
                                .read_frametime_ring(1)
                                .map(|(idx, _)| idx)
                                .unwrap_or(0);
                            self.probe_start_widx = start_widx;
                            next_state = Some(AutoState::ProbingUp {
                                previous_cap: from_fps,
                                probe_cap: to_fps,
                                started_at: now,
                                in_drop_state,
                                reason,
                            });
                        }
                        PacingAction::MeasureNative => {
                            log_info(format!(
                                "[BENCHMARK] {}s benchmark pulse -> disengaging limiter for {:.2}s to measure native FPS",
                                if in_drop_state {
                                    self.config.drop_recheck_interval_secs
                                } else {
                                    self.config.stable_recheck_interval_secs
                                },
                                self.config.measure_duration_secs
                            ));
                            let _ = self.ipc.set_limiter_enabled(false);
                            game.limiter_enabled = false;
                            if let Ok(mut rec) = get_global_recorder().lock() {
                                rec.clear_pid(pid);
                            }
                            next_state = Some(AutoState::MeasuringNative {
                                started_at: now,
                                previous_cap: cap_fps,
                            });
                        }
                    }
                }
                AutoState::ProbingUp {
                    previous_cap,
                    probe_cap,
                    started_at,
                    in_drop_state,
                    reason,
                } => {
                    let verify_ms = if game.fg_mode != "off" {
                        if previous_cap <= 45 {
                            self.config.probe_verify_ms.max(900)
                        } else {
                            self.config.probe_verify_ms.max(800)
                        }
                    } else if previous_cap <= 35 {
                        self.config.probe_verify_ms.max(600)
                    } else {
                        self.config.probe_verify_ms
                    };
                    if now.duration_since(started_at) >= Duration::from_millis(verify_ms) {
                        if let Some(etw) = self.etw.as_ref() {
                            etw.flush();
                            self.last_etw_flush = now;
                        }

                        let pid = game.pid;
                        let (probe_intervals, probe_src) =
                            self.get_probe_intervals(pid, Duration::from_millis(verify_ms), now);
                        let hw = self.last_hw_load.clone();

                        if probe_intervals.len() < 5 {
                            if now.duration_since(started_at)
                                < Duration::from_millis(verify_ms + 500)
                            {
                                return;
                            }
                            let _ = self.ipc.set_target_fps(previous_cap);
                            let game = self.active_game.as_mut().unwrap();
                            game.current_cap = previous_cap;
                            log_info(format!(
                                "[PROBE INCONCLUSIVE] ({}) {} -> {} FPS (samples={}, src={}, fg={}, gpu={}, cpu_thr={}) — not blocking ceiling",
                                reason,
                                probe_cap,
                                previous_cap,
                                probe_intervals.len(),
                                probe_src,
                                game.fg_mode,
                                fmt_opt_pct(hw.gpu_util_pct),
                                fmt_opt_pct(hw.max_cpu_thread_pct)
                            ));
                            next_state = Some(AutoState::Settling {
                                cap_fps: previous_cap,
                                settle_until: now + Duration::from_millis(1500),
                                in_drop_state,
                            });
                        } else {
                            let eval = self.analyzer.evaluate_probe_detailed(
                                previous_cap,
                                probe_cap,
                                &probe_intervals,
                                &hw,
                            );
                            let game = self.active_game.as_mut().unwrap();

                            if eval.passed {
                                self.ceiling.record_success(probe_cap);
                                game.current_cap = probe_cap;
                                game.in_drop_state = false;
                                let settle_ms = if hw.gpu_util_pct.is_some_and(|g| g < 70.0)
                                    && hw.max_cpu_thread_pct.is_none_or(|c| c < 70.0)
                                {
                                    600
                                } else {
                                    1200
                                };
                            log_info(format!(
                                "[PROBE PASS] ({}) locked {} FPS (measured={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, gpu={}, cpu_thr={})",
                                reason,
                                probe_cap,
                                eval.sustained_fps,
                                eval.late_ratio * 100.0,
                                eval.max_consecutive_late,
                                eval.max_ms,
                                probe_intervals.len(),
                                probe_src,
                                game.fg_mode,
                                fmt_opt_pct(hw.gpu_util_pct),
                                fmt_opt_pct(hw.max_cpu_thread_pct)
                            ));
                            next_state = Some(AutoState::Settling {
                                cap_fps: probe_cap,
                                settle_until: now + Duration::from_millis(settle_ms),
                                in_drop_state: false,
                            });
                        } else {
                            let _ = self.ipc.set_target_fps(previous_cap);
                            game.current_cap = previous_cap;
                            let step = self.config.step_fps.max(1);
                            let next_step = (previous_cap + step).min(self.config.max_fps);
                            let hw_pegged = hw
                                .gpu_util_pct
                                .is_some_and(|g| g >= self.config.hold_gpu_util_pct)
                                || hw
                                    .max_cpu_thread_pct
                                    .is_some_and(|c| c >= self.config.max_cpu_thread_util_pct);
                            let cutscene_transition_retry = in_drop_state
                                && reason == "cutscene_probe"
                                && !hw_pegged
                                && eval.sustained_fps >= (previous_cap as f64 - 2.0);
                            if eval.is_software_lock || cutscene_transition_retry {
                                let is_temporary = cutscene_transition_retry
                                    || in_drop_state
                                    || previous_cap < self.ceiling.session_high_cap;
                                self.ceiling.record_software_lock(
                                    previous_cap,
                                    next_step,
                                    is_temporary,
                                    hw.gpu_util_pct,
                                    now,
                                );
                                let kind_label = if eval.is_software_lock {
                                    "soft_lock"
                                } else {
                                    "cutscene_retry"
                                };
                                log_info(format!(
                                    "[PROBE REVERT] ({}) {} -> {} FPS (measured={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, kind={}, temp={}, blocked={}, gpu={}, cpu_thr={}, backoff={:.0}s)",
                                    reason,
                                    probe_cap,
                                    previous_cap,
                                    eval.sustained_fps,
                                    eval.late_ratio * 100.0,
                                    eval.max_consecutive_late,
                                    eval.max_ms,
                                    probe_intervals.len(),
                                    probe_src,
                                    game.fg_mode,
                                    kind_label,
                                    is_temporary,
                                    next_step,
                                    fmt_opt_pct(hw.gpu_util_pct),
                                    fmt_opt_pct(hw.max_cpu_thread_pct),
                                    self.ceiling.backoff_secs
                                ));
                            } else {
                                let can_tighten_block = hw_pegged
                                    || eval.sustained_fps < (probe_cap.saturating_sub(step) as f64);
                                let block_cap = if can_tighten_block && eval.sustained_fps > 0.0 {
                                    if eval.sustained_fps >= (next_step as f64) {
                                        let floored =
                                            ((eval.sustained_fps / (step as f64)).floor() as u32)
                                                * step;
                                        (floored + step).clamp(next_step, probe_cap)
                                    } else {
                                        next_step
                                    }
                                } else {
                                    probe_cap
                                };
                                self.ceiling.record_failure(
                                    block_cap,
                                    previous_cap,
                                    hw.gpu_util_pct,
                                    hw.max_cpu_thread_pct,
                                    self.config.max_cpu_thread_util_pct,
                                    now,
                                );
                                log_info(format!(
                                    "[PROBE REVERT] ({}) {} -> {} FPS (measured={:.1}, late={:.0}%, streak={}, max_ms={:.1}, samples={}, src={}, fg={}, kind=hw_limit, blocked={}, gpu={}, cpu_thr={}, backoff={:.0}s)",
                                    reason,
                                    probe_cap,
                                    previous_cap,
                                    eval.sustained_fps,
                                    eval.late_ratio * 100.0,
                                    eval.max_consecutive_late,
                                    eval.max_ms,
                                    probe_intervals.len(),
                                    probe_src,
                                    game.fg_mode,
                                    block_cap,
                                    fmt_opt_pct(hw.gpu_util_pct),
                                    fmt_opt_pct(hw.max_cpu_thread_pct),
                                    self.ceiling.backoff_secs
                                ));
                            }
                            next_state = Some(AutoState::Settling {
                                cap_fps: previous_cap,
                                settle_until: now + Duration::from_millis(1000),
                                in_drop_state,
                            });
                        }
                        }
                    }
                }
                AutoState::MeasuringNative {
                    started_at,
                    previous_cap,
                } => {
                    let warmup_secs = 0.25;
                    let total_measure_secs = self.config.measure_duration_secs + warmup_secs;
                    if now.duration_since(started_at)
                        >= Duration::from_secs_f64(total_measure_secs)
                    {
                        if let Some(etw) = self.etw.as_ref() {
                            etw.flush();
                            self.last_etw_flush = now;
                        }

                        let pid = game.pid;
                        let measured_fps = self.get_live_fps(
                            pid,
                            Duration::from_secs_f64(total_measure_secs),
                            Duration::from_secs_f64(warmup_secs),
                            true,
                            now,
                        );
                        let game = self.active_game.as_mut().unwrap();

                        if let Some(fps) = measured_fps {
                            let new_cap = self.config.clamp_and_round_fps(fps);
                            let stay_in_drop = game.in_drop_state && new_cap <= 35;
                            log_info(format!(
                                "[BENCHMARK COMPLETE] Measured native: {:.2} FPS -> setting cap {} FPS (in_drop={})",
                                fps, new_cap, stay_in_drop
                            ));

                            let _ = self.ipc.set_target_fps(new_cap);
                            let _ = self.ipc.set_limiter_enabled(true);
                            game.current_cap = new_cap;
                            game.limiter_enabled = true;
                            game.in_drop_state = stay_in_drop;
                            next_state = Some(AutoState::Settling {
                                cap_fps: new_cap,
                                settle_until: now + Duration::from_millis(1000),
                                in_drop_state: stay_in_drop,
                            });
                        } else if previous_cap > 0 {
                            log_warn(format!(
                                "[BENCHMARK INCONCLUSIVE] No frames captured; restoring previous cap {} FPS",
                                previous_cap
                            ));
                            let _ = self.ipc.set_target_fps(previous_cap);
                            let _ = self.ipc.set_limiter_enabled(true);
                            game.current_cap = previous_cap;
                            game.limiter_enabled = true;
                            next_state = Some(AutoState::Settling {
                                cap_fps: previous_cap,
                                settle_until: now + Duration::from_millis(1500),
                                in_drop_state: game.in_drop_state,
                            });
                        } else {
                            next_state = Some(AutoState::Settling {
                                cap_fps: 0,
                                settle_until: now + Duration::from_millis(2000),
                                in_drop_state: false,
                            });
                        }
                    }
                }
            }
        }

        if let Some(ns) = next_state {
            if matches!(
                ns,
                AutoState::PacingActive { .. } | AutoState::MeasuringNative { .. }
            ) {
                self.mark_ipc_window_start();
            }
            if let Some(game) = self.active_game.as_mut() {
                game.state = ns;
            }
        }
    }

    fn log_periodic_status_and_publish_ui(&mut self, now: Instant) {
        let active_pid = self.active_game.as_ref().map(|g| g.pid);
        let measured_fps = active_pid.and_then(|pid| {
            self.get_live_fps(pid, Duration::from_secs(2), Duration::ZERO, false, now)
        });

        let is_measuring = self
            .active_game
            .as_ref()
            .map(|g| {
                matches!(
                    g.state,
                    AutoState::MeasuringNative { .. } | AutoState::ProbingUp { .. }
                )
            })
            .unwrap_or(false);

        let ipc_alive = self.ipc.is_alive();
        let (status_str, in_drop) = if !self.auto_enabled {
            ("PAUSED".to_string(), false)
        } else if !ipc_alive {
            ("NO FRAMEPACER".to_string(), false)
        } else if let Some(game) = &self.active_game {
            if game.is_backgrounded {
                ("GAME BACKGROUNDED".to_string(), game.in_drop_state)
            } else {
                match game.state {
                    AutoState::Idle => ("STANDBY".to_string(), false),
                    AutoState::MeasuringNative { .. } => ("BENCHMARKING NATIVE".to_string(), false),
                    AutoState::ProbingUp { .. } => ("PROBING UP".to_string(), game.in_drop_state),
                    AutoState::Settling {
                        in_drop_state: true,
                        ..
                    } => ("CUTSCENE LOCKING".to_string(), true),
                    AutoState::Settling { cap_fps: 0, .. } => ("AWAITING FRAMES".to_string(), false),
                    AutoState::Settling { .. } => ("SETTLING CADENCE".to_string(), false),
                    AutoState::PacingActive {
                        in_drop_state: true,
                        ..
                    } => ("CUTSCENE SNAP".to_string(), true),
                    AutoState::PacingActive { .. } => ("PACING LOCKED".to_string(), false),
                }
            }
        } else {
            ("WAITING FOR GAME".to_string(), false)
        };

        if let Some(game) = &self.active_game
            && now.duration_since(self.last_status_log) >= Duration::from_secs(60)
        {
            self.last_status_log = now;
            let fps_str = measured_fps
                .map(|f| format!("{:.1}", f))
                .unwrap_or_else(|| "n/a".to_string());
            let blocked_str = self
                .ceiling
                .blocked_cap
                .map(|b| format!("{}", b))
                .unwrap_or_else(|| "none".to_string());
            log_info(format!(
                "[STATUS] game={} cap={} fps={} fg={} gpu={} cpu_thr={} state={} blocked={} high={} backoff={:.0}s",
                game.process_name,
                game.current_cap,
                fps_str,
                game.fg_mode,
                fmt_opt_pct(self.last_hw_load.gpu_util_pct),
                fmt_opt_pct(self.last_hw_load.max_cpu_thread_pct),
                status_str,
                blocked_str,
                self.ceiling.session_high_cap,
                self.ceiling.backoff_secs
            ));
        }

        let display_cap = self
            .active_game
            .as_ref()
            .filter(|g| g.current_cap > 0)
            .map(|g| g.current_cap)
            .unwrap_or_else(|| {
                if ipc_alive {
                    self.ipc.get_target_fps().unwrap_or(0)
                } else {
                    0
                }
            });

        if let Ok(mut telem) = self.telemetry.lock() {
            telem.auto_enabled = self.auto_enabled;
            telem.active_game_name = self.active_game.as_ref().map(|g| g.process_name.clone());
            telem.active_game_pid = self.active_game.as_ref().map(|g| g.pid);
            telem.current_cap = display_cap;
            telem.measured_fps = measured_fps;
            telem.is_measuring_native = is_measuring;
            telem.pacing_status = status_str;
            telem.ipc_connected = ipc_alive;
            telem.in_drop_state = in_drop;
            telem.etw_active = self.etw.is_some();
            telem.is_elevated = self.is_elevated;
            telem.etw_error = self.etw_error.clone();
            telem.gpu_util_pct = self
                .active_game
                .as_ref()
                .and(self.last_hw_load.gpu_util_pct);
            telem.cpu_thread_pct = self
                .active_game
                .as_ref()
                .and(self.last_hw_load.max_cpu_thread_pct);
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.poll_inputs();
        self.sync_ipc_connection_and_game(now);
        self.handle_log_events(now);
        let pause_state_machine = self.poll_hardware_and_background(now);
        if self.auto_enabled && self.ipc.is_alive() && !pause_state_machine {
            self.step_state_machine(now);
        }
        self.log_periodic_status_and_publish_ui(now);
    }

    fn shutdown(&mut self) {
        log_info("Shutting down FramePacer Companion...");
        if let Some(game) = self.active_game.take() {
            if game.initial_cap > 0 && game.current_cap != game.initial_cap {
                log_info(format!(
                    "Restoring initial cap {} FPS for {}",
                    game.initial_cap, game.process_name
                ));
                let _ = self.ipc.set_target_fps(game.initial_cap);
            }
            let _ = self.ipc.set_limiter_enabled(game.initial_limiter_enabled);
        }
        self.ipc.disconnect();
        if let Some(mut etw) = self.etw.take() {
            etw.stop();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(_single_instance) = framepacer_the_freak::tray::try_acquire_single_instance(
        framepacer_the_freak::tray::SINGLE_INSTANCE_MUTEX,
    ) else {
        framepacer_the_freak::tray::notify_existing_instance();
        return Ok(());
    };

    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    let config_dir = exe_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let data_dir = config_dir.join("data");
    init_logger(data_dir.join("framepacer_companion.log"));

    let data_config = data_dir.join("config.toml");
    let config_path = if data_config.exists() {
        data_config
    } else if config_dir.join("config.toml").exists() {
        config_dir.join("config.toml")
    } else if data_dir.is_dir() {
        data_config
    } else {
        config_dir.join("config.toml")
    };

    log_info(format!(
        "=== FRAMEPACER COMPANION v{} === (elevated={}, config={})",
        env!("CARGO_PKG_VERSION"),
        is_process_elevated(),
        config_path.display()
    ));

    let telemetry = Arc::new(Mutex::new(UiTelemetry::default()));
    let (cmd_tx, cmd_rx) = channel::<UiCommand>();

    let running = Arc::new(AtomicBool::new(true));
    let engine_running = running.clone();
    let engine_telemetry = telemetry.clone();

    // Spawn background pacing engine thread (running at 100ms cadence)
    let engine_thread = std::thread::spawn(move || {
        let mut engine = EngineController::new(config_path, engine_telemetry, cmd_rx);
        log_info("Pacing engine initialized.");

        while engine_running.load(Ordering::Relaxed) {
            engine.tick();
            std::thread::sleep(Duration::from_millis(100));
        }

        engine.shutdown();
        log_info("Pacing engine cleanly stopped.");
    });

    // Run Luxury Cyber GUI on the main thread (blocking until window closed)
    let gui_res = run_gui(telemetry, cmd_tx);

    // Stop background engine
    running.store(false, Ordering::Relaxed);
    let _ = engine_thread.join();

    if let Err(e) = gui_res {
        log_error(format!("GUI error: {}", e));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use framepacer_the_freak::etw::FrameRecorder;

    static ETW_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_controller(name_suffix: &str) -> (EngineController, FramepacerIpc) {
        let name = format!(r"Local\FPMainTest_{}_{}", std::process::id(), name_suffix);
        let server = FramepacerIpc::create_mock_for_test(&name).expect("create mock IPC");
        let mut client = FramepacerIpc::with_name(&name);
        client.connect().expect("connect mock IPC");
        let telemetry = Arc::new(Mutex::new(UiTelemetry::default()));
        let (_tx, rx) = channel();
        let cfg = AppConfig {
            framepacer_log_path: std::env::temp_dir().join("nonexistent_fp_test.log"),
            ..Default::default()
        };
        (EngineController::new_for_test(cfg, client, telemetry, rx), server)
    }

    #[test]
    fn test_get_live_intervals_and_fps_prefer_ipc_over_etw() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, server) = make_controller("prefer_ipc");
        let now = Instant::now();
        let pid = 88101;

        // Populate ETW with 30 FPS (33.33ms), fewer/wrong frames
        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
            let step_30 = 10_000_000 / 30;
            let base = FrameRecorder::current_qpc() - step_30 * 10;
            for i in 0..8 {
                rec.record_present(pid, base + i * step_30);
            }
        }

        // Populate IPC ring with 60 FPS (16.667ms)
        let samples = vec![16.667; 25];
        server.write_mock_frametime_ring(25, &samples);

        let (intervals, src) = ctrl.get_live_intervals(pid, Duration::from_secs(2), now);
        assert_eq!(src, "ipc");
        assert_eq!(intervals.len(), 25);

        let fps = ctrl
            .get_live_fps(pid, Duration::from_secs(2), Duration::ZERO, false, now)
            .expect("IPC FPS should be returned");
        assert!((fps - 60.0).abs() < 1.0, "expected ~60 FPS, got {:.2}", fps);

        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
        }
    }

    #[test]
    fn test_stale_ipc_falls_back_to_etw() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, server) = make_controller("stale_ipc");
        let now = Instant::now();
        let pid = 88102;

        // Seed IPC ring at widx=5 and mark it stale (last_ipc_ft_change > 2s ago)
        server.write_mock_frametime_ring(5, &[16.667; 5]);
        let _ = ctrl.read_ipc_frametime_ring_fresh(pid, 120, now);
        ctrl.last_ipc_ft_change = now - Duration::from_secs(5);

        // Seed recent ETW 90 FPS frames
        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
            let step_90 = 10_000_000 / 90;
            let base = FrameRecorder::current_qpc() - step_90 * 12;
            for i in 0..10 {
                rec.record_present(pid, base + i * step_90);
            }
        }

        let (intervals, src) = ctrl.get_live_intervals(pid, Duration::from_secs(2), now);
        assert_eq!(src, "etw");
        assert!(!intervals.is_empty());

        let fps = ctrl
            .get_live_fps(pid, Duration::from_secs(2), Duration::ZERO, false, now)
            .expect("ETW fallback FPS expected");
        assert!((fps - 90.0).abs() < 10.0, "expected ~90 FPS, got {:.2}", fps);

        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
        }
    }

    #[test]
    fn test_setting_changed_guarded_during_probe_and_resets_to_settling() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, _server) = make_controller("setting_changed");
        let now = Instant::now();
        let pid = 88103;
        ctrl.attach_game("Game.exe".to_string(), pid, 60, true, now);

        // 1. Mid-probe: limiter.setting_changed must NOT overwrite probe state or cap
        if let Some(g) = ctrl.active_game.as_mut() {
            g.current_cap = 65;
            g.state = AutoState::ProbingUp {
                previous_cap: 60,
                probe_cap: 65,
                started_at: now,
                in_drop_state: false,
                reason: "headroom",
            };
        }
        let ev = LogLine {
            timestamp: String::new(),
            level: "INFO".to_string(),
            component: "dll".to_string(),
            writer_pid: None,
            event: "limiter.setting_changed".to_string(),
            fields: vec![
                ("target_fps".to_string(), "120".to_string()),
                ("enabled".to_string(), "true".to_string()),
            ],
        };
        ctrl.apply_log_event(&ev, now);
        let game = ctrl.active_game.as_ref().unwrap();
        assert_eq!(game.current_cap, 65);
        assert!(matches!(game.state, AutoState::ProbingUp { .. }));

        // 2. Normal PacingActive: external setting_changed updates cap and moves to Settling
        ctrl.active_game.as_mut().unwrap().state = AutoState::PacingActive {
            cap_fps: 65,
            stable_since: now,
            in_drop_state: false,
        };
        ctrl.apply_log_event(&ev, now);
        let game = ctrl.active_game.as_ref().unwrap();
        assert_eq!(game.current_cap, 120);
        assert!(matches!(
            game.state,
            AutoState::Settling { cap_fps: 120, .. }
        ));
    }

    #[test]
    fn test_background_pause_restores_probe_cap() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, mut server) = make_controller("bg_pause");
        let now = Instant::now();
        let pid = 88104;
        server.set_target_fps(65).unwrap();
        ctrl.attach_game("Game.exe".to_string(), pid, 65, true, now);
        if let Some(g) = ctrl.active_game.as_mut() {
            g.current_cap = 70;
            g.state = AutoState::ProbingUp {
                previous_cap: 65,
                probe_cap: 70,
                started_at: now,
                in_drop_state: false,
                reason: "headroom",
            };
        }

        let paused = ctrl.apply_background_state(true, now);
        assert!(paused);
        let game = ctrl.active_game.as_ref().unwrap();
        assert!(game.is_backgrounded);
        assert_eq!(game.current_cap, 65);
        assert_eq!(server.get_target_fps().unwrap(), 65);
        assert!(matches!(
            game.state,
            AutoState::Settling { cap_fps: 65, .. }
        ));
    }

    #[test]
    fn test_live_intervals_never_fallback_to_etw_while_ipc_is_fresh() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, server) = make_controller("ipc_no_etw_fallback");
        let now = Instant::now();
        let pid = 88105;

        // Seed 25 half-rate ETW presents (e.g. FSR Frame Gen proxy) while IPC ring has 8 fresh samples
        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
            let step_30 = 10_000_000 / 30;
            let base = FrameRecorder::current_qpc() - step_30 * 26;
            for i in 0..26 {
                rec.record_present(pid, base + i * step_30);
            }
        }

        // Write initial 2 frames at widx=2, mark window start, then write 8 new post-settle 60 FPS frames
        server.write_mock_frametime_ring(2, &[16.667; 2]);
        ctrl.mark_ipc_window_start();
        server.write_mock_frametime_ring(10, &[16.667; 10]);

        let (intervals, src) = ctrl.get_live_intervals(pid, Duration::from_secs(2), now);
        assert_eq!(src, "ipc");
        assert_eq!(intervals.len(), 7);

        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
        }
    }

    #[test]
    fn test_stale_pacing_state_log_does_not_rollback_cap_when_ipc_alive() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, _server) = make_controller("stale_pacing_state");
        let now = Instant::now();
        let pid = 88106;
        ctrl.attach_game("MonsterHunterWilds.exe".to_string(), pid, 60, true, now);
        ctrl.active_game.as_mut().unwrap().current_cap = 65;

        let ev = LogLine {
            timestamp: String::new(),
            level: "INFO".to_string(),
            component: "dll64".to_string(),
            writer_pid: None,
            event: "pacing.state".to_string(),
            fields: vec![
                ("target_fps".to_string(), "60.000".to_string()),
                ("enabled".to_string(), "true".to_string()),
                ("mode".to_string(), "frame_gen".to_string()),
                ("fsr_fg".to_string(), "detected".to_string()),
            ],
        };
        ctrl.apply_log_event(&ev, now);
        let game = ctrl.active_game.as_ref().unwrap();
        assert_eq!(game.current_cap, 65);
        assert_eq!(game.fg_mode, "fsr");
    }

    #[test]
    fn test_tick_skips_state_machine_when_ipc_disconnected() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ipc = FramepacerIpc::with_name(format!(r"Local\MissingFPTest_{}", std::process::id()));
        let telemetry = Arc::new(Mutex::new(UiTelemetry::default()));
        let (_tx, rx) = channel();
        let cfg = AppConfig {
            framepacer_log_path: std::env::temp_dir().join("nonexistent_fp_test.log"),
            ..Default::default()
        };
        let mut ctrl = EngineController::new_for_test(cfg, ipc, telemetry.clone(), rx);
        let now = Instant::now();
        let pid = 88107;

        // Seed 30 FPS ETW frames so the analyzer would snap down 100 -> 30 if step_state_machine ran.
        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
            let step_30 = 10_000_000 / 30;
            let base = FrameRecorder::current_qpc() - step_30 * 20;
            for i in 0..16 {
                rec.record_present(pid, base + i * step_30);
            }
        }

        ctrl.active_game = Some(ActiveGame {
            process_name: "Game.exe".to_string(),
            pid,
            attached_at: now - Duration::from_secs(10),
            initial_cap: 100,
            initial_limiter_enabled: true,
            current_cap: 100,
            limiter_enabled: true,
            state: AutoState::PacingActive {
                cap_fps: 100,
                stable_since: now - Duration::from_secs(10),
                in_drop_state: false,
            },
            in_drop_state: false,
            is_backgrounded: false,
            fg_mode: "off",
            fg_off_candidate_since: None,
        });

        ctrl.tick();

        let game = ctrl.active_game.as_ref().unwrap();
        assert_eq!(game.current_cap, 100);
        assert!(matches!(
            game.state,
            AutoState::PacingActive { cap_fps: 100, .. }
        ));
        assert_eq!(telemetry.lock().unwrap().pacing_status, "NO FRAMEPACER");

        if let Ok(mut rec) = get_global_recorder().lock() {
            rec.clear_pid(pid);
        }
    }

    #[test]
    fn test_detach_checked_before_manual_sync_no_bogus_sync() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, mut server) = make_controller("detach_before_sync");
        let now = Instant::now();
        let pid = 88108;

        server.set_target_fps(60).unwrap();
        server.set_limiter_enabled(true).unwrap();
        ctrl.attach_game("Game.exe".to_string(), pid, 60, true, now);
        assert!(ctrl.active_game.is_some());

        // Simulate FramePacer shutting down: cap resets to 49 and DLL attached/PID clear simultaneously.
        server.set_target_fps(49).unwrap();
        server.set_limiter_enabled(false).unwrap();
        ctrl.sync_ipc_connection_and_game(now + Duration::from_secs(2));
        assert!(
            ctrl.active_game.is_none(),
            "Must detach cleanly without treating shutdown cap reset as manual sync"
        );
    }

    #[test]
    fn test_inconclusive_probe_waits_grace_then_reverts_without_blocking_ceiling() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, mut server) = make_controller("inconclusive_probe");
        let now = Instant::now();
        let pid = 88109;
        server.set_target_fps(100).unwrap();
        ctrl.attach_game("Game.exe".to_string(), pid, 100, true, now);

        let started = now - Duration::from_millis(600);
        if let Some(g) = ctrl.active_game.as_mut() {
            g.current_cap = 110;
            g.state = AutoState::ProbingUp {
                previous_cap: 100,
                probe_cap: 110,
                started_at: started,
                in_drop_state: false,
                reason: "headroom",
            };
        }

        // At 600ms (< 500 + 500 grace) with 0 samples: stay in ProbingUp waiting for frames
        ctrl.step_state_machine(now);
        assert!(matches!(
            ctrl.active_game.as_ref().unwrap().state,
            AutoState::ProbingUp { .. }
        ));

        // Past grace (1100ms >= 1000ms) with still 0 samples: revert without blocking ceiling
        ctrl.step_state_machine(started + Duration::from_millis(1100));
        let game = ctrl.active_game.as_ref().unwrap();
        assert_eq!(game.current_cap, 100);
        assert_eq!(server.get_target_fps().unwrap(), 100);
        assert!(matches!(game.state, AutoState::Settling { cap_fps: 100, .. }));
        assert_eq!(ctrl.ceiling.blocked_cap, None);
        assert_eq!(ctrl.ceiling.backoff_secs, 0.0);
    }

    #[test]
    fn test_fg_mode_off_blip_debounced_for_two_seconds() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, _server) = make_controller("fg_debounce");
        let now = Instant::now();
        let pid = 88110;
        ctrl.attach_game("MonsterHunterWilds.exe".to_string(), pid, 90, true, now);

        let ev_dlss = LogLine {
            timestamp: String::new(),
            level: "INFO".to_string(),
            component: "dll64".to_string(),
            writer_pid: None,
            event: "pacing.state".to_string(),
            fields: vec![
                ("mode".to_string(), "reverse".to_string()),
                ("dlss_fg".to_string(), "detected".to_string()),
            ],
        };
        let ev_off = LogLine {
            timestamp: String::new(),
            level: "INFO".to_string(),
            component: "dll64".to_string(),
            writer_pid: None,
            event: "pacing.state".to_string(),
            fields: vec![
                ("mode".to_string(), "normal".to_string()),
                ("dlss_fg".to_string(), "not_detected".to_string()),
            ],
        };

        // Turning FG ON is immediate
        ctrl.apply_log_event(&ev_dlss, now);
        assert_eq!(ctrl.active_game.as_ref().unwrap().fg_mode, "dlss");

        // Transient off blip at +0.5s and +1.5s stays "dlss"
        ctrl.apply_log_event(&ev_off, now + Duration::from_millis(500));
        assert_eq!(ctrl.active_game.as_ref().unwrap().fg_mode, "dlss");
        ctrl.apply_log_event(&ev_off, now + Duration::from_millis(1500));
        assert_eq!(ctrl.active_game.as_ref().unwrap().fg_mode, "dlss");

        // Brief re-detection resets debounce timer
        ctrl.apply_log_event(&ev_dlss, now + Duration::from_millis(1800));
        assert_eq!(
            ctrl.active_game.as_ref().unwrap().fg_off_candidate_since,
            None
        );

        // Sustained off >= 2s flips back to "off"
        ctrl.apply_log_event(&ev_off, now + Duration::from_secs(3));
        assert_eq!(ctrl.active_game.as_ref().unwrap().fg_mode, "dlss");
        ctrl.apply_log_event(&ev_off, now + Duration::from_secs(5));
        assert_eq!(ctrl.active_game.as_ref().unwrap().fg_mode, "off");
    }

    #[test]
    fn test_probe_revert_tightens_block_cap_when_sustained_below_next_step() {
        let _guard = ETW_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut ctrl, mut server) = make_controller("tighten_block_cap");
        let now = Instant::now();
        let pid = 88111;
        server.set_target_fps(60).unwrap();
        ctrl.attach_game("Game.exe".to_string(), pid, 60, true, now);
        ctrl.last_hw_load = HardwareLoad {
            gpu_util_pct: Some(90.0),
            game_gpu_util_pct: Some(90.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };

        // Mark start of probe at widx=5, then write 25 samples at ~62.1 FPS while probing 60 -> 85
        server.write_mock_frametime_ring(5, &[16.667; 5]);
        ctrl.probe_start_widx = 5;
        server.write_mock_frametime_ring(30, &[1000.0 / 62.1; 25]);
        if let Some(g) = ctrl.active_game.as_mut() {
            g.current_cap = 85;
            g.state = AutoState::ProbingUp {
                previous_cap: 60,
                probe_cap: 85,
                started_at: now - Duration::from_millis(700),
                in_drop_state: false,
                reason: "headroom",
            };
        }

        ctrl.step_state_machine(now);
        assert_eq!(ctrl.active_game.as_ref().unwrap().current_cap, 60);
        assert_eq!(
            ctrl.ceiling.blocked_cap,
            Some(65),
            "Must tighten block_cap to 65 when sustained=62.1 < next_step=65"
        );
    }
}
