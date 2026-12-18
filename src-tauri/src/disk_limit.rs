//! 按进程限制磁盘读写速度（读写合计）。
//!
//! 每个目标进程放进一个以「PID + 启动时间」命名的作业对象，用 `SetIoRateControlInformationJobObject`
//! 设置 `MaxBandwidth`，由系统在 I/O 层排队限流，进程本身不会被暂停。卷名留空时作用于所有卷，
//! 各卷的读写共用同一份额度。只限制真正访问磁盘的读写：命中系统缓存的读取不受限，缓存写入在落盘时受限。
//!
//! 作业对象开启 `SILENT_BREAKAWAY_OK`，目标进程创建的子进程不会自动加入、分走同一份限额。
//! 作业对象随进程存在，取消限速时把带宽上限清零。作业对象的名称在最后一个句柄关闭时失效，
//! 因此会把一个句柄复制到目标进程中，使名称与目标进程同生命周期：程序重启后复用同一个作业对象，
//! 不会越套越深；已限速的进程记录在状态文件中，异常退出后下次启动时按名称打开作业对象解除限速。

use crate::{
    config::{self, Config},
    monitor::Event,
    process::{self, ProcessInfo},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::mpsc::Sender,
};

pub const KB: u64 = 1024;
/// 不允许限速的系统关键进程与本程序（不区分大小写比较）。
const PROTECTED: [&str; 12] = [
    "system",
    "registry",
    "memory compression",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "dwm.exe",
    "processaffinitymanager.exe",
    "process-affinity-manager.exe",
];

pub fn is_protected(name: &str) -> bool {
    PROTECTED.iter().any(|item| item.eq_ignore_ascii_case(name))
}

/// 一个需要限速的进程。`bps` 为读写合计上限，单位字节/秒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub pid: u32,
    pub start_time: u64,
    pub name: String,
    pub bps: u64,
}

/// 根据已启用规则计算限速目标。同一进程命中多条规则时取更严格的限速。
pub fn targets_from(config: &Config, processes: &[ProcessInfo]) -> Vec<Target> {
    let own = std::process::id();
    let mut targets: Vec<Target> = Vec::new();
    for rule in config.processes.iter().filter(|rule| rule.enabled && rule.has_disk_limit()) {
        let bps = rule.disk_limit * KB;
        for item in process::matching_from(processes, rule) {
            if item.pid == own || is_protected(&item.name) {
                continue;
            }
            match targets.iter_mut().find(|target| target.pid == item.pid) {
                Some(target) => target.bps = target.bps.min(bps),
                None => targets.push(Target {
                    pid: item.pid,
                    start_time: item.start_time,
                    name: item.name.clone(),
                    bps,
                }),
            }
        }
    }
    targets
}

pub fn format_rate(bytes_per_second: u64) -> String {
    match bytes_per_second {
        0 => "不限".into(),
        value if value % (KB * KB) == 0 => format!("{} MB/s", value / KB / KB),
        value if value >= KB * KB => format!("{:.1} MB/s", value as f64 / (KB * KB) as f64),
        value => format!("{} KB/s", value / KB),
    }
}

/// 作业对象限速的系统接口，测试时替换为假实现。
pub trait ProcessOps {
    type Handle;
    /// 把进程放入专属作业对象（上次运行遗留的同名作业对象会被复用）并设置限速。
    /// 打开进程时核对启动时间，防止 PID 被复用后限制到别的进程。
    fn limit(&self, target: &Target) -> Result<Self::Handle, String>;
    fn update(&self, handle: &Self::Handle, bps: u64) -> Result<(), String>;
    /// 解除限速。进程仍留在作业对象中，但不再受限。
    fn unlimit(&self, handle: &Self::Handle) -> Result<(), String>;
    /// 解除上次运行遗留的限速。作业对象已不存在（进程已退出）时返回 `Ok(false)`。
    fn unlimit_stale(&self, pid: u32, start_time: u64) -> Result<bool, String>;
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    processes: Vec<StateEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StateEntry {
    pid: u32,
    start_time: u64,
}

fn persist(path: Option<&Path>, recorded: &BTreeSet<(u32, u64)>) {
    let Some(path) = path else { return };
    if recorded.is_empty() {
        let _ = fs::remove_file(path);
        return;
    }
    let state = StateFile {
        processes: recorded.iter().map(|&(pid, start_time)| StateEntry { pid, start_time }).collect(),
    };
    if let Ok(text) = toml::to_string(&state) {
        let _ = config::write_atomic(path, text.as_bytes());
    }
}

struct Limited<H> {
    target: Target,
    handle: H,
}

pub struct Controller<P: ProcessOps> {
    ops: P,
    limited: HashMap<u32, Limited<P::Handle>>,
    /// 无法限速的进程（PID → 启动时间），避免每次扫描重复尝试和记录日志。
    failed: HashMap<u32, u64>,
    state_path: Option<PathBuf>,
}

fn log(tx: &Sender<Event>, message: String) {
    let _ = tx.send(Event::DiskLimit { message });
}

impl<P: ProcessOps> Controller<P> {
    pub fn new(ops: P, state_path: Option<PathBuf>) -> Self {
        Self { ops, limited: HashMap::new(), failed: HashMap::new(), state_path }
    }

    fn recorded(&self) -> BTreeSet<(u32, u64)> {
        self.limited.values().map(|entry| (entry.target.pid, entry.target.start_time)).collect()
    }

    /// 解除上次异常退出时遗留的限速。
    pub fn recover(&mut self, tx: &Sender<Event>) {
        let Some(path) = &self.state_path else { return };
        let Ok(text) = fs::read_to_string(path) else { return };
        let entries = toml::from_str::<StateFile>(&text).map(|state| state.processes).unwrap_or_default();
        let released = entries
            .iter()
            .filter(|entry| matches!(self.ops.unlimit_stale(entry.pid, entry.start_time), Ok(true)))
            .count();
        let _ = fs::remove_file(path);
        if released > 0 {
            log(tx, format!("磁盘限速：上次程序未正常退出，已解除 {released} 个进程的遗留限速"));
        }
    }

    pub fn set_targets(&mut self, targets: Vec<Target>, tx: &Sender<Event>) {
        let before = self.recorded();
        let wanted: HashMap<u32, u64> = targets.iter().map(|target| (target.pid, target.start_time)).collect();
        let stale: Vec<u32> = self
            .limited
            .iter()
            .filter(|(pid, entry)| wanted.get(pid) != Some(&entry.target.start_time))
            .map(|(pid, _)| *pid)
            .collect();
        for pid in stale {
            self.release(pid);
        }
        self.failed.retain(|pid, start| wanted.get(pid) == Some(start));
        for target in targets {
            let (name, pid, rate) = (target.name.clone(), target.pid, format_rate(target.bps));
            if let Some(entry) = self.limited.get_mut(&pid) {
                if entry.target.bps != target.bps {
                    match self.ops.update(&entry.handle, target.bps) {
                        Ok(()) => log(tx, format!("磁盘限速：{name} PID={pid} 限速已更新为读写合计 {rate}")),
                        Err(error) => log(tx, format!("磁盘限速：更新 {name} PID={pid} 的限速失败：{error}")),
                    }
                }
                entry.target = target;
                continue;
            }
            if self.failed.contains_key(&pid) {
                continue;
            }
            match self.ops.limit(&target) {
                Ok(handle) => {
                    log(tx, format!("磁盘限速：开始限制 {name} PID={pid}（读写合计 {rate}）"));
                    self.limited.insert(pid, Limited { target, handle });
                }
                Err(error) => {
                    log(tx, format!("磁盘限速：无法限制 {name} PID={pid}：{error}"));
                    self.failed.insert(pid, target.start_time);
                }
            }
        }
        let after = self.recorded();
        if after != before {
            persist(self.state_path.as_deref(), &after);
        }
    }

    fn release(&mut self, pid: u32) {
        if let Some(entry) = self.limited.remove(&pid) {
            // 进程已退出时作业对象为空，解除失败也无影响。
            let _ = self.ops.unlimit(&entry.handle);
        }
    }

    /// 解除所有限速并停止跟踪。
    pub fn release_all(&mut self) {
        let pids: Vec<u32> = self.limited.keys().copied().collect();
        for pid in pids {
            self.release(pid);
        }
        self.failed.clear();
        persist(self.state_path.as_deref(), &BTreeSet::new());
    }
}

impl<P: ProcessOps> Drop for Controller<P> {
    /// 监控线程异常退出（panic）时也要解除限速。
    fn drop(&mut self) {
        if !self.limited.is_empty() {
            self.release_all();
        }
    }
}

#[cfg(windows)]
mod system {
    use super::{ProcessOps, Target};
    use std::{ffi::c_void, mem::size_of};
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, DuplicateHandle, BOOL, DUPLICATE_SAME_ACCESS, FILETIME, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation,
        OpenJobObjectW, SetInformationJobObject, SetIoRateControlInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECT_IO_RATE_CONTROL_INFORMATION,
        JOB_OBJECT_IO_RATE_CONTROL_ENABLE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// winnt.h 中的 `JOB_OBJECT_ALL_ACCESS`（windows-rs 元数据未包含）。实测按名称重新打开时，
    /// 仅有文档所述的 `JOB_OBJECT_SET_ATTRIBUTES` 调整 I/O 限速会返回拒绝访问。
    const JOB_OBJECT_ALL_ACCESS: u32 = 0x001F_003F;

    pub struct SystemOps;

    pub struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn describe(action: &str, error: &windows::core::Error) -> String {
        format!("{action}失败：{}（错误码 {}）", error.message().trim_end(), (error.code().0 as u32) & 0xffff)
    }

    fn job_name(pid: u32, start_time: u64) -> HSTRING {
        HSTRING::from(format!("Local\\ProcessAffinityManager-DiskLimit-{pid}-{start_time}"))
    }

    /// 与 sysinfo 相同的换算：FILETIME（100 纳秒，自 1601 年起）→ Unix 秒。
    fn creation_time(handle: HANDLE) -> Option<u64> {
        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).ok()? };
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        (ticks / 10_000_000).checked_sub(11_644_473_600)
    }

    fn open_checked(pid: u32, start_time: u64) -> Result<OwnedHandle, String> {
        let access = PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        let handle = unsafe { OpenProcess(access, false, pid) }.map_err(|error| describe("打开进程", &error))?;
        let process = OwnedHandle(handle);
        match creation_time(handle) {
            Some(created) if created.abs_diff(start_time) <= 1 => Ok(process),
            _ => Err("进程已退出或 PID 已被复用".into()),
        }
    }

    /// `bps` 为 0 时关闭限速。
    fn set_rate(job: HANDLE, bps: u64) -> Result<(), String> {
        let info = JOBOBJECT_IO_RATE_CONTROL_INFORMATION {
            MaxIops: 0,
            MaxBandwidth: i64::try_from(bps).unwrap_or(i64::MAX),
            ReservationIops: 0,
            VolumeName: PCWSTR::null(),
            BaseIoSize: 0,
            ControlFlags: if bps > 0 { JOB_OBJECT_IO_RATE_CONTROL_ENABLE.0 as u32 } else { 0 },
        };
        if unsafe { SetIoRateControlInformationJobObject(job, &info) } == 0 {
            return Err(describe("设置 I/O 限速", &windows::core::Error::from_win32()));
        }
        Ok(())
    }

    /// 把作业对象句柄复制到目标进程，让作业对象名称在本程序退出或崩溃后仍然有效。
    /// 失败不影响限速，只是异常退出后无法按名称找回该作业对象。
    fn keep_name_alive(pid: u32, job: HANDLE) {
        let Ok(target) = (unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }) else { return };
        let target = OwnedHandle(target);
        let mut copied = HANDLE::default();
        unsafe {
            let _ = DuplicateHandle(GetCurrentProcess(), job, target.0, &mut copied, 0, false, DUPLICATE_SAME_ACCESS);
        }
    }

    /// 测试辅助：读取进程启动时间（Unix 秒）。
    #[cfg(test)]
    pub fn start_time_of(pid: u32) -> Option<u64> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let process = OwnedHandle(handle);
        creation_time(process.0)
    }

    impl ProcessOps for SystemOps {
        type Handle = OwnedHandle;

        fn limit(&self, target: &Target) -> Result<OwnedHandle, String> {
            let process = open_checked(target.pid, target.start_time)?;
            let job = unsafe { CreateJobObjectW(None, &job_name(target.pid, target.start_time)) }
                .map(OwnedHandle)
                .map_err(|error| describe("创建作业对象", &error))?;
            let mut inside = BOOL(0);
            unsafe { IsProcessInJob(process.0, job.0, &mut inside) }
                .map_err(|error| describe("查询作业对象", &error))?;
            if !inside.as_bool() {
                let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
                unsafe {
                    SetInformationJobObject(
                        job.0,
                        JobObjectExtendedLimitInformation,
                        std::ptr::from_ref(&limits).cast::<c_void>(),
                        size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    )
                }
                .map_err(|error| describe("设置作业对象", &error))?;
                unsafe { AssignProcessToJobObject(job.0, process.0) }
                    .map_err(|error| describe("加入作业对象", &error))?;
                keep_name_alive(target.pid, job.0);
            }
            set_rate(job.0, target.bps)?;
            Ok(job)
        }

        fn update(&self, handle: &OwnedHandle, bps: u64) -> Result<(), String> {
            set_rate(handle.0, bps)
        }

        fn unlimit(&self, handle: &OwnedHandle) -> Result<(), String> {
            set_rate(handle.0, 0)
        }

        fn unlimit_stale(&self, pid: u32, start_time: u64) -> Result<bool, String> {
            let Ok(job) = (unsafe { OpenJobObjectW(JOB_OBJECT_ALL_ACCESS, false, &job_name(pid, start_time)) }) else {
                return Ok(false);
            };
            let job = OwnedHandle(job);
            set_rate(job.0, 0).map(|()| true)
        }
    }
}

#[cfg(not(windows))]
mod system {
    use super::{ProcessOps, Target};

    pub struct SystemOps;

    impl ProcessOps for SystemOps {
        type Handle = ();
        fn limit(&self, _target: &Target) -> Result<(), String> {
            Err("仅支持 Windows".into())
        }
        fn update(&self, _handle: &(), _bps: u64) -> Result<(), String> {
            Ok(())
        }
        fn unlimit(&self, _handle: &()) -> Result<(), String> {
            Ok(())
        }
        fn unlimit_stale(&self, _pid: u32, _start_time: u64) -> Result<bool, String> {
            Ok(false)
        }
    }
}

pub use system::SystemOps;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        affinity::AffinityMode,
        config::{MatchMode, ProcessRule},
        priority::Priority,
    };
    use std::{
        cell::{Cell, RefCell},
        collections::HashSet,
        sync::mpsc::{self, Receiver},
    };

    const MB: u64 = KB * KB;

    /// 记录每个 PID 当前的限速（0 表示已解除）。
    #[derive(Default)]
    struct FakeOps {
        rates: RefCell<HashMap<u32, u64>>,
        deny: HashSet<u32>,
        limits: Cell<usize>,
        stale: RefCell<Vec<u32>>,
    }

    impl ProcessOps for &FakeOps {
        type Handle = u32;
        fn limit(&self, target: &Target) -> Result<u32, String> {
            self.limits.set(self.limits.get() + 1);
            if self.deny.contains(&target.pid) {
                return Err("拒绝访问".into());
            }
            self.rates.borrow_mut().insert(target.pid, target.bps);
            Ok(target.pid)
        }
        fn update(&self, pid: &u32, bps: u64) -> Result<(), String> {
            self.rates.borrow_mut().insert(*pid, bps);
            Ok(())
        }
        fn unlimit(&self, pid: &u32) -> Result<(), String> {
            self.rates.borrow_mut().insert(*pid, 0);
            Ok(())
        }
        fn unlimit_stale(&self, pid: u32, _start_time: u64) -> Result<bool, String> {
            self.stale.borrow_mut().push(pid);
            Ok(true)
        }
    }

    impl FakeOps {
        fn rate(&self, pid: u32) -> Option<u64> {
            self.rates.borrow().get(&pid).copied()
        }
    }

    fn target(pid: u32, bps: u64) -> Target {
        Target { pid, start_time: 100, name: format!("p{pid}.exe"), bps }
    }

    fn messages(rx: &Receiver<Event>) -> Vec<String> {
        rx.try_iter()
            .filter_map(|event| match event {
                Event::DiskLimit { message } => Some(message),
                _ => None,
            })
            .collect()
    }

    fn state_file(label: &str) -> PathBuf {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir()
            .join(format!("pam-disklimit-{label}-{}-{suffix}", std::process::id()))
            .join("disk_limit_state.toml")
    }

    fn rule(name: &str, limit: u64) -> ProcessRule {
        ProcessRule {
            name: name.into(),
            enabled: true,
            affinity: AffinityMode::None,
            cpus: vec![],
            priority: Priority::Normal,
            match_mode: MatchMode::AllInstances,
            path: None,
            disk_limit: limit,
        }
    }

    fn info(pid: u32, name: &str) -> ProcessInfo {
        ProcessInfo { pid, name: name.into(), path: None, start_time: 100 }
    }

    #[test]
    fn targets_take_stricter_limit_and_skip_protected() {
        let mut disabled = rule("a.exe", 64);
        disabled.enabled = false;
        let config = Config {
            processes: vec![
                rule("a.exe", 1024),
                rule(r"a\.exe|b\.exe", 2048),
                rule("c.exe", 0),
                disabled,
                rule(r"(dwm|csrss)\.exe", 100),
            ],
            ..Config::default()
        };
        let processes = vec![
            info(1, "A.exe"),
            info(2, "b.exe"),
            info(3, "c.exe"),
            info(4, "dwm.exe"),
            info(5, "csrss.exe"),
            info(std::process::id(), "a.exe"),
        ];
        assert_eq!(targets_from(&config, &processes), vec![
            Target { pid: 1, start_time: 100, name: "A.exe".into(), bps: 1024 * KB },
            Target { pid: 2, start_time: 100, name: "b.exe".into(), bps: 2048 * KB },
        ]);
    }

    #[test]
    fn rates_are_formatted_for_logs() {
        assert_eq!(format_rate(0), "不限");
        assert_eq!(format_rate(512 * KB), "512 KB/s");
        assert_eq!(format_rate(10 * MB), "10 MB/s");
        assert_eq!(format_rate(1536 * KB), "1.5 MB/s");
    }

    #[test]
    fn targets_are_limited_once_updated_and_released() {
        let ops = FakeOps::default();
        let (tx, rx) = mpsc::channel();
        let mut controller = Controller::new(&ops, None);
        controller.set_targets(vec![target(1, MB), target(2, MB)], &tx);
        controller.set_targets(vec![target(1, MB), target(2, MB)], &tx);
        assert_eq!(ops.limits.get(), 2, "已限速的进程不应重复设置");
        controller.set_targets(vec![target(1, 4 * MB)], &tx);
        assert_eq!(ops.rate(1), Some(4 * MB), "限速变化时应更新");
        assert_eq!(ops.rate(2), Some(0), "移除的目标应解除限速");
        let mut reused = target(1, 4 * MB);
        reused.start_time = 200;
        controller.set_targets(vec![reused], &tx);
        assert_eq!(ops.limits.get(), 3, "PID 复用（启动时间不同）应视为新进程");
        let logged = messages(&rx);
        assert!(logged[0].contains("开始限制 p1.exe PID=1（读写合计 1 MB/s）"));
        assert!(logged.iter().any(|line| line.contains("限速已更新为读写合计 4 MB/s")));
    }

    #[test]
    fn failures_are_logged_once_per_process() {
        let ops = FakeOps { deny: HashSet::from([9]), ..FakeOps::default() };
        let (tx, rx) = mpsc::channel();
        let mut controller = Controller::new(&ops, None);
        for _ in 0..3 {
            controller.set_targets(vec![target(9, MB)], &tx);
        }
        assert_eq!(ops.limits.get(), 1);
        assert_eq!(messages(&rx).len(), 1);
        controller.set_targets(vec![], &tx);
        controller.set_targets(vec![target(9, MB)], &tx);
        assert_eq!(ops.limits.get(), 2, "目标消失后再次出现应重新尝试");
    }

    #[test]
    fn limited_processes_are_persisted_and_recovered() {
        let ops = FakeOps::default();
        let path = state_file("persist");
        let (tx, rx) = mpsc::channel();
        {
            let mut controller = Controller::new(&ops, Some(path.clone()));
            controller.set_targets(vec![target(5, MB)], &tx);
            let text = fs::read_to_string(&path).expect("限速后应写入状态文件");
            assert!(text.contains("pid = 5"));
            // 模拟异常退出：跳过 Drop 中的解除。
            std::mem::forget(controller);
        }
        let fresh = FakeOps::default();
        let mut controller = Controller::new(&fresh, Some(path.clone()));
        controller.recover(&tx);
        assert_eq!(*fresh.stale.borrow(), vec![5]);
        assert!(!path.exists());
        assert!(messages(&rx).last().unwrap().contains("已解除 1 个"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn release_all_and_drop_unlimit_everything() {
        let ops = FakeOps::default();
        let path = state_file("release");
        let (tx, _rx) = mpsc::channel();
        let mut controller = Controller::new(&ops, Some(path.clone()));
        controller.set_targets(vec![target(1, MB), target(2, 2 * MB)], &tx);
        assert!(path.exists());
        drop(controller);
        assert_eq!((ops.rate(1), ops.rate(2)), (Some(0), Some(0)), "Drop 时应解除所有限速");
        assert!(!path.exists(), "解除后应删除状态文件");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// 端到端：以 4 MB/s 限制子进程直写 16 MB；再模拟本程序崩溃（关闭作业对象句柄但不解除限速），
    /// 验证重启后能按名称找回作业对象并解除限速。会创建作业对象并读写临时文件，耗时数秒。
    #[cfg(windows)]
    #[test]
    #[ignore = "会对真实进程设置作业对象限速，耗时数秒"]
    fn real_process_io_is_throttled() {
        use std::{
            io::Write,
            process::{Child, Command, Stdio},
            time::{Duration, Instant},
        };
        let path = state_file("e2e");
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        let file = dir.join("data.bin");
        let script = format!(
            "$null = [Console]::In.ReadLine(); $fs = [IO.FileStream]::new('{}', [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::None, 4096, [IO.FileOptions]::WriteThrough); $b = [byte[]]::new(1MB); 1..16 | % {{ $fs.Write($b, 0, $b.Length) }}; $fs.Close()",
            file.display()
        );
        let spawn = || {
            Command::new("powershell.exe").args(["-NoProfile", "-Command", &script]).stdin(Stdio::piped()).spawn().unwrap()
        };
        let target_of = |child: &Child| {
            let start_time = system::start_time_of(child.id()).expect("读取子进程启动时间失败");
            Target { pid: child.id(), start_time, name: "powershell.exe".into(), bps: 4 * MB }
        };
        let finish = |mut child: Child| {
            let started = Instant::now();
            child.stdin.take().unwrap().write_all(b"go\n").unwrap();
            child.wait().unwrap();
            started.elapsed()
        };
        let (tx, rx) = mpsc::channel();
        let baseline = finish(spawn());

        let child = spawn();
        let mut controller = Controller::new(SystemOps, Some(path.clone()));
        controller.set_targets(vec![target_of(&child)], &tx);
        let logged = messages(&rx);
        assert!(logged.iter().any(|line| line.contains("开始限制")), "限速失败：{logged:?}");
        let limited = finish(child);
        controller.release_all();

        let child = spawn();
        let mut crashed = Controller::new(SystemOps, Some(path.clone()));
        crashed.set_targets(vec![target_of(&child)], &tx);
        // 只关闭句柄、不解除限速，等同于本程序崩溃。
        crashed.limited.clear();
        drop(crashed);
        assert!(path.exists(), "崩溃时应保留状态文件");
        let mut recovered = Controller::new(SystemOps, Some(path.clone()));
        recovered.recover(&tx);
        let recover_log = messages(&rx);
        let after_recover = finish(child);
        let _ = fs::remove_dir_all(dir);
        eprintln!("baseline {baseline:?}, limited {limited:?}, after recover {after_recover:?}, log {recover_log:?}");
        assert!(limited >= Duration::from_millis(2500), "16 MB / 4 MB/s 应明显变慢，实际 {limited:?}");
        assert!(limited > baseline * 2, "限速前后差异不明显：{baseline:?} → {limited:?}");
        assert!(recover_log.iter().any(|line| line.contains("已解除 1 个")), "未能解除遗留限速：{recover_log:?}");
        assert!(after_recover < Duration::from_millis(2000), "解除后仍被限速：{after_recover:?}");
        assert!(!path.exists());
    }
}
