use crate::enforcer::{
    apply_process_affinity, foreground_process, is_protected_os_process, list_processes,
    AffinityOutcome, CoreParkingController, ProcEntry,
};
use crate::present::{PresentStats, PresentTracker};
use crate::telemetry::{CpuTracker, GpuSnapshot, GpuTelemetry};
use crate::topology::{query_display_refresh_hz, AllocationTier, CpuTopology};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

const STARVED_TRIGGER_TICKS: u32 = 4; // 1.0s at 250ms poll
const EVAL_WARMUP_TICKS: u32 = 2; // 0.5s clock/scheduler settle
const EVAL_SAMPLE_TICKS: u32 = 4; // 1.0s measurement window
const COOLDOWN_MAX_TICKS: u32 = 24; // 6.0s max quiet time on capped menus unless scene shifts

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
    /// True when the GPU is actively executing a real 3D graphics workload in P0 boost state
    /// (excludes desktop idle, video playback/encode, and pure CPU benchmarks like Time Spy CPU Test).
    pub fn is_active_3d_demand(&self) -> bool {
        if !self.is_p0 || self.sm_clock_mhz < 1500 {
            return false;
        }
        if self.enc_dec_util_pct > self.gpu_util_pct {
            return false;
        }
        let significant_util = self.gpu_util_pct >= 18;
        let significant_power =
            self.power_limit_watts > 10.0 && self.power_watts >= self.power_limit_watts * 0.28;
        significant_util || significant_power
    }

    /// True when the process is executing massive parallel CPU compute across multiple CCDs
    /// (e.g. shader compilation, asset decompression, or 64-thread physics simulation).
    pub fn is_heavy_multi_ccd_compute(&self) -> bool {
        let threshold = (self.total_logical_threads as f32 * 0.42).max(self.ccd_smt_threads as f32 * 1.35);
        self.active_cpu_threads >= threshold
    }

    /// True when the GPU is already well-fed (`>= 90%` utilization or board power limit).
    pub fn is_gpu_saturated(&self) -> bool {
        let power_sat =
            self.power_limit_watts > 10.0 && self.power_watts >= self.power_limit_watts * 0.90;
        self.gpu_util_pct >= 90 || power_sat
    }

    /// True when rendered FPS is cleanly sitting against the display refresh rate cap (V-Sync / G-Sync / Reflex).
    pub fn is_at_display_refresh_cap(&self) -> bool {
        let (Some(hz), Some(p)) = (self.display_refresh_hz, self.present) else {
            return false;
        };
        if hz < 50 {
            return false;
        }
        let target = hz as f32;
        p.fps >= target * 0.95 && p.fps <= target * 1.03 && p.frame_time_cv < 0.06
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct WindowAccumulator {
    ticks: u32,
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
        self.ticks += 1;
        self.power_sum += frame.power_watts;
        self.util_sum += frame.gpu_util_pct as f32;
        self.threads_sum += frame.active_cpu_threads;
        if let Some(p) = frame.present {
            if p.fps > 1.0 {
                self.fps_sum += p.fps;
                self.low_fps_sum += p.one_pct_low_fps;
                self.fps_ticks += 1;
            }
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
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
}

/// Pure per-process closed-loop topology controller.
#[derive(Debug, Clone)]
pub struct ProcessController {
    current_tier: AllocationTier,
    stage: ControlStage,
}

impl ProcessController {
    pub fn new() -> Self {
        Self {
            current_tier: AllocationTier::FullSystem,
            stage: ControlStage::MonitoringFull {
                acc: WindowAccumulator::default(),
            },
        }
    }

    pub fn current_tier(&self) -> AllocationTier {
        self.current_tier
    }

    pub fn step(&mut self, frame: &TelemetryFrame) -> ControlDecision {
        match &mut self.stage {
            ControlStage::MonitoringFull { acc } => {
                let eligible_starved = frame.is_active_3d_demand()
                    && !frame.is_heavy_multi_ccd_compute()
                    && !frame.is_gpu_saturated()
                    && !frame.is_at_display_refresh_cap()
                    && frame.active_cpu_threads >= 0.8;

                if !eligible_starved {
                    acc.reset();
                    return ControlDecision::Hold(AllocationTier::FullSystem);
                }

                acc.record(frame);
                if acc.ticks >= STARVED_TRIGGER_TICKS {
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
                            reason: "3D demand ended during evaluation -> restoring full_system".into(),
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
                    let phys_core_sat =
                        phys.active_threads / (frame.ccd_phys_cores.max(1) as f32);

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
                        self.current_tier = AllocationTier::SingleCcdPhysical;
                        self.stage = ControlStage::LockedActive {
                            tier: AllocationTier::SingleCcdPhysical,
                            low_3d_ticks: 0,
                            smt_pressure_ticks: 0,
                            baseline: base,
                        };
                        debug!(
                            "Locked single_ccd_physical ({:.0}% -> {:.0}% GPU util, {:.0}W -> {:.0}W)",
                            base.gpu_util_pct, phys.gpu_util_pct, base.power_watts, phys.power_watts
                        );
                        return ControlDecision::Hold(AllocationTier::SingleCcdPhysical);
                    } else {
                        let reason = format!(
                            "No throughput gain on single_ccd_physical ({:.0}W vs {:.0}W baseline) -> restoring full_system",
                            phys.power_watts, base.power_watts
                        );
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::CooldownFull {
                            remaining_ticks: COOLDOWN_MAX_TICKS,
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
                            reason: "3D demand ended during SMT evaluation -> restoring full_system".into(),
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
                    let (best_tier, best_avg) = if improved_over(&smt, &phys_avg, 1.03, 4.0) {
                        (AllocationTier::SingleCcdSmt, smt)
                    } else {
                        (AllocationTier::SingleCcdPhysical, phys_avg)
                    };

                    if improved_over(&best_avg, &base, 1.04, 5.0) {
                        let prev = self.current_tier;
                        self.current_tier = best_tier;
                        self.stage = ControlStage::LockedActive {
                            tier: best_tier,
                            low_3d_ticks: 0,
                            smt_pressure_ticks: 0,
                            baseline: base,
                        };
                        if best_tier != prev {
                            return ControlDecision::Transition {
                                to: best_tier,
                                reason: format!(
                                    "Selected {best_tier} ({:.0}% GPU util, {:.0}W vs {:.0}W SMT)",
                                    best_avg.gpu_util_pct, best_avg.power_watts, smt.power_watts
                                ),
                            };
                        }
                        return ControlDecision::Hold(best_tier);
                    } else {
                        self.current_tier = AllocationTier::FullSystem;
                        self.stage = ControlStage::CooldownFull {
                            remaining_ticks: COOLDOWN_MAX_TICKS,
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

                // 2. Dynamic scale-up: if locked on physical-only (8C/8T) and gameplay enters a thread-saturated
                // scene (>=88% of 8 cores while GPU util drops <82%), probe SingleCcdSmt dynamically.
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
                } else {
                    *smt_pressure_ticks = 0;
                }

                ControlDecision::Hold(locked_tier)
            }

            ControlStage::CooldownFull {
                remaining_ticks,
                anchor,
            } => {
                let power_shifted = (frame.power_watts - anchor.power_watts).abs()
                    >= (anchor.power_watts * 0.18).max(25.0);
                let util_shifted =
                    (frame.gpu_util_pct as f32 - anchor.gpu_util_pct).abs() >= 15.0;
                let fps_shifted = match (frame.present, anchor.fps) {
                    (Some(cur), Some(anc)) => (cur.fps - anc).abs() >= (anc * 0.18).max(10.0),
                    _ => false,
                };

                if *remaining_ticks == 0
                    || !frame.is_active_3d_demand()
                    || power_shifted
                    || util_shifted
                    || fps_shifted
                {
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

fn improved_over(
    candidate: &WindowAverage,
    reference: &WindowAverage,
    min_ratio: f32,
    min_util_delta: f32,
) -> bool {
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
    gpu: GpuTelemetry,
    cpu: CpuTracker,
    present: Option<PresentTracker>,
    parking: Option<CoreParkingController>,
    managed: HashMap<u32, ManagedProcess>,
    parked_for_pid: Option<u32>,
    tick_counter: u64,
    cached_refresh_hz: Option<u32>,
}

impl ShimEngine {
    pub fn new(topo: CpuTopology, poll_interval_ms: u64) -> Result<Self> {
        let gpu = GpuTelemetry::init()?;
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
            managed: HashMap::new(),
            parked_for_pid: None,
            tick_counter: 0,
            cached_refresh_hz,
        })
    }

    pub fn run_loop(&mut self, running: Arc<AtomicBool>) -> Result<()> {
        let poll_dur = Duration::from_millis(self.poll_interval_ms);
        let etw_state = if self.present.is_some() {
            "ETW Present FPS active"
        } else {
            "NVML+CPU mode (run as Admin for ETW FPS)"
        };
        info!(
            "GameShim dynamic controller active ({}C/{}T across {} CCDs, display={}Hz, {}, poll={}ms).",
            self.topo.physical_core_count,
            self.topo.logical_thread_count,
            self.topo.ccds.len(),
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
        let full_mask = self.topo.mask_for(AllocationTier::FullSystem);
        for (&pid, proc_state) in &self.managed {
            if proc_state.controller.current_tier() != AllocationTier::FullSystem {
                let _ = apply_process_affinity(pid, full_mask);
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
        if self.tick_counter % 40 == 0 {
            self.cached_refresh_hz = query_display_refresh_hz();
        }

        let procs = list_processes()?;
        let proc_names: HashMap<u32, String> =
            procs.iter().map(|p| (p.pid, p.exe_name.clone())).collect();

        // Prune exited processes
        self.managed.retain(|pid, _| proc_names.contains_key(pid));

        let snap = self.gpu.sample()?;
        let fg = foreground_process();
        let fg_pid = fg.as_ref().map(|f| f.pid);

        // Build candidate PID set: all non-OS graphics-context processes + any currently managed PIDs.
        let mut candidate_pids: HashSet<u32> = self.managed.keys().copied().collect();
        for &pid in snap.graphics_vram_bytes.keys() {
            if let Some(name) = proc_names.get(&pid) {
                if !is_protected_os_process(pid, name) {
                    candidate_pids.insert(pid);
                }
            }
        }
        if let Some(f) = &fg {
            if !is_protected_os_process(f.pid, &f.exe_name) {
                candidate_pids.insert(f.pid);
            }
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
            return Ok(());
        }

        // Identify the single primary active 3D workload (if any) across graphics-context processes.
        let active_target_pid = self.select_primary_3d_pid(&snap, &proc_names, &cpu_threads, fg.as_ref());

        let full_mask = self.topo.mask_for(AllocationTier::FullSystem);
        let ccd_phys_cores = self.topo.thread_capacity_for(AllocationTier::SingleCcdPhysical);
        let ccd_smt_threads = self.topo.thread_capacity_for(AllocationTier::SingleCcdSmt);

        // First, release any previously constrained process that is no longer the primary 3D target.
        let stale_pids: Vec<u32> = self
            .managed
            .keys()
            .copied()
            .filter(|&pid| Some(pid) != active_target_pid)
            .collect();

        for pid in stale_pids {
            if let Some(m) = self.managed.get_mut(&pid) {
                if m.controller.current_tier() != AllocationTier::FullSystem {
                    if matches!(
                        apply_process_affinity(pid, full_mask),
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
        }

        let Some(target_pid) = active_target_pid else {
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

        let entry = self.managed.entry(target_pid).or_insert_with(|| ManagedProcess {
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
            {
                if let Some(parking) = &mut self.parking {
                    let pct = self.topo.primary_ccd_core_percentage();
                    if parking.engage_primary_ccd_parking(pct).is_ok() {
                        self.parked_for_pid = Some(target_pid);
                    }
                }
            }
            return Ok(());
        }

        match entry.controller.step(&frame) {
            ControlDecision::Hold(_) => {}
            ControlDecision::Transition { to, reason } => {
                let desired_mask = self.topo.mask_for(to);
                match apply_process_affinity(target_pid, desired_mask) {
                    AffinityOutcome::Applied | AffinityOutcome::AlreadySet => {
                        info!(
                            "[Dynamic] {} (PID {}) -> {} (0x{:016X}) | {}",
                            entry.exe_name, target_pid, to, desired_mask, reason
                        );
                    }
                    AffinityOutcome::AccessDenied => {
                        entry.handle_denied = true;
                        entry.controller = ProcessController::new();
                        warn!(
                            "[Dynamic] {} (PID {}) blocked SetProcessAffinityMask; switching to focus-scoped OS Core Parking fallback",
                            entry.exe_name, target_pid
                        );
                        if fg_pid == Some(target_pid) {
                            if let Some(parking) = &mut self.parking {
                                let pct = self.topo.primary_ccd_core_percentage();
                                if parking.engage_primary_ccd_parking(pct).is_ok() {
                                    self.parked_for_pid = Some(target_pid);
                                }
                            }
                        }
                    }
                    AffinityOutcome::Failed(err) => {
                        warn!(
                            "[Dynamic] SetProcessAffinityMask failed on {} (PID {}): Win32 error {}",
                            entry.exe_name, target_pid, err
                        );
                        entry.controller = ProcessController::new();
                    }
                }
            }
        }

        Ok(())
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
            let has_live_activity = fps >= 10.0
                || sm_util >= 5
                || (is_fg && threads >= 0.5)
                || already_constrained;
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
            active_cpu_threads: 19.5,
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
    fn contracts_to_ccd_physical_on_starved_3d_and_skips_smt_when_saturated() {
        // Simulates Time Spy Extreme GT1 / GT2: 64T starved (36% GPU, 55 FPS) -> 8C/8T (98% GPU, 152 FPS).
        let mut ctrl = ProcessController::new();
        let starved = base_7970x_frame();

        for _ in 0..3 {
            assert_eq!(ctrl.step(&starved), ControlDecision::Hold(AllocationTier::FullSystem));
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

        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            assert_eq!(
                ctrl.step(&fed),
                ControlDecision::Hold(AllocationTier::SingleCcdPhysical)
            );
        }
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
            assert_eq!(ctrl.step(&cpu_test), ControlDecision::Hold(AllocationTier::FullSystem));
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
        assert!(saw_smt_probe, "Should probe SingleCcdSmt when 8 cores saturate");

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

        for _ in 0..(EVAL_WARMUP_TICKS + EVAL_SAMPLE_TICKS) {
            let _ = ctrl.step(&smt_better);
        }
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
        assert!(reverted, "Should revert to FullSystem when 60 FPS cap shows zero gain");
    }
}
