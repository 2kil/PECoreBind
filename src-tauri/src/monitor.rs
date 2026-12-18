use crate::{
    affinity::CpuTopology,
    config::{self, Config, ProcessRule},
    disk_limit::{self, Controller as DiskLimiter, SystemOps},
    low_power::LowPowerController,
    power::SystemPower,
    process::{self, ApplyResult, ProcessInfo},
};
use serde::Serialize;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum Command {
    Scan,
    SetConfig(Config),
    Pause,
    Resume,
    Stop,
}

/// 低功耗判定的轮询周期。电源计划切换的判定精度由此决定，与监控间隔解耦。
const POWER_POLL: Duration = Duration::from_secs(5);
/// 应用失败后的首次重试间隔，之后每次失败翻倍，最长 10 分钟。
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuleSnapshot {
    pub index: usize,
    pub name: String,
    pub running: bool,
    pub pids: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    Applied { rule_name: String, result: ApplyResult },
    Status { message: String, paused: bool },
    Snapshot { rules: Vec<RuleSnapshot> },
    LowPower { active: bool, plan: Option<String>, message: String },
    DiskLimit { message: String },
}

fn scan_interval(config: &Config) -> Duration {
    Duration::from_millis(
        config
            .general
            .interval_ms
            .clamp(config::INTERVAL_OPTIONS[0], config::INTERVAL_OPTIONS[2]),
    )
}

/// 规则下标、PID、启动时间。启动时间用于区分 PID 复用后的新进程。
type ProcessKey = (usize, u32, u64);

struct Failure {
    retry_at: Instant,
    delay: Duration,
    message: String,
}

/// 扫描状态：成功缓存、失败退避和上次快照。只保留仍在运行的进程，避免长期运行后无限增长。
#[derive(Default)]
pub struct Scanner {
    applied: HashSet<ProcessKey>,
    failures: HashMap<ProcessKey, Failure>,
    last_snapshots: Option<Vec<RuleSnapshot>>,
}

impl Scanner {
    pub fn reset(&mut self) {
        self.applied.clear();
        self.failures.clear();
    }

    /// 配置变化时只让改动过的规则重新应用；切换自动监控开关时全部重新应用。
    pub fn retain_unchanged(&mut self, old: &Config, new: &Config) {
        if old.general.enabled != new.general.enabled {
            self.reset();
            return;
        }
        let same = |index: usize| old.processes.get(index) == new.processes.get(index);
        self.applied.retain(|key| same(key.0));
        self.failures.retain(|key, _| same(key.0));
    }

    /// 匹配进程并生成快照；`apply` 为 false（暂停或关闭监控）时只刷新运行状态，不修改进程。
    pub fn scan(
        &mut self,
        config: &Config,
        processes: &[ProcessInfo],
        apply: bool,
        now: Instant,
        tx: &Sender<Event>,
        mut applier: impl FnMut(&ProcessInfo, &ProcessRule) -> ApplyResult,
    ) {
        let mut snapshots = Vec::new();
        let mut live = HashSet::new();
        for (index, rule) in config.processes.iter().enumerate().filter(|(_, rule)| rule.enabled) {
            let matches = process::matching_from(processes, rule);
            snapshots.push(RuleSnapshot {
                index,
                name: rule.name.clone(),
                running: !matches.is_empty(),
                pids: matches.iter().map(|item| item.pid).collect(),
            });
            if !apply {
                continue;
            }
            for item in matches {
                let key = (index, item.pid, item.start_time);
                live.insert(key);
                let waiting = self.failures.get(&key).is_some_and(|failure| now < failure.retry_at);
                if self.applied.contains(&key) || waiting {
                    continue;
                }
                let result = applier(item, rule);
                let report = if result.ok {
                    self.applied.insert(key);
                    self.failures.remove(&key);
                    true
                } else if let Some(failure) = self.failures.get_mut(&key) {
                    // 同一进程反复失败时只在原因变化时记录，避免挤掉其他日志。
                    failure.delay = (failure.delay * 2).min(RETRY_MAX);
                    failure.retry_at = now + failure.delay;
                    let changed = failure.message != result.message;
                    failure.message.clone_from(&result.message);
                    changed
                } else {
                    self.failures.insert(
                        key,
                        Failure { retry_at: now + RETRY_BASE, delay: RETRY_BASE, message: result.message.clone() },
                    );
                    true
                };
                if report {
                    let _ = tx.send(Event::Applied { rule_name: rule.name.clone(), result });
                }
            }
        }
        if apply {
            self.applied.retain(|key| live.contains(key));
            self.failures.retain(|key, _| live.contains(key));
        }
        if self.last_snapshots.as_ref() != Some(&snapshots) {
            self.last_snapshots = Some(snapshots.clone());
            let _ = tx.send(Event::Snapshot { rules: snapshots });
        }
    }
}

pub fn spawn(
    mut config: Config,
    topology: CpuTopology,
    rx: Receiver<Command>,
    tx: Sender<Event>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut paused = false;
        let mut scanner = Scanner::default();
        let mut system = sysinfo::System::new();
        let mut low = LowPowerController::new(SystemPower, Some(config::low_power_state_path()));
        let disk = RefCell::new(DiskLimiter::new(SystemOps, Some(config::disk_limit_state_path())));
        disk.borrow_mut().recover(&tx);
        let mut scan = |config: &Config, paused: bool, scanner: &mut Scanner| {
            let processes = if config.processes.iter().any(|rule| rule.enabled) {
                process::list_processes_with_system(&mut system)
            } else {
                Vec::new()
            };
            let apply = !paused && config.general.enabled;
            scanner.scan(config, &processes, apply, Instant::now(), &tx, |item, rule| {
                process::apply(item, rule, topology)
            });
            let targets = if apply { disk_limit::targets_from(config, &processes) } else { Vec::new() };
            disk.borrow_mut().set_targets(targets, &tx);
        };
        low.recover(&tx);
        scan(&config, paused, &mut scanner);
        low.tick(&config, &tx);
        let mut next_scan = Instant::now() + scan_interval(&config);
        loop {
            // 等待时间取「距下次扫描的剩余时间」与「低功耗轮询周期」的较小值，
            // 这样扫描间隔仍是用户选择的 30 秒/1 分钟/10 分钟，而闲置判定每 5 秒一次。
            let remaining = next_scan.saturating_duration_since(Instant::now());
            let wait = if low.needs_polling(&config) { remaining.min(POWER_POLL) } else { remaining };
            match rx.recv_timeout(wait) {
                Ok(Command::Scan) => {
                    scanner.reset();
                    scan(&config, paused, &mut scanner);
                    next_scan = Instant::now() + scan_interval(&config);
                }
                Ok(Command::SetConfig(next)) => {
                    scanner.retain_unchanged(&config, &next);
                    config = next;
                    scan(&config, paused, &mut scanner);
                    next_scan = Instant::now() + scan_interval(&config);
                    low.reset_settled();
                }
                Ok(Command::Pause) => {
                    paused = true;
                    disk.borrow_mut().set_targets(Vec::new(), &tx);
                    let _ = tx.send(Event::Status { message: "监控已暂停".into(), paused });
                }
                Ok(Command::Resume) => {
                    paused = false;
                    let _ = tx.send(Event::Status { message: "监控已恢复".into(), paused });
                    scanner.reset();
                    scan(&config, paused, &mut scanner);
                    next_scan = Instant::now() + scan_interval(&config);
                }
                Ok(Command::Stop) => {
                    low.restore(&tx, "程序退出");
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= next_scan {
                        scan(&config, paused, &mut scanner);
                        next_scan = Instant::now() + scan_interval(&config);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    low.restore(&tx, "监控线程结束");
                    break;
                }
            }
            low.tick(&config, &tx);
        }
        disk.borrow_mut().release_all();
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{affinity::AffinityMode, config::MatchMode, priority::Priority};
    use std::sync::mpsc::channel;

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

    fn config(rules: Vec<ProcessRule>) -> Config {
        Config { processes: rules, ..Config::default() }
    }

    fn process(pid: u32, name: &str, start_time: u64) -> ProcessInfo {
        ProcessInfo { pid, name: name.into(), path: None, start_time }
    }

    fn result(item: &ProcessInfo, ok: bool, message: &str) -> ApplyResult {
        ApplyResult { pid: item.pid, ok, message: message.into() }
    }

    fn applied_events(rx: &Receiver<Event>) -> usize {
        rx.try_iter().filter(|event| matches!(event, Event::Applied { .. })).count()
    }

    #[test]
    fn successful_applies_are_cached_and_exited_processes_pruned() {
        let cfg = config(vec![rule("demo.exe")]);
        let (tx, _rx) = channel();
        let mut scanner = Scanner::default();
        let mut calls = 0;
        let now = Instant::now();
        let mut items = vec![process(42, "demo.exe", 1)];
        for _ in 0..3 {
            scanner.scan(&cfg, &items, true, now, &tx, |item, _| {
                calls += 1;
                result(item, true, "应用成功")
            });
        }
        assert_eq!(calls, 1, "成功应用后未缓存");
        items[0].start_time = 2;
        scanner.scan(&cfg, &items, true, now, &tx, |item, _| {
            calls += 1;
            result(item, true, "应用成功")
        });
        assert_eq!(calls, 2, "PID 复用导致新进程被跳过");
        assert_eq!(scanner.applied.len(), 1, "旧进程缓存未清理");
        scanner.scan(&cfg, &[], true, now, &tx, |item, _| result(item, true, ""));
        assert!(scanner.applied.is_empty() && scanner.failures.is_empty(), "已退出进程未清理");
    }

    #[test]
    fn repeated_failures_back_off_and_log_once() {
        let cfg = config(vec![rule("demo.exe")]);
        let (tx, rx) = channel();
        let mut scanner = Scanner::default();
        let items = vec![process(42, "demo.exe", 1)];
        let mut calls = 0;
        let start = Instant::now();
        let mut scan_at = |seconds: u64, message: &str, calls: &mut usize| {
            scanner.scan(&cfg, &items, true, start + Duration::from_secs(seconds), &tx, |item, _| {
                *calls += 1;
                result(item, false, message)
            });
        };
        scan_at(0, "拒绝访问", &mut calls);
        scan_at(4, "拒绝访问", &mut calls);
        assert_eq!(calls, 1, "失败后立即重试");
        scan_at(5, "拒绝访问", &mut calls);
        assert_eq!(calls, 2, "失败后未在五秒重试");
        scan_at(14, "拒绝访问", &mut calls);
        assert_eq!(calls, 2, "第二次失败后应等待 10 秒");
        scan_at(15, "拒绝访问", &mut calls);
        assert_eq!(calls, 3);
        assert_eq!(applied_events(&rx), 1, "相同失败原因重复记录日志");
        scan_at(35, "其他错误", &mut calls);
        assert_eq!(applied_events(&rx), 1, "失败原因变化时应记录");
    }

    #[test]
    fn config_change_only_invalidates_changed_rules() {
        let old = config(vec![rule("a.exe"), rule("b.exe")]);
        let (tx, _rx) = channel();
        let mut scanner = Scanner::default();
        let items = vec![process(1, "a.exe", 1), process(2, "b.exe", 1)];
        scanner.scan(&old, &items, true, Instant::now(), &tx, |item, _| result(item, true, ""));
        let mut new = old.clone();
        new.processes[1].priority = Priority::High;
        new.general.minimize_to_tray = false;
        scanner.retain_unchanged(&old, &new);
        let mut applied = Vec::new();
        scanner.scan(&new, &items, true, Instant::now(), &tx, |item, _| {
            applied.push(item.pid);
            result(item, true, "")
        });
        assert_eq!(applied, vec![2], "未修改的规则不应重新应用");
        let mut disabled = new.clone();
        disabled.general.enabled = false;
        scanner.retain_unchanged(&new, &disabled);
        assert!(scanner.applied.is_empty(), "切换自动监控后应全部重新应用");
    }

    #[test]
    fn paused_scan_refreshes_snapshots_without_applying() {
        let cfg = config(vec![rule("demo.exe")]);
        let (tx, rx) = channel();
        let mut scanner = Scanner::default();
        scanner.scan(&cfg, &[process(7, "demo.exe", 1)], false, Instant::now(), &tx, |_, _| {
            panic!("暂停时不应修改进程")
        });
        let snapshots: Vec<_> = rx
            .try_iter()
            .filter_map(|event| match event {
                Event::Snapshot { rules } => Some(rules),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0][0].pids, vec![7]);
        scanner.scan(&cfg, &[process(7, "demo.exe", 1)], false, Instant::now(), &tx, |_, _| unreachable!());
        assert_eq!(rx.try_iter().count(), 0, "快照未变化时不应重复发送");
    }

    #[test]
    fn disabled_rules_keep_original_indices() {
        let mut disabled = rule("demo.exe");
        disabled.enabled = false;
        let cfg = config(vec![rule("demo.exe"), disabled, rule("demo.exe")]);
        let (tx, _rx) = channel();
        let mut scanner = Scanner::default();
        let mut calls = 0;
        scanner.scan(&cfg, &[process(42, "demo.exe", 1)], true, Instant::now(), &tx, |item, _| {
            calls += 1;
            result(item, true, "")
        });
        let snapshots = scanner.last_snapshots.unwrap();
        assert_eq!(calls, 2);
        assert_eq!(snapshots.iter().map(|s| s.index).collect::<Vec<_>>(), vec![0, 2]);
    }
}
