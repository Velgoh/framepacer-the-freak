# Changelog

All notable changes to FramePacer Companion are documented in this file.

## v0.4.0

### IPC
- Verified FramePacer `v0.6.0.0` uses `Local\FramepacerIPC_v6` (1208 bytes, seqlock `0x4B4`, attached game PID `0x420`) with automatic fallback to `Local\FramepacerIPC_v5` (1256 bytes, seqlock `0x4DC`).
- Renamed offset `0x40C` from `OFFSET_GAME_PID` to `OFFSET_PROBE_STATE` to reflect its actual role as a probe/state enum.

### Pacing & Analyzer
- Reduced false step-downs and cap oscillation (observed across Monster Hunter Wilds, Library of Ruina, Path of Exile, and Hatsune Miku: Project DIVA Mega Mix+) with median-backed shortfall checks and an FPS-scaled minimum sample window.
- Tightened cutscene hitch detection (`10/15` + median `<= 35` FPS) and added idle-hardware engine-cap soft-lock detection.
- Guarded ceiling clears so they are blocked during CPU stalls, `<5%` GPU idle states, and soft locks.
- Added wall-aware ramp throttling and cliff/recent-fail guards on `wakeup_nudge`.
- Checked detach / PID switches before `[MANUAL SYNC]`, added `+500ms` grace for inconclusive probes without blocking the ceiling, tightened `block_cap` when sustained FPS is below the next step, debounced Frame Generation off blips (`2s`), and raised the FG ring sample cap to `90`.

### System Tray & Lifecycle
- Switched the tray helper to a hidden top-level `WS_EX_TOOLWINDOW` for reliable `FindWindowW` / `TaskbarCreated` handling with UIPI message filtering.
- Used direct Win32 `ShowWindow` / `SetForegroundWindow` for single-instance restore and added `SW_SHOWNOACTIVATE` + `WM_CLOSE` wakeup for clean hidden tray exit.

### Packaging & Docs
- Derived release zip version dynamically from `Cargo.toml` in `scripts/package.ps1` and excluded `window.json` from distributable archives.
- Switched runtime startup version banner to `env!("CARGO_PKG_VERSION")`.
- Expanded `README.md`, added `CHANGELOG.md` and `.github/ISSUE_TEMPLATE/bug_report.md`, and hardened `.gitignore` against runtime artifacts.
- Serialized ETW integration tests via `ETW_TEST_LOCK`.

## v0.3.1

- Preferred FramePacer's direct IPC frametime ring over noisy ETW samples by fixing sample-count comparisons against the 120-frame ring cap.
- Replaced fixed 3-frame / 5% late-frame step-down triggers with FPS-scaled consecutive late streaks (~120 ms, 5–20 frames), `>= 8%` floor, and `>= 20`-sample minimum for subtle drops.
- Restricted cutscene drop classification to `<= 65` FPS, cleared `in_drop_state` once scaling past 65 FPS, and retried near-pass cutscene probe exits after `4s` instead of a `15s` hardware-limit penalty.
- Aligned `wakeup_nudge` guards with `hold_gpu_util_pct` and `max_cpu_thread_util_pct`.

## v0.3.0

- Introduced Never-Off headroom-guided pacing using Windows PDH GPU engine utilization and per-thread CPU load.
- Added cutscene and software-lock detection with step-down cooldowns.
- Combined IPC frametime ring and ETW telemetry with Alt-Tab/minimized protection.
- Added custom GIF picker (URL, share link, local file, drag-and-drop) and portable borderless UI.
