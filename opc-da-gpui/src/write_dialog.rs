//! 写值对话框：输入新值 → [`parse_write_value`] → `write_tag_value`，结果经回调交宿主展示。

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Focusable as _, ParentElement as _, Styled as _, Window, div, px,
};
use opc_da_client::{OpcValue, WriteResult};

use crate::i18n::tr;
use crate::opc::OpcService;
use crate::runtime::run_opc;

/// 把输入文本解析为 [`OpcValue`]：`true`/`false` → Bool；整数 → Int（超 i32 → Float）；
/// 浮点 → Float；其它非空文本 → String；空文本 → `None`。
#[must_use]
#[allow(clippy::cast_precision_loss)] // 超 i32 的整数回退为 Float；i64→f64 精度损失可接受（OPC Float）
pub fn parse_write_value(text: &str) -> Option<OpcValue> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("true") {
        return Some(OpcValue::Bool(true));
    }
    if t.eq_ignore_ascii_case("false") {
        return Some(OpcValue::Bool(false));
    }
    if let Ok(i) = t.parse::<i64>() {
        return Some(match i32::try_from(i) {
            Ok(v) => OpcValue::Int(v),
            Err(_) => OpcValue::Float(i as f64),
        });
    }
    if let Ok(f) = t.parse::<f64>() {
        return Some(OpcValue::Float(f));
    }
    Some(OpcValue::String(t.to_string()))
}

/// 打开写值对话框。完成后在宿主回调里拿到 [`WriteResult`]（失败也会给出带 error 的结果）。
pub fn open_write_dialog(
    service: Arc<OpcService>,
    prog_id: String,
    tag_id: String,
    current_value: String,
    window: &mut Window,
    cx: &mut App,
    on_done: impl Fn(WriteResult, &mut App) + 'static,
) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(current_value));
    let on_done = Arc::new(on_done);
    let focus_once = std::cell::Cell::new(true);
    let input_for_focus = input.clone();

    window.open_dialog(cx, move |dialog, window, cx| {
        if focus_once.replace(false) {
            input_for_focus.focus_handle(cx).focus(window, cx);
        }
        // 对话框 builder 会被再次调用（层重建），这里每次都克隆一份给内部闭包持有。
        let input_for_body = input.clone();
        let input_for_write = input.clone();
        let service = Arc::clone(&service);
        let prog_id = prog_id.clone();
        let tag_id = tag_id.clone();
        let on_done = Arc::clone(&on_done);
        dialog
            .title(format!("{} {tag_id}", tr("写入", "Write to")))
            .w(px(440.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(
                                "新值：true / false、整数、浮点或文本；留空取消。",
                                "New value: true / false, integer, float or text. Empty = cancel.",
                            )),
                    )
                    .child(Input::new(&input_for_body)),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("write-cancel")
                            .label(tr("取消", "Cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("write-ok")
                            .primary()
                            .label(tr("写入", "Write"))
                            .on_click(move |_, window, cx| {
                                let text = input_for_write.read(cx).value().to_string();
                                // 先解析再关闭：空输入时保持对话框打开，避免静默取消。
                                let Some(value) = parse_write_value(&text) else {
                                    return;
                                };
                                window.close_dialog(cx);
                                // on_click 闭包是 `Fn`：先克隆出本次调用的局部变量，再交给
                                // `AsyncFnOnce` 的 spawn 闭包，避免从 Fn 闭包里 move 出捕获值。
                                let service = Arc::clone(&service);
                                let prog_id = prog_id.clone();
                                let tag_id = tag_id.clone();
                                let on_done = Arc::clone(&on_done);
                                cx.spawn(async move |cx| {
                                    let tag_for_write = tag_id.clone();
                                    let result = run_opc(async move {
                                        service
                                            .write_tag_value(&prog_id, &tag_for_write, value)
                                            .await
                                    })
                                    .await;
                                    let outcome = result.unwrap_or_else(|e| WriteResult {
                                        tag_id: tag_id.clone(),
                                        success: false,
                                        error: Some(e.to_string()),
                                    });
                                    cx.update(|cx| on_done(outcome, cx));
                                })
                                .detach();
                            }),
                    ),
            )
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bool_int_float_and_text() {
        // bool 大小写不敏感：OPC 客户端用户常写 True / FALSE。
        assert_eq!(parse_write_value(" true "), Some(OpcValue::Bool(true)));
        assert_eq!(parse_write_value("True"), Some(OpcValue::Bool(true)));
        assert_eq!(parse_write_value("FALSE"), Some(OpcValue::Bool(false)));
        assert_eq!(parse_write_value("False"), Some(OpcValue::Bool(false)));
        assert_eq!(parse_write_value("42"), Some(OpcValue::Int(42)));
        assert_eq!(parse_write_value("-7"), Some(OpcValue::Int(-7)));
        assert_eq!(parse_write_value("3.5"), Some(OpcValue::Float(3.5)));
        assert_eq!(parse_write_value("1e3"), Some(OpcValue::Float(1000.0)));
        assert_eq!(
            parse_write_value("hello"),
            Some(OpcValue::String("hello".into()))
        );
        assert_eq!(parse_write_value("   "), None);
        assert_eq!(parse_write_value(""), None);
    }

    #[test]
    fn integers_beyond_i32_fall_back_to_float() {
        assert_eq!(
            parse_write_value("3000000000"),
            Some(OpcValue::Float(3_000_000_000.0))
        );
        assert_eq!(
            parse_write_value("-3000000000"),
            Some(OpcValue::Float(-3_000_000_000.0))
        );
    }
}
