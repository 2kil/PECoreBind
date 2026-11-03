use crate::{config::{self, Config}, power, process::{self, ApplyResult}};
use serde::Serialize;
use std::{collections::{HashMap, HashSet}, sync::mpsc::{Receiver, Sender}, thread, time::{Duration, Instant}};

#[derive(Debug)] pub enum Command { Scan, SetConfig(Config), Pause, Resume, Stop }

/// 低功耗判定的轮询周期。电源计划切换的判定精度由此决定，与监控间隔解耦。
const POWER_POLL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuleSnapshot { pub index: usize, pub name: String, pub running: bool, pub pids: Vec<u32> }

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    Applied { rule_name: String, result: ApplyResult },
    Status { message: String, paused: bool },
    Snapshot { rules: Vec<RuleSnapshot> },
    LowPower { active: bool, plan: Option<String>, message: String },
}

/// 低功耗状态机。`saved` 记录进入低功耗前用户正在使用的电源计划，退出时据此还原。
#[derive(Default)]
struct LowPowerState {
    active: bool,
    saved: Option<power::PowerPlan>,
    idle_guid: Option<String>,
    last_error: Option<String>,
    /// 已确认"无需切换"（当前方案就是目标方案，或目标方案不存在）。
    /// 用于避免在长闲置期间反复查询电源计划——那两次查询各约 250 微秒，
    /// 相比读取闲置时长的 8 纳秒高出数个数量级。
    settled: bool,
}

fn scan_interval(config: &Config) -> Duration {
    Duration::from_millis(config.general.interval_ms.clamp(config::INTERVAL_OPTIONS[0], config::INTERVAL_OPTIONS[2]))
}

/// 每次低功耗轮询需要执行的动作，抽成纯函数以便单元测试。
#[derive(Debug, PartialEq, Eq)]
enum LowPowerAction { Idle, Enter, Restore }

fn decide(enabled: bool, idle: Option<Duration>, threshold: Duration, active: bool) -> LowPowerAction {
    if !enabled {
        return if active { LowPowerAction::Restore } else { LowPowerAction::Idle };
    }
    // 读不到闲置时长时保持现状，避免误切或误还原。
    let Some(idle) = idle else { return LowPowerAction::Idle; };
    if idle >= threshold {
        if active { LowPowerAction::Idle } else { LowPowerAction::Enter }
    } else if active {
        LowPowerAction::Restore
    } else {
        LowPowerAction::Idle
    }
}

fn low_power_tick(config: &Config, state: &mut LowPowerState, tx: &Sender<Event>) {
    let threshold = Duration::from_secs(config.low_power.idle_minutes.saturating_mul(60));
    let idle = power::idle_duration();
    if !idle.map(|value| value >= threshold).unwrap_or(false) {
        // 一旦结束闲置，就允许下一个闲置周期重新判定。
        state.settled = false;
    }
    match decide(config.low_power.enabled, idle, threshold, state.active) {
        LowPowerAction::Idle => {}
        LowPowerAction::Enter => {
            if !state.settled {
                enter_low_power(config, state, tx);
            }
        }
        LowPowerAction::Restore => restore_power_plan(
            state,
            tx,
            if config.low_power.enabled { "检测到用户活动" } else { "低功耗模式已关闭" },
        ),
    }
}

fn enter_low_power(config: &Config, state: &mut LowPowerState, tx: &Sender<Event>) {
    let Some(target) = power::find_plan(&config.low_power.idle_plan) else {
        report_error(state, tx, "低功耗：配置的电源计划在本机不存在，请在“低功耗模式”中重新选择");
        state.settled = true;
        return;
    };
    let current = power::active_plan();
    if current.as_ref().map(|plan| plan.guid == target.guid).unwrap_or(false) {
        // 当前已经是目标方案（用户本来就在用该计划，或刚被手动切过来），
        // 不做任何写入，也不进入 active 状态，避免恢复时把用户自己的选择改掉。
        state.settled = true;
        return;
    }
    match power::set_active(&target.guid) {
        Ok(()) => {
            let from = current.as_ref().map(|plan| plan.name.clone()).unwrap_or_else(|| "未知".into());
            let message = format!(
                "低功耗：闲置已达 {} 分钟，电源计划「{from}」→「{}」",
                config.low_power.idle_minutes, target.name
            );
            state.active = true;
            state.saved = current;
            state.idle_guid = Some(target.guid.clone());
            state.last_error = None;
            let _ = tx.send(Event::LowPower { active: true, plan: Some(target.name), message });
        }
        Err(error) => report_error(state, tx, &format!("低功耗：切换电源计划失败，{error}")),
    }
}

fn restore_power_plan(state: &mut LowPowerState, tx: &Sender<Event>, reason: &str) {
    if !state.active {
        return;
    }
    state.active = false;
    let idle_guid = state.idle_guid.take();
    let Some(saved) = state.saved.take() else {
        let _ = tx.send(Event::LowPower {
            active: false,
            plan: None,
            message: format!("低功耗：{reason}，但未记录到切换前的电源计划，请手动确认电源设置"),
        });
        return;
    };
    let current = power::active_plan();
    let current_guid = current.as_ref().map(|plan| plan.guid.clone()).unwrap_or_default();
    // 用户在闲置期间手动改过电源计划时尊重其选择，不做覆盖。
    if idle_guid.as_deref() != Some(current_guid.as_str()) {
        let name = current.map(|plan| plan.name).unwrap_or_else(|| "未知".into());
        let _ = tx.send(Event::LowPower {
            active: false,
            plan: Some(name.clone()),
            message: format!("低功耗：{reason}，电源计划已被手动改为「{name}」，跳过自动恢复"),
        });
        return;
    }
    match power::set_active(&saved.guid) {
        Ok(()) => {
            let _ = tx.send(Event::LowPower {
                active: false,
                plan: Some(saved.name.clone()),
                message: format!("低功耗：{reason}，电源计划已恢复为「{}」", saved.name),
            });
        }
        Err(error) => report_error(state, tx, &format!("低功耗：恢复电源计划失败，{error}")),
    }
}

/// 同类错误只记录一次，避免每 5 秒刷屏。
fn report_error(state: &mut LowPowerState, tx: &Sender<Event>, message: &str) {
    if state.last_error.as_deref() == Some(message) {
        return;
    }
    state.last_error = Some(message.to_owned());
    let _ = tx.send(Event::LowPower { active: false, plan: None, message: message.to_owned() });
}

pub fn spawn(mut config: Config, logical_cpus: usize, rx: Receiver<Command>, tx: Sender<Event>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut paused = false;
        let mut cache = HashSet::<(usize, u32, String, u64)>::new();
        let mut retry_after = HashMap::<(usize, u32, String, u64), Instant>::new();
        let mut system = sysinfo::System::new();
        let mut last_snapshots: Option<Vec<RuleSnapshot>> = None;
        let mut scan = |config: &Config, cache: &mut HashSet<(usize, u32, String, u64)>, retry_after: &mut HashMap<(usize, u32, String, u64), Instant>| {
            let mut snapshots = Vec::new();
            let processes = if config.processes.iter().any(|rule| rule.enabled) { process::list_processes_with_system(&mut system) } else { Vec::new() };
            for (index, rule) in config.processes.iter().enumerate().filter(|(_, rule)| rule.enabled) {
                let matches = process::matching_from(&processes, rule);
                let pids = matches.iter().map(|item| item.pid).collect::<Vec<_>>();
                snapshots.push(RuleSnapshot { index, name: rule.name.clone(), running: !pids.is_empty(), pids });
                for item in matches {
                    let key = (index, item.pid, rule.name.clone(), item.start_time);
                    let retry_ready = retry_after.get(&key).map(|time| time.elapsed() >= Duration::from_secs(5)).unwrap_or(true);
                    if !cache.contains(&key) && retry_ready {
                        let result = process::apply(&item, rule, logical_cpus);
                        if result.ok { cache.insert(key.clone()); retry_after.remove(&key); } else { retry_after.insert(key.clone(), Instant::now()); }
                        let _ = tx.send(Event::Applied { rule_name: rule.name.clone(), result });
                    }
                }
            }
            if last_snapshots.as_ref() != Some(&snapshots) {
                last_snapshots = Some(snapshots.clone());
                let _ = tx.send(Event::Snapshot { rules: snapshots });
            }
        };
        if config.general.enabled { scan(&config, &mut cache, &mut retry_after); }
        let mut next_scan = Instant::now() + scan_interval(&config);
        let mut low = LowPowerState::default();
        loop {
            // 等待时间取「距下次扫描的剩余时间」与「低功耗轮询周期」的较小值，
            // 这样扫描间隔仍是用户选择的 30 秒/1 分钟/10 分钟，而闲置判定每 5 秒一次。
            let remaining = next_scan.saturating_duration_since(Instant::now());
            let wait = if config.low_power.enabled { remaining.min(POWER_POLL) } else { remaining };
            match rx.recv_timeout(wait) {
                Ok(Command::Scan) => { cache.clear(); retry_after.clear(); if !paused && config.general.enabled { scan(&config, &mut cache, &mut retry_after); } next_scan = Instant::now() + scan_interval(&config); },
                Ok(Command::SetConfig(next)) => {
                    let low_power_disabled = !next.low_power.enabled;
                    config = next;
                    cache.clear(); retry_after.clear();
                    if !paused && config.general.enabled { scan(&config, &mut cache, &mut retry_after); }
                    next_scan = Instant::now() + scan_interval(&config);
                    low.settled = false;
                    if low_power_disabled { restore_power_plan(&mut low, &tx, "低功耗模式已关闭"); }
                },
                Ok(Command::Pause) => { paused = true; let _ = tx.send(Event::Status { message: "监控已暂停".into(), paused }); },
                Ok(Command::Resume) => { paused = false; let _ = tx.send(Event::Status { message: "监控已恢复".into(), paused }); cache.clear(); retry_after.clear(); if config.general.enabled { scan(&config, &mut cache, &mut retry_after); } },
                Ok(Command::Stop) => { restore_power_plan(&mut low, &tx, "程序退出"); break; },
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => { if Instant::now() >= next_scan { if !paused && config.general.enabled { scan(&config, &mut cache, &mut retry_after); } next_scan = Instant::now() + scan_interval(&config); } },
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => { restore_power_plan(&mut low, &tx, "监控线程结束"); break; },
            }
            low_power_tick(&config, &mut low, &tx);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn threshold_minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    #[test]
    fn idle_shorter_than_threshold_keeps_current_plan() {
        let limit = threshold_minutes(10);
        assert_eq!(decide(true, Some(Duration::from_secs(59)), limit, false), LowPowerAction::Idle);
        assert_eq!(decide(true, Some(Duration::from_secs(9 * 60)), limit, false), LowPowerAction::Idle);
    }

    #[test]  // 恰好到达阈值即进入低功耗
    fn reaching_threshold_enters_low_power() {
        let limit = threshold_minutes(10);
        assert_eq!(decide(true, Some(limit), limit, false), LowPowerAction::Enter);
        assert_eq!(decide(true, Some(Duration::from_secs(11 * 60)), limit, false), LowPowerAction::Enter);
    }

    #[test]
    fn activity_restores_previous_plan_only_once() {
        let limit = threshold_minutes(10);
        assert_eq!(decide(true, Some(Duration::from_secs(1)), limit, true), LowPowerAction::Restore);
        // 已还原后再次出现输入不应重复触发还原（避免重复写电源计划）
        assert_eq!(decide(true, Some(Duration::from_secs(1)), limit, false), LowPowerAction::Idle);
    }

    #[test]
    fn disabled_mode_restores_and_stops_reacting() {
        let limit = threshold_minutes(10);
        assert_eq!(decide(false, Some(Duration::from_secs(3600)), limit, true), LowPowerAction::Restore);
        assert_eq!(decide(false, Some(Duration::from_secs(3600)), limit, false), LowPowerAction::Idle);
    }

    #[test]
    fn unknown_idle_duration_never_switches() {
        let limit = threshold_minutes(10);
        assert_eq!(decide(true, None, limit, false), LowPowerAction::Idle);
        assert_eq!(decide(true, None, limit, true), LowPowerAction::Idle);
    }
}
