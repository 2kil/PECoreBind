use crate::{affinity::AffinityMode, error::AppError, priority::Priority};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode { AllInstances, FirstInstance, SpecificPath }
impl Default for MatchMode { fn default() -> Self { Self::AllInstances } }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessRule {
    pub name: String,
    #[serde(default = "enabled_default")] pub enabled: bool,
    #[serde(default)] pub affinity: AffinityMode,
    #[serde(default)] pub cpus: Vec<usize>,
    #[serde(default)] pub priority: Priority,
    #[serde(default)] pub match_mode: MatchMode,
    #[serde(default)] pub path: Option<String>,
}
fn enabled_default() -> bool { true }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct General {
    #[serde(default = "enabled_default")] pub enabled: bool,
    #[serde(default = "interval_default")] pub interval_ms: u64,
    #[serde(default)] pub start_with_windows: bool,
    #[serde(default = "enabled_default")] pub minimize_to_tray: bool,
    #[serde(default = "window_width_default")] pub window_width: u32,
    #[serde(default = "window_height_default")] pub window_height: u32,
}
fn interval_default() -> u64 { 30_000 }
fn window_width_default() -> u32 { 900 }
fn window_height_default() -> u32 { 650 }
/// 可选的监控间隔（毫秒）：30 秒、1 分钟、10 分钟。
pub const INTERVAL_OPTIONS: [u64; 3] = [30_000, 60_000, 600_000];

/// 把历史配置里已下线的档位（250~5000 毫秒）或异常值归一到最近的合法档位。
pub fn normalize_interval(value: u64) -> u64 {
    if INTERVAL_OPTIONS.contains(&value) { return value; }
    INTERVAL_OPTIONS.iter().copied().min_by_key(|option| option.abs_diff(value)).unwrap_or(interval_default())
}
pub const MIN_WINDOW_WIDTH: u32 = 900;
pub const MIN_WINDOW_HEIGHT: u32 = 650;
pub const MAX_WINDOW_WIDTH: u32 = 3840;
pub const MAX_WINDOW_HEIGHT: u32 = 2160;

pub fn clamp_window_size(width: u32, height: u32) -> (u32, u32) {
    (width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH), height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT))
}

impl Default for General { fn default() -> Self { Self { enabled: true, interval_ms: interval_default(), start_with_windows: false, minimize_to_tray: true, window_width: window_width_default(), window_height: window_height_default() } } }

/// 低功耗模式：系统闲置超过 `idle_minutes` 后切换到 `idle_plan` 指定的电源计划，恢复活动后还原。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LowPower {
    #[serde(default)] pub enabled: bool,
    #[serde(default = "idle_minutes_default")] pub idle_minutes: u64,
    #[serde(default = "idle_plan_default")] pub idle_plan: String,
}
fn idle_minutes_default() -> u64 { 10 }
/// Windows 内置「节能」方案的固定 GUID，作为默认闲置模式；目标系统若不存在会在界面上回退到列表首项。
fn idle_plan_default() -> String { "a1841308-3541-4fab-bc81-f71556f20b4a".into() }
pub const IDLE_MINUTE_OPTIONS: [u64; 3] = [10, 20, 30];

impl Default for LowPower { fn default() -> Self { Self { enabled: false, idle_minutes: idle_minutes_default(), idle_plan: idle_plan_default() } } }

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Config { #[serde(default)] pub general: General, #[serde(default)] pub low_power: LowPower, #[serde(default)] pub processes: Vec<ProcessRule> }

pub fn config_path() -> PathBuf {
    #[cfg(windows)]
    { if let Ok(app_data) = std::env::var("APPDATA") { return PathBuf::from(app_data).join("ProcessAffinityManager").join("config").join("config.toml"); } }
    ProjectDirs::from("com", "ProcessAffinityManager", "ProcessAffinityManager").map(|p| p.config_dir().join("config.toml")).unwrap_or_else(|| PathBuf::from("config.toml"))
}
pub fn log_path() -> PathBuf { config_path().parent().unwrap_or(std::path::Path::new(".")).join("..").join("logs").join("app.log") }
pub fn load() -> Result<Config, AppError> { let path=config_path(); if !path.exists(){return Ok(Config::default());} let text=fs::read_to_string(path)?; let mut config:Config=toml::from_str(&text).map_err(|e|AppError::Config(e.to_string()))?; config.general.interval_ms=normalize_interval(config.general.interval_ms); Ok(config) }
pub fn save(config: &Config) -> Result<(), AppError> { let path=config_path(); if let Some(parent)=path.parent(){fs::create_dir_all(parent)?;} let text=toml::to_string_pretty(config).map_err(|e|AppError::Config(e.to_string()))?; fs::write(path,text)?; Ok(()) }
pub fn validate(config: &Config, cpus: usize) -> Vec<String> { let mut errors=Vec::new(); if !INTERVAL_OPTIONS.contains(&config.general.interval_ms){errors.push("监控间隔必须是 30 秒、1 分钟或 10 分钟".into());} if !IDLE_MINUTE_OPTIONS.contains(&config.low_power.idle_minutes){errors.push("闲置时间必须是 10、20 或 30 分钟".into());} if config.low_power.enabled&&config.low_power.idle_plan.trim().is_empty(){errors.push("低功耗模式已启用，请选择闲置时的电源计划".into());} for rule in &config.processes { if rule.name.trim().is_empty(){errors.push("进程名不能为空".into());} if matches!(rule.affinity,AffinityMode::CpuList){if rule.cpus.is_empty(){errors.push(format!("{}：CPU 列表不能为空",rule.name));} for &cpu in &rule.cpus {if cpu>=cpus{errors.push(format!("{}：CPU {} 不存在",rule.name,cpu));}}} if matches!(rule.match_mode,MatchMode::SpecificPath)&&rule.path.as_deref().unwrap_or("").trim().is_empty(){errors.push(format!("{}：指定路径不能为空",rule.name));} } errors }

#[cfg(test)] mod tests { use super::*; #[test] fn toml_roundtrip(){let c=Config{general:General::default(),low_power:LowPower::default(),processes:vec![ProcessRule{name:"x.exe".into(),enabled:true,affinity:AffinityMode::LastCpu,cpus:vec![],priority:Priority::Idle,match_mode:MatchMode::AllInstances,path:None}]}; let s=toml::to_string(&c).unwrap(); let d:Config=toml::from_str(&s).unwrap(); assert_eq!(d,c);} #[test] fn legacy_config_uses_window_defaults(){let c:Config=toml::from_str("[general]\nenabled = true\n").unwrap(); assert_eq!(c.general.window_width,900); assert_eq!(c.general.window_height,650);} #[test] fn window_size_is_clamped(){assert_eq!(clamp_window_size(1,1),(MIN_WINDOW_WIDTH,MIN_WINDOW_HEIGHT)); assert_eq!(clamp_window_size(5000,5000),(MAX_WINDOW_WIDTH,MAX_WINDOW_HEIGHT)); assert_eq!(clamp_window_size(900,650),(900,650));} #[test] fn default_interval_is_thirty_seconds(){assert_eq!(General::default().interval_ms,30_000); assert_eq!(interval_default(),INTERVAL_OPTIONS[0]);} #[test] fn valid_intervals_are_preserved(){for option in INTERVAL_OPTIONS{assert_eq!(normalize_interval(option),option);}} #[test] fn legacy_millisecond_intervals_upgrade_to_thirty_seconds(){for legacy in [250,500,1000,2000,5000]{assert_eq!(normalize_interval(legacy),30_000,"{legacy}");}} #[test] fn out_of_range_intervals_snap_to_nearest_option(){assert_eq!(normalize_interval(50_000),60_000); assert_eq!(normalize_interval(1_000_000),600_000); assert_eq!(normalize_interval(0),30_000);} #[test] fn validation_rejects_removed_intervals(){let mut c=Config::default(); c.general.interval_ms=1000; assert!(validate(&c,8).iter().any(|error|error.contains("30 秒"))); c.general.interval_ms=60_000; assert!(validate(&c,8).is_empty());} #[test] fn low_power_defaults_are_safe(){let low=LowPower::default(); assert!(!low.enabled); assert_eq!(low.idle_minutes,10); assert_eq!(low.idle_plan,"a1841308-3541-4fab-bc81-f71556f20b4a");} #[test] fn legacy_config_without_low_power_section_keeps_defaults(){let c:Config=toml::from_str("[general]\nenabled = true\n").unwrap(); assert_eq!(c.low_power,LowPower::default());} #[test] fn validation_checks_low_power_options(){let mut c=Config::default(); c.low_power.idle_minutes=15; assert!(validate(&c,8).iter().any(|error|error.contains("闲置时间"))); c.low_power.idle_minutes=20; assert!(validate(&c,8).is_empty()); c.low_power.enabled=true; c.low_power.idle_plan=String::new(); assert!(validate(&c,8).iter().any(|error|error.contains("电源计划"))); c.low_power.idle_plan="a1841308-3541-4fab-bc81-f71556f20b4a".into(); assert!(validate(&c,8).is_empty());} }
