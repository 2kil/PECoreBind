use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority { Realtime, High, AboveNormal, #[default] Normal, BelowNormal, Idle }
#[cfg(windows)] impl Priority { pub fn class(&self)->windows::Win32::System::Threading::PROCESS_CREATION_FLAGS{use windows::Win32::System::Threading::*;match self{Self::Realtime=>REALTIME_PRIORITY_CLASS,Self::High=>HIGH_PRIORITY_CLASS,Self::AboveNormal=>ABOVE_NORMAL_PRIORITY_CLASS,Self::Normal=>NORMAL_PRIORITY_CLASS,Self::BelowNormal=>BELOW_NORMAL_PRIORITY_CLASS,Self::Idle=>IDLE_PRIORITY_CLASS}} }
#[cfg(test)] mod tests{use super::*;#[test]fn default_normal(){assert_eq!(Priority::default(),Priority::Normal);}}
