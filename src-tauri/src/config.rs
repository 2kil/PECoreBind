use crate::{affinity::AffinityMode, error::AppError, priority::Priority};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    AllInstances,
    FirstInstance,
    SpecificPath,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessRule {
    pub name: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default)]
    pub affinity: AffinityMode,
    #[serde(default)]
    pub cpus: Vec<usize>,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub path: Option<String>,
    /// 磁盘读写合计限速，单位 KB/s（1 KB = 1024 字节），0 表示不限速。
    #[serde(default)]
    pub disk_limit: u64,
}

impl ProcessRule {
    pub fn has_disk_limit(&self) -> bool {
        self.disk_limit > 0
    }
}

/// 磁盘限速的取值范围（KB/s）。过低的限速会让进程的每次读写都长时间排队。
pub const DISK_LIMIT_MIN_KB: u64 = 64;
pub const DISK_LIMIT_MAX_KB: u64 = 10 * 1024 * 1024;
fn enabled_default() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct General {
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default = "interval_default")]
    pub interval_ms: u64,
    #[serde(default)]
    pub start_with_windows: bool,
    #[serde(default = "enabled_default")]
    pub minimize_to_tray: bool,
    #[serde(default = "window_width_default")]
    pub window_width: u32,
    #[serde(default = "window_height_default")]
    pub window_height: u32,
}
fn interval_default() -> u64 {
    30_000
}
fn window_width_default() -> u32 {
    900
}
fn window_height_default() -> u32 {
    650
}
/// 可选的监控间隔（毫秒）：30 秒、1 分钟、10 分钟。
pub const INTERVAL_OPTIONS: [u64; 3] = [30_000, 60_000, 600_000];

fn nearest_option(options: &[u64], value: u64, fallback: u64) -> u64 {
    if options.contains(&value) {
        return value;
    }
    options
        .iter()
        .copied()
        .min_by_key(|option| option.abs_diff(value))
        .unwrap_or(fallback)
}

/// 把历史配置里已下线的档位（250~5000 毫秒）或异常值归一到最近的合法档位。
pub fn normalize_interval(value: u64) -> u64 {
    nearest_option(&INTERVAL_OPTIONS, value, interval_default())
}
pub const MIN_WINDOW_WIDTH: u32 = 900;
pub const MIN_WINDOW_HEIGHT: u32 = 650;
pub const MAX_WINDOW_WIDTH: u32 = 3840;
pub const MAX_WINDOW_HEIGHT: u32 = 2160;

pub fn clamp_window_size(width: u32, height: u32) -> (u32, u32) {
    (
        width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
        height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
    )
}

impl Default for General {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_ms: interval_default(),
            start_with_windows: false,
            minimize_to_tray: true,
            window_width: window_width_default(),
            window_height: window_height_default(),
        }
    }
}

/// 低功耗模式：系统闲置超过 `idle_minutes` 后切换到 `idle_plan` 指定的电源计划，恢复活动后还原。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LowPower {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "idle_minutes_default")]
    pub idle_minutes: u64,
    #[serde(default = "idle_plan_default")]
    pub idle_plan: String,
}
fn idle_minutes_default() -> u64 {
    10
}
/// Windows 内置「节能」方案的固定 GUID，作为默认闲置模式；目标系统若不存在会在界面上回退到列表首项。
fn idle_plan_default() -> String {
    "a1841308-3541-4fab-bc81-f71556f20b4a".into()
}
pub const IDLE_MINUTE_OPTIONS: [u64; 3] = [10, 20, 30];

impl Default for LowPower {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_minutes: idle_minutes_default(),
            idle_plan: idle_plan_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub low_power: LowPower,
    #[serde(default)]
    pub processes: Vec<ProcessRule>,
}

pub fn config_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(app_data) = std::env::var("APPDATA") {
            return PathBuf::from(app_data)
                .join("ProcessAffinityManager")
                .join("config")
                .join("config.toml");
        }
    }
    ProjectDirs::from("com", "ProcessAffinityManager", "ProcessAffinityManager")
        .map(|p| p.config_dir().join("config.toml"))
        .unwrap_or_else(|| PathBuf::from("config.toml"))
}
pub fn log_path() -> PathBuf {
    config_path()
        .parent()
        .unwrap_or(Path::new("."))
        .join("..")
        .join("logs")
        .join("app.log")
}
/// 记录「已切换到低功耗电源计划、尚未还原」的状态，异常退出后用于下次启动时还原。
pub fn low_power_state_path() -> PathBuf {
    config_path().with_file_name("low_power_state.toml")
}
/// 记录已设置磁盘限速的进程，异常退出后下次启动时据此解除限速，避免规则删除后限速仍然残留。
pub fn disk_limit_state_path() -> PathBuf {
    config_path().with_file_name("disk_limit_state.toml")
}

pub fn load() -> Result<Config, AppError> {
    load_from(&config_path())
}

fn load_from(path: &Path) -> Result<Config, AppError> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let text = fs::read_to_string(path)?;
    let mut config: Config =
        toml::from_str(&text).map_err(|e| AppError::Config(e.to_string()))?;
    config.general.interval_ms = normalize_interval(config.general.interval_ms);
    config.low_power.idle_minutes = nearest_option(
        &IDLE_MINUTE_OPTIONS,
        config.low_power.idle_minutes,
        idle_minutes_default(),
    );
    Ok(config)
}

pub fn save(config: &Config) -> Result<(), AppError> {
    save_to(&config_path(), config)
}

fn save_to(path: &Path, config: &Config) -> Result<(), AppError> {
    let text = toml::to_string_pretty(config).map_err(|e| AppError::Config(e.to_string()))?;
    write_atomic(path, text.as_bytes())?;
    Ok(())
}

/// 解析失败时把原文件复制一份，避免之后保存设置时覆盖掉用户的规则。
pub fn backup_broken() -> Option<PathBuf> {
    backup_broken_at(&config_path())
}

fn backup_broken_at(path: &Path) -> Option<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or_default();
    let backup = path.with_file_name(format!("config.broken-{stamp}.toml"));
    fs::copy(path, &backup).ok().map(|_| backup)
}

/// 先写同目录临时文件并落盘，再替换目标文件；写入中途崩溃或断电时保留旧文件。
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// 单条规则的问题。亲和性只支持单个 Processor Group，CPU 编号上限按 64 计算。
pub fn rule_errors(rule: &ProcessRule, cpus: usize) -> Vec<String> {
    let mut errors = Vec::new();
    if rule.name.trim().is_empty() {
        errors.push("进程名不能为空".into());
    }
    if matches!(rule.affinity, AffinityMode::CpuList) {
        if rule.cpus.is_empty() {
            errors.push(format!("{}：CPU 列表不能为空", rule.name));
        }
        for &cpu in &rule.cpus {
            if cpu >= cpus.min(64) {
                errors.push(format!("{}：CPU {} 不存在", rule.name, cpu));
            }
        }
    }
    if matches!(rule.match_mode, MatchMode::SpecificPath)
        && rule.path.as_deref().unwrap_or("").trim().is_empty()
    {
        errors.push(format!("{}：指定路径不能为空", rule.name));
    }
    if rule.disk_limit != 0 && !(DISK_LIMIT_MIN_KB..=DISK_LIMIT_MAX_KB).contains(&rule.disk_limit) {
        errors.push(format!(
            "{}：磁盘读写限速需在 {DISK_LIMIT_MIN_KB} KB/s ~ 10 GB/s 之间（0 表示不限速）",
            rule.name
        ));
    }
    errors
}

/// 校验即将保存的配置。已停用的规则不参与匹配，加载时被停用的无效规则不应阻止保存其他设置。
pub fn validate(config: &Config, cpus: usize) -> Vec<String> {
    let mut errors = Vec::new();
    if !INTERVAL_OPTIONS.contains(&config.general.interval_ms) {
        errors.push("监控间隔必须是 30 秒、1 分钟或 10 分钟".into());
    }
    if !IDLE_MINUTE_OPTIONS.contains(&config.low_power.idle_minutes) {
        errors.push("闲置时间必须是 10、20 或 30 分钟".into());
    }
    if config.low_power.enabled && config.low_power.idle_plan.trim().is_empty() {
        errors.push("低功耗模式已启用，请选择闲置时的电源计划".into());
    }
    for rule in config.processes.iter().filter(|rule| rule.enabled) {
        errors.extend(rule_errors(rule, cpus));
    }
    errors
}

/// 加载后的清理：无效的启用规则改为停用，避免静默扩大匹配范围或反复应用失败。
/// 返回清理后的配置和问题列表；问题列表为空表示配置原样可用。
pub fn sanitize(mut config: Config, cpus: usize) -> (Config, Vec<String>) {
    let mut problems = Vec::new();
    if config.low_power.enabled && config.low_power.idle_plan.trim().is_empty() {
        config.low_power.enabled = false;
        problems.push("低功耗模式未选择电源计划，已关闭".to_owned());
    }
    for rule in config.processes.iter_mut().filter(|rule| rule.enabled) {
        let errors = rule_errors(rule, cpus);
        if !errors.is_empty() {
            rule.enabled = false;
            problems.push(format!("{}（规则已停用）", errors.join("，")));
        }
    }
    (config, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pam-config-{label}-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rule(name: &str) -> ProcessRule {
        ProcessRule {
            name: name.into(),
            enabled: true,
            affinity: AffinityMode::None,
            cpus: vec![],
            priority: Priority::Normal,
            match_mode: MatchMode::AllInstances,
            path: None,
            disk_limit: 0,
        }
    }

    #[test]
    fn toml_roundtrip() {
        let c = Config {
            general: General::default(),
            low_power: LowPower::default(),
            processes: vec![ProcessRule {
                affinity: AffinityMode::LastCpu,
                priority: Priority::Idle,
                ..rule("x.exe")
            }],
        };
        let s = toml::to_string(&c).unwrap();
        let d: Config = toml::from_str(&s).unwrap();
        assert_eq!(d, c);
    }
    #[test]
    fn legacy_config_uses_window_defaults() {
        let c: Config = toml::from_str("[general]\nenabled = true\n").unwrap();
        assert_eq!(c.general.window_width, 900);
        assert_eq!(c.general.window_height, 650);
    }
    #[test]
    fn window_size_is_clamped() {
        assert_eq!(clamp_window_size(1, 1), (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT));
        assert_eq!(clamp_window_size(5000, 5000), (MAX_WINDOW_WIDTH, MAX_WINDOW_HEIGHT));
        assert_eq!(clamp_window_size(900, 650), (900, 650));
    }
    #[test]
    fn default_interval_is_thirty_seconds() {
        assert_eq!(General::default().interval_ms, 30_000);
        assert_eq!(interval_default(), INTERVAL_OPTIONS[0]);
    }
    #[test]
    fn valid_intervals_are_preserved() {
        for option in INTERVAL_OPTIONS {
            assert_eq!(normalize_interval(option), option);
        }
    }
    #[test]
    fn legacy_millisecond_intervals_upgrade_to_thirty_seconds() {
        for legacy in [250, 500, 1000, 2000, 5000] {
            assert_eq!(normalize_interval(legacy), 30_000, "{legacy}");
        }
    }
    #[test]
    fn out_of_range_intervals_snap_to_nearest_option() {
        assert_eq!(normalize_interval(50_000), 60_000);
        assert_eq!(normalize_interval(1_000_000), 600_000);
        assert_eq!(normalize_interval(0), 30_000);
    }
    #[test]
    fn validation_rejects_removed_intervals() {
        let mut c = Config::default();
        c.general.interval_ms = 1000;
        assert!(validate(&c, 8).iter().any(|error| error.contains("30 秒")));
        c.general.interval_ms = 60_000;
        assert!(validate(&c, 8).is_empty());
    }
    #[test]
    fn low_power_defaults_are_safe() {
        let low = LowPower::default();
        assert!(!low.enabled);
        assert_eq!(low.idle_minutes, 10);
        assert_eq!(low.idle_plan, "a1841308-3541-4fab-bc81-f71556f20b4a");
    }
    #[test]
    fn legacy_config_without_low_power_section_keeps_defaults() {
        let c: Config = toml::from_str("[general]\nenabled = true\n").unwrap();
        assert_eq!(c.low_power, LowPower::default());
    }
    #[test]
    fn validation_checks_low_power_options() {
        let mut c = Config::default();
        c.low_power.idle_minutes = 15;
        assert!(validate(&c, 8).iter().any(|error| error.contains("闲置时间")));
        c.low_power.idle_minutes = 20;
        assert!(validate(&c, 8).is_empty());
        c.low_power.enabled = true;
        c.low_power.idle_plan = String::new();
        assert!(validate(&c, 8).iter().any(|error| error.contains("电源计划")));
        c.low_power.idle_plan = "a1841308-3541-4fab-bc81-f71556f20b4a".into();
        assert!(validate(&c, 8).is_empty());
    }

    #[test]
    fn sanitize_disables_invalid_rules_and_keeps_valid_ones() {
        let config = Config {
            processes: vec![
                rule("ok.exe"),
                ProcessRule { match_mode: MatchMode::SpecificPath, ..rule("nopath.exe") },
                ProcessRule { affinity: AffinityMode::CpuList, cpus: vec![8], ..rule("cpu.exe") },
                ProcessRule { affinity: AffinityMode::CpuList, cpus: vec![], ..rule("empty.exe") },
            ],
            ..Config::default()
        };
        let (clean, problems) = sanitize(config, 8);
        assert_eq!(
            clean.processes.iter().map(|rule| rule.enabled).collect::<Vec<_>>(),
            vec![true, false, false, false]
        );
        assert_eq!(problems.len(), 3);
        assert!(validate(&clean, 8).is_empty(), "停用后的无效规则不应阻止保存");
    }

    #[test]
    fn sanitize_turns_off_low_power_without_plan() {
        let mut config = Config::default();
        config.low_power.enabled = true;
        config.low_power.idle_plan = " ".into();
        let (clean, problems) = sanitize(config, 8);
        assert!(!clean.low_power.enabled);
        assert_eq!(problems.len(), 1);
        assert!(sanitize(Config::default(), 8).1.is_empty());
    }

    #[test]
    fn cpu_numbers_are_limited_to_single_group() {
        let wide = ProcessRule {
            affinity: AffinityMode::CpuList,
            cpus: vec![63, 64],
            ..rule("a.exe")
        };
        let errors = rule_errors(&wide, 128);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("CPU 64"));
    }

    #[test]
    fn load_normalizes_idle_minutes_and_rejects_broken_toml() {
        let dir = temp_dir("load");
        let path = dir.join("config.toml");
        fs::write(&path, "[low_power]\nidle_minutes = 14\n").unwrap();
        assert_eq!(load_from(&path).unwrap().low_power.idle_minutes, 10);
        fs::write(&path, "[general\nbroken").unwrap();
        assert!(matches!(load_from(&path), Err(AppError::Config(_))));
        let backup = backup_broken_at(&path).expect("备份失败");
        assert_eq!(fs::read_to_string(backup).unwrap(), "[general\nbroken");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_save_replaces_file_without_leftovers() {
        let dir = temp_dir("save");
        let path = dir.join("config.toml");
        let mut config = Config::default();
        save_to(&path, &config).unwrap();
        config.processes.push(rule("demo.exe"));
        save_to(&path, &config).unwrap();
        assert_eq!(load_from(&path).unwrap(), config);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "临时文件未清理");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_rules_have_no_disk_limit() {
        let c: Config = toml::from_str("[[processes]]\nname = \"a.exe\"\n").unwrap();
        assert_eq!(c.processes[0].disk_limit, 0);
        assert!(!c.processes[0].has_disk_limit());
    }

    #[test]
    fn disk_limit_range_is_validated() {
        let check = |limit: u64| rule_errors(&ProcessRule { disk_limit: limit, ..rule("a.exe") }, 8);
        assert!(check(0).is_empty());
        assert!(check(DISK_LIMIT_MIN_KB).is_empty());
        assert!(check(DISK_LIMIT_MAX_KB).is_empty());
        let low = check(DISK_LIMIT_MIN_KB - 1);
        assert_eq!(low.len(), 1);
        assert!(low[0].contains("磁盘读写限速"));
        assert_eq!(check(DISK_LIMIT_MAX_KB + 1).len(), 1);
    }
}
