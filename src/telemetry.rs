use anyhow::{Context, Result};
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor};
use nvml_wrapper::enums::device::UsedGpuMemory;
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcGpuUtil {
    pub sm_util_pct: u32,
    pub mem_util_pct: u32,
    pub enc_util_pct: u32,
    pub dec_util_pct: u32,
}

#[derive(Debug, Clone)]
pub struct GpuSnapshot {
    pub name: String,
    pub gpu_util_pct: u32,
    pub mem_util_pct: u32,
    pub enc_util_pct: u32,
    pub dec_util_pct: u32,
    pub power_watts: f32,
    pub power_limit_watts: f32,
    pub sm_clock_mhz: u32,
    pub max_sm_clock_mhz: u32,
    pub temp_c: u32,
    pub is_p0: bool,
    pub pstate: String,
    /// Map of PID -> used VRAM bytes for processes holding a graphics (DirectX/Vulkan/OpenGL) context.
    pub graphics_vram_bytes: HashMap<u32, u64>,
    /// Per-PID GPU utilization samples reported by NVML over the recent sampling window.
    pub proc_gpu_util: HashMap<u32, ProcGpuUtil>,
}

pub struct GpuTelemetry {
    nvml: Nvml,
    device_index: u32,
    last_proc_sample_ts_us: Option<u64>,
}

impl GpuTelemetry {
    pub fn init() -> Result<Self> {
        let nvml = Nvml::init().context("Failed to initialize NVIDIA NVML (nvml.dll)")?;
        Ok(Self {
            nvml,
            device_index: 0,
            last_proc_sample_ts_us: None,
        })
    }

    pub fn sample(&mut self) -> Result<GpuSnapshot> {
        let dev = self
            .nvml
            .device_by_index(self.device_index)
            .context("Failed to open primary NVIDIA GPU")?;

        let name = dev.name().unwrap_or_else(|_| "NVIDIA GPU".to_string());
        let util = dev.utilization_rates().ok();
        let gpu_util_pct = util.as_ref().map(|u| u.gpu).unwrap_or(0);
        let mem_util_pct = util.as_ref().map(|u| u.memory).unwrap_or(0);
        let enc_util_pct = dev
            .encoder_utilization()
            .map(|u| u.utilization)
            .unwrap_or(0);
        let dec_util_pct = dev
            .decoder_utilization()
            .map(|u| u.utilization)
            .unwrap_or(0);

        let power_watts = dev
            .power_usage()
            .map(|mw| mw as f32 / 1000.0)
            .unwrap_or(0.0);
        let power_limit_watts = dev
            .enforced_power_limit()
            .map(|mw| mw as f32 / 1000.0)
            .unwrap_or(0.0);
        let sm_clock_mhz = dev.clock_info(Clock::Graphics).unwrap_or(0);
        let max_sm_clock_mhz = dev.max_clock_info(Clock::Graphics).unwrap_or(0);
        let temp_c = dev.temperature(TemperatureSensor::Gpu).unwrap_or(0);

        let raw_pstate = dev.performance_state().ok();
        let is_p0 = matches!(raw_pstate, Some(PerformanceState::Zero));
        let pstate = raw_pstate
            .map(|p| format!("{p:?}"))
            .unwrap_or_else(|| "Unknown".into());

        let graphics_vram_bytes: HashMap<u32, u64> = dev
            .running_graphics_processes()
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let bytes = match p.used_gpu_memory {
                    UsedGpuMemory::Used(b) => b,
                    UsedGpuMemory::Unavailable => 0,
                };
                (p.pid, bytes)
            })
            .collect();

        let mut proc_gpu_util: HashMap<u32, ProcGpuUtil> = HashMap::new();
        if let Ok(samples) = dev.process_utilization_stats(self.last_proc_sample_ts_us) {
            let mut max_ts = self.last_proc_sample_ts_us.unwrap_or(0);
            for s in samples {
                if s.timestamp > max_ts {
                    max_ts = s.timestamp;
                }
                let entry = proc_gpu_util.entry(s.pid).or_default();
                entry.sm_util_pct = entry.sm_util_pct.max(s.sm_util);
                entry.mem_util_pct = entry.mem_util_pct.max(s.mem_util);
                entry.enc_util_pct = entry.enc_util_pct.max(s.enc_util);
                entry.dec_util_pct = entry.dec_util_pct.max(s.dec_util);
            }
            if max_ts > 0 {
                self.last_proc_sample_ts_us = Some(max_ts);
            }
        }

        Ok(GpuSnapshot {
            name,
            gpu_util_pct,
            mem_util_pct,
            enc_util_pct,
            dec_util_pct,
            power_watts,
            power_limit_watts,
            sm_clock_mhz,
            max_sm_clock_mhz,
            temp_c,
            is_p0,
            pstate,
            graphics_vram_bytes,
            proc_gpu_util,
        })
    }
}

struct ProcCpuSample {
    total_time_100ns: u64,
    sampled_at: Instant,
    last_active_threads: f32,
}

/// Tracks system-wide CPU utilization and exact per-process active thread equivalents
/// (`0.0 ..= logical_threads`) via `GetSystemTimes` and `GetProcessTimes`.
pub struct CpuTracker {
    prev_sys_idle: u64,
    prev_sys_total: u64,
    proc_samples: HashMap<u32, ProcCpuSample>,
}

impl CpuTracker {
    pub fn new() -> Self {
        let (idle, total) = read_system_times().unwrap_or((0, 0));
        Self {
            prev_sys_idle: idle,
            prev_sys_total: total,
            proc_samples: HashMap::new(),
        }
    }

    /// Samples overall workstation CPU load (`0.0 ..= 100.0%`).
    pub fn sample_system_cpu_pct(&mut self) -> f32 {
        let Some((idle, total)) = read_system_times() else {
            return 0.0;
        };
        let d_idle = idle.saturating_sub(self.prev_sys_idle);
        let d_total = total.saturating_sub(self.prev_sys_total);
        self.prev_sys_idle = idle;
        self.prev_sys_total = total;

        if d_total == 0 {
            return 0.0;
        }
        let busy = d_total.saturating_sub(d_idle);
        ((busy as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }

    /// Updates CPU time counters for `candidate_pids` and returns a map of
    /// `PID -> active_thread_equivalents` (e.g., `8.0` = 8 logical CPU threads running at 100%).
    pub fn sample_processes(&mut self, candidate_pids: &HashSet<u32>) -> HashMap<u32, f32> {
        self.proc_samples
            .retain(|pid, _| candidate_pids.contains(pid));

        let now = Instant::now();
        let mut results = HashMap::with_capacity(candidate_pids.len());

        for &pid in candidate_pids {
            let Some(total_100ns) = read_process_cpu_100ns(pid) else {
                continue;
            };

            if let Some(prev) = self.proc_samples.get_mut(&pid) {
                let wall_ns = now.duration_since(prev.sampled_at).as_nanos();
                if wall_ns >= 20_000_000 {
                    let wall_100ns = (wall_ns as f64) / 100.0;
                    let cpu_delta_100ns = total_100ns.saturating_sub(prev.total_time_100ns) as f64;
                    let active_threads = (cpu_delta_100ns / wall_100ns).max(0.0) as f32;
                    prev.total_time_100ns = total_100ns;
                    prev.sampled_at = now;
                    prev.last_active_threads = active_threads;
                    results.insert(pid, active_threads);
                } else {
                    results.insert(pid, prev.last_active_threads);
                }
            } else {
                self.proc_samples.insert(
                    pid,
                    ProcCpuSample {
                        total_time_100ns: total_100ns,
                        sampled_at: now,
                        last_active_threads: 0.0,
                    },
                );
                results.insert(pid, 0.0);
            }
        }

        results
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_system_times() -> Option<(u64, u64)> {
    let mut idle: FILETIME = unsafe { core::mem::zeroed() };
    let mut kernel: FILETIME = unsafe { core::mem::zeroed() };
    let mut user: FILETIME = unsafe { core::mem::zeroed() };
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let idle_u = filetime_to_u64(idle);
    // Note: Win32 `lpKernelTime` from `GetSystemTimes` includes idle time.
    let total_u = filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));
    Some((idle_u, total_u))
}

fn read_process_cpu_100ns(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let handle: HANDLE = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut creation: FILETIME = unsafe { core::mem::zeroed() };
    let mut exit: FILETIME = unsafe { core::mem::zeroed() };
    let mut kernel: FILETIME = unsafe { core::mem::zeroed() };
    let mut user: FILETIME = unsafe { core::mem::zeroed() };
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    Some(filetime_to_u64(kernel).saturating_add(filetime_to_u64(user)))
}
