//! 开机自启。
//!
//! 主程序启用了 `requireAdministrator` 清单，而 Windows 在登录阶段通过
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 启动程序时不会申请提权，
//! `CreateProcess` 会直接失败并返回 `ERROR_ELEVATION_REQUIRED`（740），
//! 因此注册表方案对本程序无效。这里改用「登录触发的计划任务 + 最高权限运行」，
//! 由任务计划服务代为启动，既不需要 UAC 提示，也能获得管理员权限。

/// 通过开机自启拉起时附加的命令行参数，用于静默启动到托盘。
pub const STARTUP_FLAG: &str = "--autostart";

#[cfg(windows)]
const TASK_NAME: &str = "ProcessAffinityManager";
#[cfg(windows)]
const LEGACY_RUN_VALUE: &str = "ProcessAffinityManager";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 当前进程是否由开机自启拉起。
pub fn is_autostart_launch() -> bool {
    is_autostart_args(std::env::args())
}

fn is_autostart_args<I: IntoIterator<Item = String>>(args: I) -> bool {
    args.into_iter().any(|arg| arg == STARTUP_FLAG)
}

#[cfg(windows)]
fn run_schtasks(args: &[&str]) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("无法调用 schtasks：{error}"))
}

#[cfg(windows)]
fn status_detail(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("退出码 {}", output.status.code().unwrap_or(-1))
    } else {
        format!("退出码 {}：{stderr}", output.status.code().unwrap_or(-1))
    }
}

/// 计划任务是否存在（代表开机自启是否真正生效）。
#[cfg(windows)]
pub fn is_enabled() -> bool {
    matches!(run_schtasks(&["/Query", "/TN", TASK_NAME]), Ok(output) if output.status.success())
}

#[cfg(not(windows))]
pub fn is_enabled() -> bool {
    false
}

/// 开启或关闭开机自启。关闭时会顺带清理旧版本残留的注册表自启项。
#[cfg(windows)]
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    remove_legacy_run_value();
    if enabled {
        create_logon_task()
    } else {
        delete_logon_task()
    }
}

#[cfg(not(windows))]
pub fn set_enabled(_enabled: bool) -> Result<(), String> {
    Err("仅支持 Windows".into())
}

#[cfg(windows)]
fn current_user_id() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

#[cfg(windows)]
fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(windows)]
fn task_definition(exe: &str, user: &str) -> String {
    // 关键设置：HighestAvailable 保证沿用管理员权限；DisallowStartIfOnBatteries=false
    // 避免笔记本电池供电时不启动；ExecutionTimeLimit=PT0S 取消默认 72 小时强制结束。
    let command = format!("\"{}\"", escape_xml(exe));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>270K Plus管理器开机启动</Description>
    <URI>\{task}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{flag}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        task = TASK_NAME,
        user = user,
        exe = command,
        flag = STARTUP_FLAG,
    )
}

#[cfg(windows)]
fn create_logon_task() -> Result<(), String> {
    use std::fs;

    let exe = std::env::current_exe().map_err(|error| format!("无法获取当前程序路径：{error}"))?;
    let exe_text = exe.display().to_string();
    let definition = task_definition(&exe_text, &escape_xml(&current_user_id()));
    let path = std::env::temp_dir().join(format!(
        "pam-autostart-{}-{}.xml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis())
            .unwrap_or_default()
    ));

    // schtasks 要求 /XML 文件为带 BOM 的 UTF-16LE，否则中文描述会解析失败。
    let mut bytes = vec![0xFF_u8, 0xFE];
    bytes.extend(definition.encode_utf16().flat_map(|unit| unit.to_le_bytes()));
    fs::write(&path, &bytes).map_err(|error| format!("无法写入计划任务定义：{error}"))?;

    let path_text = path.to_string_lossy().to_string();
    let result = run_schtasks(&["/Create", "/TN", TASK_NAME, "/XML", &path_text, "/F"]);
    let _ = fs::remove_file(&path);

    match result {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "创建计划任务失败（{}）。该操作需要管理员权限，请以管理员身份运行程序后重试。",
            status_detail(&output)
        )),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn delete_logon_task() -> Result<(), String> {
    if !is_enabled() {
        return Ok(());
    }
    match run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]) {
        Ok(output) if output.status.success() || !is_enabled() => Ok(()),
        Ok(output) => Err(format!("删除计划任务失败（{}）", status_detail(&output))),
        Err(error) => Err(error),
    }
}

/// 清理 0.2.0 及更早版本写入的注册表自启项（提权程序通过它无法启动）。
#[cfg(windows)]
fn remove_legacy_run_value() {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::System::Registry::*;

    let sub_key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let name: Vec<u16> = std::ffi::OsStr::new(LEGACY_RUN_VALUE)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, sub_key, 0, KEY_SET_VALUE, &mut key) != WIN32_ERROR(0) {
            return;
        }
        let _ = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
        let _ = RegCloseKey(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_flag_is_detected_only_when_present() {
        let args = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        assert!(is_autostart_args(args(&["app.exe", STARTUP_FLAG])));
        assert!(!is_autostart_args(args(&["app.exe"])));
        assert!(!is_autostart_args(args(&["app.exe", "--autostart=1"])));
    }

    #[cfg(windows)]
    #[test]
    fn task_definition_quotes_executable_and_elevates() {
        let xml = task_definition("C:\\Program Files\\A & B\\app.exe", "PC\\tester");
        // 含空格的路径必须带引号，否则任务计划程序会解析失败；& 需转义成实体。
        assert!(xml.contains("<Command>\"C:\\Program Files\\A &amp; B\\app.exe\"</Command>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Arguments>--autostart</Arguments>"));
    }

    #[cfg(windows)]
    #[test]
    fn xml_escaping_covers_markup_characters() {
        assert_eq!(escape_xml("a&b<c>\"d\""), "a&amp;b&lt;c&gt;&quot;d&quot;");
    }
}
