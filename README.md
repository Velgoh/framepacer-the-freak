# FramePacer Companion

<p align="center">
  <img src="assets/default.gif" width="240" alt="FramePacer Companion" />
</p>

An automatic companion utility in Rust for Steam's **FramePacer**. It monitors live frame pacing alongside Windows GPU and per-thread CPU utilization, continuously adjusting FramePacer's FPS cap via shared-memory IPC without disabling the limiter during normal gameplay.

---

## Requirements

- **OS**: Windows 10 / 11 x64
- **Dependency**: Steam **FramePacer** (`v0.6.0.0`, IPC `v6` protocol; automatic fallback to `v5`) running on the system
- **Privileges**: Administrator elevation (manifested via UAC on `FramePacerCompanion.exe` for kernel ETW session management and FramePacer shared-memory IPC)

---

## Installation & Usage

1. Download and extract `FramePacerCompanion-v0.4.0.zip`.
2. Run `FramePacerCompanion.exe` alongside Steam FramePacer (accept the UAC prompt).
3. Launch your game normally. FramePacer Companion attaches automatically once FramePacer hooks the process.

### Controls & Interface

- **Hover Overlay**: Hover over the window to inspect live telemetry (`IPC` / `ETW` metric source, attached process, pacing status, measured FPS, and GPU %), pause/resume auto pacing, minimize, or close.
- **Global Hotkey**: `Alt+Shift+A` toggles automatic pacing on or off from anywhere.
- **System Tray & Single Instance**: Clicking `X` hides the window to the Windows system tray. Left-click or double-click the tray icon to restore it. Right-clicking opens the tray menu:
  - `Show Window` / `Hide to Tray`
  - `Toggle Auto`
  - `Quit`
  Launching a second copy of `FramePacerCompanion.exe` restores the existing window instead of spawning a duplicate instance.
- **Custom GIF Picker**: Swap the displayed animation using a direct `.gif` URL, a Tenor or Giphy share link, a local file picker, or drag-and-drop. Custom images are saved to `data/assets/custom.gif`, and window proportions and accent colors adapt automatically.

---

## How It Works

### Pacing & Safeguards

1. **Never-Off GPU/CPU Headroom Pacing (`never_off`, default)**:
   - Keeps FramePacer's limiter enabled continuously while stepping or ramping the FPS cap upward whenever the game holds its current cap with spare GPU and single-thread CPU headroom.
   - Uses a median-backed shortfall check and an FPS-scaled minimum sample window to avoid false step-downs from transient frame spikes.
   - Applies wall-aware ramp throttling, guarded ceiling clears (blocked during CPU stalls, `<5%` GPU idle states, and soft locks), and cliff/recent-fail guards on `wakeup_nudge` so the cap does not oscillate against the hardware limit.
   - An optional `pulse` mode is also available in configuration for periodic uncapped sampling.
2. **Cutscene & Software-Lock Detection**:
   - Distinguishes self-capped cutscenes, menus, and in-game FPS locks (low GPU utilization with flat pinned FPS) from real GPU/CPU bottlenecks.
   - Applies guarded upward re-probes during software locks so the cap recovers quickly once gameplay unlocks.
3. **DLSS / FSR / XeSS Frame Generation Support**:
   - Recognizes Frame Generation half-rate/proxy present patterns, debounces brief FG-off blips (`2s`), raises the FG ring sample cap (`90` samples), and avoids false step-downs caused by proxy pacing.
4. **Alt-Tab / Minimized Protection**:
   - Detects when FramePacer marks the target process inactive or the game window is minimized, freezing cap adjustments until focus returns.

### Architecture & FramePacer IPC

```
+-----------------------------------------------------------------------+
|                         FramePacer Companion                          |
|                                                                       |
|  +----------------------+   0x028 / 0x02C   +----------------------+  |
|  |  Engine Controller   | ----------------> | Local\FramepacerIPC  |  |
|  |  (Never-Off / Pulse  |                   |   _v6 (1208B) / _v5  |  |
|  |   State Machine)     | <---------------- |  (Win32 Shared Mem)  |  |
|  +----------------------+  0x038 Ring / PID +----------------------+  |
|        ^          ^                                    |              |
|        |          | Frametimes                         v              |
|  +-----+----+ +---+-------------------+    +-----------------------+  |
|  | Windows  | |     ETW Consumer      |    |      FramePacer       |  |
|  | PDH GPU  | | DXGI (42, 55) & D3D9  |    |   (framepacer.dll)    |  |
|  | & Thread | +-----------------------+    +-----------------------+  |
|  | CPU Mon  |             ^                            |              |
|  +----------+             | Present QPC                v              |
|                    +------+----------------------------+------+       |
|                    |        Game Process (D3D9/11/12)         |       |
|                    +------------------------------------------+       |
+-----------------------------------------------------------------------+
```

Primary shared memory is `Local\FramepacerIPC_v6` (1208 bytes, seqlock at `0x4B4`). If `v6` is unavailable, the companion falls back automatically to `Local\FramepacerIPC_v5` (1256 bytes, seqlock at `0x4DC`).

| Offset | Type | Description |
|---|---|---|
| `0x000` | `u32` | Magic (`0x43504946`, `"FIPC"`) |
| `0x004` | `u32` | Protocol version (`6` or `5`) |
| `0x008` | `u32` | Section size (`1208` for `v6`, `1256` for `v5`) |
| `0x00C` | `u32` | FramePacer owner PID |
| `0x020` | `u32` | IPC active flag (`1` = active, `2` / `0xDEAD` = closed) |
| `0x028` | `u32` | Target FPS in millihertz (`fps * 1000`) |
| `0x02C` | `u32` | Limiter enabled flag (`1` = ON, `0` = OFF) |
| `0x030` | `u32` | Frametime ring write index |
| `0x034` | `u32` | Target process active state (`2` = inactive) |
| `0x038` | `f64[120]` | Live frametime ring buffer (ms), guarded by seqlock |
| `0x408` | `u32` | In-game DLL attached flag |
| `0x40C` | `u32` | Probe/state enum (not a PID) |
| `0x420` | `u32` | Attached game PID |
| `0x4B4` / `0x4DC` | `u32` | Seqlock counter (`v6` / `v5`) |

### Telemetry Sources

- **Frametimes**: Prefers FramePacer's `0x038` IPC frametime ring when sufficient post-settle samples exist, falling back to ETW (`DXGI` events `42`/`55` and `D3D9` event `1`).
- **GPU Utilization**: Vendor-agnostic Windows PDH `\GPU Engine(*)\Utilization Percentage` across `3d`, `graphics*`, and `compute*` engines on the game's active GPU LUID, with brief-blip tolerance and automatic query recovery.
- **CPU Utilization**: Per-thread CPU saturation via `ToolHelp` + `GetThreadTimes` to detect single-thread bottlenecks even when aggregate CPU usage appears low.

---

## Configuration (`data/config.toml`)

```toml
pacing_mode = "never_off"           # "never_off" or "pulse"
target_gpu_util_pct = 88.0          # Target GPU % used for headroom jump sizing
hold_gpu_util_pct = 88.0            # Above this %, avoid speculative upward probes
scale_up_gpu_util_pct = 80.0        # Below this %, scale up toward target GPU load
max_cpu_thread_util_pct = 85.0      # Peak single-thread CPU % limit
probe_verify_ms = 500               # Upward probe verification window (ms)
wakeup_nudge_interval_secs = 45.0   # Hold-zone nudge interval
min_fps = 30
max_fps = 200
step_fps = 5
stable_recheck_interval_secs = 30.0 # Pulse mode only
measure_duration_secs = 1.0         # Pulse mode only
drop_recheck_interval_secs = 4.0    # Pulse mode only
spike_tolerance_ms = 2.0
late_frame_threshold_ratio = 0.05
drop_detection_fps = 15
framepacer_log_path = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\framepacer\\framepacer.log"
exclude_processes = []
auto_enabled_at_startup = true
```

If Steam/FramePacer is installed outside the default path, `framepacer.log` is also auto-detected from `framepacer.exe`'s directory via the IPC owner PID (`0x00C`).

---

## Logs & Troubleshooting

Runtime logs are written to `data/framepacer_companion.log` (automatically rotated at 2 MB on startup). When diagnosing pacing issues, collect both `data/framepacer_companion.log` and FramePacer's `framepacer.log`.

Key log tags:
- `[CONFIG]` startup settings, elevation status, ETW/PDH initialization, and IPC connection details
- `[ATTACH]` / `[DETACH]` / `[BACKGROUND]` / `[FOREGROUND]` process lifecycle and focus transitions
- `[SCALE UP]` / `[PROBE PASS]` / `[PROBE REVERT]` / `[STEP]` / `[CUTSCENE]` / `[SNAP]` pacing decisions with measured FPS, sample count, metric source (`ipc` / `etw`), GPU %, and peak CPU thread %
- `[STATUS]` periodic heartbeat summaries while a game is attached

---

## Build from Source

### Prerequisites
- Windows 10 / 11 x64
- Rust toolchain (edition 2024 / `rustc 1.85+`)

### Commands
```powershell
cargo test
cargo clippy --all-targets -- -D warnings
powershell -ExecutionPolicy Bypass -File scripts\package.ps1
```

Packaged output is written to `dist/` containing `FramePacerCompanion.exe`, `data/config.toml`, and `FramePacerCompanion-v0.4.0.zip`.

---

## Support

Glory to mankind.
