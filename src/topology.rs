use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, RelationCache, RelationProcessorCore,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};

/// Internal hardware allocation tiers managed dynamically by the closed-loop controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationTier {
    /// All logical processors across all CCDs (default workstation / GPU-saturated / compute state).
    FullSystem,
    /// Primary CCD with all logical threads (e.g. 8C/16T inside one 32 MB L3 cache domain).
    SingleCcdSmt,
    /// Primary CCD physical cores only, SMT siblings masked off (e.g. 8C/8T lowest latency, max boost).
    SingleCcdPhysical,
}

impl std::fmt::Display for AllocationTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::FullSystem => "full_system",
            Self::SingleCcdSmt => "single_ccd_smt",
            Self::SingleCcdPhysical => "single_ccd_physical",
        };
        write!(f, "{label}")
    }
}

#[derive(Debug, Clone)]
pub struct CcdInfo {
    pub index: usize,
    pub size_kb: u32,
    pub all_threads_mask: u64,
    pub physical_only_mask: u64,
    pub core_count: u32,
    pub thread_count: u32,
}

#[derive(Debug, Clone)]
pub struct CpuTopology {
    pub physical_core_count: u32,
    pub logical_thread_count: u32,
    pub all_threads_mask: u64,
    pub physical_primary_mask: u64,
    pub primary_ccd_index: usize,
    pub ccds: Vec<CcdInfo>,
}

impl CpuTopology {
    pub fn discover() -> Result<Self> {
        let mut return_len: u32 = 0;
        // SAFETY: Null buffer with 0 length queries required byte size.
        unsafe {
            GetLogicalProcessorInformation(core::ptr::null_mut(), &mut return_len);
            let err = GetLastError();
            if err != ERROR_INSUFFICIENT_BUFFER || return_len == 0 {
                bail!("GetLogicalProcessorInformation size query failed (Win32 error {err})");
            }
        }

        let elem_size = core::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        let count = (return_len as usize) / elem_size;
        let mut buffer: Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION> =
            vec![unsafe { core::mem::zeroed() }; count];

        // SAFETY: Buffer is aligned and sized for `count` elements.
        let ok = unsafe { GetLogicalProcessorInformation(buffer.as_mut_ptr(), &mut return_len) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            bail!("GetLogicalProcessorInformation failed (Win32 error {err})");
        }

        let mut core_masks: Vec<u64> = Vec::new();
        let mut l3_caches: Vec<(u64, u32)> = Vec::new();

        for info in &buffer {
            let mask = info.ProcessorMask as u64;
            if info.Relationship == RelationProcessorCore {
                core_masks.push(mask);
            } else if info.Relationship == RelationCache {
                // SAFETY: `Cache` union member is active when `Relationship == RelationCache`.
                let cache = unsafe { info.Anonymous.Cache };
                if cache.Level == 3 {
                    l3_caches.push((mask, cache.Size / 1024));
                }
            }
        }

        core_masks.sort_by_key(|m| m.trailing_zeros());
        l3_caches.sort_by_key(|(m, _)| m.trailing_zeros());

        let mut all_threads_mask = 0u64;
        let mut physical_primary_mask = 0u64;

        for &cm in &core_masks {
            all_threads_mask |= cm;
            let first_thread = cm.trailing_zeros();
            if first_thread < 64 {
                physical_primary_mask |= 1u64 << first_thread;
            }
        }

        let mut ccds = Vec::new();
        if l3_caches.is_empty() {
            ccds.push(CcdInfo {
                index: 0,
                size_kb: 0,
                all_threads_mask,
                physical_only_mask: physical_primary_mask,
                core_count: core_masks.len() as u32,
                thread_count: all_threads_mask.count_ones(),
            });
        } else {
            for (idx, &(l3_mask, size_kb)) in l3_caches.iter().enumerate() {
                let phys_mask = l3_mask & physical_primary_mask;
                ccds.push(CcdInfo {
                    index: idx,
                    size_kb,
                    all_threads_mask: l3_mask,
                    physical_only_mask: phys_mask,
                    core_count: phys_mask.count_ones(),
                    thread_count: l3_mask.count_ones(),
                });
            }
        }

        // Prefer the CCD with the largest L3 cache (for asymmetric 3D V-Cache parts),
        // breaking ties by lowest logical CPU index (CCD1, AMD's preferred boost die).
        let primary_ccd_index = ccds
            .iter()
            .enumerate()
            .max_by_key(|&(idx, ccd)| (ccd.size_kb, core::cmp::Reverse(idx)))
            .map(|(idx, _)| idx)
            .unwrap_or(0);

        Ok(Self {
            physical_core_count: core_masks.len() as u32,
            logical_thread_count: all_threads_mask.count_ones(),
            all_threads_mask,
            physical_primary_mask,
            primary_ccd_index,
            ccds,
        })
    }

    pub fn is_multi_ccd_or_smt(&self) -> bool {
        self.ccds.len() > 1 || self.logical_thread_count > self.physical_core_count
    }

    pub fn primary_ccd(&self) -> Option<&CcdInfo> {
        self.ccds.get(self.primary_ccd_index)
    }

    pub fn mask_for(&self, tier: AllocationTier) -> u64 {
        match tier {
            AllocationTier::FullSystem => self.all_threads_mask,
            AllocationTier::SingleCcdSmt => self
                .primary_ccd()
                .map(|c| c.all_threads_mask)
                .unwrap_or(self.all_threads_mask),
            AllocationTier::SingleCcdPhysical => self
                .primary_ccd()
                .map(|c| c.physical_only_mask)
                .unwrap_or(self.physical_primary_mask),
        }
    }

    pub fn thread_capacity_for(&self, tier: AllocationTier) -> u32 {
        self.mask_for(tier).count_ones().max(1)
    }

    /// Percentage of total physical cores in the primary CCD (used for OS Core Parking fallback).
    pub fn primary_ccd_core_percentage(&self) -> u32 {
        if self.physical_core_count == 0 {
            return 100;
        }
        let primary_cores = self
            .primary_ccd()
            .map(|c| c.core_count)
            .unwrap_or(self.physical_core_count);
        ((primary_cores * 100) / self.physical_core_count).clamp(10, 100)
    }
}

/// Queries the active primary monitor refresh rate in Hz (e.g. 120 Hz).
pub fn query_display_refresh_hz() -> Option<u32> {
    let mut devmode: DEVMODEW = unsafe { core::mem::zeroed() };
    devmode.dmSize = core::mem::size_of::<DEVMODEW>() as u16;
    let ok = unsafe { EnumDisplaySettingsW(core::ptr::null(), ENUM_CURRENT_SETTINGS, &mut devmode) };
    if ok != 0 && devmode.dmDisplayFrequency > 1 {
        Some(devmode.dmDisplayFrequency)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_valid_host_topology_and_tiers() {
        let topo = CpuTopology::discover().expect("Topology discovery should succeed");
        assert!(topo.physical_core_count >= 1);
        assert!(topo.logical_thread_count >= topo.physical_core_count);
        assert!(!topo.ccds.is_empty());

        let phys = topo.mask_for(AllocationTier::SingleCcdPhysical);
        let smt = topo.mask_for(AllocationTier::SingleCcdSmt);
        let full = topo.mask_for(AllocationTier::FullSystem);

        assert_ne!(phys, 0);
        assert_eq!(phys & smt, phys);
        assert_eq!(smt & full, smt);
        assert!(topo.thread_capacity_for(AllocationTier::SingleCcdPhysical) <= topo.thread_capacity_for(AllocationTier::SingleCcdSmt));
        assert!(topo.thread_capacity_for(AllocationTier::SingleCcdSmt) <= topo.thread_capacity_for(AllocationTier::FullSystem));
    }
}
