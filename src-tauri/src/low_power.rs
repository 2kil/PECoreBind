//! 低功耗模式状态机：闲置达到阈值时切换电源计划，检测到活动、关闭功能或退出时还原。

use crate::{
    config::{self, Config},
    monitor::Event,
    power::{PowerBackend, PowerPlan},
};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, sync::mpsc::Sender, time::Duration};

/// 每次低功耗轮询需要执行的动作，抽成纯函数以便单元测试。
#[derive(Debug, PartialEq, Eq)]
enum LowPowerAction {
    Idle,
    Enter,
    Restore,
}

fn decide(enabled: bool, idle: Option<Duration>, threshold: Duration, active: bool) -> LowPowerAction {
    if !enabled {
        return if active { LowPowerAction::Restore } else { LowPowerAction::Idle };
    }
    // 读不到闲置时长时保持现状，避免误切或误还原。
    let Some(idle) = idle else {
        return LowPowerAction::Idle;
    };
    if idle >= threshold {
        if active {
            LowPowerAction::Idle
        } else {
            LowPowerAction::Enter
        }
    } else if active {
        LowPowerAction::Restore
    } else {
        LowPowerAction::Idle
    }
}

/// 切换后写入磁盘的状态。程序崩溃、被结束或系统关机时，下次启动据此还原电源计划。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedState {
    saved_guid: String,
    saved_name: String,
    idle_guid: String,
}

pub struct LowPowerController<P: PowerBackend> {
    power: P,
    state_path: Option<PathBuf>,
    active: bool,
    /// 进入低功耗前用户正在使用的电源计划，退出时据此还原。
    saved: Option<PowerPlan>,
    idle_guid: Option<String>,
    last_error: Option<String>,
    /// 本轮闲置已确认无需或无法切换（当前就是目标方案、目标不存在、切换失败）。
    /// 结束闲置或修改配置后才重新判定，避免每 5 秒重复查询和写入电源计划。
    settled: bool,
}

impl<P: PowerBackend> LowPowerController<P> {
    pub fn new(power: P, state_path: Option<PathBuf>) -> Self {
        Self {
            power,
            state_path,
            active: false,
            saved: None,
            idle_guid: None,
            last_error: None,
            settled: false,
        }
    }

    /// 是否需要按 5 秒周期轮询。已切换但功能被关闭时也要继续轮询，直到还原成功。
    pub fn needs_polling(&self, config: &Config) -> bool {
        config.low_power.enabled || self.active
    }

    pub fn reset_settled(&mut self) {
        self.settled = false;
    }

    /// 读取上次运行遗留的低功耗状态，交给常规流程还原。
    pub fn recover(&mut self, tx: &Sender<Event>) {
        let Some(path) = &self.state_path else {
            return;
        };
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let Ok(state) = toml::from_str::<PersistedState>(&text) else {
            let _ = fs::remove_file(path);
            return;
        };
        self.active = true;
        self.saved = Some(PowerPlan { guid: state.saved_guid, name: state.saved_name, active: false });
        self.idle_guid = Some(state.idle_guid);
        let _ = tx.send(Event::LowPower {
            active: true,
            plan: None,
            message: "低功耗：上次退出时未还原电源计划，将在检测到活动后还原".into(),
        });
    }

    pub fn tick(&mut self, config: &Config, tx: &Sender<Event>) {
        let threshold = Duration::from_secs(config.low_power.idle_minutes.saturating_mul(60));
        let idle = self.power.idle_duration();
        if idle.is_none_or(|value| value < threshold) {
            // 一旦结束闲置，就允许下一个闲置周期重新判定。
            self.settled = false;
        }
        match decide(config.low_power.enabled, idle, threshold, self.active) {
            LowPowerAction::Idle => {}
            LowPowerAction::Enter => {
                if !self.settled {
                    self.enter(config, tx);
                }
            }
            LowPowerAction::Restore => self.restore(
                tx,
                if config.low_power.enabled { "检测到用户活动" } else { "低功耗模式已关闭" },
            ),
        }
    }

    fn enter(&mut self, config: &Config, tx: &Sender<Event>) {
        self.settled = true;
        let Some(target) = self.power.find_plan(&config.low_power.idle_plan) else {
            self.report_error(tx, "低功耗：配置的电源计划在本机不存在，请在“低功耗模式”中重新选择");
            return;
        };
        let Some(current) = self.power.active_plan() else {
            self.report_error(tx, "低功耗：无法读取当前电源计划，本次闲置不切换");
            return;
        };
        if current.guid == target.guid {
            // 当前已经是目标方案，不做任何写入，也不进入 active 状态，避免恢复时改掉用户自己的选择。
            return;
        }
        match self.power.set_active(&target.guid) {
            Ok(()) => {
                let message = format!(
                    "低功耗：闲置已达 {} 分钟，电源计划「{}」→「{}」",
                    config.low_power.idle_minutes, current.name, target.name
                );
                self.active = true;
                self.idle_guid = Some(target.guid.clone());
                self.saved = Some(current);
                self.last_error = None;
                self.persist();
                let _ = tx.send(Event::LowPower { active: true, plan: Some(target.name), message });
            }
            Err(error) => self.report_error(tx, &format!("低功耗：切换电源计划失败，{error}")),
        }
    }

    /// 还原进入低功耗前的电源计划。还原失败时保留状态，下次轮询继续重试。
    pub fn restore(&mut self, tx: &Sender<Event>, reason: &str) {
        if !self.active {
            return;
        }
        let Some(saved) = self.saved.clone() else {
            self.clear();
            let _ = tx.send(Event::LowPower {
                active: false,
                plan: None,
                message: format!("低功耗：{reason}，但未记录到切换前的电源计划，请手动确认电源设置"),
            });
            return;
        };
        let Some(current) = self.power.active_plan() else {
            self.report_error(tx, "低功耗：无法读取当前电源计划，稍后重试还原");
            return;
        };
        // 用户在闲置期间手动改过电源计划时尊重其选择，不做覆盖。
        if self.idle_guid.as_deref() != Some(current.guid.as_str()) {
            self.clear();
            let _ = tx.send(Event::LowPower {
                active: false,
                plan: Some(current.name.clone()),
                message: format!("低功耗：{reason}，电源计划已被手动改为「{}」，跳过自动恢复", current.name),
            });
            return;
        }
        match self.power.set_active(&saved.guid) {
            Ok(()) => {
                self.clear();
                let _ = tx.send(Event::LowPower {
                    active: false,
                    plan: Some(saved.name.clone()),
                    message: format!("低功耗：{reason}，电源计划已恢复为「{}」", saved.name),
                });
            }
            Err(error) => self.report_error(tx, &format!("低功耗：恢复电源计划失败，稍后重试，{error}")),
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.saved = None;
        self.idle_guid = None;
        self.last_error = None;
        if let Some(path) = &self.state_path {
            let _ = fs::remove_file(path);
        }
    }

    fn persist(&self) {
        let (Some(path), Some(saved), Some(idle_guid)) = (&self.state_path, &self.saved, &self.idle_guid) else {
            return;
        };
        let state = PersistedState {
            saved_guid: saved.guid.clone(),
            saved_name: saved.name.clone(),
            idle_guid: idle_guid.clone(),
        };
        if let Ok(text) = toml::to_string(&state) {
            let _ = config::write_atomic(path, text.as_bytes());
        }
    }

    /// 同类错误只记录一次，避免每 5 秒刷屏。事件保持当前 active 状态，界面不会误显示已还原。
    fn report_error(&mut self, tx: &Sender<Event>, message: &str) {
        if self.last_error.as_deref() == Some(message) {
            return;
        }
        self.last_error = Some(message.to_owned());
        let _ = tx.send(Event::LowPower { active: self.active, plan: None, message: message.to_owned() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        sync::mpsc::{channel, Receiver},
    };

    const BALANCED: &str = "balanced";
    const SAVER: &str = "saver";

    struct FakePower {
        plans: Vec<&'static str>,
        active: RefCell<Option<String>>,
        idle: Cell<Option<Duration>>,
        fail_set: Cell<bool>,
        sets: Cell<usize>,
    }

    impl FakePower {
        fn new() -> Self {
            Self {
                plans: vec![BALANCED, SAVER],
                active: RefCell::new(Some(BALANCED.into())),
                idle: Cell::new(Some(Duration::from_secs(1))),
                fail_set: Cell::new(false),
                sets: Cell::new(0),
            }
        }
        fn plan(guid: &str) -> PowerPlan {
            PowerPlan { guid: guid.into(), name: format!("{guid}-name"), active: false }
        }
        fn active_guid(&self) -> Option<String> {
            self.active.borrow().clone()
        }
    }

    impl PowerBackend for &FakePower {
        fn active_plan(&self) -> Option<PowerPlan> {
            self.active.borrow().as_deref().map(FakePower::plan)
        }
        fn find_plan(&self, guid: &str) -> Option<PowerPlan> {
            self.plans.contains(&guid).then(|| FakePower::plan(guid))
        }
        fn set_active(&self, guid: &str) -> Result<(), String> {
            self.sets.set(self.sets.get() + 1);
            if self.fail_set.get() {
                return Err("系统返回错误码 5".into());
            }
            *self.active.borrow_mut() = Some(guid.into());
            Ok(())
        }
        fn idle_duration(&self) -> Option<Duration> {
            self.idle.get()
        }
    }

    fn config(plan: &str) -> Config {
        let mut config = Config::default();
        config.low_power.enabled = true;
        config.low_power.idle_plan = plan.into();
        config
    }

    fn idle(power: &FakePower, minutes: u64) {
        power.idle.set(Some(Duration::from_secs(minutes * 60)));
    }

    fn messages(rx: &Receiver<Event>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|event| match event {
                Event::LowPower { message, .. } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn state_file(label: &str) -> PathBuf {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("pam-lowpower-{label}-{}-{suffix}", std::process::id()))
            .join("low_power_state.toml")
    }

    #[test]
    fn idle_shorter_than_threshold_keeps_current_plan() {
        let limit = Duration::from_secs(600);
        assert_eq!(decide(true, Some(Duration::from_secs(59)), limit, false), LowPowerAction::Idle);
        assert_eq!(decide(true, Some(Duration::from_secs(540)), limit, false), LowPowerAction::Idle);
    }

    #[test] // 恰好到达阈值即进入低功耗
    fn reaching_threshold_enters_low_power() {
        let limit = Duration::from_secs(600);
        assert_eq!(decide(true, Some(limit), limit, false), LowPowerAction::Enter);
        assert_eq!(decide(true, Some(Duration::from_secs(660)), limit, false), LowPowerAction::Enter);
    }

    #[test]
    fn activity_restores_previous_plan_only_once() {
        let limit = Duration::from_secs(600);
        assert_eq!(decide(true, Some(Duration::from_secs(1)), limit, true), LowPowerAction::Restore);
        assert_eq!(decide(true, Some(Duration::from_secs(1)), limit, false), LowPowerAction::Idle);
    }

    #[test]
    fn disabled_mode_restores_and_stops_reacting() {
        let limit = Duration::from_secs(600);
        assert_eq!(decide(false, Some(Duration::from_secs(3600)), limit, true), LowPowerAction::Restore);
        assert_eq!(decide(false, Some(Duration::from_secs(3600)), limit, false), LowPowerAction::Idle);
    }

    #[test]
    fn unknown_idle_duration_never_switches() {
        let limit = Duration::from_secs(600);
        assert_eq!(decide(true, None, limit, false), LowPowerAction::Idle);
        assert_eq!(decide(true, None, limit, true), LowPowerAction::Idle);
    }

    #[test]
    fn enters_and_restores_with_persisted_state() {
        let power = FakePower::new();
        let path = state_file("cycle");
        let (tx, rx) = channel();
        let mut low = LowPowerController::new(&power, Some(path.clone()));
        let cfg = config(SAVER);
        idle(&power, 10);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(SAVER));
        assert!(path.exists(), "进入低功耗后未持久化状态");
        low.tick(&cfg, &tx);
        assert_eq!(power.sets.get(), 1, "闲置期间不应重复切换");
        idle(&power, 0);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(BALANCED));
        assert!(!path.exists(), "还原后未清理状态文件");
        assert_eq!(messages(&rx).len(), 2);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn missing_plan_is_reported_once_without_retrying_every_tick() {
        let power = FakePower::new();
        let (tx, rx) = channel();
        let mut low = LowPowerController::new(&power, None);
        let cfg = config("deleted-plan");
        idle(&power, 30);
        for _ in 0..5 {
            low.tick(&cfg, &tx);
        }
        let logged = messages(&rx);
        assert_eq!(logged.len(), 1);
        assert!(logged[0].contains("不存在"));
        assert_eq!(power.sets.get(), 0);
    }

    #[test]
    fn failed_switch_waits_for_next_idle_period() {
        let power = FakePower::new();
        power.fail_set.set(true);
        let (tx, rx) = channel();
        let mut low = LowPowerController::new(&power, None);
        let cfg = config(SAVER);
        idle(&power, 10);
        low.tick(&cfg, &tx);
        low.tick(&cfg, &tx);
        assert_eq!(power.sets.get(), 1, "同一闲置周期内不应每 5 秒重试");
        let logged = messages(&rx);
        assert_eq!(logged.len(), 1);
        assert!(!logged[0].contains("切换电源计划失败，切换电源计划失败"));
        power.fail_set.set(false);
        idle(&power, 0);
        low.tick(&cfg, &tx);
        idle(&power, 10);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(SAVER));
    }

    #[test]
    fn failed_restore_keeps_state_and_retries() {
        let power = FakePower::new();
        let path = state_file("retry");
        let (tx, _rx) = channel();
        let mut low = LowPowerController::new(&power, Some(path.clone()));
        let cfg = config(SAVER);
        idle(&power, 10);
        low.tick(&cfg, &tx);
        power.fail_set.set(true);
        idle(&power, 0);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(SAVER));
        assert!(path.exists(), "还原失败时不应丢失状态");
        power.fail_set.set(false);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(BALANCED));
        assert!(!path.exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn manual_plan_change_is_respected() {
        let power = FakePower::new();
        let (tx, rx) = channel();
        let mut low = LowPowerController::new(&power, None);
        let cfg = config(SAVER);
        idle(&power, 10);
        low.tick(&cfg, &tx);
        *power.active.borrow_mut() = Some("custom".into());
        idle(&power, 0);
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some("custom"));
        assert!(messages(&rx).last().unwrap().contains("跳过自动恢复"));
    }

    #[test]
    fn unreadable_current_plan_prevents_switching() {
        let power = FakePower::new();
        *power.active.borrow_mut() = None;
        let (tx, _rx) = channel();
        let mut low = LowPowerController::new(&power, None);
        idle(&power, 10);
        low.tick(&config(SAVER), &tx);
        assert_eq!(power.sets.get(), 0, "无法记录原计划时切换后无法还原");
    }

    #[test]
    fn leftover_state_is_restored_after_restart() {
        let power = FakePower::new();
        *power.active.borrow_mut() = Some(SAVER.into());
        let path = state_file("recover");
        let saved = PersistedState { saved_guid: BALANCED.into(), saved_name: "平衡".into(), idle_guid: SAVER.into() };
        config::write_atomic(&path, toml::to_string(&saved).unwrap().as_bytes()).unwrap();
        let (tx, rx) = channel();
        let mut low = LowPowerController::new(&power, Some(path.clone()));
        low.recover(&tx);
        let mut cfg = config(SAVER);
        cfg.low_power.enabled = false;
        assert!(low.needs_polling(&cfg), "关闭功能后仍需轮询直到还原");
        low.tick(&cfg, &tx);
        assert_eq!(power.active_guid().as_deref(), Some(BALANCED));
        assert!(!path.exists());
        assert!(messages(&rx).last().unwrap().contains("已恢复为「平衡」"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn stop_restores_active_plan() {
        let power = FakePower::new();
        let (tx, _rx) = channel();
        let mut low = LowPowerController::new(&power, None);
        idle(&power, 10);
        low.tick(&config(SAVER), &tx);
        low.restore(&tx, "程序退出");
        assert_eq!(power.active_guid().as_deref(), Some(BALANCED));
    }
}
