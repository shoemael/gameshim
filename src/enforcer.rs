use crate::topology::{AllocationTier, CpuTopology};
use anyhow::{bail, Result};
use std::path::Path;
use tracing::{info, warn};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, HANDLE, INVALID_HANDLE_VALUE,
    MAX_PATH,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerSetActiveScheme, PowerWriteACValueIndex,
};
use windows_sys::Win32::System::Threading::{
    GetProcessAffinityMask, GetProcessDefaultCpuSets, OpenProcess, QueryFullProcessImageNameW,
    SetProcessAffinityMask, SetProcessDefaultCpuSets, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_INFORMATION, PROCESS_SET_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Processor Power Management Subgroup GUID: 54533251-82be-4824-96c1-47b60b740d00
const GUID_SUB_PROCESSOR: GUID = GUID {
    data1: 0x5453_3251,
    data2: 0x82be,
    data3: 0x4824,
    data4: [0x96, 0xc1, 0x47, 0xb6, 0x0b, 0x74, 0x0d, 0x00],
};

/// Processor performance core parking min cores GUID (`CPMINCORES`): 0cc5b647-c1df-4637-891a-dec35c318583
const GUID_CPMINCORES: GUID = GUID {
    data1: 0x0cc5_b647,
    data2: 0xc1df,
    data3: 0x4637,
    data4: [0x89, 0x1a, 0xde, 0xc3, 0x5c, 0x31, 0x85, 0x83],
};

/// Processor performance core parking max cores GUID (`CPMAXCORES`): ea062031-0e34-4ff1-9b6d-eb1059334028
const GUID_CPMAXCORES: GUID = GUID {
    data1: 0xea06_2031,
    data2: 0x0e34,
    data3: 0x4ff1,
    data4: [0x9b, 0x6d, 0xeb, 0x10, 0x59, 0x33, 0x40, 0x28],
};

/// Core OS compositor & shell infrastructure that must never have process affinity restricted.
const PROTECTED_OS_PROCESSES: &[&str] = &[
    "System",
    "Registry",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "svchost.exe",
    "winlogon.exe",
    "dwm.exe",
    "explorer.exe",
    "SearchHost.exe",
    "ShellExperienceHost.exe",
    "StartMenuExperienceHost.exe",
    "ApplicationFrameHost.exe",
    "SystemSettings.exe",
    "TextInputHost.exe",
    "RuntimeBroker.exe",
    "sihost.exe",
    "taskhostw.exe",
    "audiodg.exe",
    "nvcontainer.exe",
];

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub exe_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityOutcome {
    Applied,
    AlreadySet,
    AccessDenied,
    Failed(u32),
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn is_protected_os_process(pid: u32, exe_name: &str) -> bool {
    if pid <= 4 || pid == std::process::id() {
        return true;
    }
    PROTECTED_OS_PROCESSES
        .iter()
        .any(|&sys| sys.eq_ignore_ascii_case(exe_name))
}

pub fn list_processes() -> Result<Vec<ProcEntry>> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        let err = unsafe { GetLastError() };
        bail!("CreateToolhelp32Snapshot failed (Win32 error {err})");
    }
    let _guard = HandleGuard(snap);

    let mut entry: PROCESSENTRY32W = unsafe { core::mem::zeroed() };
    entry.dwSize = core::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut results = Vec::with_capacity(256);
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let nul_pos = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
            results.push(ProcEntry {
                pid: entry.th32ProcessID,
                exe_name,
            });

            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    Ok(results)
}

pub fn foreground_process() -> Option<ProcEntry> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let exe_name = query_process_exe_name(pid)?;
    Some(ProcEntry { pid, exe_name })
}

pub fn query_process_exe_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let _guard = HandleGuard(handle);

    let mut buf = [0u16; MAX_PATH as usize * 2];
    let mut size = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
    if ok == 0 || size == 0 {
        return None;
    }
    let full_path = String::from_utf16_lossy(&buf[..size as usize]);
    Path::new(&full_path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
}

/// Applies `tier` to `pid`, automatically dispatching between:
/// - Single-group `SetProcessAffinityMask` on `<=64T` systems (1 Processor Group), and
/// - Multi-group `SetProcessDefaultCpuSets` on `>64T` systems (2+ Processor Groups, e.g. 128T / 192T),
///   which works seamlessly across multi-group processes without `ERROR_INVALID_PARAMETER` (87) and
///   restores full multi-group scheduling when cleared (`&[]`).
pub fn apply_process_tier(pid: u32, topo: &CpuTopology, tier: AllocationTier) -> AffinityOutcome {
    if topo.is_multi_group() {
        apply_process_cpu_sets(pid, topo.cpu_set_ids_for(tier))
    } else {
        apply_process_affinity(pid, topo.mask_for(tier))
    }
}

pub fn apply_process_affinity(pid: u32, desired_mask: u64) -> AffinityOutcome {
    let handle = unsafe {
        OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        return if err == ERROR_ACCESS_DENIED {
            AffinityOutcome::AccessDenied
        } else {
            AffinityOutcome::Failed(err)
        };
    }
    let _guard = HandleGuard(handle);

    let mut current_proc_mask: usize = 0;
    let mut system_mask: usize = 0;
    if unsafe { GetProcessAffinityMask(handle, &mut current_proc_mask, &mut system_mask) } != 0
        && (current_proc_mask as u64) == desired_mask
    {
        return AffinityOutcome::AlreadySet;
    }

    let ok = unsafe { SetProcessAffinityMask(handle, desired_mask as usize) };
    if ok != 0 {
        AffinityOutcome::Applied
    } else {
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED {
            AffinityOutcome::AccessDenied
        } else {
            AffinityOutcome::Failed(err)
        }
    }
}

/// Applies or clears (`desired_cpu_sets = &[]`) Windows CPU Set restrictions on `pid`
/// via `SetProcessDefaultCpuSets` (used for `>64T` multi-Processor-Group systems).
pub fn apply_process_cpu_sets(pid: u32, desired_cpu_sets: &[u32]) -> AffinityOutcome {
    let handle = unsafe {
        let h = OpenProcess(
            PROCESS_SET_LIMITED_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        if !h.is_null() {
            h
        } else {
            OpenProcess(
                PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        }
    };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        return if err == ERROR_ACCESS_DENIED {
            AffinityOutcome::AccessDenied
        } else {
            AffinityOutcome::Failed(err)
        };
    }
    let _guard = HandleGuard(handle);

    let mut req_count: u32 = 0;
    unsafe {
        GetProcessDefaultCpuSets(handle, core::ptr::null_mut(), 0, &mut req_count);
    }
    if desired_cpu_sets.is_empty() && req_count == 0 {
        return AffinityOutcome::AlreadySet;
    }
    if req_count > 0 && (req_count as usize) == desired_cpu_sets.len() {
        let mut cur_ids = vec![0u32; req_count as usize];
        let mut out_count: u32 = 0;
        if unsafe {
            GetProcessDefaultCpuSets(handle, cur_ids.as_mut_ptr(), req_count, &mut out_count)
        } != 0
            && (out_count as usize) == desired_cpu_sets.len()
        {
            cur_ids.sort_unstable();
            let mut want_sorted = desired_cpu_sets.to_vec();
            want_sorted.sort_unstable();
            if cur_ids == want_sorted {
                return AffinityOutcome::AlreadySet;
            }
        }
    }

    let (ptr, count) = if desired_cpu_sets.is_empty() {
        (core::ptr::null(), 0u32)
    } else {
        (desired_cpu_sets.as_ptr(), desired_cpu_sets.len() as u32)
    };

    let ok = unsafe { SetProcessDefaultCpuSets(handle, ptr, count) };
    if ok != 0 {
        AffinityOutcome::Applied
    } else {
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED {
            AffinityOutcome::AccessDenied
        } else {
            AffinityOutcome::Failed(err)
        }
    }
}

/// Resets any currently restricted user processes back to unrestricted `FullSystem`
/// (using `SetProcessDefaultCpuSets(null, 0)` on `>64T` multi-group machines, or `full_mask` on `<=64T`).
pub fn restore_all_process_tiers(topo: &CpuTopology) -> usize {
    let Ok(procs) = list_processes() else {
        return 0;
    };
    let mut restored = 0usize;
    for p in procs {
        if is_protected_os_process(p.pid, &p.exe_name) {
            continue;
        }
        if matches!(
            apply_process_tier(p.pid, topo, AllocationTier::FullSystem),
            AffinityOutcome::Applied
        ) {
            restored += 1;
        }
    }
    restored
}

/// Manages Tier-2 OS Core Parking (`CPMINCORES` + `CPMAXCORES`) for anti-cheat protected games,
/// including automatic startup crash recovery and unconditional restoration on `Drop`.
pub struct CoreParkingController {
    scheme_guid: GUID,
    original_min_cores_pct: u32,
    original_max_cores_pct: u32,
    currently_parked: bool,
}

impl CoreParkingController {
    pub fn new() -> Result<Self> {
        let scheme_guid = get_active_power_scheme_guid()?;
        let orig_min = read_ac_value(&scheme_guid, &GUID_CPMINCORES).unwrap_or(100);
        let mut orig_max = read_ac_value(&scheme_guid, &GUID_CPMAXCORES).unwrap_or(100);

        // Startup crash recovery: if a prior hard power loss left CPMAXCORES < 100%, restore 100% immediately.
        if orig_max < 100 {
            if write_parking_bounds(&scheme_guid, orig_min, 100).is_ok() {
                info!(
                    "Startup recovery: restored OS Core Parking (CPMAXCORES) from {}% -> 100%",
                    orig_max
                );
                orig_max = 100;
            }
        }

        Ok(Self {
            scheme_guid,
            original_min_cores_pct: orig_min.clamp(0, 100),
            original_max_cores_pct: orig_max.clamp(50, 100),
            currently_parked: false,
        })
    }

    pub fn current_parking_bounds_pct(&self) -> Result<(u32, u32)> {
        let guid = get_active_power_scheme_guid()?;
        let min_pct = read_ac_value(&guid, &GUID_CPMINCORES)?;
        let max_pct = read_ac_value(&guid, &GUID_CPMAXCORES)?;
        Ok((min_pct, max_pct))
    }

    pub fn engage_primary_ccd_parking(&mut self, ccd_pct: u32) -> Result<()> {
        if self.currently_parked {
            return Ok(());
        }
        let target_min = self.original_min_cores_pct.min(ccd_pct);
        write_parking_bounds(&self.scheme_guid, target_min, ccd_pct)?;
        self.currently_parked = true;
        info!(
            "Engaged OS Core Parking fallback (CPMAXCORES = {}%) for handle-protected 3D workload",
            ccd_pct
        );
        Ok(())
    }

    pub fn restore(&mut self) -> Result<()> {
        if !self.currently_parked {
            return Ok(());
        }
        write_parking_bounds(
            &self.scheme_guid,
            self.original_min_cores_pct,
            self.original_max_cores_pct,
        )?;
        self.currently_parked = false;
        info!(
            "Restored OS Core Parking (CPMINCORES = {}%, CPMAXCORES = {}%)",
            self.original_min_cores_pct, self.original_max_cores_pct
        );
        Ok(())
    }

    pub fn force_unpark_100() -> Result<()> {
        let guid = get_active_power_scheme_guid()?;
        let cur_min = read_ac_value(&guid, &GUID_CPMINCORES).unwrap_or(100);
        write_parking_bounds(&guid, cur_min, 100)
    }
}

impl Drop for CoreParkingController {
    fn drop(&mut self) {
        if self.currently_parked {
            if let Err(e) = self.restore() {
                warn!("Failed to restore OS core parking during shutdown: {e:#}");
            }
        }
    }
}

fn get_active_power_scheme_guid() -> Result<GUID> {
    let mut guid_ptr: *mut GUID = core::ptr::null_mut();
    let rc = unsafe { PowerGetActiveScheme(core::ptr::null_mut(), &mut guid_ptr) };
    if rc != 0 || guid_ptr.is_null() {
        bail!("PowerGetActiveScheme failed (Win32 error {rc})");
    }
    let guid = unsafe { *guid_ptr };
    unsafe {
        LocalFree(guid_ptr as _);
    }
    Ok(guid)
}

fn read_ac_value(scheme: &GUID, setting: &GUID) -> Result<u32> {
    let mut val: u32 = 100;
    let rc = unsafe {
        PowerReadACValueIndex(
            core::ptr::null_mut(),
            scheme,
            &GUID_SUB_PROCESSOR,
            setting,
            &mut val,
        )
    };
    if rc != 0 {
        bail!("PowerReadACValueIndex failed (Win32 error {rc})");
    }
    Ok(val)
}

fn write_parking_bounds(scheme: &GUID, min_pct: u32, max_pct: u32) -> Result<()> {
    let _ = unsafe {
        PowerWriteACValueIndex(
            core::ptr::null_mut(),
            scheme,
            &GUID_SUB_PROCESSOR,
            &GUID_CPMINCORES,
            min_pct,
        )
    };
    let rc = unsafe {
        PowerWriteACValueIndex(
            core::ptr::null_mut(),
            scheme,
            &GUID_SUB_PROCESSOR,
            &GUID_CPMAXCORES,
            max_pct,
        )
    };
    if rc != 0 {
        bail!("PowerWriteACValueIndex(CPMAXCORES={max_pct}) failed (Win32 error {rc})");
    }
    let rc2 = unsafe { PowerSetActiveScheme(core::ptr::null_mut(), scheme) };
    if rc2 != 0 {
        bail!("PowerSetActiveScheme failed (Win32 error {rc2})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    fn read_default_cpu_sets(pid: u32) -> Vec<u32> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            assert!(!h.is_null(), "OpenProcess should succeed on own child");
            let _guard = HandleGuard(h);
            let mut req: u32 = 0;
            GetProcessDefaultCpuSets(h, core::ptr::null_mut(), 0, &mut req);
            if req == 0 {
                return Vec::new();
            }
            let mut ids = vec![0u32; req as usize];
            let ok = GetProcessDefaultCpuSets(h, ids.as_mut_ptr(), req, &mut req);
            assert_ne!(ok, 0);
            ids.truncate(req as usize);
            ids
        }
    }

    #[test]
    fn kernel_cpu_sets_apply_and_clear_round_trip() {
        let topo = CpuTopology::discover().expect("host topology discovery");
        let phys_sets = topo.cpu_set_ids_for(AllocationTier::SingleCcdPhysical);
        let smt_sets = topo.cpu_set_ids_for(AllocationTier::SingleCcdSmt);
        assert!(!phys_sets.is_empty());

        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping 127.0.0.1 -n 6 > nul"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy child process");
        let pid = child.id();

        // 1. Initially unrestricted (0 default CPU Sets)
        assert!(read_default_cpu_sets(pid).is_empty());
        assert_eq!(apply_process_cpu_sets(pid, &[]), AffinityOutcome::AlreadySet);

        // 2. Constrain to CCD1 physical-only CPU Sets
        assert_eq!(
            apply_process_cpu_sets(pid, phys_sets),
            AffinityOutcome::Applied
        );
        let mut active = read_default_cpu_sets(pid);
        active.sort_unstable();
        let mut expected = phys_sets.to_vec();
        expected.sort_unstable();
        assert_eq!(active, expected);

        // 3. Idempotent re-apply returns AlreadySet
        assert_eq!(
            apply_process_cpu_sets(pid, phys_sets),
            AffinityOutcome::AlreadySet
        );

        // 4. Step up to CCD1 SMT CPU Sets
        if smt_sets.len() > phys_sets.len() {
            assert_eq!(
                apply_process_cpu_sets(pid, smt_sets),
                AffinityOutcome::Applied
            );
            assert_eq!(read_default_cpu_sets(pid).len(), smt_sets.len());
        }

        // 5. Release back to FullSystem (&[]) -> clears all CPU Set constraints across all groups
        assert_eq!(apply_process_cpu_sets(pid, &[]), AffinityOutcome::Applied);
        assert!(read_default_cpu_sets(pid).is_empty());

        let _ = child.kill();
        let _ = child.wait();
    }
}
