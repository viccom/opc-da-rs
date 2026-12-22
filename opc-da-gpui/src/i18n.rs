//! 多语言（中 / 英）：启动时读取系统 UI 语言，固定本次运行的语言。
//!
//! - `tr(zh, en)` 按当前语言返回对应文案；带参数的文案在调用处用 `format!` 拼接。
//! - 同时把 gpui-kit 内置组件（对话框按钮、输入框菜单等）的 locale 切到 `zh-CN` / `en`。

use std::sync::OnceLock;

/// 界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// 简体中文。
    Zh,
    /// English。
    En,
}

static LANG: OnceLock<Lang> = OnceLock::new();

/// 读取界面语言：`OPC_DA_GPUI_LANG=zh|en` 可覆盖；否则读系统 UI 语言
/// （主语言 ID 为中文 `LANGID & 0x3FF == 0x04` 用中文，其余英文）。
fn detect() -> Lang {
    if let Ok(raw) = std::env::var("OPC_DA_GPUI_LANG") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" => return Lang::Zh,
            "en" | "en-us" | "en_us" => return Lang::En,
            _ => {}
        }
    }
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::GetUserDefaultUILanguage;
        // SAFETY: 无指针参数，只查询当前用户的 UI 语言 ID。
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        if lang_id & 0x03FF == 0x04 {
            Lang::Zh
        } else {
            Lang::En
        }
    }
    #[cfg(not(windows))]
    {
        Lang::En
    }
}

/// 初始化语言（在创建任何视图之前调用一次）。同步 gpui-kit 内置组件的 locale。
pub fn init() {
    let lang = *LANG.get_or_init(detect);
    match lang {
        Lang::Zh => gpui_kit::component::set_locale("zh-CN"),
        Lang::En => gpui_kit::component::set_locale("en"),
    }
}

/// 当前语言。
#[must_use]
pub fn lang() -> Lang {
    *LANG.get().unwrap_or(&Lang::En)
}

/// 是否中文界面。
#[must_use]
pub fn is_zh() -> bool {
    lang() == Lang::Zh
}

/// 按当前语言取文案：`tr("中文", "English")`。
#[must_use]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if is_zh() { zh } else { en }
}
