mod engine;
mod enforcer;
mod present;
mod telemetry;
mod topology;

use crate::enforcer::{
    foreground_process, is_protected_os_process, list_processes, restore_all_process_affinities,
    CoreParkingController,
};
use crate::engine::ShimEngine;
use crate::present::PresentTracker;
use crate::telemetry::{CpuTracker, GpuTelemetry};
use crate::topology::{query_display_refresh_hz, AllocationTier, CpuTopology};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_EXTENDED_FLAGS, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

#[derive(Parser, Debug)]
#[command(
    name = "gameshim",
    version,
    about = "Zero-configuration dynamic CCD/SMT topology controller driven by live CPU, GPU, and frame-pacing telemetry"
)]
struct Cli {
    /// Telemetry sampling interval in milliseconds (default: 250ms)
    #[arg(long, default_value_t = 250)]
    poll_ms: u64,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the zero-configuration dynamic closed-loop optimizer (default when no subcommand is given)
    Watch,

    /// Inspect live CPU CCD topology, display refresh rate, OS core parking, GPU, and active 3D processes
    Status,

    /// Safety reset: restore all process affinities to full system threads and OS Core Parking to 100%
    #[command(visible_alias = "unpark")]
    Reset,
}

fn main() -> Result<()> {
    let ansi_enabled = configure_windows_console();
    tracing_subscriber::fmt()
        .with_ansi(ansi_enabled)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let topo = CpuTopology::discover()?;

    match cli.command.unwrap_or(Commands::Watch) {
        Commands::Watch => {
            let running = Arc::new(AtomicBool::new(true));
            let r_flag = running.clone();
            ctrlc::set_handler(move || {
                r_flag.store(false, Ordering::Relaxed);
            })?;

            let mut engine = ShimEngine::new(topo, cli.poll_ms)?;
            engine.run_loop(running)
        }
        Commands::Status => cmd_status(&topo),
        Commands::Reset => {
            let full_mask = topo.mask_for(AllocationTier::FullSystem);
            let count = restore_all_process_affinities(full_mask);
            CoreParkingController::force_unpark_100()?;
            println!(
                "Safety reset complete: restored {} process(es) to 0x{:016X} and OS Core Parking (CPMAXCORES) to 100%.",
                count, full_mask
            );
            Ok(())
        }
    }
}

fn cmd_status(topo: &CpuTopology) -> Result<()> {
    println!("=== CPU & Display Topology ===");
    println!(
        "Physical Cores : {} | Logical Threads : {} | L3 CCD Domains : {} | Display Refresh : {} Hz",
        topo.physical_core_count,
        topo.logical_thread_count,
        topo.ccds.len(),
        query_display_refresh_hz()
            .map(|hz| hz.to_string())
            .unwrap_or_else(|| "Unknown".into())
    );
    for ccd in &topo.ccds {
        let primary_tag = if ccd.index == topo.primary_ccd_index {
            " [Primary]"
        } else {
            ""
        };
        println!(
            "  CCD{} ({:>5} KB L3, {}C/{}T){} -> SMT Mask: 0x{:016X} | Physical Only: 0x{:016X}",
            ccd.index + 1,
            ccd.size_kb,
            ccd.core_count,
            ccd.thread_count,
            primary_tag,
            ccd.all_threads_mask,
            ccd.physical_only_mask
        );
    }
    println!("  Dynamic Allocation Tiers:");
    for tier in [
        AllocationTier::SingleCcdPhysical,
        AllocationTier::SingleCcdSmt,
        AllocationTier::FullSystem,
    ] {
        println!(
            "    {:20} ({:>2}T) -> 0x{:016X}",
            tier.to_string(),
            topo.thread_capacity_for(tier),
            topo.mask_for(tier)
        );
    }

    println!("\n=== OS Core Parking ===");
    match CoreParkingController::new().and_then(|c| c.current_parking_bounds_pct()) {
        Ok((min_pct, max_pct)) => println!(
            "Active Scheme Bounds : CPMINCORES = {}% | CPMAXCORES = {}% (Single-CCD anti-cheat fallback = {}%)",
            min_pct,
            max_pct,
            topo.primary_ccd_core_percentage()
        ),
        Err(e) => println!("Could not query power scheme: {e}"),
    }

    println!("\n=== Live Hardware & Process Telemetry ===");
    let mut cpu_tracker = CpuTracker::new();
    let present = PresentTracker::try_start();
    let procs = list_processes().unwrap_or_default();
    let proc_names: HashMap<u32, String> =
        procs.iter().map(|p| (p.pid, p.exe_name.clone())).collect();
    let all_pids: HashSet<u32> = proc_names.keys().copied().collect();
    let _ = cpu_tracker.sample_processes(&all_pids);
    let _ = cpu_tracker.sample_system_cpu_pct();

    std::thread::sleep(Duration::from_millis(250));
    let sys_cpu_pct = cpu_tracker.sample_system_cpu_pct();
    let proc_threads = cpu_tracker.sample_processes(&all_pids);
    println!("System CPU Load  : {:.1}%", sys_cpu_pct);
    println!(
        "ETW Present Hook : {}",
        if present.is_some() {
            "Active (real-time DXGI/D3D9 FPS)"
        } else {
            "Inactive (run as Administrator to enable ETW FPS)"
        }
    );

    match GpuTelemetry::init().and_then(|mut g| g.sample()) {
        Ok(snap) => {
            println!(
                "GPU              : {} (P-State: {}, P0={})",
                snap.name, snap.pstate, snap.is_p0
            );
            println!(
                "Utilization      : {}% GPU | {}% Mem | {}% Enc / {}% Dec | Clock: {} / {} MHz | Temp: {} C",
                snap.gpu_util_pct,
                snap.mem_util_pct,
                snap.enc_util_pct,
                snap.dec_util_pct,
                snap.sm_clock_mhz,
                snap.max_sm_clock_mhz,
                snap.temp_c
            );
            println!(
                "Board Power      : {:.1} W / {:.1} W",
                snap.power_watts, snap.power_limit_watts
            );

            let mut active_gfx: Vec<_> = snap
                .graphics_vram_bytes
                .iter()
                .filter_map(|(&pid, &vram)| {
                    let name = proc_names.get(&pid)?;
                    if is_protected_os_process(pid, name) {
                        return None;
                    }
                    let threads = proc_threads.get(&pid).copied().unwrap_or(0.0);
                    let sm = snap
                        .proc_gpu_util
                        .get(&pid)
                        .map(|u| u.sm_util_pct)
                        .unwrap_or(0);
                    let pst = present.as_ref().and_then(|pt| pt.stats_for_pid(pid));
                    Some((pid, name.clone(), vram / (1024 * 1024), threads, sm, pst))
                })
                .collect();
            active_gfx.sort_by(|a, b| b.2.cmp(&a.2));

            println!("Graphics Contexts ({} user app(s)):", active_gfx.len());
            for (pid, name, vram_mb, threads, sm, pst) in active_gfx.into_iter().take(8) {
                let fps_str = pst
                    .map(|s| format!("{:>5.1} FPS ({:>5.1} 1% low)", s.fps, s.one_pct_low_fps))
                    .unwrap_or_else(|| "    -".into());
                println!(
                    "  PID {:>6} | {:<26} | {:>5} MiB VRAM | {:>4.1} CPU threads | {:>2}% SM | {}",
                    pid, name, vram_mb, threads, sm, fps_str
                );
            }
        }
        Err(e) => println!("NVML unavailable: {e:#}"),
    }

    if let Some(fg) = foreground_process() {
        println!("\nForeground Window: {} (PID {})", fg.exe_name, fg.pid);
    }

    Ok(())
}

/// Enables Virtual Terminal ANSI colors on `conhost.exe` (falling back to plain text if unsupported)
/// and disables QuickEdit mouse-click selection pauses so clicking the window never freezes telemetry.
fn configure_windows_console() -> bool {
    unsafe {
        let stdin_h = GetStdHandle(STD_INPUT_HANDLE);
        if !stdin_h.is_null() && stdin_h != INVALID_HANDLE_VALUE {
            let mut in_mode: u32 = 0;
            if GetConsoleMode(stdin_h, &mut in_mode) != 0 {
                let new_in_mode = (in_mode & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS;
                let _ = SetConsoleMode(stdin_h, new_in_mode);
            }
        }

        let stdout_h = GetStdHandle(STD_OUTPUT_HANDLE);
        if stdout_h.is_null() || stdout_h == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut out_mode: u32 = 0;
        if GetConsoleMode(stdout_h, &mut out_mode) == 0 {
            return false;
        }
        SetConsoleMode(stdout_h, out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}
