use crate::enforcer::{
    AffinityOutcome, CoreParkingController, ProcEntry, apply_process_tier, foreground_process,
    is_protected_os_process, list_processes, restore_all_process_tiers,
};
use crate::present::{PresentStats, PresentTracker};
use crate::telemetry::{CpuTracker, GpuSnapshot, GpuTelemetry};
use crate::topology::{AllocationTier, CpuTopology, query_display_refresh_hz};
use crate::tray::{TrayBridge, TrayStatusSnapshot, TrayVisualState};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{info, warn};

const STARVED_TRIGGER_TICKS: u32 = 4; // 1.0s steady starvation window at 250ms poll
const EVAL_WARMUP_TICKS: u32 = 2; // 0.5s clock/scheduler settle
const EVAL_SAMPLE_TICKS: u32 = 4; // 1.0s measurement window
const COOLDOWN_BASE_TICKS: u32 = 24; // 6.0s initial cooldown; backs off exponentially (24s -> 90s -> 300s) on steady caps

/// Normalized live telemetry inputs fed into the pure per-process closed-loop state machine.
#[derive(Debug, Clone, Copy)]
pub struct TelemetryFrame {
    pub is_p0: bool,
    pub sm_clock_mhz: u32,
    pub gpu_util_pct: u32,
    pub enc_dec_util_pct: u32,
    pub power_watts: f32,
    pub power_limit_watts: f32,
    pub active_cpu_threads: f32,
    pub total_logical_threads: u32,
    pub ccd_phys_cores: u32,
    pub ccd_smt_threads: u32,
    pub display_refresh_hz: Option<u32>,
    pub present: Option<PresentStats>,
}

impl TelemetryFrame {
    /// True when the GPU is actively executing a sustained 3D graphics workload in P0 boost state.
    /// Requires BOTH meaningful SM utilization (>=20%) AND active 3D board power (>=28% TDP when reported),
    /// filtering out lightweight 2D/UI menus (~135-145W on a 575W GPU) and post-scene idle coast-downs (<20% util).
    pub fn is_active_3d_demand(&self) -> bool {
        if !self.is_p0 || self.sm_clock_mhz < 1500 {
            return false;
        }
        if self.enc_dec_util_pct > self.gpu_util_pct {
            return false;
        }
        let util_ok = self.gpu_util_pct >= 20;
        let power_ok = if self.power_limit_watts > 10.0 {
            self.power_watts >= self.power_limit_watts * 0.28
        } else {
            true
        };
        util_ok && power_ok
    }

    /// True when the process is executing massive parallel CPU compute across multiple CCDs
    /// (e.g. UE5 shader compilation with 3D background UI, asset decompression, or 64T–192T physics).
    /// Any workload sustaining >1.18x a single CCD's full SMT capacity (~18.9 active threads on 8C/16T CCDs,
    /// ~14.2 active threads on 6C/12T Ryzen 9 CCDs) cannot physically fit inside one CCD without starving workers.
    pub fn is_heavy_multi_ccd_compute(&self) -> bool {
        let ccd_overflow = (self.ccd_smt_threads as f32 * 1.18).max(13.5);
        let sys_fraction = self.total_logical_threads as f32 * 0.42;
        self.active_cpu_threads >= ccd_overflow.min(sys_fraction.max(ccd_overflow))
    }

    /// True when the GPU is already well-fed (`>= 90%` utilization or board power limit).
    pub fn is_gpu_saturated(&self) -> bool {
        let power_sat =
            self.power_limit_watts > 10.0 && self.power_watts >= self.power_limit_watts * 0.90;
        self.gpu_util_pct >= 90 || power_sat
    }

    /// True when frame delivery already satisfies or exceeds the display's refresh capability:
    /// 1. Cleanly locked on display refresh or NVIDIA Reflex cap (`Hz - Hz^2/3600`, e.g. ~116 FPS on 120 Hz),
    /// 2. Exceeding display refresh with solid 1% lows (`fps >= 1.08x Hz` AND `1% low >= 0.88x reflex_cap`,
    ///    so stuttery high-FPS scenes with poor 1% lows still get optimized!), or
    /// 3. Extreme uncapped / multi-frame-gen rates (`>= 1.65x Hz`, e.g. 198-450+ FPS on a 120 Hz panel).
    pub fn is_display_demand_satisfied(&self) -> bool {
        let (Some(hz), Some(p)) = (self.display_refresh_hz, self.present) else {
            return false;
        };
        if hz < 50 {
            return false;
        }
        let target = hz as f32;
        let reflex_cap = (target - (target * target) / 3600.0).max(target * 0.90);
        let locked_at_cap = p.fps >= reflex_cap * 0.985
            && p.fps <= target * 1.04
            && (p.frame_time_cv < 0.08 || p.one_pct_low_fps >= reflex_cap * 0.84);
        let smooth_above_refresh = p.fps >= target * 1.08 && p.one_pct_low_fps >= reflex_cap * 0.88;
        let extreme_uncapped_rate = p.fps >= (target * 1.65).max(195.0);

        locked_at_cap || smooth_above_refresh || extreme_uncapped_rate
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct WindowAccumulator {
    ticks: u32,
    first_util_pct: u32,
    last_util_pct: u32,
    first_power_watts: f32,
    last_power_watts: f32,
    power_sum: f32,
    util_sum: f32,
    threads_sum: f32,
    fps_sum: f32,
    low_fps_sum: f32,
    fps_ticks: u32,
}

#[derive(Debug, Clone, Copy)]
struct WindowAverage {
    power_watts: f32,
    gpu_util_pct: f32,
    active_threads: f32,
    fps: Option<f32>,
    one_pct_low_fps: Option<f32>,
}

impl WindowAccumulator {
    fn record(&mut self, frame: &TelemetryFrame) {
        if self.ticks == 0 {
            self.first_util_pct = frame.gpu_util_pct;
            self.first_power_watts = frame.power_watts;
        }
        self.last_util_pct = frame.gpu_util_pct;
        self.last_power_watts = frame.power_watts;

        self.ticks += 1;
        self.power_sum += frame.power_watts;
        self.util_sum += frame.gpu_util_pct as f32;
        self.threads_sum += frame.active_cpu_threads;
        if let Some(p) = frame.present
            && p.fps > 1.0
        {
            self.fps_sum += p.fps;
            self.low_fps_sum += p.one_pct_low_fps;
            self.fps_ticks += 1;
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Detects a falling-edge "coast-down cliff" (e.g. exiting 550W gameplay onto a pause/results screen
    /// where SM utilization drops rapidly while averaged board power coasts down over ~1s).
    fn is_coasting_down_cliff(&self) -> bool {
        if self.ticks < 2 {
            return false;
        }
        let util_cliff = self.first_util_pct >= self.last_util_pct.saturating_add(18)
            || (self.last_util_pct < 24 && self.first_util_pct >= 32);
        let power_cliff =
            self.first_power_watts > 50.0 && self.last_power_watts < self.first_power_watts * 0.80;
        util_cliff || power_cliff
    }

    fn average(&self) -> WindowAverage {
        let n = (self.ticks.max(1)) as f32;
        WindowAverage {
            power_watts: self.power_sum / n,
            gpu_util_pct: self.util_sum / n,
            active_threads: self.threads_sum / n,
            fps: if self.fps_ticks >= 2 {
                Some(self.fps_sum / (self.fps_ticks as f32))
            } else {
                None
            },
            one_pct_low_fps: if self.fps_ticks >= 2 {
                Some(self.low_fps_sum / (self.fps_ticks as f32))
            } else {
                None
            },
        }
    }
}

#[derive(Debug, Clone)]
enum ControlStage {
    MonitoringFull {
        acc: WindowAccumulator,
    },
    EvaluatingPhysical {
        ticks: u32,
        low_3d_ticks: u32,
        baseline: WindowAverage,
        acc: WindowAccumulator,
    },
    EvaluatingSmt {
        ticks: u32,
        low_3d_ticks: u32,
        baseline: WindowAverage,
        phys: WindowAverage,
        acc: WindowAccumulator,
    },
    LockedActive {
        tier: AllocationTier,
        low_3d_ticks: u32,
        smt_pressure_ticks: u32,
        baseline: WindowAverage,
    },
    CooldownFull {
        remaining_ticks: u32,
        anchor: WindowAverage,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlDecision {
    Hold(AllocationTier),
    Transition {
        to: AllocationTier,
        reason: String,
    },
    Locked {
        tier: AllocationTier,
        summary: String,
    },
}

/// Pure per-process closed-loop topology controller.
#[derive(Debug, Clone)]
pub struct ProcessController {
    current_tier: AllocationTier,
    stage: ControlStage,
    no_gain_streak: u32,
    last_no_gain_anchor: Option<WindowAverage>,
}

fn cooldown_ticks_for_streak(streak: u32) -> u32 {
    match streak {
        0 | 1 => COOLDOWN_BASE_TICKS,  // 6s
        2 => COOLDOWN_BASE_TICKS * 4,  // 24s
        3 => COOLDOWN_BASE_TICKS * 15, // 90s
        _ => COOLDOWN_BASE_TICKS * 50, // 300s (5m) until scene load shifts
    }
}

fn scene_shifted_from_anchor(frame: &TelemetryFrame, anchor: &WindowAverage) -> bool {
    let power_shifted =
        (frame.power_watts - anchor.power_watts).abs() >= (anchor.power_watts * 0.18).max(25.0);
    let util_shifted = (frame.gpu_util_pct as f32 - anchor.gpu_util_pct).abs() >= 15.0;
    let fps_shifted = match (frame.present, anchor.fps) {
        (Some(cur), Some(anc)) => (cur.fps - anc).abs() >= (anc * 0.18).max(10.0),
        _ => false,
    };
    power_shifted || util_shifted || fps_shifted
}

impl ProcessController {
    pub fn new() -> Self {
        Self {
            current_tier: AllocationTier::FullSystem,
            stage: ControlStage::MonitoringFull {
                acc: WindowAccumulator::default(),
            },
            no_gain_streak: 0,
            last_no_gain_anchor: None,
        }
    }

    pub fn current_tier(&self) -> AllocationTier {
        self.current_tier
    }

    pub fn step(&mut self, frame: &TelemetryFrame) -> ControlDecision {
        match &mut self.stage {
            ControlStage::MonitoringFull { acc } => {
                if !frame.is_active_3d_demand() {
                    self.no_gain_streak = 0;
                    self.last_no_gain_anchor = None;
                } else if let Some(prev_anchor) = &self.last_no_gain_anchor
                    && scene_shifted_from_anchor(frame, prev_anchor)
                {
                    self.no_gain_streak = 0;
                    self.last_no_gain_anchor = None;
                }

                let eligible_starved = frame.is_active_3d_demand()
                    && !frame.is_heavy_multi_ccd_compute()
                    && !frame.is_gpu_saturated()
                    && !frame.is_display_demand_satisfied()
                    && frame.active_cpu_threads >= 0.8;

                if !eligible_starved {
                    acc.reset();
                    return ControlDecision::Hold(AllocationTier::FullSystem);
                }

                acc.record(frame);
                if acc.ticks >= STARVED_TRIGGER_TICKS {
                    // Reject menu/fade-out coast-down cliffs and re-seed from current frame if load settles.
                    if acc.is_coasting_down_cliff() {
                        acc.reset();
                        acc.record(frame);
                        return ControlDecision::Hold(AllocationTier::FullSystem);
                    }

                    let baseline = acc.average();
                    let fps_desc = match (baseline.fps, baseline.one_pct_low_fps) {
                        (Some(f), Some(low)) => format!(", {f:.1} FPS / {low:.1} 1% low"),
                        (Some(f), None) => format!(", {f:.1} FPS"),
                        _ => String::new(),
                    };
                    let reason = format!(
                        "3D GPU starved on {}T ({:.0}% util, {:.0}W{fps_desc}, {:.1} CPU threads) -> testing single_ccd_physical",
                        frame.total_logical_threads,
                        baseline.gpu_util_pct,
                        baseline.power_watts,
                        baseline.active_threads
                    );
                    self.current_tier = AllocationTier::SingleCcdPhysical;
                    self.stage = ControlStage::EvaluatingPhysical {
                        ticks: 0,
                        low_3d_ticks: 0,
                        baseline,
                        acc: WindowAccumulator::default(),
                    };
                    return ControlDecision::Transition {
                        to: AllocationTier::SingleCcdPhysical,
                        reason,
                    };
                }

                ControlDecision::Hold(AllocationTier::FullSystem)
            }

            ControlStage::EvaluatingPhysical {
                ticks,
                low_3d_ticks,
                baseline,
                acc,
            } => {
                if !frame.is_active_3d_demand() {
                    *low_3d_ticks += 1;
                    if *low_3d_ticks >= 3 {
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::MonitoringFull {
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason: "3D demand ended during evaluation -> restoring full_system"
                                .into(),
                        };
                    }
                    return ControlDecision::Hold(AllocationTier::SingleCcdPhysical);
                }
                *low_3d_ticks = 0;

                *ticks += 1;
                if *ticks > EVAL_WARMUP_TICKS {
                    acc.record(frame);
                }

                if *ticks >= EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS {
                    let phys = acc.average();
                    let base = *baseline;
                    let phys_core_sat = phys.active_threads / (frame.ccd_phys_cores.max(1) as f32);

                    // If all physical cores on CCD1 are saturated (>=80%) AND GPU still has headroom (<90%),
                    // test unlocking SMT sibling threads inside CCD1 before deciding.
                    if phys_core_sat >= 0.80
                        && phys.gpu_util_pct < 90.0
                        && frame.ccd_smt_threads > frame.ccd_phys_cores
                    {
                        let reason = format!(
                            "single_ccd_physical saturated {:.0}% of {} cores at {:.0}% GPU util -> testing single_ccd_smt",
                            phys_core_sat * 100.0,
                            frame.ccd_phys_cores,
                            phys.gpu_util_pct
                        );
                        self.current_tier = AllocationTier::SingleCcdSmt;
                        self.stage = ControlStage::EvaluatingSmt {
                            ticks: 0,
                            low_3d_ticks: 0,
                            baseline: base,
                            phys,
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::SingleCcdSmt,
                            reason,
                        };
                    }

                    if improved_over(&phys, &base, 1.04, 5.0) {
                        self.no_gain_streak = 0;
                        self.last_no_gain_anchor = None;
                        let summary = format_lock_summary(&base, &phys, None);
                        self.current_tier = AllocationTier::SingleCcdPhysical;
                        self.stage = ControlStage::LockedActive {
                            tier: AllocationTier::SingleCcdPhysical,
                            low_3d_ticks: 0,
                            smt_pressure_ticks: 0,
                            baseline: base,
                        };
                        return ControlDecision::Locked {
                            tier: AllocationTier::SingleCcdPhysical,
                            summary,
                        };
                    } else {
                        self.no_gain_streak = self.no_gain_streak.saturating_add(1);
                        self.last_no_gain_anchor = Some(base);
                        let cooldown_ticks = cooldown_ticks_for_streak(self.no_gain_streak);
                        let reason = format!(
                            "No throughput gain on single_ccd_physical ({:.0}W vs {:.0}W baseline) -> restoring full_system",
                            phys.power_watts, base.power_watts
                        );
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::CooldownFull {
                            remaining_ticks: cooldown_ticks,
                            anchor: base,
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason,
                        };
                    }
                }

                ControlDecision::Hold(AllocationTier::SingleCcdPhysical)
            }

            ControlStage::EvaluatingSmt {
                ticks,
                low_3d_ticks,
                baseline,
                phys,
                acc,
            } => {
                if !frame.is_active_3d_demand() {
                    *low_3d_ticks += 1;
                    if *low_3d_ticks >= 3 {
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::MonitoringFull {
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason:
                                "3D demand ended during SMT evaluation -> restoring full_system"
                                    .into(),
                        };
                    }
                    return ControlDecision::Hold(AllocationTier::SingleCcdSmt);
                }
                *low_3d_ticks = 0;

                *ticks += 1;
                if *ticks > EVAL_WARMUP_TICKS {
                    acc.record(frame);
                }

                if *ticks >= EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS {
                    let smt = acc.average();
                    let base = *baseline;
                    let phys_avg = *phys;

                    // Require SMT to beat Physical-only by >=3% to justify enabling sibling threads.
                    let (best_tier, best_avg, note) = if improved_over(&smt, &phys_avg, 1.03, 4.0) {
                        (
                            AllocationTier::SingleCcdSmt,
                            smt,
                            Some("SMT outperformed physical-only"),
                        )
                    } else {
                        (
                            AllocationTier::SingleCcdPhysical,
                            phys_avg,
                            Some("physical-only beat SMT"),
                        )
                    };

                    if improved_over(&best_avg, &base, 1.04, 5.0) {
                        self.no_gain_streak = 0;
                        self.last_no_gain_anchor = None;
                        let summary = format_lock_summary(&base, &best_avg, note);
                        self.current_tier = best_tier;
                        self.stage = ControlStage::LockedActive {
                            tier: best_tier,
                            low_3d_ticks: 0,
                            smt_pressure_ticks: 0,
                            baseline: base,
                        };
                        return ControlDecision::Locked {
                            tier: best_tier,
                            summary,
                        };
                    } else {
                        self.no_gain_streak = self.no_gain_streak.saturating_add(1);
                        self.last_no_gain_anchor = Some(base);
                        let cooldown_ticks = cooldown_ticks_for_streak(self.no_gain_streak);
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::CooldownFull {
                            remaining_ticks: cooldown_ticks,
                            anchor: base,
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason: "Neither single-CCD tier improved throughput over full_system -> restoring full_system".into(),
                        };
                    }
                }

                ControlDecision::Hold(AllocationTier::SingleCcdSmt)
            }

            ControlStage::LockedActive {
                tier,
                low_3d_ticks,
                smt_pressure_ticks,
                baseline,
            } => {
                let locked_tier = *tier;
                let assigned_cap = match locked_tier {
                    AllocationTier::SingleCcdPhysical => frame.ccd_phys_cores.max(1) as f32,
                    AllocationTier::SingleCcdSmt => frame.ccd_smt_threads.max(1) as f32,
                    AllocationTier::FullSystem => frame.total_logical_threads.max(1) as f32,
                };
                let core_sat = frame.active_cpu_threads / assigned_cap;

                // 1. Detect transition out of 3D rendering into CPU compute / loading / shader compilation.
                if !frame.is_active_3d_demand() {
                    *low_3d_ticks += 1;
                    // Release faster (3 ticks = 750ms) when the constrained cores are heavily pegged (>=80%)!
                    let release_limit = if core_sat >= 0.80 { 3 } else { 6 };
                    if *low_3d_ticks >= release_limit {
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::MonitoringFull {
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason: format!(
                                "3D rendering inactive (core saturation {:.0}%) -> expanding back to full_system",
                                core_sat * 100.0
                            ),
                        };
                    }
                    return ControlDecision::Hold(locked_tier);
                }
                *low_3d_ticks = 0;

                // 2. Dynamic scale-up:
                //    - From physical-only (8C/8T) -> SingleCcdSmt (8C/16T) when >=88% saturated & GPU <82%.
                //    - From SingleCcdSmt (8C/16T) -> FullSystem (64T) when >=92% of 16 threads saturate & GPU <65%
                //      (e.g. mid-game UE5 shader/world-partition streaming burst while 3D rendering continues).
                if locked_tier == AllocationTier::SingleCcdPhysical
                    && frame.ccd_smt_threads > frame.ccd_phys_cores
                    && core_sat >= 0.88
                    && frame.gpu_util_pct < 82
                {
                    *smt_pressure_ticks += 1;
                    if *smt_pressure_ticks >= 8 {
                        let base = *baseline;
                        let current_snap = WindowAverage {
                            power_watts: frame.power_watts,
                            gpu_util_pct: frame.gpu_util_pct as f32,
                            active_threads: frame.active_cpu_threads,
                            fps: frame.present.map(|p| p.fps),
                            one_pct_low_fps: frame.present.map(|p| p.one_pct_low_fps),
                        };
                        self.current_tier = AllocationTier::SingleCcdSmt;
                        self.stage = ControlStage::EvaluatingSmt {
                            ticks: 0,
                            low_3d_ticks: 0,
                            baseline: base,
                            phys: current_snap,
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::SingleCcdSmt,
                            reason: format!(
                                "Assigned {} physical cores saturated ({:.0}%) with GPU at {}% -> probing single_ccd_smt",
                                frame.ccd_phys_cores,
                                core_sat * 100.0,
                                frame.gpu_util_pct
                            ),
                        };
                    }
                } else if locked_tier == AllocationTier::SingleCcdSmt
                    && core_sat >= 0.92
                    && frame.gpu_util_pct < 65
                {
                    *smt_pressure_ticks += 1;
                    if *smt_pressure_ticks >= 8 {
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::MonitoringFull {
                            acc: WindowAccumulator::default(),
                        };
                        return ControlDecision::Transition {
                            to: AllocationTier::FullSystem,
                            reason: format!(
                                "Assigned {} CCD threads saturated ({:.0}%) with GPU at {}% -> expanding to full_system",
                                frame.ccd_smt_threads,
                                core_sat * 100.0,
                                frame.gpu_util_pct
                            ),
                        };
                    }
                } else {
                    *smt_pressure_ticks = 0;
                }

                ControlDecision::Hold(locked_tier)
            }

            ControlStage::CooldownFull {
                remaining_ticks,
                anchor,
            } => {
                let shifted = scene_shifted_from_anchor(frame, anchor);
                if !frame.is_active_3d_demand() || shifted {
                    self.no_gain_streak = 0;
                    self.last_no_gain_anchor = None;
                    self.stage = ControlStage::MonitoringFull {
                        acc: WindowAccumulator::default(),
                    };
                } else if *remaining_ticks == 0 {
                    self.stage = ControlStage::MonitoringFull {
                        acc: WindowAccumulator::default(),
                    };
                } else {
                    *remaining_ticks -= 1;
                }
                ControlDecision::Hold(AllocationTier::FullSystem)
            }
        }
    }
}

fn format_lock_summary(base: &WindowAverage, winner: &WindowAverage, note: Option<&str>) -> String {
    let fps_part = match (base.fps, winner.fps, winner.one_pct_low_fps) {
        (Some(bf), Some(wf), Some(wlow)) => {
            format!(", {bf:.1} -> {wf:.1} FPS ({wlow:.1} 1% low)")
        }
        (None, Some(wf), Some(wlow)) => {
            format!(", {wf:.1} FPS ({wlow:.1} 1% low)")
        }
        (Some(bf), Some(wf), None) => format!(", {bf:.1} -> {wf:.1} FPS"),
        _ => String::new(),
    };
    let prefix = note.map(|n| format!("{n} | ")).unwrap_or_default();
    format!(
        "{prefix}GPU {:.0}% -> {:.0}%, {:.0}W -> {:.0}W{fps_part}",
        base.gpu_util_pct, winner.gpu_util_pct, base.power_watts, winner.power_watts
    )
}

fn improved_over(
    candidate: &WindowAverage,
    reference: &WindowAverage,
    min_ratio: f32,
    min_util_delta: f32,
) -> bool {
    // Reject phantom UI/loading FPS rises where squeezing threads starved GPU work submission
    // (e.g. board power collapsing >15% AND GPU utilization dropping >=12 points).
    if reference.power_watts > 50.0
        && candidate.power_watts < reference.power_watts * 0.85
        && candidate.gpu_util_pct + 12.0 <= reference.gpu_util_pct
    {
        return false;
    }

    if let (Some(cand_fps), Some(ref_fps)) = (candidate.fps, reference.fps) {
        if ref_fps > 5.0 && cand_fps >= ref_fps * min_ratio {
            return true;
        }
        // If FPS is accurately measured and regressed noticeably, reject even if wattage rose.
        if ref_fps > 5.0 && cand_fps < ref_fps * 0.97 {
            return false;
        }
    }
    let power_ok =
        reference.power_watts > 20.0 && candidate.power_watts >= reference.power_watts * min_ratio;
    let util_ok = candidate.gpu_util_pct >= reference.gpu_util_pct + min_util_delta;
    power_ok || util_ok
}

struct ManagedProcess {
    exe_name: String,
    controller: ProcessController,
    handle_denied: bool,
}

pub struct ShimEngine {
    topo: CpuTopology,
    poll_interval_ms: u64,
    gpu: Option<GpuTelemetry>,
    cpu: CpuTracker,
    present: Option<PresentTracker>,
    parking: Option<CoreParkingController>,
    tray: Option<Arc<TrayBridge>>,
    managed: HashMap<u32, ManagedProcess>,
    parked_for_pid: Option<u32>,
    tick_counter: u64,
    cached_refresh_hz: Option<u32>,
    was_paused: bool,
}

impl ShimEngine {
    pub fn new(topo: CpuTopology, poll_interval_ms: u64) -> Result<Self> {
        Self::new_with_tray(topo, poll_interval_ms, None)
    }

    pub fn new_with_tray(
        topo: CpuTopology,
        poll_interval_ms: u64,
        tray: Option<Arc<TrayBridge>>,
    ) -> Result<Self> {
        let gpu = match GpuTelemetry::init() {
            Ok(g) => Some(g),
            Err(e) => {
                warn!(
                    "NVIDIA NVML unavailable at startup ({e:#}); running in standby mode and retrying periodically."
                );
                None
            }
        };
        let cpu = CpuTracker::new();
        let present = PresentTracker::try_start();
        let parking = CoreParkingController::new().ok();
        let cached_refresh_hz = query_display_refresh_hz();

        Ok(Self {
            topo,
            poll_interval_ms: poll_interval_ms.clamp(100, 2000),
            gpu,
            cpu,
            present,
            parking,
            tray,
            managed: HashMap::new(),
            parked_for_pid: None,
            tick_counter: 0,
            cached_refresh_hz,
            was_paused: false,
        })
    }

    pub fn run_loop(&mut self, running: Arc<AtomicBool>) -> Result<()> {
        let poll_dur = Duration::from_millis(self.poll_interval_ms);
        let etw_state = if self.present.is_some() {
            "ETW Present FPS active"
        } else {
            "NVML+CPU mode (run as Admin for ETW FPS)"
        };
        let enforcement_mode = if self.topo.is_multi_group() {
            format!("{} groups via CPU Sets", self.topo.processor_group_count)
        } else {
            "1 group via AffinityMask".to_string()
        };
        info!(
            "GameShim dynamic controller active ({}C/{}T across {} CCDs [{}], display={}Hz, {}, poll={}ms).",
            self.topo.physical_core_count,
            self.topo.logical_thread_count,
            self.topo.ccds.len(),
            enforcement_mode,
            self.cached_refresh_hz.unwrap_or(0),
            etw_state,
            poll_dur.as_millis()
        );

        while running.load(Ordering::Relaxed) {
            if let Err(e) = self.tick() {
                warn!("Telemetry tick error: {e:#}");
            }
            std::thread::sleep(poll_dur);
        }

        self.shutdown_restore();
        info!("GameShim stopped cleanly (all threads unrestricted).");
        Ok(())
    }

    fn shutdown_restore(&mut self) {
        for (&pid, proc_state) in &self.managed {
            if proc_state.controller.current_tier() != AllocationTier::FullSystem {
                let _ = apply_process_tier(pid, &self.topo, AllocationTier::FullSystem);
            }
        }
        self.managed.clear();
        if let Some(parking) = &mut self.parking {
            let _ = parking.restore();
        }
        self.parked_for_pid = None;
    }

    fn tick(&mut self) -> Result<()> {
        self.tick_counter += 1;
        if self.tick_counter.is_multiple_of(40) {
            self.cached_refresh_hz = query_display_refresh_hz();
        }

        let procs = list_processes()?;
        let proc_names: HashMap<u32, String> =
            procs.iter().map(|p| (p.pid, p.exe_name.clone())).collect();

        // Prune exited processes
        self.managed.retain(|pid, _| proc_names.contains_key(pid));

        if self.gpu.is_none() && self.tick_counter % 40 == 1 {
            self.gpu = GpuTelemetry::init().ok();
        }

        let snap_opt = self.gpu.as_mut().and_then(|g| g.sample().ok());

        // Handle manual Force Reset or Paused toggle from the System Tray UI
        if let Some(tray) = self.tray.clone() {
            if tray.take_force_reset() {
                self.shutdown_restore();
                let _ = restore_all_process_tiers(&self.topo);
                let _ = CoreParkingController::force_unpark_100();
            }

            let paused_now = tray.is_paused();
            if paused_now {
                if !self.was_paused {
                    self.shutdown_restore();
                    self.was_paused = true;
                }
                self.publish_tray_state(snap_opt.as_ref(), None, None, true);
                return Ok(());
            } else if self.was_paused {
                self.was_paused = false;
            }
        }

        let Some(snap) = snap_opt else {
            self.publish_tray_state(None, None, None, false);
            return Ok(());
        };

        let fg = foreground_process();
        let fg_pid = fg.as_ref().map(|f| f.pid);

        // Build candidate PID set: all non-OS graphics-context processes + any currently managed PIDs.
        let mut candidate_pids: HashSet<u32> = self.managed.keys().copied().collect();
        for &pid in snap.graphics_vram_bytes.keys() {
            if let Some(name) = proc_names.get(&pid)
                && !is_protected_os_process(pid, name)
            {
                candidate_pids.insert(pid);
            }
        }
        if let Some(f) = &fg
            && !is_protected_os_process(f.pid, &f.exe_name)
        {
            candidate_pids.insert(f.pid);
        }

        let cpu_threads = self.cpu.sample_processes(&candidate_pids);

        // Release OS Core Parking immediately if the parked anti-cheat game lost foreground focus or exited
        if let Some(parked_pid) = self.parked_for_pid {
            let keep_parked = fg_pid == Some(parked_pid)
                && proc_names.contains_key(&parked_pid)
                && snap.is_p0
                && snap.sm_clock_mhz >= 1500;
            if !keep_parked {
                if let Some(parking) = &mut self.parking {
                    let _ = parking.restore();
                }
                self.parked_for_pid = None;
            }
        }

        if !self.topo.is_multi_ccd_or_smt() {
            self.publish_tray_state(Some(&snap), None, None, false);
            return Ok(());
        }

        // Identify the single primary active 3D workload (if any) across graphics-context processes.
        let active_target_pid =
            self.select_primary_3d_pid(&snap, &proc_names, &cpu_threads, fg.as_ref());

        let ccd_phys_cores = self
            .topo
            .thread_capacity_for(AllocationTier::SingleCcdPhysical);
        let ccd_smt_threads = self.topo.thread_capacity_for(AllocationTier::SingleCcdSmt);

        // First, release any previously constrained process that is no longer the primary 3D target.
        let stale_pids: Vec<u32> = self
            .managed
            .keys()
            .copied()
            .filter(|&pid| Some(pid) != active_target_pid)
            .collect();

        for pid in stale_pids {
            if let Some(m) = self.managed.get_mut(&pid)
                && m.controller.current_tier() != AllocationTier::FullSystem
            {
                if matches!(
                    apply_process_tier(pid, &self.topo, AllocationTier::FullSystem),
                    AffinityOutcome::Applied | AffinityOutcome::AlreadySet
                ) {
                    info!(
                        "[Release] {} (PID {}) -> full_system ({}T)",
                        m.exe_name, pid, self.topo.logical_thread_count
                    );
                }
                m.controller = ProcessController::new();
            }
        }

        let Some(target_pid) = active_target_pid else {
            self.publish_tray_state(Some(&snap), None, None, false);
            return Ok(());
        };

        let exe_name = proc_names
            .get(&target_pid)
            .cloned()
            .unwrap_or_else(|| format!("PID-{target_pid}"));

        let present_stats = self
            .present
            .as_ref()
            .and_then(|pt| pt.stats_for_pid(target_pid));
        let active_threads = cpu_threads.get(&target_pid).copied().unwrap_or(0.0);

        let frame = TelemetryFrame {
            is_p0: snap.is_p0,
            sm_clock_mhz: snap.sm_clock_mhz,
            gpu_util_pct: snap.gpu_util_pct,
            enc_dec_util_pct: snap.enc_util_pct.saturating_add(snap.dec_util_pct),
            power_watts: snap.power_watts,
            power_limit_watts: snap.power_limit_watts,
            active_cpu_threads: active_threads,
            total_logical_threads: self.topo.logical_thread_count,
            ccd_phys_cores,
            ccd_smt_threads,
            display_refresh_hz: self.cached_refresh_hz,
            present: present_stats,
        };

        let entry = self
            .managed
            .entry(target_pid)
            .or_insert_with(|| ManagedProcess {
                exe_name: exe_name.clone(),
                controller: ProcessController::new(),
                handle_denied: false,
            });

        // If handle access was blocked by kernel anti-cheat, manage Tier-2 OS Core Parking dynamically.
        if entry.handle_denied {
            if fg_pid == Some(target_pid)
                && frame.is_active_3d_demand()
                && !frame.is_gpu_saturated()
                && !frame.is_heavy_multi_ccd_compute()
                && !frame.is_display_demand_satisfied()
                && let Some(parking) = &mut self.parking
            {
                let pct = self.topo.primary_ccd_core_percentage();
                if parking.engage_primary_ccd_parking(pct).is_ok() {
                    self.parked_for_pid = Some(target_pid);
                }
            }
            let parked_tier = if self.parked_for_pid == Some(target_pid) {
                AllocationTier::SingleCcdSmt
            } else {
                AllocationTier::FullSystem
            };
            self.publish_tray_state(
                Some(&snap),
                Some((&exe_name, parked_tier)),
                present_stats.map(|p| p.fps),
                false,
            );
            return Ok(());
        }

        let api_name = if self.topo.is_multi_group() {
            "SetProcessDefaultCpuSets"
        } else {
            "SetProcessAffinityMask"
        };

        match entry.controller.step(&frame) {
            ControlDecision::Hold(_) => {}
            ControlDecision::Transition { to, reason } => {
                let target_desc = self.topo.format_tier_target(to);
                match apply_process_tier(target_pid, &self.topo, to) {
                    AffinityOutcome::Applied | AffinityOutcome::AlreadySet => {
                        info!(
                            "[Dynamic] {} (PID {}) -> {} ({}) | {}",
                            entry.exe_name, target_pid, to, target_desc, reason
                        );
                    }
                    AffinityOutcome::AccessDenied => {
                        entry.handle_denied = true;
                        entry.controller = ProcessController::new();
                        warn!(
                            "[Dynamic] {} (PID {}) blocked {}; switching to focus-scoped OS Core Parking fallback",
                            entry.exe_name, target_pid, api_name
                        );
                        if fg_pid == Some(target_pid)
                            && let Some(parking) = &mut self.parking
                        {
                            let pct = self.topo.primary_ccd_core_percentage();
                            if parking.engage_primary_ccd_parking(pct).is_ok() {
                                self.parked_for_pid = Some(target_pid);
                            }
                        }
                    }
                    AffinityOutcome::Failed(err) => {
                        warn!(
                            "[Dynamic] {} failed on {} (PID {}): Win32 error {}",
                            api_name, entry.exe_name, target_pid, err
                        );
                        entry.controller = ProcessController::new();
                    }
                }
            }
            ControlDecision::Locked { tier, summary } => {
                let target_desc = self.topo.format_tier_target(tier);
                match apply_process_tier(target_pid, &self.topo, tier) {
                    AffinityOutcome::Applied | AffinityOutcome::AlreadySet => {
                        info!(
                            "[Locked]  {} (PID {}) -> {} ({}) | {}",
                            entry.exe_name, target_pid, tier, target_desc, summary
                        );
                    }
                    AffinityOutcome::AccessDenied => {
                        entry.handle_denied = true;
                        entry.controller = ProcessController::new();
                    }
                    AffinityOutcome::Failed(err) => {
                        warn!(
                            "[Locked] {} failed on {} (PID {}): Win32 error {}",
                            api_name, entry.exe_name, target_pid, err
                        );
                        entry.controller = ProcessController::new();
                    }
                }
            }
        }

        let current_tier = self
            .managed
            .get(&target_pid)
            .map(|m| m.controller.current_tier())
            .unwrap_or(AllocationTier::FullSystem);
        self.publish_tray_state(
            Some(&snap),
            Some((&exe_name, current_tier)),
            present_stats.map(|p| p.fps),
            false,
        );

        Ok(())
    }

    fn publish_tray_state(
        &self,
        snap: Option<&GpuSnapshot>,
        active_app: Option<(&str, AllocationTier)>,
        fps: Option<f32>,
        paused: bool,
    ) {
        let Some(tray) = &self.tray else {
            return;
        };

        let gpu_line = if let Some(snap) = snap {
            let short_gpu = snap
                .name
                .strip_prefix("NVIDIA GeForce ")
                .or_else(|| snap.name.strip_prefix("NVIDIA "))
                .unwrap_or(&snap.name);

            let fps_suffix = fps
                .filter(|&f| f >= 5.0)
                .map(|f| format!(" | {f:.0} FPS"))
                .unwrap_or_default();

            format!(
                "{short_gpu}: {}% | {:.0}W | {}°C{fps_suffix}",
                snap.gpu_util_pct, snap.power_watts, snap.temp_c
            )
        } else {
            "GPU: NVIDIA NVML not detected (Standby)".to_string()
        };

        let (visual, menu_status_line, tooltip) = if paused {
            let status = format!("Paused ({}T Unrestricted)", self.topo.logical_thread_count);
            let tip = format!("GameShim — {status}\n{gpu_line}");
            (TrayVisualState::Paused, status, tip)
        } else if let Some((exe, tier)) = active_app {
            if tier != AllocationTier::FullSystem {
                let tier_short = match tier {
                    AllocationTier::SingleCcdPhysical => format!(
                        "CCD1 {}C/{}T",
                        self.topo.thread_capacity_for(tier),
                        self.topo.thread_capacity_for(tier)
                    ),
                    AllocationTier::SingleCcdSmt => {
                        format!("CCD1 {}T SMT", self.topo.thread_capacity_for(tier))
                    }
                    AllocationTier::FullSystem => {
                        format!("Full {}T", self.topo.logical_thread_count)
                    }
                };
                let status = format!("Active: {exe} ({tier_short})");
                let tip = format!("GameShim — {tier_short}\nApp: {exe}\n{gpu_line}");
                (TrayVisualState::ActiveLocked, status, tip)
            } else {
                let status = format!("Full {}T ({exe})", self.topo.logical_thread_count);
                let tip = format!(
                    "GameShim — Auto (Full {}T)\n3D: {exe}\n{gpu_line}",
                    self.topo.logical_thread_count
                );
                (TrayVisualState::Monitoring, status, tip)
            }
        } else {
            let status = format!("Auto — Full {}T Ready", self.topo.logical_thread_count);
            let tip = format!("GameShim — {status}\n{gpu_line}");
            (TrayVisualState::Monitoring, status, tip)
        };

        // Refresh tooltip either immediately on visual state change or every ~2s (8 ticks) for wattage/temp
        let prev = tray.read_snapshot();
        if prev.visual != visual || self.tick_counter % 8 == 1 {
            tray.publish_snapshot(TrayStatusSnapshot {
                visual,
                menu_status_line,
                menu_gpu_line: gpu_line,
                tooltip,
            });
        }
    }

    fn select_primary_3d_pid(
        &self,
        snap: &GpuSnapshot,
        proc_names: &HashMap<u32, String>,
        cpu_threads: &HashMap<u32, f32>,
        fg: Option<&ProcEntry>,
    ) -> Option<u32> {
        let fg_pid = fg.map(|f| f.pid);
        let mut best: Option<(u32, i64)> = None;

        for (&pid, &vram_bytes) in &snap.graphics_vram_bytes {
            let Some(name) = proc_names.get(&pid) else {
                continue;
            };
            if is_protected_os_process(pid, name) {
                continue;
            }

            let threads = cpu_threads.get(&pid).copied().unwrap_or(0.0);
            let sm_util = snap
                .proc_gpu_util
                .get(&pid)
                .map(|u| u.sm_util_pct)
                .unwrap_or(0);
            let fps = self
                .present
                .as_ref()
                .and_then(|pt| pt.stats_for_pid(pid))
                .map(|s| s.fps)
                .unwrap_or(0.0);
            let is_fg = fg_pid == Some(pid);
            let already_constrained = self
                .managed
                .get(&pid)
                .map(|m| m.controller.current_tier() != AllocationTier::FullSystem)
                .unwrap_or(false);

            // Must show genuine live execution activity (rendering frames, burning GPU SM, foreground CPU, or currently constrained).
            let has_live_activity =
                fps >= 10.0 || sm_util >= 5 || (is_fg && threads >= 0.5) || already_constrained;
            if !has_live_activity {
                continue;
            }

            let vram_mb = (vram_bytes / (1024 * 1024)).min(16_384) as i64;
            let mut score: i64 = 0;
            if fps >= 10.0 {
                score += 1_200 + (fps.min(500.0) as i64);
            }
            if sm_util > 0 {
                score += (sm_util as i64) * 15;
            }
            if is_fg {
                score += 600;
            }
            if already_constrained {
                score += 400; // Hysteresis so clicking a terminal window doesn't drop an active benchmark
            }
            score += vram_mb / 16;
            score += (threads * 20.0) as i64;

            if best.map(|(_, b)| score > b).unwrap_or(true) {
                best = Some((pid, score));
            }
        }

        best.map(|(pid, _)| pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_7970x_frame() -> TelemetryFrame {
        TelemetryFrame {
            is_p0: true,
            sm_clock_mhz: 2750,
            gpu_util_pct: 36,
            enc_dec_util_pct: 0,
            power_watts: 265.0,
            power_limit_watts: 575.0,
            active_cpu_threads: 8.5,
            total_logical_threads: 64,
            ccd_phys_cores: 8,
            ccd_smt_threads: 16,
            display_refresh_hz: Some(120),
            present: Some(PresentStats {
                fps: 55.0,
                one_pct_low_fps: 44.0,
                frame_time_cv: 0.12,
            }),
        }
    }

    #[test]
    fn contracts_to_ccd_physical_on_starved_3d_and_emits_locked_summary() {
        // Simulates Time Spy Extreme GT1 / GT2: 64T starved (36% GPU, 55 FPS) -> 8C/8T (98% GPU, 152 FPS).
        let mut ctrl = ProcessController::new();
        let starved = base_7970x_frame();

        for _ in 0..3 {
            assert_eq!(
                ctrl.step(&starved),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }
        match ctrl.step(&starved) {
            ControlDecision::Transition { to, .. } => {
                assert_eq!(to, AllocationTier::SingleCcdPhysical);
            }
            other => panic!("Expected transition to SingleCcdPhysical, got {other:?}"),
        }

        let mut fed = starved;
        fed.gpu_util_pct = 98;
        fed.power_watts = 555.0;
        fed.active_cpu_threads = 7.2;
        fed.present = Some(PresentStats {
            fps: 152.0,
            one_pct_low_fps: 128.0,
            frame_time_cv: 0.08,
        });

        let mut locked_msg = None;
        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            if let ControlDecision::Locked { tier, summary } = ctrl.step(&fed) {
                assert_eq!(tier, AllocationTier::SingleCcdPhysical);
                locked_msg = Some(summary);
            }
        }
        let msg = locked_msg.expect("Should emit ControlDecision::Locked with before/after gain");
        assert!(msg.contains("36% -> 98%"), "Unexpected summary: {msg}");
        assert!(
            msg.contains("55.0 -> 152.0 FPS"),
            "Unexpected summary: {msg}"
        );
        assert_eq!(ctrl.current_tier(), AllocationTier::SingleCcdPhysical);
    }

    #[test]
    fn leaves_cpu_physics_test_and_shader_compile_unrestricted() {
        let mut ctrl = ProcessController::new();

        // 1. Time Spy Stage 3 CPU Test: SM clock ~800 MHz (non-P0), 12% GPU util, 40.5 threads
        let mut cpu_test = base_7970x_frame();
        cpu_test.is_p0 = false;
        cpu_test.sm_clock_mhz = 800;
        cpu_test.gpu_util_pct = 12;
        cpu_test.power_watts = 110.0;
        cpu_test.active_cpu_threads = 40.5;
        for _ in 0..10 {
            assert_eq!(
                ctrl.step(&cpu_test),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        // 2. UE5 Shader Compilation in P0 menu: 48 active CPU threads while GPU sits at 30%
        let mut shader_compile = base_7970x_frame();
        shader_compile.active_cpu_threads = 48.0;
        shader_compile.gpu_util_pct = 30;
        for _ in 0..10 {
            assert_eq!(
                ctrl.step(&shader_compile),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }
    }

    #[test]
    fn filters_high_fps_menus_and_low_wattage_ui_while_optimizing_stuttery_scenes() {
        let mut ctrl = ProcessController::new();

        // 1. Low-wattage Cyberpunk menu: 50% util at 144W (< 28% of 575W) and 452 FPS
        let mut menu_ui = base_7970x_frame();
        menu_ui.gpu_util_pct = 50;
        menu_ui.power_watts = 144.0;
        menu_ui.present = Some(PresentStats {
            fps: 452.2,
            one_pct_low_fps: 302.2,
            frame_time_cv: 0.08,
        });
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&menu_ui),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        // 2. Smooth gameplay exceeding 120 Hz monitor on both avg and 1% lows (222 FPS / 205 1% low)
        let mut smooth_high_fps = base_7970x_frame();
        smooth_high_fps.gpu_util_pct = 78;
        smooth_high_fps.power_watts = 410.0;
        smooth_high_fps.present = Some(PresentStats {
            fps: 222.9,
            one_pct_low_fps: 205.4,
            frame_time_cv: 0.04,
        });
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&smooth_high_fps),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        // 3. Stuttery high-avg-FPS scene where 1% lows dip below 120 Hz (138 FPS avg, 72 FPS 1% low!) -> SHOULD optimize!
        let mut stuttery = base_7970x_frame();
        stuttery.gpu_util_pct = 62;
        stuttery.power_watts = 340.0;
        stuttery.present = Some(PresentStats {
            fps: 138.0,
            one_pct_low_fps: 72.0,
            frame_time_cv: 0.22,
        });
        let mut triggered = false;
        for _ in 0..4 {
            if let ControlDecision::Transition { to, .. } = ctrl.step(&stuttery) {
                assert_eq!(to, AllocationTier::SingleCcdPhysical);
                triggered = true;
            }
        }
        assert!(
            triggered,
            "Stuttery scene with 72 FPS 1% lows on 120Hz display should be optimized"
        );
    }

    #[test]
    fn filters_coast_down_cliff_when_exiting_gameplay_into_menu_or_results() {
        let mut ctrl = ProcessController::new();

        // Simulate 4 ticks coasting down from 575W gameplay onto Cyberpunk's static Results screen:
        // Tick 1: 68% util, 490W -> Tick 2: 42% util, 410W -> Tick 3: 25% util, 350W -> Tick 4: 21% util, 290W
        let sequence = [(68, 490.0), (42, 410.0), (25, 350.0), (21, 290.0)];
        for (util, watts) in sequence {
            let mut f = base_7970x_frame();
            f.gpu_util_pct = util;
            f.power_watts = watts;
            f.present = Some(PresentStats {
                fps: 95.0,
                one_pct_low_fps: 55.0,
                frame_time_cv: 0.25,
            });
            assert_eq!(
                ctrl.step(&f),
                ControlDecision::Hold(AllocationTier::FullSystem),
                "Coast-down cliff must not trigger false single-CCD probe"
            );
        }
        assert_eq!(ctrl.current_tier(), AllocationTier::FullSystem);
    }

    #[test]
    fn leaves_gpu_saturated_and_120hz_capped_games_unrestricted() {
        let mut ctrl = ProcessController::new();

        // Steel Nomad: 99% GPU load, 570W
        let mut steel_nomad = base_7970x_frame();
        steel_nomad.gpu_util_pct = 99;
        steel_nomad.power_watts = 570.0;
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&steel_nomad),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        // 120 Hz V-Sync / Reflex capped game at 55% GPU load
        let mut capped_120 = base_7970x_frame();
        capped_120.gpu_util_pct = 55;
        capped_120.present = Some(PresentStats {
            fps: 119.8,
            one_pct_low_fps: 118.5,
            frame_time_cv: 0.02,
        });
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&capped_120),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }
    }

    #[test]
    fn expands_back_to_full_system_when_locked_process_enters_cpu_phase() {
        let mut ctrl = ProcessController::new();
        let starved = base_7970x_frame();
        for _ in 0..4 {
            let _ = ctrl.step(&starved);
        }
        let mut fed = starved;
        fed.gpu_util_pct = 97;
        fed.power_watts = 545.0;
        fed.active_cpu_threads = 6.5;
        for _ in 0..6 {
            let _ = ctrl.step(&fed);
        }
        assert_eq!(ctrl.current_tier(), AllocationTier::SingleCcdPhysical);

        // Same PID suddenly transitions into a CPU-heavy loading / shader / physics phase (GPU drops out of P0, 8 cores pegged at 7.6/8)
        let mut mid_game_load = fed;
        mid_game_load.is_p0 = false;
        mid_game_load.sm_clock_mhz = 600;
        mid_game_load.gpu_util_pct = 5;
        mid_game_load.power_watts = 85.0;
        mid_game_load.active_cpu_threads = 7.6;

        assert_eq!(
            ctrl.step(&mid_game_load),
            ControlDecision::Hold(AllocationTier::SingleCcdPhysical)
        );
        assert_eq!(
            ctrl.step(&mid_game_load),
            ControlDecision::Hold(AllocationTier::SingleCcdPhysical)
        );
        match ctrl.step(&mid_game_load) {
            ControlDecision::Transition { to, .. } => {
                assert_eq!(to, AllocationTier::FullSystem);
            }
            other => panic!("Expected immediate expansion to FullSystem, got {other:?}"),
        }
    }

    #[test]
    fn probes_smt_when_8_physical_cores_saturate_and_picks_higher_throughput() {
        let mut ctrl = ProcessController::new();
        let starved = base_7970x_frame();
        for _ in 0..4 {
            let _ = ctrl.step(&starved);
        }

        // On 8C/8T, all 8 cores saturate (7.2 / 8 = 90%) while GPU only reaches 75% (420W, 95 FPS)
        let mut phys_saturated = starved;
        phys_saturated.gpu_util_pct = 75;
        phys_saturated.power_watts = 420.0;
        phys_saturated.active_cpu_threads = 7.2;
        phys_saturated.present = Some(PresentStats {
            fps: 95.0,
            one_pct_low_fps: 80.0,
            frame_time_cv: 0.09,
        });

        let mut saw_smt_probe = false;
        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            if let ControlDecision::Transition { to, .. } = ctrl.step(&phys_saturated) {
                assert_eq!(to, AllocationTier::SingleCcdSmt);
                saw_smt_probe = true;
            }
        }
        assert!(
            saw_smt_probe,
            "Should probe SingleCcdSmt when 8 cores saturate"
        );

        // Suppose SingleCcdSmt (8C/16T) drives 112 FPS (+18%) and 495W
        let mut smt_better = phys_saturated;
        smt_better.gpu_util_pct = 89;
        smt_better.power_watts = 495.0;
        smt_better.active_cpu_threads = 12.4;
        smt_better.present = Some(PresentStats {
            fps: 112.0,
            one_pct_low_fps: 96.0,
            frame_time_cv: 0.06,
        });

        let mut locked_smt = false;
        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            if let ControlDecision::Locked { tier, summary } = ctrl.step(&smt_better) {
                assert_eq!(tier, AllocationTier::SingleCcdSmt);
                assert!(summary.contains("SMT outperformed physical-only"));
                locked_smt = true;
            }
        }
        assert!(locked_smt);
        assert_eq!(ctrl.current_tier(), AllocationTier::SingleCcdSmt);
    }

    #[test]
    fn reverts_to_full_system_with_cooldown_when_60fps_menu_cap_shows_zero_gain() {
        let mut ctrl = ProcessController::new();
        let mut menu_60 = base_7970x_frame();
        menu_60.gpu_util_pct = 32;
        menu_60.power_watts = 210.0;
        menu_60.active_cpu_threads = 2.0;
        menu_60.present = Some(PresentStats {
            fps: 60.0,
            one_pct_low_fps: 59.5,
            frame_time_cv: 0.01,
        });

        for _ in 0..4 {
            let _ = ctrl.step(&menu_60);
        }
        assert_eq!(ctrl.current_tier(), AllocationTier::SingleCcdPhysical);

        // Still 60.0 FPS and 208W on SingleCcdPhysical -> should revert to FullSystem
        menu_60.power_watts = 208.0;
        let mut reverted = false;
        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            if let ControlDecision::Transition { to, .. } = ctrl.step(&menu_60) {
                assert_eq!(to, AllocationTier::FullSystem);
                reverted = true;
            }
        }
        assert!(
            reverted,
            "Should revert to FullSystem when 60 FPS cap shows zero gain"
        );
    }

    #[test]
    fn leaves_ue5_animated_shader_compile_unrestricted_while_optimizing_17t_dx11_games() {
        let mut ctrl = ProcessController::new();

        // 1. Borderlands 4 animated 3D shader pre-compile: 76% GPU, 348W, 22.6 CPU threads (>18.88 CCD overflow)
        let mut bl4_shader_screen = base_7970x_frame();
        bl4_shader_screen.gpu_util_pct = 76;
        bl4_shader_screen.power_watts = 348.0;
        bl4_shader_screen.active_cpu_threads = 22.6;
        bl4_shader_screen.present = Some(PresentStats {
            fps: 92.5,
            one_pct_low_fps: 36.6,
            frame_time_cv: 0.28,
        });
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&bl4_shader_screen),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        // 2. Fire Strike Ultra GT1: 74% GPU, 280W, 17.6 CPU threads (<18.88) -> MUST still trigger!
        let mut fire_strike_gt1 = base_7970x_frame();
        fire_strike_gt1.gpu_util_pct = 74;
        fire_strike_gt1.power_watts = 280.0;
        fire_strike_gt1.active_cpu_threads = 17.6;
        fire_strike_gt1.present = Some(PresentStats {
            fps: 86.8,
            one_pct_low_fps: 35.9,
            frame_time_cv: 0.26,
        });
        let mut triggered = false;
        for _ in 0..4 {
            if let ControlDecision::Transition { to, .. } = ctrl.step(&fire_strike_gt1) {
                assert_eq!(to, AllocationTier::SingleCcdPhysical);
                triggered = true;
            }
        }
        assert!(
            triggered,
            "17.6-thread DX11 game must remain eligible for single-CCD optimization"
        );

        // 3. Reject phantom UI FPS gains where GPU wattage collapses >15% & util drops >=12 pts (348W -> 250W, 76% -> 57%)
        let base_avg = WindowAverage {
            power_watts: 348.0,
            gpu_util_pct: 76.0,
            active_threads: 17.0,
            fps: Some(92.5),
            one_pct_low_fps: Some(36.6),
        };
        let choked_avg = WindowAverage {
            power_watts: 250.0,
            gpu_util_pct: 57.0,
            active_threads: 7.8,
            fps: Some(109.4),
            one_pct_low_fps: Some(69.4),
        };
        assert!(!improved_over(&choked_avg, &base_avg, 1.04, 5.0));
    }

    #[test]
    fn backs_off_exponentially_on_60fps_cutscene_and_wakes_immediately_on_scene_shift() {
        let mut ctrl = ProcessController::new();
        let mut cutscene_60 = base_7970x_frame();
        cutscene_60.gpu_util_pct = 48;
        cutscene_60.power_watts = 240.0;
        cutscene_60.active_cpu_threads = 5.0;
        cutscene_60.present = Some(PresentStats {
            fps: 60.0,
            one_pct_low_fps: 57.5,
            frame_time_cv: 0.02,
        });

        // Simulate 180 seconds (720 ticks at 250ms) of a 3-minute 60 FPS cutscene.
        // Without backoff this probed ~21 times; with exponential backoff (6s -> 24s -> 90s -> 300s) it probes <=4 times!
        let mut probe_count = 0;
        for _ in 0..720 {
            if let ControlDecision::Transition {
                to: AllocationTier::SingleCcdPhysical,
                ..
            } = ctrl.step(&cutscene_60)
            {
                probe_count += 1;
            }
        }
        assert!(
            (1..=4).contains(&probe_count),
            "Expected exponential backoff (<=4 probes in 3m cutscene), got {probe_count}"
        );

        // The instant the cutscene ends and real gameplay begins (40.5 FPS, 245W -> FPS shift >18%),
        // CooldownFull wakes immediately and optimizes within 1.25s (5 ticks)!
        let mut gameplay_starved = cutscene_60;
        gameplay_starved.gpu_util_pct = 72;
        gameplay_starved.power_watts = 245.0;
        gameplay_starved.active_cpu_threads = 9.7;
        gameplay_starved.present = Some(PresentStats {
            fps: 40.5,
            one_pct_low_fps: 18.7,
            frame_time_cv: 0.25,
        });
        let mut woke_and_probed = false;
        for _ in 0..6 {
            if let ControlDecision::Transition {
                to: AllocationTier::SingleCcdPhysical,
                ..
            } = ctrl.step(&gameplay_starved)
            {
                woke_and_probed = true;
            }
        }
        assert!(
            woke_and_probed,
            "Cooldown must wake immediately when cutscene transitions to starved gameplay"
        );
    }

    #[test]
    fn recognizes_nvidia_reflex_116fps_cap_on_120hz_display() {
        let mut ctrl = ProcessController::new();

        // Borderlands 4 with Reflex + MFG on 120 Hz monitor (~115.8 FPS cap, 100.6 1% low, 80% GPU)
        let mut reflex_capped = base_7970x_frame();
        reflex_capped.gpu_util_pct = 80;
        reflex_capped.power_watts = 289.0;
        reflex_capped.active_cpu_threads = 7.1;
        reflex_capped.present = Some(PresentStats {
            fps: 115.8,
            one_pct_low_fps: 100.6,
            frame_time_cv: 0.09,
        });
        for _ in 0..8 {
            assert_eq!(
                ctrl.step(&reflex_capped),
                ControlDecision::Hold(AllocationTier::FullSystem),
                "NVIDIA Reflex ~116 FPS cap on 120 Hz display already meets panel demand"
            );
        }
    }

    #[test]
    fn handles_24t_ryzen9_6c_ccds_and_128t_192t_multi_group_threadrippers() {
        // 1. 12C/24T Ryzen 9 (7900X / 9900X with 6C/12T CCDs):
        //    15.5-thread UE5 animated shader compile (> 12 * 1.18 = 14.16T) stays unrestricted on 24T,
        //    while an 8.2-thread starved 3D game contracts to 6C/6T SingleCcdPhysical.
        let mut ctrl_24t = ProcessController::new();
        let mut r9_shader = base_7970x_frame();
        r9_shader.total_logical_threads = 24;
        r9_shader.ccd_phys_cores = 6;
        r9_shader.ccd_smt_threads = 12;
        r9_shader.active_cpu_threads = 15.5;
        for _ in 0..8 {
            assert_eq!(
                ctrl_24t.step(&r9_shader),
                ControlDecision::Hold(AllocationTier::FullSystem)
            );
        }

        let mut r9_game = r9_shader;
        r9_game.active_cpu_threads = 8.2;
        let mut r9_contracted = false;
        for _ in 0..4 {
            if let ControlDecision::Transition { to, reason } = ctrl_24t.step(&r9_game) {
                assert_eq!(to, AllocationTier::SingleCcdPhysical);
                assert!(reason.contains("on 24T"));
                r9_contracted = true;
            }
        }
        assert!(r9_contracted);

        // 2. 64C/128T Threadripper 7980X / 9980X & 96C/192T PRO 7995WX / 9995WX:
        //    Starved 3D scene on 128T/192T contracts to CCD1 8C/8T; 64-thread shader compile stays on FullSystem.
        for total_threads in [128u32, 192u32] {
            let mut ctrl_tr = ProcessController::new();
            let mut tr_shader = base_7970x_frame();
            tr_shader.total_logical_threads = total_threads;
            tr_shader.active_cpu_threads = 64.0;
            for _ in 0..6 {
                assert_eq!(
                    ctrl_tr.step(&tr_shader),
                    ControlDecision::Hold(AllocationTier::FullSystem)
                );
            }

            let mut tr_starved = base_7970x_frame();
            tr_starved.total_logical_threads = total_threads;
            let mut contracted = false;
            for _ in 0..4 {
                if let ControlDecision::Transition { to, reason } = ctrl_tr.step(&tr_starved) {
                    assert_eq!(to, AllocationTier::SingleCcdPhysical);
                    assert!(reason.contains(&format!("on {total_threads}T")));
                    contracted = true;
                }
            }
            assert!(contracted);
        }
    }
}
