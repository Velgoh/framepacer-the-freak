use crate::config::AppConfig;
use crate::telemetry::HardwareLoad;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingAction {
    /// Keep current cap, pacing is smooth and flat.
    KeepCap,
    /// Stepping down by step_fps (e.g. 5) because of sustained late frames.
    StepDown { from_fps: u32, to_fps: u32 },
    /// Jumping directly to target_fps (e.g. 30 in cutscenes).
    JumpTo { from_fps: u32, to_fps: u32 },
    /// Disengage limiter briefly (for 1.0s) to measure native uncapped FPS (pulse mode).
    MeasureNative,
    /// Step or ramp upward while keeping the limiter engaged (never-off mode).
    ScaleUp {
        from_fps: u32,
        to_fps: u32,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoState {
    /// Waiting for game or disabled.
    Idle,
    /// Measuring native uncapped FPS for measure_duration_secs (limiter disengaged, pulse mode).
    MeasuringNative {
        started_at: Instant,
        previous_cap: u32,
    },
    /// Actively pacing at current cap (limiter engaged).
    PacingActive {
        cap_fps: u32,
        stable_since: Instant,
        in_drop_state: bool,
    },
    /// Testing a higher cap with the limiter still engaged (never-off mode).
    ProbingUp {
        previous_cap: u32,
        probe_cap: u32,
        started_at: Instant,
        in_drop_state: bool,
        reason: &'static str,
    },
    /// Cooldown period right after changing cap to allow frame pacing to settle.
    Settling {
        cap_fps: u32,
        settle_until: Instant,
        in_drop_state: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeEvaluation {
    pub passed: bool,
    pub sustained_fps: f64,
    pub is_software_lock: bool,
    pub late_ratio: f64,
    pub max_consecutive_late: usize,
    pub max_ms: f64,
}

/// Tracks failed upward probes (e.g. in-game cap / VSync / engine limit) with adaptive backoff.
#[derive(Debug, Clone, Default)]
pub struct CeilingTracker {
    pub blocked_cap: Option<u32>,
    pub backoff_secs: f64,
    pub blocked_until: Option<Instant>,
    pub blocked_since: Option<Instant>,
    pub load_drop_since: Option<Instant>,
    pub baseline_gpu_pct: Option<f64>,
    pub consecutive_up_passes: u32,
    pub session_high_cap: u32,
    pub soft_lock_cap: Option<u32>,
    pub recent_failed_cap: Option<u32>,
    pub recent_failed_backoff: f64,
    pub cpu_bound: bool,
}

impl CeilingTracker {
    fn clear_active_block(&mut self) {
        self.blocked_cap = None;
        self.blocked_until = None;
        self.blocked_since = None;
        self.load_drop_since = None;
        self.backoff_secs = 0.0;
        self.baseline_gpu_pct = None;
    }

    pub fn note_achieved_cap(&mut self, cap_fps: u32) {
        self.session_high_cap = self.session_high_cap.max(cap_fps);
        if self.blocked_cap.is_some_and(|b| cap_fps >= b) {
            self.clear_active_block();
        }
        if self.recent_failed_cap.is_some_and(|c| cap_fps >= c) {
            self.recent_failed_cap = None;
            self.recent_failed_backoff = 0.0;
            self.cpu_bound = false;
        }
    }

    pub fn is_soft_locked_at(&self, current_cap: u32) -> bool {
        self.soft_lock_cap == Some(current_cap)
    }

    pub fn record_software_lock(
        &mut self,
        locked_cap: u32,
        next_step_cap: u32,
        is_temporary: bool,
        gpu_pct: Option<f64>,
        now: Instant,
    ) {
        self.backoff_secs = if is_temporary {
            4.0
        } else if self.soft_lock_cap != Some(locked_cap) || self.backoff_secs < 10.0 {
            10.0
        } else {
            (self.backoff_secs + 5.0).min(20.0)
        };
        self.soft_lock_cap = Some(locked_cap);
        self.blocked_cap = Some(next_step_cap);
        self.blocked_until = Some(now + Duration::from_secs_f64(self.backoff_secs));
        self.blocked_since = Some(now);
        self.load_drop_since = None;
        self.baseline_gpu_pct = gpu_pct;
        self.consecutive_up_passes = 0;
    }

    pub fn record_failure(
        &mut self,
        failed_cap: u32,
        previous_cap: u32,
        gpu_pct: Option<f64>,
        cpu_pct: Option<f64>,
        max_cpu_pct: f64,
        now: Instant,
    ) {
        self.soft_lock_cap = None;
        let prev_backoff = if self.backoff_secs >= 15.0 {
            self.backoff_secs
        } else if self.recent_failed_cap.is_some_and(|c| failed_cap >= c)
            && self.recent_failed_backoff >= 15.0
        {
            self.recent_failed_backoff
        } else {
            0.0
        };
        self.backoff_secs = if prev_backoff >= 15.0 {
            (prev_backoff * 2.0).min(120.0)
        } else {
            15.0
        };
        self.recent_failed_cap = Some(
            self.recent_failed_cap
                .map_or(failed_cap, |c| c.min(failed_cap)),
        );
        self.recent_failed_backoff = self.backoff_secs;
        self.cpu_bound = cpu_pct.is_some_and(|c| c >= max_cpu_pct);
        self.blocked_cap = Some(failed_cap);
        self.blocked_until = Some(now + Duration::from_secs_f64(self.backoff_secs));
        self.blocked_since = Some(now);
        self.load_drop_since = None;
        self.baseline_gpu_pct = gpu_pct.map(|g| {
            if failed_cap > 0 && previous_cap > 0 {
                (g * (previous_cap as f64 / failed_cap as f64)).min(g)
            } else {
                g
            }
        });
        self.consecutive_up_passes = 0;
    }

    pub fn record_success(&mut self, achieved_cap: u32) {
        self.consecutive_up_passes = self.consecutive_up_passes.saturating_add(1);
        if self.soft_lock_cap.is_some_and(|s| achieved_cap > s) {
            self.soft_lock_cap = None;
        }
        if self.blocked_cap.is_some_and(|b| achieved_cap >= b) {
            self.recent_failed_cap = self.blocked_cap;
            self.recent_failed_backoff = self.backoff_secs;
            self.clear_active_block();
        }
    }

    pub fn record_step_down_ceiling(
        &mut self,
        failed_cap: u32,
        new_cap: u32,
        gpu_pct: Option<f64>,
        cpu_pct: Option<f64>,
        max_cpu_pct: f64,
        now: Instant,
    ) {
        self.soft_lock_cap = None;
        self.consecutive_up_passes = 0;
        let recent_active = self.blocked_until.is_some_and(|u| now < u)
            || self
                .blocked_since
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(30));
        let existing_backoff = self.backoff_secs.max(self.recent_failed_backoff);
        self.backoff_secs = if (self.blocked_cap == Some(failed_cap) && self.backoff_secs >= 15.0)
            || (self.recent_failed_cap.is_some_and(|c| failed_cap >= c)
                && self.recent_failed_backoff >= 15.0)
        {
            (existing_backoff * 2.0).min(120.0)
        } else if recent_active && existing_backoff >= 15.0 {
            existing_backoff
        } else {
            15.0
        };
        self.recent_failed_cap = Some(
            self.recent_failed_cap
                .map_or(failed_cap, |c| c.min(failed_cap)),
        );
        self.recent_failed_backoff = self.backoff_secs;
        self.cpu_bound = cpu_pct.is_some_and(|c| c >= max_cpu_pct);
        self.blocked_cap = Some(failed_cap);
        self.blocked_until = Some(now + Duration::from_secs_f64(self.backoff_secs));
        self.blocked_since = Some(now);
        self.load_drop_since = None;
        self.baseline_gpu_pct = gpu_pct.map(|g| {
            if failed_cap > 0 {
                (g * (new_cap as f64 / failed_cap as f64)).min(g)
            } else {
                g
            }
        });
    }

    pub fn on_step_down(&mut self, new_cap: u32) {
        self.consecutive_up_passes = 0;
        if self.soft_lock_cap.is_some_and(|s| new_cap < s) {
            self.soft_lock_cap = None;
        }
        if self.blocked_cap.is_some_and(|b| new_cap + 5 < b) {
            self.clear_active_block();
            self.cpu_bound = false;
            self.recent_failed_cap = None;
            self.recent_failed_backoff = 0.0;
        }
    }

    pub fn maybe_clear_on_load_drop(
        &mut self,
        gpu_pct: Option<f64>,
        cpu_pct: Option<f64>,
        max_cpu_pct: f64,
        now: Instant,
    ) -> Option<u32> {
        if self.blocked_cap.is_none()
            || self.soft_lock_cap.is_some()
            || self
                .blocked_since
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(3))
            || gpu_pct.is_some_and(|g| g < 5.0)
            || cpu_pct.is_some_and(|c| c >= max_cpu_pct - 5.0)
        {
            self.load_drop_since = None;
            return None;
        }

        let cpu_ok = !self.cpu_bound || cpu_pct.is_some_and(|c| c < max_cpu_pct - 10.0);
        let gpu_dropped = self
            .baseline_gpu_pct
            .zip(gpu_pct)
            .is_some_and(|(base, cur)| (base - cur) >= 15.0);

        if cpu_ok && gpu_dropped {
            let since = *self.load_drop_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(2) {
                let cleared = self.blocked_cap;
                self.soft_lock_cap = None;
                self.blocked_cap = None;
                self.blocked_until = None;
                self.blocked_since = None;
                self.load_drop_since = None;
                self.backoff_secs = 0.0;
                self.baseline_gpu_pct = None;
                self.cpu_bound = false;
                self.recent_failed_cap = None;
                self.recent_failed_backoff = 0.0;
                return cleared;
            }
        } else {
            self.load_drop_since = None;
        }
        None
    }

    pub fn is_blocked(&self, target_cap: u32, now: Instant) -> bool {
        self.blocked_cap.is_some_and(|b| target_cap >= b)
            && self.blocked_until.is_some_and(|u| now < u)
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Late-frame statistics relative to a target FPS cap and tolerance config.
#[derive(Debug, Clone, Copy)]
pub struct LateFrameStats {
    pub late_count: usize,
    pub late_ratio: f64,
    pub max_consecutive_late: usize,
    pub max_ms: f64,
}

/// Computes median FPS from frame intervals (ms), immune to short hitch tails.
pub fn median_fps(intervals: &[f64]) -> Option<f64> {
    if intervals.len() < 3 {
        return None;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    let med_ms = if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    };
    if med_ms > 0.0 {
        Some(1000.0 / med_ms)
    } else {
        None
    }
}

/// Computes trimmed-mean FPS (discarding 5% top/bottom outliers when `len >= 10`).
pub fn trimmed_mean_fps(intervals: &[f64]) -> Option<f64> {
    if intervals.len() < 3 {
        return None;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let slice = if sorted.len() >= 10 {
        let trim = ((sorted.len() as f64) * 0.05).floor().max(1.0) as usize;
        if trim * 2 < sorted.len() {
            &sorted[trim..sorted.len() - trim]
        } else {
            &sorted[..]
        }
    } else {
        &sorted[..]
    };
    if slice.is_empty() {
        return None;
    }
    let sum: f64 = slice.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    Some(1000.0 / (sum / slice.len() as f64))
}

/// Computes dynamic late-frame tolerance, count, ratio, and max consecutive late streak.
pub fn compute_late_frame_stats(
    cap_fps: u32,
    intervals: &[f64],
    config: &AppConfig,
) -> LateFrameStats {
    let nominal_ms = 1000.0 / (cap_fps.max(1) as f64);
    let step_down_fps = cap_fps.saturating_sub(config.step_fps).max(config.min_fps);
    let step_delta_ms = (1000.0 / (step_down_fps.max(1) as f64)) - nominal_ms;
    let dynamic_tolerance = if step_delta_ms > 0.0 {
        (step_delta_ms * 0.45).clamp(0.4, config.spike_tolerance_ms)
    } else {
        config.spike_tolerance_ms.clamp(0.4, 1.0)
    };
    let late_threshold_ms = nominal_ms + dynamic_tolerance;

    let mut late_count = 0usize;
    let mut consecutive_late = 0usize;
    let mut max_consecutive_late = 0usize;
    let mut max_ms = 0.0_f64;
    for &dt in intervals {
        max_ms = max_ms.max(dt);
        if dt > late_threshold_ms {
            late_count += 1;
            consecutive_late += 1;
            max_consecutive_late = max_consecutive_late.max(consecutive_late);
        } else {
            consecutive_late = 0;
        }
    }
    let late_ratio = if intervals.is_empty() {
        0.0
    } else {
        (late_count as f64) / (intervals.len() as f64)
    };

    LateFrameStats {
        late_count,
        late_ratio,
        max_consecutive_late,
        max_ms,
    }
}

#[derive(Debug)]
pub struct PacingAnalyzer {
    pub config: AppConfig,
}

impl PacingAnalyzer {
    pub fn new(config: AppConfig) -> Self {
        Self { config }
    }

    fn evaluate_downward_and_stats(
        &self,
        current_cap: u32,
        intervals: &[f64],
    ) -> Result<(f64, bool, bool), PacingAction> {
        if intervals.len() < 5 {
            return Err(PacingAction::KeepCap);
        }

        // 1. Instant Cutscene Drop Detection: inspect recent cadence tail
        let recent_count = intervals.len().min(15);
        let recent_slice = &intervals[intervals.len() - recent_count..];
        let recent_avg_ms = recent_slice.iter().sum::<f64>() / (recent_slice.len() as f64).max(1.0);
        let recent_fps = if recent_avg_ms > 0.0 {
            1000.0 / recent_avg_ms
        } else {
            current_cap as f64
        };
        let recent_late_frames = recent_slice.iter().filter(|&&dt| dt >= 28.0).count();
        let recent_median_fps = median_fps(recent_slice).unwrap_or(recent_fps);

        if recent_count >= 8
            && recent_fps <= 35.0
            && recent_median_fps <= 35.0
            && recent_late_frames * 3 >= recent_count * 2
            && current_cap >= (30 + self.config.step_fps)
            && (current_cap as f64 - recent_fps) >= (self.config.drop_detection_fps as f64)
        {
            return Err(PacingAction::JumpTo {
                from_fps: current_cap,
                to_fps: 30,
            });
        }

        // 2. Compute dynamic late threshold scaled to the step delta & trimmed FPS
        let late_stats = compute_late_frame_stats(current_cap, intervals, &self.config);
        let late_count = late_stats.late_count;
        let late_ratio = late_stats.late_ratio;
        let max_consecutive_late = late_stats.max_consecutive_late;
        let min_late_streak = ((current_cap as f64) * 0.12).round().clamp(5.0, 20.0) as usize;
        let effective_late_ratio = self.config.late_frame_threshold_ratio.max(0.08);
        let is_isolated_spike =
            max_consecutive_late < min_late_streak.min(4) && late_ratio < effective_late_ratio;

        let sustained_fps = trimmed_mean_fps(intervals).unwrap_or(current_cap as f64);
        let med_fps = median_fps(intervals).unwrap_or(sustained_fps);

        // 3. Evaluate downward pressure
        let shortfall_margin = ((current_cap as f64) * 0.02).clamp(1.5, 3.0);
        let has_sustained_shortfall = sustained_fps < (current_cap as f64 - shortfall_margin)
            && med_fps < (current_cap as f64 - shortfall_margin);
        let has_sustained_late_frames = !is_isolated_spike
            && (max_consecutive_late >= min_late_streak
                || (late_ratio > effective_late_ratio
                    && (max_consecutive_late >= 3 || late_ratio >= 0.20)));

        if has_sustained_shortfall || has_sustained_late_frames {
            if intervals.len() >= 10
                && (late_ratio >= 0.40 || max_consecutive_late >= 4)
                && (current_cap as f64 - sustained_fps) >= (self.config.drop_detection_fps as f64)
            {
                let mut target = self.config.clamp_and_round_fps(sustained_fps);
                if sustained_fps <= 35.0 {
                    target = 30;
                }
                if target < current_cap {
                    return Err(PacingAction::JumpTo {
                        from_fps: current_cap,
                        to_fps: target.max(self.config.min_fps),
                    });
                }
            }

            let min_samples_for_mild_step = ((current_cap as usize) / 2).clamp(20, 60);
            let enough_samples_for_step = intervals.len() >= min_samples_for_mild_step
                || (intervals.len() >= 10
                    && med_fps < (current_cap as f64 - 3.0)
                    && (late_ratio >= 0.40 || max_consecutive_late >= 4));
            if enough_samples_for_step && current_cap > self.config.min_fps {
                let target = current_cap
                    .saturating_sub(self.config.step_fps)
                    .max(self.config.min_fps);
                if target < current_cap {
                    return Err(PacingAction::StepDown {
                        from_fps: current_cap,
                        to_fps: target,
                    });
                }
            }
        }

        let is_pacing_smooth = late_count == 0 || (is_isolated_spike && late_ratio < 0.03);
        let is_achieving_cap = sustained_fps >= (current_cap as f64 - 0.75);
        Ok((sustained_fps, is_pacing_smooth, is_achieving_cap))
    }

    /// Evaluates a window of frame intervals (in ms) against the current cap (Pulse mode).
    pub fn evaluate_intervals(
        &self,
        current_cap: u32,
        intervals: &[f64],
        now: Instant,
        stable_since: Instant,
        in_drop_state: bool,
    ) -> PacingAction {
        let (_sustained_fps, is_pacing_smooth, is_achieving_cap) =
            match self.evaluate_downward_and_stats(current_cap, intervals) {
                Ok(stats) => stats,
                Err(action) => return action,
            };

        if !in_drop_state && current_cap >= self.config.max_fps {
            return PacingAction::KeepCap;
        }

        let benchmark_interval = if in_drop_state {
            Duration::from_secs_f64(self.config.drop_recheck_interval_secs)
        } else {
            Duration::from_secs_f64(self.config.stable_recheck_interval_secs)
        };

        if is_pacing_smooth
            && is_achieving_cap
            && now.duration_since(stable_since) >= benchmark_interval
        {
            return PacingAction::MeasureNative;
        }

        PacingAction::KeepCap
    }

    /// Computes simple average FPS across `intervals` (ms) for diagnostic logging.
    pub fn summarize_intervals(intervals: &[f64]) -> Option<f64> {
        if intervals.is_empty() {
            return None;
        }
        let sum: f64 = intervals.iter().sum();
        if sum > 0.0 {
            Some((intervals.len() as f64) * 1000.0 / sum)
        } else {
            None
        }
    }

    /// Returns true if the current cap is smoothly achieved in Never-Off mode.
    pub fn is_cap_achieved(&self, current_cap: u32, intervals: &[f64]) -> bool {
        matches!(
            self.evaluate_downward_and_stats(current_cap, intervals),
            Ok((_, true, true))
        )
    }

    /// Evaluates whether a Never-Off upward probe (`probe_cap`) succeeded cleanly,
    /// and classifies failures into software/external locks vs hardware/engine limits.
    pub fn evaluate_probe_detailed(
        &self,
        previous_cap: u32,
        probe_cap: u32,
        intervals: &[f64],
        hw: &HardwareLoad,
    ) -> ProbeEvaluation {
        if intervals.len() < 5 {
            return ProbeEvaluation {
                passed: false,
                sustained_fps: 0.0,
                is_software_lock: false,
                late_ratio: 0.0,
                max_consecutive_late: 0,
                max_ms: 0.0,
            };
        }

        let late_stats = compute_late_frame_stats(probe_cap, intervals, &self.config);
        let sustained_fps = trimmed_mean_fps(intervals).unwrap_or(0.0);
        let gpu_limit = if probe_cap <= 35 {
            92.0
        } else {
            self.config.hold_gpu_util_pct
        };
        let hw_ok = hw.gpu_util_pct.is_none_or(|g| g < gpu_limit)
            && hw
                .max_cpu_thread_pct
                .is_none_or(|c| c < self.config.max_cpu_thread_util_pct);

        let passed = sustained_fps >= (probe_cap as f64 - 1.5)
            && late_stats.late_ratio <= 0.08
            && late_stats.max_consecutive_late <= 2
            && hw_ok;

        if passed {
            return ProbeEvaluation {
                passed: true,
                sustained_fps,
                is_software_lock: false,
                late_ratio: late_stats.late_ratio,
                max_consecutive_late: late_stats.max_consecutive_late,
                max_ms: late_stats.max_ms,
            };
        }

        let is_software_lock = if previous_cap > 0 {
            let prev_late_ratio =
                compute_late_frame_stats(previous_cap, intervals, &self.config).late_ratio;

            let pinned_at_prev = sustained_fps >= (previous_cap as f64 - 1.5)
                && sustained_fps <= (previous_cap as f64 + 1.0);
            let smooth_at_prev = prev_late_ratio <= 0.15;
            let hw_not_pegged = hw
                .gpu_util_pct
                .is_none_or(|g| g < self.config.hold_gpu_util_pct)
                && hw
                    .max_cpu_thread_pct
                    .is_none_or(|c| c < self.config.max_cpu_thread_util_pct);

            let step = self.config.step_fps.max(1);
            let below_next_step = sustained_fps >= (previous_cap as f64 - 1.5)
                && sustained_fps < ((previous_cap + step) as f64 - 0.5);
            let clearly_idle_hw = hw.gpu_util_pct.is_some_and(|g| g < 60.0)
                && hw.max_cpu_thread_pct.is_some_and(|c| c < 60.0);

            (pinned_at_prev && smooth_at_prev && hw_not_pegged)
                || (below_next_step && smooth_at_prev && clearly_idle_hw)
        } else {
            false
        };

        ProbeEvaluation {
            passed: false,
            sustained_fps,
            is_software_lock,
            late_ratio: late_stats.late_ratio,
            max_consecutive_late: late_stats.max_consecutive_late,
            max_ms: late_stats.max_ms,
        }
    }

    /// Evaluates whether a Never-Off upward probe (`probe_cap`) succeeded cleanly.
    pub fn evaluate_probe_result(&self, probe_cap: u32, intervals: &[f64]) -> bool {
        self.evaluate_probe_detailed(0, probe_cap, intervals, &HardwareLoad::default())
            .passed
    }

    /// Evaluates Never-Off headroom-guided pacing with zero limiter-off pulses.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_never_off(
        &self,
        current_cap: u32,
        intervals: &[f64],
        hw: &HardwareLoad,
        ceiling: &CeilingTracker,
        now: Instant,
        stable_since: Instant,
        in_drop_state: bool,
    ) -> PacingAction {
        let (_sustained_fps, is_pacing_smooth, is_achieving_cap) =
            match self.evaluate_downward_and_stats(current_cap, intervals) {
                Ok(stats) => stats,
                Err(action) => return action,
            };

        if current_cap >= self.config.max_fps || !is_pacing_smooth || !is_achieving_cap {
            return PacingAction::KeepCap;
        }

        let step = self.config.step_fps.max(1);
        let elapsed = now.duration_since(stable_since);

        // 1. Generalized invisible cutscene recovery probe for ANY drop tier (30, 48, 60, ...)
        let drop_gpu_limit = if current_cap <= 35 {
            92.0
        } else {
            self.config.hold_gpu_util_pct
        };
        let hw_has_headroom_for_drop = hw.gpu_util_pct.is_none_or(|g| g < drop_gpu_limit)
            && hw
                .max_cpu_thread_pct
                .is_none_or(|c| c < self.config.max_cpu_thread_util_pct);
        if in_drop_state && hw_has_headroom_for_drop {
            let probe_wait = if current_cap <= 35 {
                Duration::from_secs_f64(2.5)
            } else {
                Duration::from_secs_f64(3.0)
            };
            if elapsed >= probe_wait {
                let target = (current_cap + step).min(self.config.max_fps);
                if target > current_cap && !ceiling.is_blocked(target, now) {
                    return PacingAction::ScaleUp {
                        from_fps: current_cap,
                        to_fps: target,
                        reason: "cutscene_probe",
                    };
                }
            }
            return PacingAction::KeepCap;
        }

        // 2. Soft-lock invisible +step re-probe (never attempt large headroom jumps here)
        if ceiling.is_soft_locked_at(current_cap) {
            let target = (current_cap + step).min(self.config.max_fps);
            let hw_ok = hw
                .gpu_util_pct
                .is_none_or(|g| g < self.config.hold_gpu_util_pct)
                && hw
                    .max_cpu_thread_pct
                    .is_none_or(|c| c < self.config.max_cpu_thread_util_pct);
            if hw_ok
                && target > current_cap
                && elapsed >= Duration::from_secs(1)
                && !ceiling.is_blocked(target, now)
            {
                return PacingAction::ScaleUp {
                    from_fps: current_cap,
                    to_fps: target,
                    reason: "soft_lock_probe",
                };
            }
            return PacingAction::KeepCap;
        }

        // 3. Hardware headroom-guided scale-up when GPU PDH telemetry is available
        if let Some(gpu_pct) = hw.gpu_util_pct {
            let cpu_pct = hw.max_cpu_thread_pct.unwrap_or(0.0);
            let bottleneck = gpu_pct.max(cpu_pct);
            let required_stable = if ceiling.consecutive_up_passes > 0 && bottleneck < 60.0 {
                Duration::from_millis(800)
            } else if bottleneck >= 72.0 {
                Duration::from_secs(4)
            } else {
                Duration::from_secs(2)
            };

            let scale_up_cpu_pct = (self.config.max_cpu_thread_util_pct - 5.0).max(50.0);
            let next_step_ratio = ((current_cap + step) as f64) / (current_cap.max(1) as f64);
            let headroom_fits_step = gpu_pct * next_step_ratio < self.config.hold_gpu_util_pct
                && cpu_pct * next_step_ratio < self.config.max_cpu_thread_util_pct;
            if gpu_pct < self.config.scale_up_gpu_util_pct
                && cpu_pct < scale_up_cpu_pct
                && headroom_fits_step
                && elapsed >= required_stable
            {
                let target_pct = ((self.config.scale_up_gpu_util_pct
                    + self.config.hold_gpu_util_pct)
                    * 0.5)
                    .min(self.config.target_gpu_util_pct);
                let est = (current_cap as f64) * (target_pct / bottleneck.max(20.0));
                let raw_delta = (est - current_cap as f64) * 0.65;
                let step_f = step as f64;
                let near_recent_wall = ceiling
                    .recent_failed_cap
                    .is_some_and(|c| c <= current_cap.saturating_add(25));
                let max_delta = if bottleneck >= 72.0 {
                    step
                } else if near_recent_wall || bottleneck >= 65.0 {
                    step * 2
                } else {
                    25
                };
                let delta = (((raw_delta / step_f).floor() * step_f) as u32).clamp(step, max_delta);
                let mut target = (current_cap + delta).min(self.config.max_fps);

                if ceiling.is_blocked(target, now) {
                    if let Some(blocked) = ceiling.blocked_cap {
                        let clamped = blocked.saturating_sub(step);
                        target = ((clamped / step) * step).min(self.config.max_fps);
                    }
                    if target <= current_cap || ceiling.is_blocked(target, now) {
                        return PacingAction::KeepCap;
                    }
                }

                if target > current_cap {
                    return PacingAction::ScaleUp {
                        from_fps: current_cap,
                        to_fps: target,
                        reason: "headroom",
                    };
                }
                return PacingAction::KeepCap;
            }

            // Hold zone (near target) or fast recovery / laptop downclocking wake-up nudge
            let nudge_target = (current_cap + step).min(self.config.max_fps);
            let is_near_limit = gpu_pct >= self.config.hold_gpu_util_pct
                || cpu_pct >= self.config.max_cpu_thread_util_pct;
            let step_ratio = (nudge_target as f64) / (current_cap.max(1) as f64);
            let predicted_gpu = gpu_pct * step_ratio;
            let predicted_cpu = cpu_pct * step_ratio;
            let below_session_high = ceiling.session_high_cap > current_cap;
            let fast_recovery = below_session_high
                && gpu_pct < 84.0
                && predicted_gpu <= 90.0
                && cpu_pct < self.config.max_cpu_thread_util_pct
                && ceiling.recent_failed_cap != Some(nudge_target);
            let wakeup_allowed = if fast_recovery {
                true
            } else {
                let under_cliff = gpu_pct < (self.config.hold_gpu_util_pct - 2.0);
                let recently_failed_here = ceiling
                    .recent_failed_cap
                    .is_some_and(|c| nudge_target >= c);
                under_cliff
                    && (!recently_failed_here
                        || (predicted_gpu < self.config.hold_gpu_util_pct
                            && predicted_cpu < self.config.max_cpu_thread_util_pct))
            };
            let nudge_wait = if fast_recovery {
                Duration::from_secs_f64(self.config.wakeup_nudge_interval_secs.min(8.0))
            } else {
                Duration::from_secs_f64(self.config.wakeup_nudge_interval_secs)
            };
            if !is_near_limit
                && wakeup_allowed
                && elapsed >= nudge_wait
                && nudge_target > current_cap
                && !ceiling.is_blocked(nudge_target, now)
            {
                return PacingAction::ScaleUp {
                    from_fps: current_cap,
                    to_fps: nudge_target,
                    reason: if fast_recovery {
                        "recovery_nudge"
                    } else {
                        "wakeup_nudge"
                    },
                };
            }

            return PacingAction::KeepCap;
        }

        // 4. Fallback when GPU PDH counters are unavailable on a user's system
        if hw.max_cpu_thread_pct.unwrap_or(0.0) >= self.config.max_cpu_thread_util_pct {
            return PacingAction::KeepCap;
        }
        let wait = if ceiling.consecutive_up_passes > 0 {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(12)
        };
        let delta = match ceiling.consecutive_up_passes {
            0 => step,
            1 => step * 2,
            _ => step * 3,
        };
        let target = (current_cap + delta).min(self.config.max_fps);
        if elapsed >= wait && target > current_cap && !ceiling.is_blocked(target, now) {
            return PacingAction::ScaleUp {
                from_fps: current_cap,
                to_fps: target,
                reason: "blind_probe",
            };
        }

        PacingAction::KeepCap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cap_125_when_game_stuck_at_120_steps_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Target 125 FPS (8.0ms), but game hardware max is 120 FPS (8.33ms)
        let intervals = vec![8.333; 100];
        let action = analyzer.evaluate_intervals(125, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::StepDown {
                from_fps: 125,
                to_fps: 120
            }
        );
    }

    #[test]
    fn test_cap_120_when_game_drops_to_110_steps_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Target 120 FPS (8.33ms), game drops to 110 FPS (9.09ms)
        let intervals = vec![9.09; 100];
        let action = analyzer.evaluate_intervals(120, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::StepDown {
                from_fps: 120,
                to_fps: 115
            }
        );
    }

    #[test]
    fn test_cutscene_snap_is_instant_on_recent_cadence_drop() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // 80 frames at 16.66ms (60 FPS) followed by 20 frames at 33.33ms (30 FPS cutscene started 0.6s ago)
        let mut intervals = vec![16.666; 80];
        intervals.extend(vec![33.333; 20]);
        let action = analyzer.evaluate_intervals(60, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::JumpTo {
                from_fps: 60,
                to_fps: 30
            }
        );
    }

    #[test]
    fn test_cap_65_when_game_stuck_at_60_steps_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Target 65 FPS (15.38ms), but game hardware max is 60 FPS (16.66ms)
        let intervals = vec![16.666; 100];
        let action = analyzer.evaluate_intervals(65, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::StepDown {
                from_fps: 65,
                to_fps: 60
            }
        );
    }

    #[test]
    fn test_perfect_pacing_keeps_cap_before_probe_interval() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // 60 FPS -> 16.666 ms
        let intervals = vec![16.66; 100];
        // stable_since is now (0s elapsed < 8s probe interval)
        let action = analyzer.evaluate_intervals(60, &intervals, now, now, false);
        assert_eq!(action, PacingAction::KeepCap);
    }

    #[test]
    fn test_isolated_loading_spike_is_ignored() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // 100 frames at 16.6ms, with one single 500ms spike at frame 50
        let mut intervals = vec![16.66; 100];
        intervals[50] = 500.0;
        let action = analyzer.evaluate_intervals(60, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::KeepCap,
            "Single isolated spike must be ignored"
        );
    }

    #[test]
    fn test_sustained_heavy_area_triggers_step_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Target 60 FPS (16.6ms), but game rendering 52 FPS (19.2ms) repeatedly
        let intervals = vec![19.23; 100];
        let action = analyzer.evaluate_intervals(60, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::StepDown {
                from_fps: 60,
                to_fps: 55
            }
        );
    }

    #[test]
    fn test_cutscene_drop_triggers_instant_snap_to_30() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Target 60 FPS, game drops to 30 FPS cutscene (33.3ms)
        let intervals = vec![33.33; 100];
        let action = analyzer.evaluate_intervals(60, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::JumpTo {
                from_fps: 60,
                to_fps: 30
            }
        );
    }

    #[test]
    fn test_benchmark_triggers_after_30_seconds_of_stable_frametimes() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let past = Instant::now() - Duration::from_secs(31); // >= 30s stable pacing
        let now = Instant::now();
        let intervals = vec![16.66; 100];
        let action = analyzer.evaluate_intervals(60, &intervals, now, past, false);
        assert_eq!(action, PacingAction::MeasureNative);
    }

    #[test]
    fn test_drop_state_triggers_benchmark_faster_after_4_seconds() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let past = Instant::now() - Duration::from_secs(5); // >= 4s drop recheck
        let now = Instant::now();
        // 30 FPS flat frames
        let intervals = vec![33.33; 100];
        let action = analyzer.evaluate_intervals(30, &intervals, now, past, true);
        assert_eq!(action, PacingAction::MeasureNative);
    }

    #[test]
    fn test_respects_minimum_fps() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Already at min_fps (30), game running at 20 FPS
        let intervals = vec![50.0; 100];
        let action = analyzer.evaluate_intervals(30, &intervals, now, now, false);
        // Cannot step down below 30
        assert_eq!(action, PacingAction::KeepCap);
    }

    #[test]
    fn test_empty_and_single_intervals() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        assert_eq!(
            analyzer.evaluate_intervals(60, &[], now, now, false),
            PacingAction::KeepCap
        );
        assert_eq!(
            analyzer.evaluate_intervals(60, &[16.6], now, now, false),
            PacingAction::KeepCap
        );
        // Under 5 frames: always KeepCap
        assert_eq!(
            analyzer.evaluate_intervals(60, &[20.0, 20.0, 20.0, 20.0], now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_cutscene_scenario_200_to_30() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        // Native was 200 FPS (5.0ms), cutscene drops to 30 FPS (33.33ms)
        let intervals = vec![33.33; 100];
        let action = analyzer.evaluate_intervals(200, &intervals, now, now, false);
        assert_eq!(
            action,
            PacingAction::JumpTo {
                from_fps: 200,
                to_fps: 30
            }
        );
    }

    #[test]
    fn test_flat_frametimes_before_30s_keeps_cap() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let past = Instant::now() - Duration::from_secs(10);
        let now = Instant::now();
        let intervals = vec![5.0; 100]; // 200 FPS
        let action = analyzer.evaluate_intervals(200, &intervals, now, past, false);
        // Under 30 seconds -> KeepCap
        assert_eq!(action, PacingAction::KeepCap);
    }

    #[test]
    fn test_high_fps_normal_jitter_stays_smooth() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let past = now - Duration::from_secs(31);
        // 120 FPS nominal = 8.333ms; normal ±0.34ms Windows/ETW jitter should stay smooth
        let mut intervals = Vec::with_capacity(100);
        for i in 0..100 {
            intervals.push(if i % 2 == 0 { 8.0 } else { 8.67 });
        }
        assert_eq!(
            analyzer.evaluate_intervals(120, &intervals, now, now, false),
            PacingAction::KeepCap
        );
        assert_eq!(
            analyzer.evaluate_intervals(120, &intervals, now, past, false),
            PacingAction::MeasureNative
        );
    }

    #[test]
    fn test_max_fps_skips_periodic_benchmark() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let past = now - Duration::from_secs(35);
        let intervals = vec![5.0; 100]; // Already at max_fps = 200
        assert_eq!(
            analyzer.evaluate_intervals(200, &intervals, now, past, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_never_off_scales_up_on_low_gpu_and_holds_near_limit() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(3);
        let ceiling = CeilingTracker::default();
        let intervals = vec![16.66; 60]; // 60 FPS smooth

        let low_load = HardwareLoad {
            gpu_util_pct: Some(44.0),
            game_gpu_util_pct: Some(44.0),
            max_cpu_thread_pct: Some(25.0),
            pdh_available: true,
        };
        let action = analyzer.evaluate_never_off(60, &intervals, &low_load, &ceiling, now, stable, false);
        assert!(
            matches!(action, PacingAction::ScaleUp { from_fps: 60, to_fps, reason: "headroom" } if to_fps >= 85),
            "Expected large headroom ramp from 60 FPS at 44% GPU, got {:?}",
            action
        );

        let high_load = HardwareLoad {
            gpu_util_pct: Some(89.0),
            game_gpu_util_pct: Some(89.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        let intervals_90 = vec![11.11; 60]; // 90 FPS smooth
        assert_eq!(
            analyzer.evaluate_never_off(90, &intervals_90, &high_load, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_never_off_cutscene_probe_and_ceiling_backoff() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(3);
        let mut ceiling = CeilingTracker::default();
        let intervals_30 = vec![33.33; 40];
        let hw = HardwareLoad {
            gpu_util_pct: Some(45.0),
            game_gpu_util_pct: Some(45.0),
            max_cpu_thread_pct: Some(20.0),
            pdh_available: true,
        };

        assert_eq!(
            analyzer.evaluate_never_off(30, &intervals_30, &hw, &ceiling, now, stable, true),
            PacingAction::ScaleUp {
                from_fps: 30,
                to_fps: 35,
                reason: "cutscene_probe"
            }
        );

        // Simulate blocked ceiling at 65 FPS (e.g. in-game cap at 60)
        ceiling.record_failure(65, 60, Some(50.0), Some(20.0), 85.0, now);
        let intervals_60 = vec![16.66; 60];
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &hw, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );

        // If GPU load drops >= 15% and stays down for 2s (after >= 3s block age), ceiling clears
        let t_drop = now + Duration::from_secs(4);
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(Some(30.0), Some(20.0), 85.0, t_drop),
            None
        );
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(
                Some(30.0),
                Some(20.0),
                85.0,
                t_drop + Duration::from_secs(2)
            ),
            Some(65)
        );
        assert!(!ceiling.is_blocked(65, now));
    }

    #[test]
    fn test_evaluate_probe_result() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let good = vec![15.38; 25]; // ~65 FPS
        assert!(analyzer.evaluate_probe_result(65, &good));

        let blocked = vec![16.66; 25]; // Stuck at 60 while probing 65
        assert!(!analyzer.evaluate_probe_result(65, &blocked));
    }

    #[test]
    fn test_200_to_60_cutscene_uses_plus5_probe_and_not_big_headroom_jump() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs_f64(3.5);
        let ceiling = CeilingTracker::default();
        let intervals_60 = vec![16.66; 60];

        let cutscene_hw = HardwareLoad {
            gpu_util_pct: Some(30.0),
            game_gpu_util_pct: Some(30.0),
            max_cpu_thread_pct: Some(20.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &cutscene_hw, &ceiling, now, stable, true),
            PacingAction::ScaleUp {
                from_fps: 60,
                to_fps: 65,
                reason: "cutscene_probe"
            }
        );

        let boss_fight_hw = HardwareLoad {
            gpu_util_pct: Some(95.0),
            game_gpu_util_pct: Some(95.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &boss_fight_hw, &ceiling, now, stable, true),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_70_to_60_close_drop_software_lock_recovers_fast_without_120s_backoff() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();
        ceiling.note_achieved_cap(70);

        let cutscene_hw = HardwareLoad {
            gpu_util_pct: Some(70.0),
            game_gpu_util_pct: Some(70.0),
            max_cpu_thread_pct: Some(30.0),
            pdh_available: true,
        };
        let pinned_60 = vec![16.66; 25];
        let eval = analyzer.evaluate_probe_detailed(60, 70, &pinned_60, &cutscene_hw);
        assert!(!eval.passed);
        assert!(eval.is_software_lock);

        ceiling.record_software_lock(60, 65, true, cutscene_hw.gpu_util_pct, now);
        assert_eq!(ceiling.backoff_secs, 4.0);
        assert!(ceiling.is_blocked(65, now + Duration::from_secs(2)));

        let intervals_60 = vec![16.66; 60];
        let at_2s = now + Duration::from_secs(2);
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &cutscene_hw, &ceiling, at_2s, now, false),
            PacingAction::KeepCap
        );

        let at_4_5s = now + Duration::from_secs_f64(4.5);
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &cutscene_hw, &ceiling, at_4_5s, now, false),
            PacingAction::ScaleUp {
                from_fps: 60,
                to_fps: 65,
                reason: "soft_lock_probe"
            }
        );

        // Repeated temporary soft-lock failures stay at 4.0s and never escalate to 120s
        ceiling.record_software_lock(60, 65, true, cutscene_hw.gpu_util_pct, at_4_5s);
        ceiling.record_software_lock(60, 65, true, cutscene_hw.gpu_util_pct, at_4_5s + Duration::from_secs(5));
        assert_eq!(ceiling.backoff_secs, 4.0);
    }

    #[test]
    fn test_70_to_60_close_drop_in_hold_zone_triggers_fast_recovery_nudge() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(9);
        let mut ceiling = CeilingTracker::default();
        ceiling.note_achieved_cap(70);

        let hold_zone_hw = HardwareLoad {
            gpu_util_pct: Some(82.0),
            game_gpu_util_pct: Some(82.0),
            max_cpu_thread_pct: Some(35.0),
            pdh_available: true,
        };
        let intervals_60 = vec![16.66; 60];
        assert_eq!(
            analyzer.evaluate_never_off(60, &intervals_60, &hold_zone_hw, &ceiling, now, stable, false),
            PacingAction::ScaleUp {
                from_fps: 60,
                to_fps: 65,
                reason: "recovery_nudge"
            }
        );
    }

    #[test]
    fn test_permanent_60_lock_blocks_65_directly_with_capped_20s_backoff() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();
        ceiling.note_achieved_cap(60);

        ceiling.record_software_lock(60, 65, false, Some(45.0), now);
        assert_eq!(ceiling.backoff_secs, 10.0);
        assert!(ceiling.is_blocked(65, now + Duration::from_secs(5)));

        ceiling.record_software_lock(60, 65, false, Some(45.0), now);
        assert_eq!(ceiling.backoff_secs, 15.0);

        ceiling.record_software_lock(60, 65, false, Some(45.0), now);
        assert_eq!(ceiling.backoff_secs, 20.0);

        ceiling.record_software_lock(60, 65, false, Some(45.0), now);
        assert_eq!(ceiling.backoff_secs, 20.0);
    }

    #[test]
    fn test_hardware_limited_and_ragged_probes_not_misclassified_as_software_lock() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());

        // (a) GPU pegged at 94% reaching ~61.7 FPS -> hardware-limited, not software lock
        let hw_pegged = HardwareLoad {
            gpu_util_pct: Some(94.0),
            game_gpu_util_pct: Some(94.0),
            max_cpu_thread_pct: Some(30.0),
            pdh_available: true,
        };
        let hw_fps_61_7 = vec![1000.0 / 61.7; 25];
        let eval_a = analyzer.evaluate_probe_detailed(60, 65, &hw_fps_61_7, &hw_pegged);
        assert!(!eval_a.passed);
        assert!(!eval_a.is_software_lock);

        // (b) Ragged fluctuating frames [15.5, 18.2, ...] even at 65% GPU -> not software lock
        let low_hw = HardwareLoad {
            gpu_util_pct: Some(65.0),
            game_gpu_util_pct: Some(65.0),
            max_cpu_thread_pct: Some(25.0),
            pdh_available: true,
        };
        let mut ragged = Vec::with_capacity(26);
        for i in 0..26 {
            ragged.push(if i % 2 == 0 { 15.5 } else { 18.2 });
        }
        let eval_b = analyzer.evaluate_probe_detailed(60, 65, &ragged, &low_hw);
        assert!(!eval_b.passed);
        assert!(!eval_b.is_software_lock);

        // (c) Too few samples (< 5) -> not software lock
        let eval_c = analyzer.evaluate_probe_detailed(60, 65, &[16.66; 4], &low_hw);
        assert!(!eval_c.passed);
        assert!(!eval_c.is_software_lock);
    }

    #[test]
    fn test_step_down_ceiling_prevents_immediate_ping_pong_and_clears_on_scene_lighten() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // Step down 90 -> 85 at 97% GPU estimates baseline ~91.6% at 85 FPS and blocks 90 for 15s
        ceiling.record_step_down_ceiling(90, 85, Some(97.0), Some(50.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 15.0);
        assert!(ceiling.is_blocked(90, now + Duration::from_secs(5)));

        // GPU dipping slightly to 85% is < 15% drop from 91.6% -> should NOT clear block yet
        ceiling.maybe_clear_on_load_drop(Some(85.0), Some(50.0), 85.0, now + Duration::from_secs(4));
        assert!(ceiling.is_blocked(90, now + Duration::from_secs(6)));

        // Repeat failure at 90 escalates cooldown to 30s
        ceiling.record_step_down_ceiling(90, 85, Some(97.0), Some(50.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 30.0);

        // Genuine scene lighten (gpu drops >= 15% below estimated 91.6% -> 74% sustained >= 2s) clears block
        ceiling.maybe_clear_on_load_drop(Some(74.0), Some(50.0), 85.0, now + Duration::from_secs(4));
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(
                Some(74.0),
                Some(50.0),
                85.0,
                now + Duration::from_secs(6)
            ),
            Some(90)
        );
        assert!(!ceiling.is_blocked(90, now + Duration::from_secs(6)));
    }

    #[test]
    fn test_recovery_nudge_skips_when_predicted_gpu_exceeds_90() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(12);
        let mut ceiling = CeilingTracker::default();
        ceiling.note_achieved_cap(185);

        let hw_87 = HardwareLoad {
            gpu_util_pct: Some(87.0),
            game_gpu_util_pct: Some(87.0),
            max_cpu_thread_pct: Some(50.0),
            pdh_available: true,
        };
        let intervals_85 = vec![1000.0 / 85.0; 60];
        assert_eq!(
            analyzer.evaluate_never_off(85, &intervals_85, &hw_87, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_high_fps_three_frame_micro_blip_does_not_step_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(90.0),
            game_gpu_util_pct: Some(90.0),
            max_cpu_thread_pct: Some(60.0),
            pdh_available: true,
        };
        let mut intervals = vec![1000.0 / 170.0; 200];
        intervals[100] = 6.5;
        intervals[101] = 6.5;
        intervals[102] = 6.5;
        assert_eq!(
            analyzer.evaluate_never_off(170, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_small_post_settle_sample_window_does_not_false_step_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(85.0),
            game_gpu_util_pct: Some(85.0),
            max_cpu_thread_pct: Some(50.0),
            pdh_available: true,
        };
        // Only 6 samples averaging ~64 FPS at cap 65 -> wait for >= 20 samples
        let intervals = vec![1000.0 / 64.0; 6];
        assert_eq!(
            analyzer.evaluate_never_off(65, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_wakeup_nudge_does_not_fire_at_or_above_hold_gpu() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(50);
        let ceiling = CeilingTracker::default();
        let hw_90 = HardwareLoad {
            gpu_util_pct: Some(90.0),
            game_gpu_util_pct: Some(90.0),
            max_cpu_thread_pct: Some(50.0),
            pdh_available: true,
        };
        let intervals_85 = vec![1000.0 / 85.0; 60];
        assert_eq!(
            analyzer.evaluate_never_off(85, &intervals_85, &hw_90, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_probe_pass_then_fast_step_down_escalates_backoff() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // First fail at 65 FPS sets 15s backoff, then a short probe passes at 65 FPS
        ceiling.record_step_down_ceiling(65, 60, Some(75.0), Some(70.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 15.0);
        ceiling.record_success(65);
        assert_eq!(ceiling.blocked_cap, None);

        // Failing again at 65 FPS before 6s stable hold escalates to 30s instead of resetting to 15s
        ceiling.record_step_down_ceiling(65, 60, Some(75.0), Some(70.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 30.0);

        // Holding 65 FPS cleanly resets recent_failed_cap memory
        ceiling.note_achieved_cap(65);
        ceiling.record_success(70);
        ceiling.record_step_down_ceiling(70, 65, Some(80.0), Some(70.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 15.0);
    }

    #[test]
    fn test_cpu_bound_ceiling_holds_and_ignores_gpu_only_dip() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // Step down 60 -> 55 while single-thread CPU is pegged at 96%
        ceiling.record_step_down_ceiling(60, 55, Some(74.0), Some(96.0), 85.0, now);
        assert!(ceiling.cpu_bound);
        assert!(ceiling.is_blocked(60, now + Duration::from_secs(5)));

        // GPU drops 20% while CPU is still pegged -> must NOT clear CPU-bound ceiling
        let t1 = now + Duration::from_secs(5);
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(Some(50.0), Some(92.0), 85.0, t1),
            None
        );
        assert!(ceiling.is_blocked(60, t1));

        // Once both GPU and CPU drop well below threshold for 2s, ceiling clears cleanly
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(Some(50.0), Some(65.0), 85.0, t1),
            None
        );
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(
                Some(50.0),
                Some(65.0),
                85.0,
                t1 + Duration::from_secs(2)
            ),
            Some(60)
        );
        assert!(!ceiling.is_blocked(60, t1 + Duration::from_secs(2)));
    }

    #[test]
    fn test_scattered_single_frame_jitter_at_locked_fps_does_not_step_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(82.0),
            game_gpu_util_pct: Some(82.0),
            max_cpu_thread_pct: Some(45.0),
            pdh_available: true,
        };
        // 115 FPS locked (8.69ms) with 12% isolated single-frame jitter (8.9..9.4ms), streak=1
        let mut intervals = vec![1000.0 / 115.0; 100];
        for i in (0..100).step_by(9) {
            intervals[i] = 9.4;
        }
        assert_eq!(
            analyzer.evaluate_never_off(115, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_two_frame_shader_hitch_on_nine_samples_does_not_cliff_snap() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(68.0),
            game_gpu_util_pct: Some(68.0),
            max_cpu_thread_pct: Some(32.0),
            pdh_available: true,
        };
        // 9 samples at 130 FPS with 2 isolated hitches (38ms, 7.6ms, 38ms...) pulling avg down
        let mut intervals = vec![1000.0 / 130.0; 9];
        intervals[2] = 38.8;
        intervals[6] = 38.8;
        assert_eq!(
            analyzer.evaluate_never_off(130, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_record_failure_scales_baseline_and_requires_sustained_load_drop() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // Probing 65 from 35 fails at 59% GPU -> scaled baseline at 35 FPS is ~31.8%
        ceiling.record_failure(65, 35, Some(59.0), Some(20.0), 85.0, now);

        // Normal 42% GPU at 35 FPS is NOT a scene drop and must not clear 65 FPS block
        let t_later = now + Duration::from_secs(5);
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(Some(42.0), Some(15.0), 85.0, t_later),
            None
        );
        assert!(ceiling.is_blocked(65, t_later));

        // Sustained genuine drop to 15% for 2s clears it
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(Some(15.0), Some(15.0), 85.0, t_later),
            None
        );
        assert_eq!(
            ceiling.maybe_clear_on_load_drop(
                Some(15.0),
                Some(15.0),
                85.0,
                t_later + Duration::from_secs(2)
            ),
            Some(65)
        );
    }

    #[test]
    fn test_recovery_nudge_skips_recently_failed_cap() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(10);
        let mut ceiling = CeilingTracker::default();
        ceiling.note_achieved_cap(150);
        ceiling.record_step_down_ceiling(110, 105, Some(85.0), Some(40.0), 85.0, stable);
        // Simulate past blocked_until (or record_success clearing block while keeping recent_failed_cap=110)
        ceiling.blocked_cap = None;
        ceiling.blocked_until = None;

        let hold_hw = HardwareLoad {
            gpu_util_pct: Some(83.0),
            game_gpu_util_pct: Some(83.0),
            max_cpu_thread_pct: Some(38.0),
            pdh_available: true,
        };
        let intervals_105 = vec![1000.0 / 105.0; 60];
        assert_eq!(
            analyzer.evaluate_never_off(105, &intervals_105, &hold_hw, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_single_outlier_in_ten_samples_trimmed_and_does_not_step_down() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(70.0),
            game_gpu_util_pct: Some(70.0),
            max_cpu_thread_pct: Some(45.0),
            pdh_available: true,
        };
        // 9 frames at 35 FPS (~28.57ms) plus 1 single 118ms hitch -> trimmed_mean trims 1 min & 1 max
        let mut intervals = vec![1000.0 / 35.0; 10];
        intervals[5] = 118.0;
        assert_eq!(
            analyzer.evaluate_never_off(35, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_probe_detailed_rejects_saturated_hw_and_high_late_ratio() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let good = vec![1000.0 / 60.0; 25];

        let high_gpu = HardwareLoad {
            gpu_util_pct: Some(88.0),
            game_gpu_util_pct: Some(88.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        assert!(!analyzer.evaluate_probe_detailed(55, 60, &good, &high_gpu).passed);

        let high_cpu = HardwareLoad {
            gpu_util_pct: Some(75.0),
            game_gpu_util_pct: Some(75.0),
            max_cpu_thread_pct: Some(85.0),
            pdh_available: true,
        };
        assert!(!analyzer.evaluate_probe_detailed(55, 60, &good, &high_cpu).passed);

        let low_hw = HardwareLoad {
            gpu_util_pct: Some(75.0),
            game_gpu_util_pct: Some(75.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        // 25 samples with 3 late frames (~12% > 8%) -> rejected
        let mut noisy = vec![1000.0 / 60.0; 25];
        noisy[4] = 19.0;
        noisy[12] = 19.0;
        noisy[20] = 19.0;
        assert!(!analyzer.evaluate_probe_detailed(55, 60, &noisy, &low_hw).passed);
    }

    #[test]
    fn test_ceiling_tracker_preserves_backoff_across_consecutive_steps_and_climbs() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // Fail 60 -> 55 twice -> backoff escalates to 30s
        ceiling.record_step_down_ceiling(60, 55, Some(85.0), Some(60.0), 85.0, now);
        assert_eq!(ceiling.backoff_secs, 15.0);
        ceiling.record_step_down_ceiling(60, 55, Some(85.0), Some(60.0), 85.0, now + Duration::from_secs(1));
        assert_eq!(ceiling.backoff_secs, 30.0);

        // Immediately stepping down further 55 -> 50 while still under load preserves 30s
        ceiling.record_step_down_ceiling(55, 50, Some(86.0), Some(65.0), 85.0, now + Duration::from_secs(3));
        assert_eq!(ceiling.backoff_secs, 30.0);

        // Climbs back to 60 and drops again -> escalates to 60s
        ceiling.record_success(55);
        ceiling.record_step_down_ceiling(60, 55, Some(87.0), Some(70.0), 85.0, now + Duration::from_secs(6));
        assert_eq!(ceiling.backoff_secs, 60.0);
    }

    #[test]
    fn test_predictive_headroom_guard_blocks_overshooting_step() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(5);
        let ceiling = CeilingTracker::default();

        // 55 -> 60 at 79% CPU predicts 86.2% >= 85% -> holds at 55 FPS
        let cpu_tight = HardwareLoad {
            gpu_util_pct: Some(70.0),
            game_gpu_util_pct: Some(70.0),
            max_cpu_thread_pct: Some(79.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(55, &vec![1000.0 / 55.0; 40], &cpu_tight, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );

        // 35 -> 40 at 79% GPU predicts 90.3% >= 88% -> holds at 35 FPS
        let gpu_tight_low_fps = HardwareLoad {
            gpu_util_pct: Some(79.0),
            game_gpu_util_pct: Some(79.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(35, &vec![1000.0 / 35.0; 40], &gpu_tight_low_fps, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );

        // 120 -> 125 at 79% GPU predicts 82.3% < 88% -> allows scale up
        assert!(matches!(
            analyzer.evaluate_never_off(120, &vec![1000.0 / 120.0; 60], &gpu_tight_low_fps, &ceiling, now, stable, false),
            PacingAction::ScaleUp { from_fps: 120, to_fps: 125, reason: "headroom" }
        ));
    }

    #[test]
    fn test_high_load_headroom_waits_four_seconds_while_low_load_ramps_fast() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let ceiling = CeilingTracker {
            consecutive_up_passes: 2,
            ..Default::default()
        };

        // Near-ceiling bottleneck (76%) must wait 4s even after consecutive passes
        let near_load = HardwareLoad {
            gpu_util_pct: Some(76.0),
            game_gpu_util_pct: Some(76.0),
            max_cpu_thread_pct: Some(45.0),
            pdh_available: true,
        };
        let intervals = vec![1000.0 / 120.0; 60];
        assert_eq!(
            analyzer.evaluate_never_off(
                120,
                &intervals,
                &near_load,
                &ceiling,
                now,
                now - Duration::from_secs(2),
                false,
            ),
            PacingAction::KeepCap
        );
        assert!(matches!(
            analyzer.evaluate_never_off(
                120,
                &intervals,
                &near_load,
                &ceiling,
                now,
                now - Duration::from_secs(4),
                false,
            ),
            PacingAction::ScaleUp {
                from_fps: 120,
                to_fps: 125,
                reason: "headroom"
            }
        ));

        // Plenty of headroom (55%) still ramps after 1s on consecutive passes
        let low_load = HardwareLoad {
            gpu_util_pct: Some(55.0),
            game_gpu_util_pct: Some(55.0),
            max_cpu_thread_pct: Some(40.0),
            pdh_available: true,
        };
        assert!(matches!(
            analyzer.evaluate_never_off(
                120,
                &intervals,
                &low_load,
                &ceiling,
                now,
                now - Duration::from_secs(1),
                false,
            ),
            PacingAction::ScaleUp {
                from_fps: 120,
                reason: "headroom",
                ..
            }
        ));
    }

    #[test]
    fn test_heavy_snap_preserves_ceiling_backoff_while_allowing_recovery_below_wall() {
        let now = Instant::now();
        let mut ceiling = CeilingTracker::default();

        // Build up 120s backoff at 120 FPS
        for secs in [0, 1, 2, 3] {
            ceiling.record_step_down_ceiling(
                120,
                115,
                Some(78.0),
                Some(90.0),
                85.0,
                now + Duration::from_secs(secs),
            );
        }
        assert_eq!(ceiling.backoff_secs, 120.0);

        // Heavy CPU snap 115 -> 70 preserves 120s backoff, sets cpu_bound, and blocks >= 115
        let t_snap = now + Duration::from_secs(5);
        ceiling.record_step_down_ceiling(115, 70, Some(60.0), Some(95.0), 85.0, t_snap);
        assert_eq!(ceiling.backoff_secs, 120.0);
        assert!(ceiling.cpu_bound);
        assert!(ceiling.is_blocked(115, t_snap + Duration::from_secs(30)));
        assert!(!ceiling.is_blocked(95, t_snap + Duration::from_secs(30)));
        assert!(!ceiling.is_blocked(110, t_snap + Duration::from_secs(30)));
    }

    #[test]
    fn test_two_frame_hitch_in_30_samples_does_not_trigger_false_shortfall() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(59.0),
            game_gpu_util_pct: Some(59.0),
            max_cpu_thread_pct: Some(42.0),
            pdh_available: true,
        };
        // 28 steady 135 FPS frames + 2 isolated 13.6ms hitches (median stays 135 FPS, streak=2)
        let mut intervals = vec![1000.0 / 135.0; 30];
        intervals[10] = 13.6;
        intervals[11] = 13.6;
        assert_eq!(
            analyzer.evaluate_never_off(135, &intervals, &hw, &CeilingTracker::default(), now, now, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_high_fps_short_window_waits_for_scaled_sample_count() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(78.0),
            game_gpu_util_pct: Some(78.0),
            max_cpu_thread_pct: Some(45.0),
            pdh_available: true,
        };
        // At 120 FPS, mild shortfall with only 25 samples (< 60 scaled minimum) must wait
        let intervals_mild = vec![1000.0 / 117.5; 25];
        assert_eq!(
            analyzer.evaluate_never_off(
                120,
                &intervals_mild,
                &hw,
                &CeilingTracker::default(),
                now,
                now,
                false,
            ),
            PacingAction::KeepCap
        );
        // Once 60 steady shortfall samples arrive, it steps down cleanly
        let intervals_60 = vec![1000.0 / 117.5; 60];
        assert_eq!(
            analyzer.evaluate_never_off(
                120,
                &intervals_60,
                &hw,
                &CeilingTracker::default(),
                now,
                now,
                false,
            ),
            PacingAction::StepDown {
                from_fps: 120,
                to_fps: 115
            }
        );
    }

    #[test]
    fn test_brief_loading_hitch_8_of_15_frames_does_not_snap_to_30() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let hw = HardwareLoad {
            gpu_util_pct: Some(30.0),
            game_gpu_util_pct: Some(30.0),
            max_cpu_thread_pct: Some(60.0),
            pdh_available: true,
        };
        // 7 frames at 130 FPS + 8 slow frames at 34ms (8/15 = 53% < 67% required)
        let mut intervals = vec![1000.0 / 130.0; 50];
        intervals.extend(vec![34.0; 8]);
        let action =
            analyzer.evaluate_never_off(130, &intervals, &hw, &CeilingTracker::default(), now, now, false);
        assert!(
            !matches!(action, PacingAction::JumpTo { to_fps: 30, .. }),
            "Brief 8-frame hitch must not snap to 30, got {:?}",
            action
        );
    }

    #[test]
    fn test_diva_62_fps_engine_cap_idle_hw_classified_as_software_lock() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let idle_hw = HardwareLoad {
            gpu_util_pct: Some(4.0),
            game_gpu_util_pct: Some(4.0),
            max_cpu_thread_pct: Some(15.0),
            pdh_available: true,
        };
        // DivaMegaMix engine-capped ~62.1 FPS while probing 60 -> 85 FPS on idle hardware
        let capped_62 = vec![1000.0 / 62.1; 30];
        let eval = analyzer.evaluate_probe_detailed(60, 85, &capped_62, &idle_hw);
        assert!(!eval.passed);
        assert!(eval.is_software_lock);
    }

    #[test]
    fn test_ceiling_clear_ignores_cpu_stall_low_gpu_and_soft_locks() {
        let now = Instant::now();
        let t_later = now + Duration::from_secs(5);
        let t_done = t_later + Duration::from_secs(3);

        // 1. CPU stall (98%) must NOT clear ceiling even if GPU dropped from 35% -> 1%
        let mut c1 = CeilingTracker::default();
        c1.record_step_down_ceiling(130, 30, Some(35.0), Some(70.0), 85.0, now);
        assert_eq!(c1.maybe_clear_on_load_drop(Some(1.0), Some(98.0), 85.0, t_later), None);
        assert_eq!(c1.maybe_clear_on_load_drop(Some(1.0), Some(98.0), 85.0, t_done), None);
        assert!(c1.is_blocked(130, t_done));

        // 2. Low GPU (2% loading screen) must NOT clear ceiling even if CPU is low
        let mut c2 = CeilingTracker::default();
        c2.record_step_down_ceiling(100, 90, Some(50.0), Some(40.0), 85.0, now);
        assert_eq!(c2.maybe_clear_on_load_drop(Some(2.0), Some(20.0), 85.0, t_later), None);
        assert_eq!(c2.maybe_clear_on_load_drop(Some(2.0), Some(20.0), 85.0, t_done), None);
        assert!(c2.is_blocked(100, t_done));

        // 3. Soft lock must NOT clear on GPU fluctuation (24% -> 6%)
        let mut c3 = CeilingTracker::default();
        c3.record_software_lock(60, 65, false, Some(24.0), now);
        assert_eq!(c3.maybe_clear_on_load_drop(Some(6.0), Some(15.0), 85.0, t_later), None);
        assert_eq!(c3.maybe_clear_on_load_drop(Some(6.0), Some(15.0), 85.0, t_done), None);
        assert!(c3.is_blocked(65, t_done));
    }

    #[test]
    fn test_wakeup_nudge_skips_near_gpu_cliff_and_recently_failed_overshoot() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(60);
        let intervals_70 = vec![1000.0 / 70.0; 60];

        // At 87% GPU (within 2% of 88% hold cliff), PoE-style wakeup_nudge must NOT fire
        let near_cliff = HardwareLoad {
            gpu_util_pct: Some(87.0),
            game_gpu_util_pct: Some(87.0),
            max_cpu_thread_pct: Some(30.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(
                70,
                &intervals_70,
                &near_cliff,
                &CeilingTracker::default(),
                now,
                stable,
                false,
            ),
            PacingAction::KeepCap
        );

        // At 84% GPU, predicted 70->75 is 90% >= 88%, and 75 recently failed -> must NOT nudge
        let ceiling = CeilingTracker {
            recent_failed_cap: Some(75),
            ..Default::default()
        };
        let hw_84 = HardwareLoad {
            gpu_util_pct: Some(84.0),
            game_gpu_util_pct: Some(84.0),
            max_cpu_thread_pct: Some(30.0),
            pdh_available: true,
        };
        assert_eq!(
            analyzer.evaluate_never_off(70, &intervals_70, &hw_84, &ceiling, now, stable, false),
            PacingAction::KeepCap
        );
    }

    #[test]
    fn test_far_below_recent_wall_ramps_by_25_while_near_wall_throttles() {
        let analyzer = PacingAnalyzer::new(AppConfig::default());
        let now = Instant::now();
        let stable = now - Duration::from_secs(3);
        let low_hw = HardwareLoad {
            gpu_util_pct: Some(25.0),
            game_gpu_util_pct: Some(25.0),
            max_cpu_thread_pct: Some(20.0),
            pdh_available: true,
        };

        // Far below recent wall (recent_failed_cap=150, current=40) -> ramps by +25 to 65
        let far = CeilingTracker {
            recent_failed_cap: Some(150),
            ..Default::default()
        };
        assert_eq!(
            analyzer.evaluate_never_off(40, &vec![1000.0 / 40.0; 40], &low_hw, &far, now, stable, false),
            PacingAction::ScaleUp {
                from_fps: 40,
                to_fps: 65,
                reason: "headroom"
            }
        );

        // Near recent wall (recent_failed_cap=150, current=130) -> throttles to +10 (140)
        let near = CeilingTracker {
            recent_failed_cap: Some(150),
            ..Default::default()
        };
        assert_eq!(
            analyzer.evaluate_never_off(130, &vec![1000.0 / 130.0; 60], &low_hw, &near, now, stable, false),
            PacingAction::ScaleUp {
                from_fps: 130,
                to_fps: 140,
                reason: "headroom"
            }
        );
    }
}
