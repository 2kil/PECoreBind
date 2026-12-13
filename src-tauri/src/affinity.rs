use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AffinityMode {
    #[default]
    All,
    LastCpu,
    CpuList,
    None,
}

/// 系统处理器拓扑。`SetProcessAffinityMask` 只能作用于单个 Processor Group，
/// 因此只有单组且不超过 64 个逻辑 CPU 时才允许修改亲和性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTopology {
    pub logical_cpus: usize,
    pub single_group: bool,
}

impl CpuTopology {
    fn from_counts(logical_cpus: usize, groups: usize) -> Self {
        let logical_cpus = logical_cpus.max(1);
        Self { logical_cpus, single_group: groups <= 1 && logical_cpus <= 64 }
    }
}

/// `available_parallelism` 在 Windows 上只统计当前 Processor Group，这里改为统计全部分组。
#[cfg(windows)]
pub fn cpu_topology() -> CpuTopology {
    use windows::Win32::System::Threading::{
        GetActiveProcessorCount, GetActiveProcessorGroupCount, ALL_PROCESSOR_GROUPS,
    };
    let (count, groups) = unsafe {
        (GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) as usize, GetActiveProcessorGroupCount() as usize)
    };
    if count == 0 {
        let fallback = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        return CpuTopology::from_counts(fallback, 1);
    }
    CpuTopology::from_counts(count, groups)
}

#[cfg(not(windows))]
pub fn cpu_topology() -> CpuTopology {
    CpuTopology::from_counts(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1), 1)
}

pub fn all_mask(logical_cpus: usize) -> Option<u64> {
    if logical_cpus == 0 || logical_cpus > 64 { return None; }
    Some(if logical_cpus == 64 { u64::MAX } else { (1u64 << logical_cpus) - 1 })
}

pub fn last_cpu_mask(logical_cpus: usize) -> Option<u64> {
    if logical_cpus == 0 || logical_cpus > 64 { return None; }
    Some(1u64 << (logical_cpus - 1))
}

pub fn cpu_list_mask(cpus: &[usize], logical_cpus: usize) -> Result<u64, String> {
    if logical_cpus == 0 || logical_cpus > 64 { return Err("当前版本仅支持单组且最多 64 个逻辑 CPU".into()); }
    let mut mask = 0u64;
    for &cpu in cpus {
        if cpu >= logical_cpus { return Err(format!("CPU {cpu} 不存在")); }
        mask |= 1u64 << cpu;
    }
    if mask == 0 { return Err("CPU 列表不能为空".into()); }
    Ok(mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn last_cpu() { assert_eq!(last_cpu_mask(8), Some(128)); assert_eq!(last_cpu_mask(16), Some(1 << 15)); assert_eq!(last_cpu_mask(24), Some(1 << 23)); }
    #[test] fn list_mask() { assert_eq!(cpu_list_mask(&[0,2,4,6], 8).unwrap(), 0b01010101); }
    #[test] fn invalid_cpu() { assert!(cpu_list_mask(&[8], 8).is_err()); }
    #[test]
    fn topology_requires_single_group_within_64_cpus() {
        assert!(CpuTopology::from_counts(24, 1).single_group);
        assert!(CpuTopology::from_counts(64, 1).single_group);
        assert!(!CpuTopology::from_counts(96, 2).single_group);
        assert!(!CpuTopology::from_counts(48, 2).single_group);
        assert_eq!(CpuTopology::from_counts(0, 0).logical_cpus, 1);
    }
    #[cfg(windows)]
    #[test]
    fn system_topology_counts_all_groups() {
        let topology = cpu_topology();
        assert!(topology.logical_cpus >= std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1));
    }
}
