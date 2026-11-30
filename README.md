<p align="center">
  <img src="assets/logo.png" width="160" alt="GameShim Logo" />
</p>

<h1 align="center">GameShim</h1>

Zero-configuration, closed-loop CCD/SMT topology controller and **Windows System Tray daemon** in Rust for multi-CCD AMD Ryzen & Threadripper workstations paired with NVIDIA GPUs.

`GameShim` requires **no profiles, no TOML rules, and no per-game configuration**. It runs silently in the Windows System Tray, continuously observing live CPU thread saturation, NVIDIA GPU telemetry (`nvml.dll`), and real-time DirectX frame presentation (`ETW`) to adapt thread placement dynamically as workloads change phases at runtime.

## Features

- **Silent Windows System Tray UI (`src/tray.rs`)**:
  - Multi-DPI tray icon with live visual state indicator (normal 4-CCD emblem when idle/monitoring, **bright green badge** when `CCD1` is actively locked, **amber pause badge** when paused).
  - Live hover tooltip and context-menu telemetry (`Active App`, `CCD Tier`, `GPU %`, `Watts`, `Temp`, and `FPS`).
  - One-click **`Dynamic Auto-Optimize`** pause/resume, **`Force Reset All to Full 64T`**, **`Start Automatically at Login (Admin)`** (Task Scheduler logon registration with zero UAC prompt at boot), **`Open Activity Log (gameshim.log)`**, and **`About GameShim`** (Digital Graffiti LLC attribution & open-source notices).
- **Closed-Loop Dynamic Controller (`src/engine.rs`)**:
  - **Stays on `full_system` (`64T`)** during desktop work, compiling, shader compilation bursts, pure CPU benchmarks (*3DMark CPU Profile*, *Time Spy* Stage 3 CPU Test), smooth `120 Hz`+ gameplay, and GPU-saturated workloads (*Steel Nomad*, *Port Royal*, path-traced *Cyberpunk 2077*).
  - **Contracts to `single_ccd_physical` (`8C/8T`)** within `1.0s` when an active `P0` 3D workload is starving the GPU due to cross-CCD / SMT overhead (e.g., *Time Spy* Graphics Tests 1 & 2).
  - **Scales up & releases dynamically**: Steps up to `single_ccd_smt` (`8C/16T`) if all 8 physical cores saturate (`>=80%`) with remaining GPU headroom, and releases immediately back to `64T` when 3D rendering shifts to CPU loading or compute.
- **Anti-Cheat Fallback & Crash Safety (`src/enforcer.rs`)**: Focus-scoped `powrprof.dll` (`CPMINCORES`/`CPMAXCORES`) CCD parking when kernel anti-cheats block process handles, with startup crash recovery and unconditional `Drop` restoration.

## Download & Installation

- **GitHub Releases (Full Administrator + DirectX ETW FPS Edition):**
  - Download **`GameShim-Setup-0.4.0-x64.exe`** or **`GameShim-0.4.0-portable-x64.zip`** from [**GitHub Releases**](https://github.com/shoemael/gameshim/releases).
  - Installs to `C:\Program Files\GameShim`, registers in *Windows Settings → Apps → Installed apps*, and optionally registers an elevated Windows Logon Scheduled Task so `GameShim` starts silently in the System Tray at login with zero UAC prompts.
- **Microsoft Store Edition (`MSIX`):**
  - Available from the [**Microsoft Store**](https://apps.microsoft.com/detail/9P3RC159MG0M) (signed by Microsoft Store with native *Windows Settings → Apps → Startup* integration and zero UAC prompts).

## CLI & Build from Source

```powershell
# Launch silent System Tray daemon (default)
.\target\release\gameshim.exe

# Run with an interactive live console window instead
.\target\release\gameshim.exe console

# Inspect live topology, display Hz, NVML GPU state, and active graphics processes
.\target\release\gameshim.exe status | Out-Host

# Safety reset: restore all process affinities and OS core parking to 100%
.\target\release\gameshim.exe reset | Out-Host

# Build release installer, portable archive, and MSIX packages into dist/
.\packaging\build-packages.ps1
```

---

<p align="center">
  Developed by <a href="https://digitalgraffiti.org/"><strong>Digital Graffiti LLC</strong></a>
</p>
