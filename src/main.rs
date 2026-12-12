#![cfg_attr(not(test), windows_subsystem = "windows")]

mod about;
mod engine;
mod enforcer;
mod present;
mod startup;
mod telemetry;
mod topology;
mod tray;

use crate::enforcer::{
    foreground_process, is_protected_os_process, list_processes, restore_all_process_tiers,
    CoreParkingController,
};
use crate::engine::ShimEngine;
use crate::present::PresentTracker;
use crate::startup::{
    disable_startup, enable_startup, is_running_as_msix, is_startup_enabled, resolve_log_file_path,
    uninstall_standalone_installation,
};
use crate::telemetry::{CpuTracker, GpuTelemetry};
use crate::topology::{query_display_refresh_hz, AllocationTier, CpuTopology};
use crate::tray::{
    is_elevated, relaunch_self_elevated, relaunch_self_elevated_with_args, run_tray_daemon,
};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::fmt::MakeWriter;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Console::{
    AllocConsole, AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleMode,
    ATTACH_PARENT_PROCESS, ENABLE_EXTENDED_FLAGS, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

#[derive(Parser, Debug)]
#[command(
    name = "gameshim",
    version,
    about = "Zero-configuration dynamic CCD/SMT topology controller & Windows System Tray daemon"
)]
struct Cli {
    /// Telemetry sampling interval in milliseconds (default: 250ms)
    #[arg(long, default_value_t = 250)]
    poll_ms: u64,

    /// Internal flag set after self-elevation via UAC to prevent elevation loops
    #[arg(long, global = true, hide = true)]
    elevated: bool,

    /// Run in tray mode without requesting Administrator elevation
    #[arg(long)]
    no_elevate: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run silently in the Windows System Tray (default when launched with no arguments)
    Tray,

    /// Run with a live interactive console window (useful for live benchmark observation)
    #[command(visible_alias = "watch")]
    Console,

    /// Inspect live CPU CCD topology, display refresh rate, OS core parking, GPU, and active 3D processes
    Status,

    /// Safety reset: restore all process affinities to full system threads and OS Core Parking to 100%
    #[command(visible_alias = "unpark")]
    Reset,

    /// Register an elevated Windows Logon Scheduled Task so GameShim starts silently in the tray at boot
    InstallStartup,

    /// Remove the Windows Logon Scheduled Task
    UninstallStartup,

    /// Open the About GameShim & Open-Source Notices dialog
    About,

    /// Uninstall standalone Program Files installation (used by Windows Installed Apps)
    #[command(hide = true)]
    Uninstall {
        /// Run silently without showing confirmation dialog
        #[arg(long)]
        quiet: bool,

        /// Internal install directory passed when relaunched from %TEMP%
        #[arg(long, hide = true)]
        install_dir: Option<std::path::PathBuf>,
    },
}

#[derive(Clone)]
struct DualWriterFactory {
    log_file: Option<Arc<Mutex<File>>>,
    echo_stdout: bool,
}

struct DualWriterGuard {
    log_file: Option<Arc<Mutex<File>>>,
    echo_stdout: bool,
}

impl Write for DualWriterGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(f_arc) = &self.log_file {
            if let Ok(mut f) = f_arc.lock() {
                let _ = f.write_all(buf);
            }
        }
        if self.echo_stdout {
            let _ = std::io::stdout().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(f_arc) = &self.log_file {
            if let Ok(mut f) = f_arc.lock() {
                let _ = f.flush();
            }
        }
        if self.echo_stdout {
            let _ = std::io::stdout().flush();
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DualWriterFactory {
    type Writer = DualWriterGuard;
    fn make_writer(&'a self) -> Self::Writer {
        DualWriterGuard {
            log_file: self.log_file.clone(),
            echo_stdout: self.echo_stdout,
        }
    }
}

fn open_rolling_log(path: &Path) -> Option<Arc<Mutex<File>>> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() > 1_048_576 {
            let backup = path.with_extension("old.log");
            let _ = std::fs::rename(path, backup);
        }
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
        .map(|f| Arc::new(Mutex::new(f)))
}

fn main() -> Result<()> {
    // Attach to parent terminal if invoked with CLI arguments (`status`, `reset`, `--help`, etc.)
    let has_cli_args = std::env::args_os().skip(1).any(|a| {
        a != "--elevated"
            && a != "--no-elevate"
            && a != "about"
            && a != "uninstall"
            && a != "--quiet"
            && a != "--install-dir"
    }) && !std::env::args_os().any(|a| a == "uninstall");
    let attached_console = if has_cli_args {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
    } else {
        false
    };

    let cli = Cli::parse();
    let cmd = cli.command.unwrap_or(Commands::Tray);

    // Ensure a console exists if the user explicitly requested `gameshim console`
    let console_active = if matches!(cmd, Commands::Console) {
        if !attached_console {
            unsafe {
                let _ = AllocConsole();
            }
        }
        let _ = configure_windows_console();
        true
    } else if attached_console {
        let _ = configure_windows_console();
        true
    } else {
        false
    };

    let is_uninstall = matches!(cmd, Commands::Uninstall { .. });
    if is_uninstall {
        let _ = std::env::set_current_dir(std::env::temp_dir());
    } else if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.to_string_lossy().to_ascii_lowercase().contains("\\program files") {
                let _ = std::env::set_current_dir(std::env::temp_dir());
            }
        }
    }

    // Auto-elevate in standalone Tray mode if not yet running as Administrator.
    // Packaged Microsoft Store (MSIX) builds skip UAC self-elevation to comply with Store Policy 10.2.
    if matches!(cmd, Commands::Tray)
        && !cli.no_elevate
        && !cli.elevated
        && !is_running_as_msix()
        && !is_elevated()
    {
        return relaunch_self_elevated();
    }
    if let Commands::Uninstall { quiet, ref install_dir } = cmd {
        if !cli.elevated && !is_elevated() {
            let mut args = String::from("--elevated uninstall");
            if quiet {
                args.push_str(" --quiet");
            }
            if let Some(dir) = install_dir {
                args.push_str(&format!(" --install-dir \"{}\"", dir.display()));
            }
            return relaunch_self_elevated_with_args(&args);
        }
    }

    let log_path = resolve_log_file_path();
    let log_file = if is_uninstall {
        None
    } else {
        open_rolling_log(&log_path)
    };

    let writer_factory = DualWriterFactory {
        log_file,
        echo_stdout: console_active,
    };

    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer_factory)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let topo = CpuTopology::discover()?;

    match cmd {
        Commands::Tray => run_tray_daemon(topo, cli.poll_ms, log_path),
        Commands::Console => {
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
            let count = restore_all_process_tiers(&topo);
            CoreParkingController::force_unpark_100()?;
            println!(
                "Safety reset complete: restored {} process(es) to {} and OS Core Parking (CPMAXCORES) to 100%.",
                count,
                topo.format_tier_target(AllocationTier::FullSystem)
            );
            Ok(())
        }
        Commands::InstallStartup => {
            let exe = enable_startup()?;
            println!(
                "Installed Windows Logon Scheduled Task 'GameShim' (Elevated, Silent Tray) -> {}",
                exe.display()
            );
            Ok(())
        }
        Commands::UninstallStartup => {
            disable_startup()?;
            println!("Removed Windows Logon Scheduled Task 'GameShim'.");
            Ok(())
        }
        Commands::About => {
            crate::about::run_standalone_about();
            Ok(())
        }
        Commands::Uninstall { quiet, install_dir } => {
            let _ = restore_all_process_tiers(&topo);
            let _ = CoreParkingController::force_unpark_100();
            uninstall_standalone_installation(quiet, install_dir)
        }
    }
}

fn cmd_status(topo: &CpuTopology) -> Result<()> {
    println!("=== CPU & Display Topology ===");
    println!(
        "Physical Cores : {} | Logical Threads : {} | Processor Groups : {} | L3 CCD Domains : {} | Display Refresh : {} Hz",
        topo.physical_core_count,
        topo.logical_thread_count,
        topo.processor_group_count,
        topo.ccds.len(),
        query_display_refresh_hz()
            .map(|hz| hz.to_string())
            .unwrap_or_else(|| "Unknown".into())
    );
    if topo.is_multi_group() {
        for &(grp, mask) in &topo.group_thread_masks {
            println!(
                "  Processor Group {} ({:>2}T) -> Active Mask: 0x{:016X}",
                grp,
                mask.count_ones(),
                mask
            );
        }
    }
    for ccd in &topo.ccds {
        let primary_tag = if ccd.index == topo.primary_ccd_index {
            " [Primary]"
        } else {
            ""
        };
        let group_prefix = if topo.is_multi_group() {
            format!("Group {}, ", ccd.group)
        } else {
            String::new()
        };
        println!(
            "  CCD{} ({}{:>5} KB L3, {}C/{}T){} -> SMT Mask: 0x{:016X} | Physical Only: 0x{:016X}",
            ccd.index + 1,
            group_prefix,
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
            "    {:20} ({:>3}T) -> {}",
            tier.to_string(),
            topo.thread_capacity_for(tier),
            topo.format_tier_target(tier)
        );
    }

    println!("\n=== OS Core Parking & Startup ===");
    match CoreParkingController::new().and_then(|c| c.current_parking_bounds_pct()) {
        Ok((min_pct, max_pct)) => println!(
            "Active Scheme Bounds : CPMINCORES = {}% | CPMAXCORES = {}% (Single-CCD anti-cheat fallback = {}%)",
            min_pct,
            max_pct,
            topo.primary_ccd_core_percentage()
        ),
        Err(e) => println!("Could not query power scheme: {e}"),
    }
    println!(
        "Distribution     : {}",
        if is_running_as_msix() {
            "Microsoft Store (MSIX Container)"
        } else if is_elevated() {
            "Standalone Desktop (Administrator)"
        } else {
            "Standalone Desktop (Standard User)"
        }
    );
    println!(
        "Login Auto-Start : {}",
        if is_startup_enabled() {
            if is_running_as_msix() {
                "Enabled (Windows Startup Apps)"
            } else {
                "Enabled (Task Scheduler 'GameShim')"
            }
        } else {
            "Disabled"
        }
    );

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
