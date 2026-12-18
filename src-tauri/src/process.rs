use crate::{
    affinity::{self, AffinityMode, CpuTopology},
    config::{MatchMode, ProcessRule},
};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub path: Option<String>,
    pub start_time: u64,
}

/// 出现这些字符时把进程名当作正则；`.` 不在其中，`chrome.exe` 这类普通名称不会把点当通配符。
const REGEX_META: &[char] = &['\\', '^', '$', '|', '?', '*', '+', '(', ')', '[', ']', '{', '}'];

pub fn looks_like_regex(pattern: &str) -> bool {
    pattern.contains(REGEX_META)
}

/// 按完整进程名匹配，不区分大小写。
fn compile_pattern(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(&format!("^(?:{pattern})$"))
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
}

/// 只取正则报错的最后一行（`error: ...`），去掉内部添加的锚点等上下文。
fn regex_error_text(error: &regex::Error) -> String {
    let text = error.to_string();
    let last = text.lines().last().unwrap_or_default().trim();
    last.strip_prefix("error: ").unwrap_or(last).to_owned()
}

/// 进程名匹配器：默认不区分大小写地比较完整名称；名称含正则元字符时再按正则完整匹配。
/// 字面量比较始终保留，`app(1).exe` 这类含特殊字符的真实文件名仍可匹配；正则无效时只按名称比较。
pub struct NameMatcher<'a> {
    literal: &'a str,
    regex: Option<Regex>,
}

impl<'a> NameMatcher<'a> {
    pub fn new(pattern: &'a str) -> Self {
        let regex = if looks_like_regex(pattern) { compile_pattern(pattern).ok() } else { None };
        Self { literal: pattern, regex }
    }

    pub fn is_match(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.literal) || self.regex.as_ref().is_some_and(|regex| regex.is_match(name))
    }
}

/// 添加规则时的实时预览：名称如何被解析，以及当前有哪些运行中的进程会被匹配。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NamePreview {
    pub regex: bool,
    pub error: Option<String>,
    pub instances: usize,
    pub names: Vec<String>,
}

pub fn preview_name(pattern: &str, processes: &[ProcessInfo]) -> NamePreview {
    let regex = looks_like_regex(pattern);
    let error = if regex { compile_pattern(pattern).err().map(|error| regex_error_text(&error)) } else { None };
    let matcher = NameMatcher::new(pattern);
    let matched: Vec<&ProcessInfo> = processes.iter().filter(|item| matcher.is_match(&item.name)).collect();
    let mut names: Vec<String> = matched.iter().map(|item| item.name.clone()).collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    NamePreview { regex, error, instances: matched.len(), names }
}

/// 只刷新匹配所需的数据：进程名、可执行路径和启动时间。
/// 默认刷新还会采集每个进程的内存、CPU 和磁盘 IO，`new_all` 更会读取命令行和环境变量。
fn refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::new().with_exe(UpdateKind::OnlyIfNotSet)
}

pub fn list_processes() -> Vec<ProcessInfo> {
    let mut system = System::new();
    list_processes_with_system(&mut system)
}

pub fn list_processes_with_system(system: &mut System) -> Vec<ProcessInfo> {
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind());
    system
        .processes()
        .values()
        .map(|p| ProcessInfo {
            pid: p.pid().as_u32(),
            name: p.name().to_string_lossy().into_owned(),
            path: p.exe().map(|x| x.to_string_lossy().into_owned()),
            start_time: p.start_time(),
        })
        .collect()
}

/// 按规则筛选进程。指定路径模式缺少路径时不匹配任何进程，避免静默扩大到所有同名进程。
pub fn matching_from<'a>(processes: &'a [ProcessInfo], rule: &ProcessRule) -> Vec<&'a ProcessInfo> {
    let matcher = NameMatcher::new(&rule.name);
    let named = processes.iter().filter(|p| matcher.is_match(&p.name));
    match rule.match_mode {
        MatchMode::AllInstances => named.collect(),
        MatchMode::FirstInstance => named.min_by_key(|p| (p.start_time, p.pid)).into_iter().collect(),
        MatchMode::SpecificPath => match rule.path.as_deref() {
            Some(path) => named
                .filter(|p| p.path.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(path)))
                .collect(),
            None => Vec::new(),
        },
    }
}

#[cfg(windows)]
pub fn enable_debug_privilege() -> Result<(), String> {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)
            .map_err(|error| format!("打开当前进程令牌失败：{error}"))?;
        let mut luid = LUID::default();
        if let Err(error) = LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut luid) {
            let _ = CloseHandle(token);
            return Err(format!("查询 SeDebugPrivilege 失败：{error}"));
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        if let Err(error) = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) {
            let _ = CloseHandle(token);
            return Err(format!("启用 SeDebugPrivilege 失败：{error}"));
        }
        let not_assigned = GetLastError() == ERROR_NOT_ALL_ASSIGNED;
        let _ = CloseHandle(token);
        if not_assigned {
            return Err("当前令牌未分配 SeDebugPrivilege".into());
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn enable_debug_privilege() -> Result<(), String> {
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyResult {
    pub pid: u32,
    pub ok: bool,
    pub message: String,
}

fn affinity_mask(rule: &ProcessRule, topology: CpuTopology) -> Result<Option<u64>, String> {
    if matches!(rule.affinity, AffinityMode::None) {
        return Ok(None);
    }
    if !topology.single_group {
        return Err("CPU 亲和性仅支持单 Processor Group、最多 64 个逻辑 CPU，请改为“不修改”".into());
    }
    let cpus = topology.logical_cpus;
    let mask = match rule.affinity {
        AffinityMode::All => affinity::all_mask(cpus),
        AffinityMode::LastCpu => affinity::last_cpu_mask(cpus),
        AffinityMode::CpuList => affinity::cpu_list_mask(&rule.cpus, cpus).ok(),
        AffinityMode::None => None,
    };
    mask.map(Some).ok_or_else(|| "CPU 亲和性不支持或配置无效".to_string())
}

#[cfg(windows)]
pub fn apply(info: &ProcessInfo, rule: &ProcessRule, topology: CpuTopology) -> ApplyResult {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, SetPriorityClass, SetProcessAffinityMask, PROCESS_SET_INFORMATION,
    };
    let fail = |message: String| ApplyResult { pid: info.pid, ok: false, message };
    if info.pid == std::process::id()
        || info.name.eq_ignore_ascii_case("ProcessAffinityManager.exe")
        || info.name.eq_ignore_ascii_case("process-affinity-manager.exe")
    {
        return fail("拒绝修改工具自身".into());
    }
    let mask = match affinity_mask(rule, topology) {
        Ok(mask) => mask,
        Err(message) => return fail(message),
    };
    unsafe {
        let handle = match OpenProcess(PROCESS_SET_INFORMATION, false, info.pid) {
            Ok(handle) => handle,
            Err(error) => {
                let code = (error.code().0 as u32) & 0xffff;
                return fail(format!(
                    "无法打开进程 {}：{}（错误码 {}）",
                    info.pid,
                    error.message(),
                    code
                ));
            }
        };
        let result = (|| {
            if let Some(mask) = mask {
                SetProcessAffinityMask(handle, mask as usize)
                    .map_err(|e| format!("设置 CPU 亲和性失败：{e}"))?;
            }
            SetPriorityClass(handle, rule.priority.class())
                .map_err(|e| format!("设置进程优先级失败：{e}"))
        })();
        let _ = CloseHandle(handle);
        match result {
            Ok(()) => ApplyResult { pid: info.pid, ok: true, message: "应用成功".into() },
            Err(message) => fail(message),
        }
    }
}

#[cfg(not(windows))]
pub fn apply(info: &ProcessInfo, _rule: &ProcessRule, _topology: CpuTopology) -> ApplyResult {
    ApplyResult { pid: info.pid, ok: false, message: "仅支持 Windows API".into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::priority::Priority;

    fn info(pid: u32, name: &str, path: Option<&str>, start_time: u64) -> ProcessInfo {
        ProcessInfo { pid, name: name.into(), path: path.map(Into::into), start_time }
    }

    fn rule(match_mode: MatchMode, path: Option<&str>) -> ProcessRule {
        ProcessRule {
            name: "DEMO.exe".into(),
            enabled: true,
            affinity: AffinityMode::None,
            cpus: vec![],
            priority: Priority::Normal,
            match_mode,
            path: path.map(Into::into),
            disk_limit: 0,
        }
    }

    fn pids(items: Vec<&ProcessInfo>) -> Vec<u32> {
        items.into_iter().map(|item| item.pid).collect()
    }

    #[test]
    fn matching_by_name_path_and_first_instance() {
        let items = vec![
            info(10, "demo.exe", Some(r"C:\Apps\DEMO.exe"), 2),
            info(9, "DEMO.EXE", Some(r"D:\Apps\demo.exe"), 1),
            info(8, "demo.exe", None, 1),
            info(7, "other.exe", None, 0),
        ];
        assert_eq!(pids(matching_from(&items, &rule(MatchMode::AllInstances, None))), vec![10, 9, 8]);
        assert_eq!(pids(matching_from(&items, &rule(MatchMode::FirstInstance, None))), vec![8]);
        assert_eq!(
            pids(matching_from(&items, &rule(MatchMode::SpecificPath, Some(r"c:\apps\demo.exe")))),
            vec![10]
        );
        assert!(matching_from(&[], &rule(MatchMode::FirstInstance, None)).is_empty());
    }

    #[test]
    fn specific_path_without_path_matches_nothing() {
        let items = vec![info(1, "demo.exe", Some(r"C:\demo.exe"), 1)];
        assert!(matching_from(&items, &rule(MatchMode::SpecificPath, None)).is_empty());
    }

    fn matches(pattern: &str, name: &str) -> bool {
        NameMatcher::new(pattern).is_match(name)
    }

    #[test]
    fn plain_names_ignore_case_and_treat_dot_literally() {
        assert!(matches("Chrome.EXE", "chrome.exe"));
        assert!(!matches("chrome.exe", "chromeXexe"), "普通名称里的点不应作为通配符");
        assert!(!matches("chrome.exe", "chrome.exe.bak"));
        assert!(matches("微信.exe", "微信.exe"));
    }

    #[test]
    fn regex_names_match_whole_name_case_insensitively() {
        assert!(matches(r"chrome.*\.exe", "Chrome_Helper.EXE"));
        assert!(matches(r"(msedge|chrome)\.exe", "MSEDGE.exe"));
        assert!(!matches(r"(msedge|chrome)\.exe", "xchrome.exe"), "正则应完整匹配，不做部分匹配");
        assert!(!matches(r"a\.exe|b\.exe", "xb.exe"), "顶层分支也必须锚定整个名称");
        assert!(matches(r"game\d+\.exe", "Game12.exe"));
    }

    #[test]
    fn special_characters_and_invalid_regex_fall_back_to_literal() {
        assert!(matches("app(1).exe", "APP(1).exe"), "含括号的真实文件名应按字面量匹配");
        assert!(matches("C++.exe", "c++.exe"));
        assert!(matches("chrome(.exe", "chrome(.exe"));
        assert!(!matches("chrome(.exe", "chrome.exe"));
    }

    #[test]
    fn preview_reports_mode_errors_and_unique_names() {
        let items = vec![
            info(1, "Chrome.exe", None, 1),
            info(2, "chrome.exe", None, 2),
            info(3, "chrome_helper.exe", None, 3),
            info(4, "other.exe", None, 4),
        ];
        let plain = preview_name("chrome.exe", &items);
        assert_eq!((plain.regex, plain.instances, plain.names.len()), (false, 2, 1));
        let regex = preview_name("chrome.*", &items);
        assert!(regex.regex && regex.error.is_none());
        assert_eq!(regex.instances, 3);
        assert_eq!(regex.names, vec!["Chrome.exe", "chrome_helper.exe"]);
        let broken = preview_name("chrome(.exe", &items);
        assert!(broken.regex);
        assert!(broken.error.as_deref().is_some_and(|error| !error.is_empty() && !error.contains("^(?:")));
        assert_eq!(broken.instances, 0);
    }

    #[test]
    fn affinity_is_refused_on_multiple_processor_groups() {
        let multi = CpuTopology { logical_cpus: 96, single_group: false };
        let single = CpuTopology { logical_cpus: 8, single_group: true };
        let mut target = rule(MatchMode::AllInstances, None);
        assert_eq!(affinity_mask(&target, multi), Ok(None), "不修改亲和性时多组也可设置优先级");
        target.affinity = AffinityMode::LastCpu;
        assert!(affinity_mask(&target, multi).is_err());
        assert_eq!(affinity_mask(&target, single), Ok(Some(128)));
    }
}
