//! 应用主题：Fluent 风格的亮 / 暗色语义配色（参考同框架的 Argus 主题设计）。
//!
//! 只用 gpui-kit 的 `Theme::update` 写入语义色 + 组件色：背景分层（window-bg / layer /
//! flyout）、三级文字（ink / ink-2 / ink-3）、单一强调色（accent）、低对比描边、8 px 圆角。
//! 窗口初始化时按系统外观（亮 / 暗）应用一次；后续所有视图只读 `cx.theme()`。

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, WindowAppearance, rgb, rgba};

/// 亮 / 暗色 token 集合（对应 Argus resources/theme.json 的语义色）。
struct Palette {
    window_bg: Hsla,
    ink: Hsla,
    ink_2: Hsla,
    layer: Hsla,
    flyout: Hsla,
    control: Hsla,
    control_hover: Hsla,
    control_checked: Hsla,
    hover: Hsla,
    stroke: Hsla,
    accent: Hsla,
    on_accent: Hsla,
    danger: Hsla,
    on_danger: Hsla,
    success: Hsla,
    selected: Hsla,
    overlay: Hsla,
    scrollbar_thumb: Hsla,
    scrollbar_thumb_hover: Hsla,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            window_bg: rgb(0x0020_2020).into(),
            ink: rgb(0x00f1_f2f6).into(),
            ink_2: rgb(0x00a9_adbb).into(),
            layer: rgba(0xffff_ff0a).into(),
            flyout: rgb(0x0028_2930).into(),
            control: rgba(0xffff_ff12).into(),
            control_hover: rgba(0xffff_ff1c).into(),
            control_checked: rgba(0xffff_ff22).into(),
            hover: rgba(0xffff_ff0c).into(),
            stroke: rgba(0xffff_ff14).into(),
            accent: rgb(0x004c_c2ff).into(),
            on_accent: rgb(0x0000_213b).into(),
            danger: rgb(0x00ff_6a5c).into(),
            on_danger: rgb(0x002a_0400).into(),
            success: rgb(0x004f_d18b).into(),
            selected: rgba(0x4cc2_ff26).into(),
            overlay: rgba(0x0000_0073).into(),
            scrollbar_thumb: rgba(0xffff_ff33).into(),
            scrollbar_thumb_hover: rgba(0xffff_ff57).into(),
        }
    } else {
        Palette {
            window_bg: rgb(0x00f3_f3f3).into(),
            ink: rgb(0x001b_1c22).into(),
            ink_2: rgb(0x005b_5f6d).into(),
            layer: rgb(0x00ff_ffff).into(),
            flyout: rgb(0x00fa_fafc).into(),
            control: rgb(0x00ff_ffff).into(),
            control_hover: rgb(0x00fa_fafa).into(),
            control_checked: rgb(0x00ff_ffff).into(),
            hover: rgba(0x0000_000a).into(),
            stroke: rgba(0x0000_0014).into(),
            accent: rgb(0x0000_67c0).into(),
            on_accent: rgb(0x00ff_ffff).into(),
            danger: rgb(0x00c4_2b1c).into(),
            on_danger: rgb(0x00ff_ffff).into(),
            success: rgb(0x000f_7b0f).into(),
            selected: rgba(0x0067_c026).into(),
            overlay: rgba(0x0000_0047).into(),
            scrollbar_thumb: rgba(0x0000_0038).into(),
            scrollbar_thumb_hover: rgba(0x0000_0061).into(),
        }
    }
}

/// 按当前窗口外观（亮 / 暗）应用应用级主题。在 `gpui_kit::init(cx)` 之后、创建窗口视图之前调用。
pub fn apply(cx: &mut App) {
    let mode = match cx.window_appearance() {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
        _ => ThemeMode::Light,
    };
    apply_mode(mode, cx);
}

/// 应用指定模式的主题。
pub fn apply_mode(mode: ThemeMode, cx: &mut App) {
    let p = palette(mode.is_dark());
    // 先切模式：`Theme::change` 会载入该模式的默认主题（闭包后 `apply_config`）。
    // 之后再只覆盖调色板、**不修改 `theme.mode`**，否则 `Theme::edit` 会再次
    // `apply_config`，把这里设置的颜色 / 字体 / 圆角全部冲掉（深色系统上尤其明显）。
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        // 字体：与 Argus 一致的 Windows 11 字体栈；缺字体时 GPUI 回落到默认。
        theme.font_family = "Segoe UI".into();
        theme.mono_font_family = "Consolas".into();
        theme.font_size = gpui_kit::px(16.);
        theme.radius = gpui_kit::px(4.);
        theme.radius_lg = gpui_kit::px(8.);

        // 语义 token（新组件读这里）。
        let mut tokens = theme.semantic_tokens();
        tokens.colors.background = p.window_bg;
        tokens.colors.foreground = p.ink;
        tokens.colors.surface = p.flyout;
        tokens.colors.surface_foreground = p.ink;
        tokens.colors.primary = p.accent;
        tokens.colors.primary_foreground = p.on_accent;
        tokens.colors.secondary = p.control;
        tokens.colors.secondary_foreground = p.ink;
        tokens.colors.muted = p.layer;
        tokens.colors.muted_foreground = p.ink_2;
        tokens.colors.accent = p.hover;
        tokens.colors.accent_foreground = p.ink;
        tokens.colors.destructive = p.danger;
        tokens.colors.destructive_foreground = p.on_danger;
        tokens.colors.border = p.stroke;
        tokens.colors.input = p.control;
        tokens.colors.ring = p.accent;
        tokens.colors.selection = p.selected;
        tokens.radius.sm = gpui_kit::px(4.);
        tokens.radius.md = gpui_kit::px(6.);
        tokens.radius.lg = gpui_kit::px(8.);
        tokens.typography.md.size = gpui_kit::px(16.);
        theme.apply_semantic_tokens(&tokens);

        // 组件色（gpui-component 组件读这里）。
        let c = &mut theme.colors;
        c.background = p.window_bg;
        c.foreground = p.ink;
        c.border = p.stroke;
        c.input = p.control;
        c.muted = p.layer;
        c.muted_foreground = p.ink_2;
        c.accent = p.hover;
        c.accent_foreground = p.ink;
        c.primary = p.accent;
        c.primary_hover = p.accent;
        c.primary_active = p.accent;
        c.primary_foreground = p.on_accent;
        c.secondary = p.control;
        c.secondary_hover = p.control_hover;
        c.secondary_active = p.control_checked;
        c.secondary_foreground = p.ink;
        c.danger = p.danger;
        c.danger_hover = p.danger;
        c.danger_active = p.danger;
        c.danger_foreground = p.on_danger;
        c.success = p.success;
        c.group_box = p.layer;
        c.group_box_foreground = p.ink;
        c.popover = p.flyout;
        c.popover_foreground = p.ink;
        c.list = p.layer;
        c.list_hover = p.hover;
        c.list_active = p.selected;
        c.list_active_border = p.accent;
        c.table = p.layer;
        c.table_head = p.layer;
        c.table_head_foreground = p.ink_2;
        c.table_hover = p.hover;
        c.table_active = p.selected;
        c.table_active_border = p.accent;
        c.table_even = p.layer;
        c.table_row_border = p.stroke;
        c.sidebar = p.window_bg;
        c.sidebar_foreground = p.ink;
        c.sidebar_border = p.stroke;
        c.sidebar_accent = p.hover;
        c.sidebar_accent_foreground = p.ink;
        c.sidebar_primary = p.accent;
        c.sidebar_primary_foreground = p.on_accent;
        c.status_bar = p.window_bg;
        c.status_bar_border = p.stroke;
        c.overlay = p.overlay;
        c.ring = p.accent;
        c.selection = p.selected;
        c.scrollbar = p.window_bg;
        c.scrollbar_thumb = p.scrollbar_thumb;
        c.scrollbar_thumb_hover = p.scrollbar_thumb_hover;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use gpui_kit::component::ActiveTheme as _;

    #[gpui_kit::test]
    #[allow(clippy::needless_pass_by_ref_mut)] // gpui test 约定用 &mut TestAppContext
    fn dark_mode_keeps_custom_palette(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(|cx| apply_mode(ThemeMode::Dark, cx));

        cx.read(|cx| {
            let theme = cx.theme();
            let p = palette(true);
            assert_eq!(theme.mode, ThemeMode::Dark);
            assert_eq!(
                theme.colors.background, p.window_bg,
                "Theme::change must not let the default dark theme overwrite our palette"
            );
            assert_eq!(theme.colors.primary, p.accent);
            assert_eq!(theme.font_size, gpui_kit::px(16.));
        });
    }
}
