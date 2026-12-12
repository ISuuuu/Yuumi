//! 海克斯推荐窗口的全局显隐热键监听（对照 YuumiX `Windowing/AramHotkeyMonitor.cs`）
//!
//! 基于 `GetAsyncKeyState` 物理按键状态轮询：绕过游戏 RawInput / DirectInput 对 `WM_HOTKEY`
//! 的拦截，在英雄联盟无边框对局中也能稳定「按一下切换显隐」。
//!
//! 监听线程只负责置位「请求切换」标记；真正的窗口开关由主窗在 GPUI 前台任务里消费
//! （[`take_toggle_requested`]），避免后台线程直接触碰窗口实体。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};

use crate::platform;

/// 修饰键位掩码（与 Win32 `RegisterHotKey` 的 `MOD_*` 取值一致）
pub const MOD_ALT: u8 = 0x0001;
pub const MOD_CONTROL: u8 = 0x0002;
pub const MOD_SHIFT: u8 = 0x0004;

/// 默认热键 `Alt+X`（未配置或配置无法解析时使用）
const DEFAULT_MODIFIERS: u8 = MOD_ALT;
const DEFAULT_VIRTUAL_KEY: u32 = 0x58;
/// 默认热键的展示文案
const DEFAULT_HOTKEY_LABEL: &str = "Alt+X";
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(35);

const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;

/// 解析后的热键：修饰键位掩码 + 主键虚拟键码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u8,
    pub virtual_key: u32,
}

impl Hotkey {
    /// 主键按下，且热键要求的修饰键全部处于按下状态
    fn is_held(&self) -> bool {
        platform::is_virtual_key_down(self.virtual_key)
            && (self.modifiers & MOD_ALT == 0 || platform::is_virtual_key_down(VK_MENU))
            && (self.modifiers & MOD_CONTROL == 0 || platform::is_virtual_key_down(VK_CONTROL))
            && (self.modifiers & MOD_SHIFT == 0 || platform::is_virtual_key_down(VK_SHIFT))
    }
}

static HOTKEY: Mutex<Hotkey> = Mutex::new(Hotkey {
    modifiers: DEFAULT_MODIFIERS,
    virtual_key: DEFAULT_VIRTUAL_KEY,
});
/// 当前生效热键的展示文案（用于窗口标题等界面提示）
static HOTKEY_LABEL: Mutex<Option<String>> = Mutex::new(None);
static THREAD_STARTED: Once = Once::new();
static TOGGLE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 解析热键串（如 "Alt+X"、"Ctrl+Shift+F5"、"`"、"Tab"）；无法识别返回 `None`
pub fn parse_hotkey(hotkey: &str) -> Option<Hotkey> {
    let parts: Vec<&str> = hotkey
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (key_token, modifier_tokens) = parts.split_last()?;
    let mut modifiers = 0u8;
    for token in modifier_tokens {
        modifiers |= match token.to_ascii_uppercase().as_str() {
            "ALT" => MOD_ALT,
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "SHIFT" => MOD_SHIFT,
            _ => return None,
        };
    }
    Some(Hotkey {
        modifiers,
        virtual_key: parse_virtual_key(&key_token.to_ascii_uppercase())?,
    })
}

/// 主键虚拟键码：A-Z、0-9、` / ~、F1-F12、Tab
fn parse_virtual_key(token: &str) -> Option<u32> {
    let mut chars = token.chars();
    match (chars.next(), chars.next()) {
        (Some(key @ ('A'..='Z' | '0'..='9')), None) => Some(key as u32),
        (Some('`' | '~'), None) => Some(0xC0),
        _ if token == "TAB" => Some(0x09),
        _ => {
            let function: u32 = token.strip_prefix('F')?.parse().ok()?;
            (1..=12).contains(&function).then_some(0x70 + function - 1)
        }
    }
}

fn default_hotkey() -> Hotkey {
    Hotkey {
        modifiers: DEFAULT_MODIFIERS,
        virtual_key: DEFAULT_VIRTUAL_KEY,
    }
}

/// 解析热键并给出展示文案：无法解析时回落默认热键，文案与实际生效热键保持一致
fn resolve_hotkey(hotkey: &str) -> (Hotkey, &str) {
    let trimmed = hotkey.trim();
    if trimmed.is_empty() {
        return (default_hotkey(), DEFAULT_HOTKEY_LABEL);
    }
    match parse_hotkey(trimmed) {
        Some(parsed) => {
            log::info!("[AramHotkey] 全局显隐热键已启用：{trimmed}");
            (parsed, trimmed)
        }
        None => {
            log::warn!("[AramHotkey] 无法解析热键配置：{trimmed}，回退为 Alt+X");
            (default_hotkey(), DEFAULT_HOTKEY_LABEL)
        }
    }
}

/// 启动监听并应用热键（应用启动时调用一次）；监听线程在进程内常驻
pub fn start(hotkey: &str) {
    update_hotkey(hotkey);
    THREAD_STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new()
            .name("AramHotkey".into())
            .spawn(poll_loop)
        {
            log::error!("[AramHotkey] 热键监听线程启动失败: {e}");
        }
    });
}

/// 更新热键；未配置或无法解析时回落 `Alt+X`
pub fn update_hotkey(hotkey: &str) {
    let (resolved, label) = resolve_hotkey(hotkey);
    if let Ok(mut current) = HOTKEY.lock() {
        *current = resolved;
    }
    if let Ok(mut current) = HOTKEY_LABEL.lock() {
        *current = Some(label.to_string());
    }
}

/// 当前生效热键的展示文案（未配置或无法解析时为 `Alt+X`）
pub fn hotkey_label() -> String {
    HOTKEY_LABEL
        .lock()
        .ok()
        .and_then(|label| label.clone())
        .unwrap_or_else(|| DEFAULT_HOTKEY_LABEL.to_string())
}

/// 取走一次「切换显隐」请求（无待处理请求时返回 false）
pub fn take_toggle_requested() -> bool {
    TOGGLE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// 轮询循环：只在「按下沿」触发一次，按住不放不会连续切换
fn poll_loop() {
    let mut was_pressed = false;
    loop {
        let pressed = HOTKEY
            .lock()
            .map(|hotkey| hotkey.is_held())
            .unwrap_or(false);
        if pressed && !was_pressed {
            TOGGLE_REQUESTED.store(true, Ordering::SeqCst);
        }
        was_pressed = pressed;
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_hotkeys() {
        assert_eq!(
            parse_hotkey("Alt+X"),
            Some(Hotkey {
                modifiers: MOD_ALT,
                virtual_key: 0x58
            })
        );
        assert_eq!(
            parse_hotkey("ctrl+shift+f5"),
            Some(Hotkey {
                modifiers: MOD_CONTROL | MOD_SHIFT,
                virtual_key: 0x74
            })
        );
        assert_eq!(
            parse_hotkey(" Control + H "),
            Some(Hotkey {
                modifiers: MOD_CONTROL,
                virtual_key: 0x48
            })
        );
        assert_eq!(
            parse_hotkey("Alt+Shift+`"),
            Some(Hotkey {
                modifiers: MOD_ALT | MOD_SHIFT,
                virtual_key: 0xC0
            })
        );
        // 「无修饰键」形态：单键即生效
        assert_eq!(
            parse_hotkey("Tab"),
            Some(Hotkey {
                modifiers: 0,
                virtual_key: 0x09
            })
        );
        assert_eq!(
            parse_hotkey("7").map(|hotkey| hotkey.virtual_key),
            Some(0x37)
        );
    }

    #[test]
    fn rejects_unsupported_tokens() {
        for bad in [
            "", "   ", "Alt+", "Win+X", "Alt+Foo", "Alt+F13", "Alt+FX", "Alt+AB",
        ] {
            assert_eq!(parse_hotkey(bad), None, "{bad:?} 应无法解析");
        }
    }
}
