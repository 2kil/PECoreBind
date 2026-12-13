//! 电源计划枚举/切换，以及系统闲置时长读取。
//!
//! 电源计划通过 `powrprof.dll` 的 PowerEnumerate / PowerReadFriendlyName /
//! PowerGetActiveScheme / PowerSetActiveScheme 访问；闲置时长取自
//! `GetLastInputInfo`，即"最后一次键盘或鼠标输入"的时间戳，比定时抽查更准确。

use serde::Serialize;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PowerPlan {
    /// 规范化的 GUID 文本，例如 `381b4222-f694-41f0-9685-ff5bb260df2e`。
    pub guid: String,
    /// 系统本地化的方案名称，例如「平衡」「节能」。
    pub name: String,
    pub active: bool,
}

/// 低功耗状态机依赖的系统电源接口，测试时可替换为假实现。
pub trait PowerBackend {
    fn active_plan(&self) -> Option<PowerPlan>;
    fn find_plan(&self, guid: &str) -> Option<PowerPlan>;
    fn set_active(&self, guid: &str) -> Result<(), String>;
    fn idle_duration(&self) -> Option<Duration>;
}

/// 真实的 Windows 电源接口。
pub struct SystemPower;

impl PowerBackend for SystemPower {
    fn active_plan(&self) -> Option<PowerPlan> {
        active_plan()
    }
    fn find_plan(&self, guid: &str) -> Option<PowerPlan> {
        find_plan(guid)
    }
    fn set_active(&self, guid: &str) -> Result<(), String> {
        set_active(guid)
    }
    fn idle_duration(&self) -> Option<Duration> {
        idle_duration()
    }
}

#[cfg(windows)]
mod win {
    use super::PowerPlan;
    use windows::core::GUID;
    use windows::Win32::Foundation::{LocalFree, ERROR_MORE_DATA, HLOCAL, WIN32_ERROR};
    use windows::Win32::System::Power::{
        PowerEnumerate, PowerGetActiveScheme, PowerReadFriendlyName, PowerSetActiveScheme, ACCESS_SCHEME,
    };
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    /// 枚举本机所有电源方案的 GUID（去重，保持系统顺序）。
    fn scheme_guids() -> Vec<GUID> {
        let mut guids: Vec<GUID> = Vec::new();
        let mut index = 0u32;
        loop {
            let mut guid = GUID::zeroed();
            let mut size = std::mem::size_of::<GUID>() as u32;
            let status = unsafe {
                PowerEnumerate(
                    None,
                    None,
                    None,
                    ACCESS_SCHEME,
                    index,
                    Some(&mut guid as *mut GUID as *mut u8),
                    &mut size as *mut u32,
                )
            };
            if status != WIN32_ERROR(0) {
                break;
            }
            index += 1;
            if !guids.contains(&guid) {
                guids.push(guid);
            }
        }
        guids
    }

    pub fn list_plans() -> Vec<PowerPlan> {
        let active = active_plan_guid();
        scheme_guids()
            .into_iter()
            .map(|guid| {
                let text = guid_to_string(&guid);
                PowerPlan {
                    name: friendly_name(&guid).unwrap_or_else(|| text.clone()),
                    active: active == Some(guid),
                    guid: text,
                }
            })
            .collect()
    }

    pub fn active_plan() -> Option<PowerPlan> {
        let guid = active_plan_guid()?;
        let text = guid_to_string(&guid);
        Some(PowerPlan {
            name: friendly_name(&guid).unwrap_or_else(|| text.clone()),
            guid: text,
            active: true,
        })
    }

    /// 只有本机确实存在该方案时才返回；格式正确但已被删除的 GUID 返回 `None`。
    pub fn find_plan(guid_text: &str) -> Option<PowerPlan> {
        let guid = guid_from_string(guid_text)?;
        if !scheme_guids().contains(&guid) {
            return None;
        }
        let text = guid_to_string(&guid);
        Some(PowerPlan {
            name: friendly_name(&guid).unwrap_or_else(|| text.clone()),
            active: active_plan_guid() == Some(guid),
            guid: text,
        })
    }

    pub fn set_active(guid_text: &str) -> Result<(), String> {
        let guid = guid_from_string(guid_text).ok_or_else(|| format!("电源计划标识无效：{guid_text}"))?;
        let status = unsafe { PowerSetActiveScheme(None, Some(&guid)) };
        if status == WIN32_ERROR(0) {
            Ok(())
        } else {
            Err(format!("系统返回错误码 {}", status.0))
        }
    }

    pub fn idle_duration() -> Option<std::time::Duration> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
            return None;
        }
        // GetTickCount64 是 64 位开机毫秒数，dwTime 只保留低 32 位；
        // 用 wrapping_sub 处理 49.7 天溢出，避免把"刚刚有过输入"误判为长期闲置。
        let now = unsafe { GetTickCount64() };
        let elapsed = (now as u32).wrapping_sub(info.dwTime) as u64;
        Some(std::time::Duration::from_millis(elapsed))
    }

    fn active_plan_guid() -> Option<GUID> {
        unsafe {
            let mut pointer: *mut GUID = std::ptr::null_mut();
            if PowerGetActiveScheme(None, &mut pointer) != WIN32_ERROR(0) || pointer.is_null() {
                return None;
            }
            let guid = *pointer;
            let _ = LocalFree(HLOCAL(pointer as *mut core::ffi::c_void));
            Some(guid)
        }
    }

    fn friendly_name(guid: &GUID) -> Option<String> {
        unsafe {
            let mut size = 0u32;
            // 空缓冲区查询长度时，系统返回 ERROR_SUCCESS 并写入所需字节数；
            // 部分版本返回 ERROR_MORE_DATA，两种都要接受。
            let status = PowerReadFriendlyName(None, Some(guid), None, None, None, &mut size as *mut u32);
            if (status != WIN32_ERROR(0) && status != ERROR_MORE_DATA) || size == 0 {
                return None;
            }
            let mut buffer = vec![0u8; size as usize];
            let status = PowerReadFriendlyName(
                None,
                Some(guid),
                None,
                None,
                Some(buffer.as_mut_ptr()),
                &mut size as *mut u32,
            );
            if status != WIN32_ERROR(0) {
                return None;
            }
            let units: Vec<u16> = buffer
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            if units.is_empty() {
                return None;
            }
            String::from_utf16(&units).ok()
        }
    }

    pub fn guid_to_string(guid: &GUID) -> String {
        let d4 = guid.data4;
        format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            guid.data1, guid.data2, guid.data3, d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]
        )
    }

    pub fn guid_from_string(text: &str) -> Option<GUID> {
        let parts: Vec<&str> = text.trim().split('-').collect();
        if parts.len() != 5 || parts.iter().any(|part| part.is_empty()) {
            return None;
        }
        let data1 = u32::from_str_radix(parts[0], 16).ok()?;
        let data2 = u16::from_str_radix(parts[1], 16).ok()?;
        let data3 = u16::from_str_radix(parts[2], 16).ok()?;
        let tail = format!("{}{}", parts[3], parts[4]);
        if tail.len() != 16 {
            return None;
        }
        let mut data4 = [0u8; 8];
        for (index, slot) in data4.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&tail[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(GUID { data1, data2, data3, data4 })
    }
}

#[cfg(windows)]
pub fn list_plans() -> Vec<PowerPlan> {
    win::list_plans()
}
#[cfg(windows)]
pub fn active_plan() -> Option<PowerPlan> {
    win::active_plan()
}
#[cfg(windows)]
pub fn find_plan(guid: &str) -> Option<PowerPlan> {
    win::find_plan(guid)
}
#[cfg(windows)]
pub fn set_active(guid: &str) -> Result<(), String> {
    win::set_active(guid)
}
#[cfg(windows)]
pub fn idle_duration() -> Option<Duration> {
    win::idle_duration()
}

#[cfg(not(windows))]
pub fn list_plans() -> Vec<PowerPlan> {
    Vec::new()
}
#[cfg(not(windows))]
pub fn active_plan() -> Option<PowerPlan> {
    None
}
#[cfg(not(windows))]
pub fn find_plan(_guid: &str) -> Option<PowerPlan> {
    None
}
#[cfg(not(windows))]
pub fn set_active(_guid: &str) -> Result<(), String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(windows))]
pub fn idle_duration() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn guid_text_roundtrip_preserves_all_segments() {
        let text = "381b4222-f694-41f0-9685-ff5bb260df2e";
        let guid = win::guid_from_string(text).expect("解析失败");
        assert_eq!(win::guid_to_string(&guid), text);
    }

    #[cfg(windows)]
    #[test]
    fn malformed_guid_text_is_rejected() {
        for text in ["", "平衡", "381b4222-f694-41f0-9685", "381b4222f69441f09685ff5bb260df2e"] {
            assert!(win::guid_from_string(text).is_none(), "{text}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn idle_duration_is_readable() {
        // 只能断言可用性与量级：机器上必然有输入历史，值应存在且不会超过开机时长。
        if let Some(idle) = idle_duration() {
            assert!(idle.as_secs() < 60 * 60 * 24 * 400);
        }
    }

    /// 会真实写系统电源设置，默认忽略；需要人工验证时执行：
    /// `cargo test --manifest-path src-tauri/Cargo.toml switching_power_plan_round_trip -- --ignored`
    #[cfg(windows)]
    #[test]
    #[ignore = "会临时修改系统电源计划"]
    fn switching_power_plan_round_trip() {
        let plans = list_plans();
        let original = active_plan().expect("无法读取当前电源计划");
        let target = plans.iter().find(|plan| plan.guid != original.guid).expect("系统至少需要两个电源计划").clone();
        let switched = set_active(&target.guid);
        let after = active_plan();
        let restored = set_active(&original.guid);
        let final_plan = active_plan();
        assert!(switched.is_ok(), "切换到目标方案失败：{switched:?}");
        assert_eq!(after.map(|plan| plan.guid), Some(target.guid.clone()));
        assert!(restored.is_ok(), "恢复原方案失败：{restored:?}");
        assert_eq!(final_plan.map(|plan| plan.guid), Some(original.guid));
    }

    #[cfg(windows)]
    #[test]
    fn find_plan_rejects_missing_scheme_and_normalizes_case() {
        assert!(find_plan("00000000-1111-2222-3333-444444444444").is_none(), "不存在的方案不应返回");
        let active = active_plan().expect("无法读取当前电源计划");
        let found = find_plan(&active.guid.to_uppercase()).expect("大写 GUID 应能找到");
        assert_eq!(found.guid, active.guid);
        assert!(found.active);
    }

    #[cfg(windows)]
    #[test]
    fn system_plans_expose_localized_names() {
        let plans = list_plans();
        assert!(!plans.is_empty(), "未能枚举到任何电源计划");
        assert!(plans.iter().all(|plan| !plan.name.trim().is_empty()));
        assert!(plans.iter().all(|plan| !plan.name.contains('-') || plan.name.len() > 36), "名称应取自系统而非 GUID");
        assert_eq!(plans.iter().filter(|plan| plan.active).count(), 1, "必须且只有一个方案处于激活状态");
    }
}

