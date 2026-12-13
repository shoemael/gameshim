use anyhow::{Result, bail};
use std::collections::{BTreeMap, HashMap};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows_sys::Win32::System::SystemInformation::{
    CpuSetInformation, GROUP_AFFINITY, GetLogicalProcessorInformationEx,
    GetSystemCpuSetInformation, RelationAll, RelationCache, RelationGroup, RelationProcessorCore,
    SYSTEM_CPU_SET_INFORMATION, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};

/// Internal hardware allocation tiers managed dynamically by the closed-loop controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationTier {
    /// All logical processors across all processor groups & CCDs (default workstation / GPU-saturated / compute state).
    FullSystem,
    /// Primary CCD with all logical threads (e.g. 8C/16T or 6C/12T inside one L3 cache domain).
    SingleCcdSmt,
    /// Primary CCD physical cores only, SMT siblings masked off (e.g. 8C/8T or 6C/6T lowest latency, max boost).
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

/// Raw normalized hardware records parsed from `GetLogicalProcessorInformationEx` + `GetSystemCpuSetInformation`
/// (also constructible directly in unit tests to simulate 24T Ryzen 9, X3D, 128T 2-group, and 192T 3-group topologies).
#[derive(Debug, Clone)]
pub struct RawTopologyInputs {
    /// Active processor group bitmasks `(group_index, active_thread_mask)`.
    pub groups: Vec<(u16, u64)>,
    /// Physical processor cores `(group_index, logical_siblings_mask)`.
    pub cores: Vec<(u16, u64)>,
    /// L3 cache domains `(group_index, shared_threads_mask, size_kb)`.
    pub l3_caches: Vec<(u16, u64, u32)>,
    /// Mapping from `(group_index, group_logical_bit_0_to_63)` -> Windows CPU Set `Id`.
    pub cpu_set_ids: HashMap<(u16, u8), u32>,
}

#[derive(Debug, Clone)]
pub struct CcdInfo {
    pub index: usize,
    pub group: u16,
    pub size_kb: u32,
    pub all_threads_mask: u64,
    pub physical_only_mask: u64,
    pub all_cpu_set_ids: Vec<u32>,
    pub physical_cpu_set_ids: Vec<u32>,
    pub core_count: u32,
    pub thread_count: u32,
}

#[derive(Debug, Clone)]
pub struct CpuTopology {
    pub processor_group_count: u16,
    pub group_thread_masks: Vec<(u16, u64)>,
    pub physical_core_count: u32,
    pub logical_thread_count: u32,
    /// Group-0 full thread mask (used directly by the single-group `<=64T` `SetProcessAffinityMask` fast path).
    pub all_threads_mask: u64,
    /// Group-0 physical primary thread mask.
    pub physical_primary_mask: u64,
    pub primary_ccd_index: usize,
    pub ccds: Vec<CcdInfo>,
}

impl CpuTopology {
    /// Queries full multi-group processor, L3 cache, and Windows CPU Set topology across all active
    /// Windows Processor Groups (`<=64T` single-group up through `128T` / `192T`+ multi-group Threadrippers).
    pub fn discover() -> Result<Self> {
        let mut ex_len: u32 = 0;
        unsafe {
            GetLogicalProcessorInformationEx(RelationAll, core::ptr::null_mut(), &mut ex_len);
            let err = GetLastError();
            if err != ERROR_INSUFFICIENT_BUFFER || ex_len == 0 {
                bail!("GetLogicalProcessorInformationEx size query failed (Win32 error {err})");
            }
        }

        // Allocate 8-byte aligned backing storage for variable-length EX records
        let u64_len = (ex_len as usize).div_ceil(8);
        let mut ex_storage = vec![0u64; u64_len];
        let ex_ptr = ex_storage.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX;

        let ok = unsafe { GetLogicalProcessorInformationEx(RelationAll, ex_ptr, &mut ex_len) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            bail!("GetLogicalProcessorInformationEx failed (Win32 error {err})");
        }

        let mut groups: Vec<(u16, u64)> = Vec::new();
        let mut cores: Vec<(u16, u64)> = Vec::new();
        let mut l3_caches: Vec<(u16, u64, u32)> = Vec::new();

        let base_bytes = ex_storage.as_ptr() as *const u8;
        let total_bytes = ex_len as usize;
        let mut offset = 0usize;

        while offset + 8 <= total_bytes {
            let rec = unsafe {
                &*(base_bytes.add(offset) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX)
            };
            let rec_size = rec.Size as usize;
            if rec_size == 0 || offset + rec_size > total_bytes {
                break;
            }

            if rec.Relationship == RelationGroup {
                let grp_rel = unsafe { &rec.Anonymous.Group };
                let count = grp_rel.ActiveGroupCount as usize;
                let info_slice =
                    unsafe { core::slice::from_raw_parts(grp_rel.GroupInfo.as_ptr(), count) };
                for (g_idx, g_info) in info_slice.iter().enumerate() {
                    let mask = g_info.ActiveProcessorMask as u64;
                    if mask != 0 {
                        groups.push((g_idx as u16, mask));
                    }
                }
            } else if rec.Relationship == RelationProcessorCore {
                let proc_rel = unsafe { &rec.Anonymous.Processor };
                let count = (proc_rel.GroupCount as usize).max(1);
                let gm_slice =
                    unsafe { core::slice::from_raw_parts(proc_rel.GroupMask.as_ptr(), count) };
                let ga = gm_slice[0];
                if ga.Mask != 0 {
                    cores.push((ga.Group, ga.Mask as u64));
                }
            } else if rec.Relationship == RelationCache {
                let cache_rel = unsafe { &rec.Anonymous.Cache };
                if cache_rel.Level == 3 {
                    let size_kb = cache_rel.CacheSize / 1024;
                    let g_count = cache_rel.GroupCount as usize;
                    let masks: &[GROUP_AFFINITY] = if g_count <= 1 {
                        unsafe { core::slice::from_ref(&cache_rel.Anonymous.GroupMask) }
                    } else {
                        unsafe {
                            core::slice::from_raw_parts(
                                cache_rel.Anonymous.GroupMasks.as_ptr(),
                                g_count,
                            )
                        }
                    };
                    for ga in masks {
                        if ga.Mask != 0 {
                            l3_caches.push((ga.Group, ga.Mask as u64, size_kb));
                        }
                    }
                }
            }

            offset += rec_size;
        }

        let cpu_set_ids = query_system_cpu_set_map();

        Self::from_raw_inputs(RawTopologyInputs {
            groups,
            cores,
            l3_caches,
            cpu_set_ids,
        })
    }

    pub fn from_raw_inputs(mut raw: RawTopologyInputs) -> Result<Self> {
        if raw.cores.is_empty() {
            bail!("No physical processor cores reported by topology discovery");
        }

        raw.cores
            .sort_by_key(|&(grp, mask)| (grp, mask.trailing_zeros()));
        raw.l3_caches
            .sort_by_key(|&(grp, mask, _)| (grp, mask.trailing_zeros()));

        let mut group_all_masks: BTreeMap<u16, u64> = BTreeMap::new();
        let mut group_phys_masks: BTreeMap<u16, u64> = BTreeMap::new();

        for &(grp, mask) in &raw.groups {
            if mask != 0 {
                *group_all_masks.entry(grp).or_insert(0) |= mask;
            }
        }

        for &(grp, cm) in &raw.cores {
            *group_all_masks.entry(grp).or_insert(0) |= cm;
            let first_thread = cm.trailing_zeros();
            if first_thread < 64 {
                *group_phys_masks.entry(grp).or_insert(0) |= 1u64 << first_thread;
            }
        }

        let group_thread_masks: Vec<(u16, u64)> =
            group_all_masks.iter().map(|(&g, &m)| (g, m)).collect();
        let processor_group_count = (group_thread_masks.len() as u16).max(1);
        let physical_core_count = raw.cores.len() as u32;
        let logical_thread_count: u32 = group_thread_masks
            .iter()
            .map(|&(_, mask)| mask.count_ones())
            .sum();

        let primary_group = group_thread_masks.first().map(|&(g, _)| g).unwrap_or(0);
        let all_threads_mask = group_all_masks.get(&primary_group).copied().unwrap_or(0);
        let physical_primary_mask = group_phys_masks.get(&primary_group).copied().unwrap_or(0);

        let mut ccds = Vec::new();
        if raw.l3_caches.is_empty() {
            for (idx, &(grp, g_mask)) in group_thread_masks.iter().enumerate() {
                let p_mask = group_phys_masks.get(&grp).copied().unwrap_or(g_mask);
                ccds.push(CcdInfo {
                    index: idx,
                    group: grp,
                    size_kb: 0,
                    all_threads_mask: g_mask,
                    physical_only_mask: p_mask,
                    all_cpu_set_ids: collect_cpu_sets_for_mask(grp, g_mask, &raw.cpu_set_ids),
                    physical_cpu_set_ids: collect_cpu_sets_for_mask(grp, p_mask, &raw.cpu_set_ids),
                    core_count: p_mask.count_ones(),
                    thread_count: g_mask.count_ones(),
                });
            }
        } else {
            for (idx, &(grp, l3_mask, size_kb)) in raw.l3_caches.iter().enumerate() {
                let grp_phys = group_phys_masks.get(&grp).copied().unwrap_or(l3_mask);
                let phys_mask = l3_mask & grp_phys;
                ccds.push(CcdInfo {
                    index: idx,
                    group: grp,
                    size_kb,
                    all_threads_mask: l3_mask,
                    physical_only_mask: phys_mask,
                    all_cpu_set_ids: collect_cpu_sets_for_mask(grp, l3_mask, &raw.cpu_set_ids),
                    physical_cpu_set_ids: collect_cpu_sets_for_mask(
                        grp,
                        phys_mask,
                        &raw.cpu_set_ids,
                    ),
                    core_count: phys_mask.count_ones(),
                    thread_count: l3_mask.count_ones(),
                });
            }
        }

        // Prefer the CCD with the largest L3 cache (for asymmetric 3D V-Cache parts),
        // breaking ties by lowest processor group & lowest logical CPU index (CCD1, AMD's preferred boost die).
        let primary_ccd_index = ccds
            .iter()
            .enumerate()
            .max_by_key(|&(idx, ccd)| (ccd.size_kb, core::cmp::Reverse((ccd.group, idx))))
            .map(|(idx, _)| idx)
            .unwrap_or(0);

        Ok(Self {
            processor_group_count,
            group_thread_masks,
            physical_core_count,
            logical_thread_count,
            all_threads_mask,
            physical_primary_mask,
            primary_ccd_index,
            ccds,
        })
    }

    /// True when the system spans more than one 64-thread Windows Processor Group (e.g. 64C/128T or 96C/192T).
    pub fn is_multi_group(&self) -> bool {
        self.processor_group_count > 1
    }

    pub fn is_multi_ccd_or_smt(&self) -> bool {
        self.ccds.len() > 1 || self.logical_thread_count > self.physical_core_count
    }

    pub fn primary_ccd(&self) -> Option<&CcdInfo> {
        self.ccds.get(self.primary_ccd_index)
    }

    /// Single-group 64-bit affinity mask for `<=64T` systems.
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

    /// Windows CPU Set ID list for multi-group (`>64T`) enforcement via `SetProcessDefaultCpuSets`.
    /// Returns an empty slice `&[]` for `AllocationTier::FullSystem` (which clears process CPU Set limits
    /// and restores full scheduling across all processor groups — 128T / 192T+).
    pub fn cpu_set_ids_for(&self, tier: AllocationTier) -> &[u32] {
        match tier {
            AllocationTier::FullSystem => &[],
            AllocationTier::SingleCcdSmt => self
                .primary_ccd()
                .map(|c| c.all_cpu_set_ids.as_slice())
                .unwrap_or(&[]),
            AllocationTier::SingleCcdPhysical => self
                .primary_ccd()
                .map(|c| c.physical_cpu_set_ids.as_slice())
                .unwrap_or(&[]),
        }
    }

    pub fn thread_capacity_for(&self, tier: AllocationTier) -> u32 {
        match tier {
            AllocationTier::FullSystem => self.logical_thread_count.max(1),
            AllocationTier::SingleCcdSmt => self
                .primary_ccd()
                .map(|c| c.thread_count.max(1))
                .unwrap_or_else(|| self.logical_thread_count.max(1)),
            AllocationTier::SingleCcdPhysical => self
                .primary_ccd()
                .map(|c| c.core_count.max(1))
                .unwrap_or_else(|| self.physical_core_count.max(1)),
        }
    }

    /// Human-readable mask / CPU Set target description for logs & `gameshim status`.
    pub fn format_tier_target(&self, tier: AllocationTier) -> String {
        if !self.is_multi_group() {
            return format!("0x{:016X}", self.mask_for(tier));
        }
        match tier {
            AllocationTier::FullSystem => format!(
                "All {} Groups ({}T Unrestricted)",
                self.processor_group_count, self.logical_thread_count
            ),
            AllocationTier::SingleCcdSmt | AllocationTier::SingleCcdPhysical => {
                let grp = self.primary_ccd().map(|c| c.group).unwrap_or(0);
                let mask = self.mask_for(tier);
                let n_sets = self.cpu_set_ids_for(tier).len();
                format!("Group {grp}:0x{mask:016X} ({n_sets} CPU Sets)")
            }
        }
    }

    /// Percentage of total physical cores in the primary CCD (rounded up, used for OS Core Parking fallback
    /// across 12C..96C+ systems: e.g. 50% on 16C, 25% on 32C, 13% on 64C, 9% on 96C).
    pub fn primary_ccd_core_percentage(&self) -> u32 {
        if self.physical_core_count == 0 {
            return 100;
        }
        let primary_cores = self
            .primary_ccd()
            .map(|c| c.core_count)
            .unwrap_or(self.physical_core_count);
        (primary_cores * 100)
            .div_ceil(self.physical_core_count)
            .clamp(5, 100)
    }
}

fn query_system_cpu_set_map() -> HashMap<(u16, u8), u32> {
    let mut map = HashMap::new();
    let mut req_len: u32 = 0;
    unsafe {
        GetSystemCpuSetInformation(
            core::ptr::null_mut(),
            0,
            &mut req_len,
            core::ptr::null_mut(),
            0,
        );
    }
    if req_len == 0 {
        return map;
    }

    let u64_len = (req_len as usize).div_ceil(8);
    let mut storage = vec![0u64; u64_len];
    let buf_ptr = storage.as_mut_ptr() as *mut SYSTEM_CPU_SET_INFORMATION;

    let ok = unsafe {
        GetSystemCpuSetInformation(buf_ptr, req_len, &mut req_len, core::ptr::null_mut(), 0)
    };
    if ok == 0 {
        return map;
    }

    let base_bytes = storage.as_ptr() as *const u8;
    let total = req_len as usize;
    let mut offset = 0usize;

    while offset + 8 <= total {
        let info = unsafe { &*(base_bytes.add(offset) as *const SYSTEM_CPU_SET_INFORMATION) };
        let step = info.Size as usize;
        if step == 0 || offset + step > total {
            break;
        }
        if info.Type == CpuSetInformation {
            let cs = unsafe { &info.Anonymous.CpuSet };
            map.insert((cs.Group, cs.LogicalProcessorIndex), cs.Id);
        }
        offset += step;
    }

    map
}

fn collect_cpu_sets_for_mask(
    group: u16,
    mask: u64,
    cpu_set_ids: &HashMap<(u16, u8), u32>,
) -> Vec<u32> {
    let mut ids = Vec::with_capacity(mask.count_ones() as usize);
    for bit in 0..64u8 {
        if (mask & (1u64 << bit)) != 0
            && let Some(&id) = cpu_set_ids.get(&(group, bit))
        {
            ids.push(id);
        }
    }
    ids
}

/// Queries the active primary monitor refresh rate in Hz (e.g. 120 Hz).
pub fn query_display_refresh_hz() -> Option<u32> {
    let mut devmode: DEVMODEW = unsafe { core::mem::zeroed() };
    devmode.dmSize = core::mem::size_of::<DEVMODEW>() as u16;
    let ok =
        unsafe { EnumDisplaySettingsW(core::ptr::null(), ENUM_CURRENT_SETTINGS, &mut devmode) };
    if ok != 0 && devmode.dmDisplayFrequency > 1 {
        Some(devmode.dmDisplayFrequency)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_chip(
        num_groups: u16,
        ccds_per_group: usize,
        cores_per_ccd: usize,
        l3_sizes_kb: Option<&[u32]>,
    ) -> CpuTopology {
        let mut groups = Vec::new();
        let mut cores = Vec::new();
        let mut l3_caches = Vec::new();
        let mut cpu_set_ids = HashMap::new();
        let mut global_ccd_idx = 0usize;

        for grp in 0..num_groups {
            let mut grp_mask = 0u64;
            for ccd_local in 0..ccds_per_group {
                let base_bit = ccd_local * cores_per_ccd * 2;
                let mut l3_mask = 0u64;
                for c in 0..cores_per_ccd {
                    let t0 = (base_bit + c * 2) as u8;
                    let t1 = t0 + 1;
                    let pair_mask = (1u64 << t0) | (1u64 << t1);
                    cores.push((grp, pair_mask));
                    l3_mask |= pair_mask;
                    grp_mask |= pair_mask;
                    cpu_set_ids.insert((grp, t0), 0x100 + (grp as u32) * 64 + t0 as u32);
                    cpu_set_ids.insert((grp, t1), 0x100 + (grp as u32) * 64 + t1 as u32);
                }
                let size_kb = l3_sizes_kb
                    .and_then(|s| s.get(global_ccd_idx).copied())
                    .unwrap_or(32_768);
                l3_caches.push((grp, l3_mask, size_kb));
                global_ccd_idx += 1;
            }
            groups.push((grp, grp_mask));
        }

        CpuTopology::from_raw_inputs(RawTopologyInputs {
            groups,
            cores,
            l3_caches,
            cpu_set_ids,
        })
        .expect("synthetic topology should build cleanly")
    }

    #[test]
    fn discovers_valid_host_topology_and_cpu_sets() {
        let topo = CpuTopology::discover().expect("Topology discovery should succeed");
        assert!(topo.physical_core_count >= 1);
        assert!(topo.logical_thread_count >= topo.physical_core_count);
        assert!(topo.processor_group_count >= 1);
        assert!(!topo.ccds.is_empty());

        let phys = topo.mask_for(AllocationTier::SingleCcdPhysical);
        let smt = topo.mask_for(AllocationTier::SingleCcdSmt);
        let full = topo.mask_for(AllocationTier::FullSystem);

        assert_ne!(phys, 0);
        assert_eq!(phys & smt, phys);
        assert_eq!(smt & full, smt);

        let phys_sets = topo.cpu_set_ids_for(AllocationTier::SingleCcdPhysical);
        let smt_sets = topo.cpu_set_ids_for(AllocationTier::SingleCcdSmt);
        let full_sets = topo.cpu_set_ids_for(AllocationTier::FullSystem);

        assert_eq!(
            phys_sets.len() as u32,
            topo.thread_capacity_for(AllocationTier::SingleCcdPhysical)
        );
        assert_eq!(
            smt_sets.len() as u32,
            topo.thread_capacity_for(AllocationTier::SingleCcdSmt)
        );
        assert!(full_sets.is_empty(), "FullSystem must clear CPU Set limits");
    }

    #[test]
    fn supports_64c_128t_two_group_and_96c_192t_three_group_threadrippers() {
        // 64C/128T Threadripper 7980X / 9980X: 2 Processor Groups x 4 CCDs x 8C/16T
        let tr_128t = build_synthetic_chip(2, 4, 8, None);
        assert!(tr_128t.is_multi_group());
        assert_eq!(tr_128t.processor_group_count, 2);
        assert_eq!(tr_128t.physical_core_count, 64);
        assert_eq!(tr_128t.logical_thread_count, 128);
        assert_eq!(tr_128t.ccds.len(), 8);
        assert_eq!(tr_128t.primary_ccd_index, 0);
        assert_eq!(
            tr_128t.thread_capacity_for(AllocationTier::SingleCcdPhysical),
            8
        );
        assert_eq!(
            tr_128t.thread_capacity_for(AllocationTier::SingleCcdSmt),
            16
        );
        assert_eq!(tr_128t.thread_capacity_for(AllocationTier::FullSystem), 128);
        assert_eq!(
            tr_128t
                .cpu_set_ids_for(AllocationTier::SingleCcdPhysical)
                .len(),
            8
        );
        assert_eq!(
            tr_128t.cpu_set_ids_for(AllocationTier::SingleCcdSmt).len(),
            16
        );
        assert!(
            tr_128t
                .cpu_set_ids_for(AllocationTier::FullSystem)
                .is_empty()
        );
        assert_eq!(tr_128t.primary_ccd_core_percentage(), 13); // ceil(8 * 100 / 64) = 13%

        // 96C/192T Threadripper PRO 7995WX / 9995WX: 3 Processor Groups x 4 CCDs x 8C/16T
        let tr_192t = build_synthetic_chip(3, 4, 8, None);
        assert!(tr_192t.is_multi_group());
        assert_eq!(tr_192t.processor_group_count, 3);
        assert_eq!(tr_192t.physical_core_count, 96);
        assert_eq!(tr_192t.logical_thread_count, 192);
        assert_eq!(tr_192t.ccds.len(), 12);
        assert_eq!(tr_192t.thread_capacity_for(AllocationTier::FullSystem), 192);
        assert_eq!(tr_192t.primary_ccd_core_percentage(), 9); // ceil(8 * 100 / 96) = 9%
    }

    #[test]
    fn supports_6c_12t_ryzen9_and_asymmetric_x3d_vcache_selection() {
        // Ryzen 9 7900X / 9900X: 1 Group, 2 CCDs x 6C/12T = 12C/24T
        let r9_24t = build_synthetic_chip(1, 2, 6, None);
        assert!(!r9_24t.is_multi_group());
        assert_eq!(r9_24t.physical_core_count, 12);
        assert_eq!(r9_24t.logical_thread_count, 24);
        assert_eq!(
            r9_24t.thread_capacity_for(AllocationTier::SingleCcdPhysical),
            6
        );
        assert_eq!(r9_24t.thread_capacity_for(AllocationTier::SingleCcdSmt), 12);
        assert_eq!(r9_24t.mask_for(AllocationTier::SingleCcdPhysical), 0x0555);
        assert_eq!(r9_24t.mask_for(AllocationTier::SingleCcdSmt), 0x0FFF);

        // Asymmetric X3D where CCD2 carries 96 MB 3D V-Cache and CCD1 carries 32 MB
        let x3d = build_synthetic_chip(1, 2, 8, Some(&[32_768, 98_304]));
        assert_eq!(
            x3d.primary_ccd_index, 1,
            "Must prefer larger 3D V-Cache CCD"
        );
        assert_eq!(x3d.mask_for(AllocationTier::SingleCcdPhysical), 0x5555_0000);
    }
}
