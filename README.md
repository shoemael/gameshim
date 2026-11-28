# GameShim

Zero-configuration, closed-loop CCD/SMT topology controller in Rust for multi-CCD AMD Ryzen & Threadripper workstations paired with NVIDIA GPUs.

`GameShim` requires **no profiles, no TOML rules, and no per-game configuration**. It continuously observes live CPU thread saturation, NVIDIA GPU telemetry (`nvml.dll`), and real-time DirectX frame presentation (`ETW`) to adapt thread placement dynamically as workloads change phases at runtime.

## How It Works

1. **Topology & Refresh Discovery (`src/topology.rs`)**: Queries Win32 `GetLogicalProcessorInformation` and `EnumDisplaySettingsW` at startup to map L3 cache CCD domains (`SingleCcdPhysical`, `SingleCcdSmt`, `FullSystem`) and active monitor refresh rate (`Hz`).
2. **Multi-Signal Live Telemetry (`src/telemetry.rs`, `src/present.rs`)**:
   - **NVML GPU**: P-state (`P0`), SM boost clock, GPU/encoder/decoder utilization, board wattage vs. power limit, per-PID VRAM and SM load.
   - **Win32 CPU**: Exact per-process active thread equivalents (`GetProcessTimes`) relative to currently assigned core capacity.
   - **ETW Swapchain Presents**: Real-time `Microsoft-Windows-DXGI` / `D3D9` `Present` intervals for ground-truth FPS, `1% low` FPS, and display refresh-cap (`V-Sync` / `G-Sync` / `Reflex`) detection.
3. **Closed-Loop Dynamic Controller (`src/engine.rs`)**:
   - **Leaves full workstation threads open (`FullSystem`)** during desktop work, compiling, shader compilation / asset decompression bursts, pure CPU benchmarks (e.g., *3DMark CPU Profile* or *Time Spy* Stage 3 CPU Physics Test), `120 Hz` refresh-capped games, and GPU-saturated workloads (e.g., *Steel Nomad* at `98%+` GPU load).
   - **Contracts automatically to `SingleCcdPhysical` (`8C/8T`)** within `1.0s` when an active 3D workload in `P0` is starving the GPU due to cross-CCD / SMT synchronization overhead (e.g., *Time Spy* Graphics Tests 1 & 2).
   - **Scales up dynamically (`SingleCcdSmt` -> `FullSystem`)** if all 8 physical cores saturate (`>=80%`) with remaining GPU headroom, or immediately releases back to `FullSystem` the instant a process transitions from 3D rendering into heavy CPU loading/shader/physics work.
4. **Anti-Cheat Fallback & Crash Safety (`src/enforcer.rs`)**: Falls back to focus-scoped Windows `powrprof.dll` (`CPMINCORES`/`CPMAXCORES`) CCD parking when kernel anti-cheats block process handles, restoring `100%` unparked cores on `Alt+Tab`, exit, `Ctrl+C`, or startup recovery.

## Usage

```powershell
# Start the zero-config dynamic optimizer (double-click Run-GameShim-Admin.bat for Admin + ETW FPS)
.\Run-GameShim-Admin.bat

# Inspect live CCD masks, display Hz, NVML GPU state, and active graphics processes
.\target\release\gameshim.exe status

# Safety reset: restore all process affinities and OS core parking to 100%
.\target\release\gameshim.exe reset
```
