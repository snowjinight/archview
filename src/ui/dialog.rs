//! 模态对话框统一抽象：居中 `egui::Window` 骨架 + 统一按键语义 + 统一按钮行。
//!
//! 覆盖对象（dialogs.rs 各确认/输入/选择窗）：密码输入、「下一个压缩包」
//! 选择、「编码为视频」确认、「删除选中」确认；纯进度窗（编码中 / 评级
//! 同步）复用窗口骨架但不接按键（无按钮）。
//!
//! 统一交互语义（全部对话框一致）：
//! - Enter = 确认（等价点击主按钮，可在对话框内任意位置按）
//! - Esc = 取消（等价点击「取消」）
//! - 按钮行右对齐，主按钮最右（用户 UI 偏好）
//!
//! 与全局快捷键的协作不变量：模态对话框在场时全局快捷键整体让位
//!（[`App::modal_dialog_open`] 门控，nav.rs `handle_shortcuts` 早退）——
//! 事件流不被全局分派消费，Enter 才是确认而非全屏、Esc 是取消而非退
//! 全屏、字母/空格不触发播放键（对话框内 TextEdit 要收字符）。本模块
//! 读键发生在同帧 nav 早退之后，事件原样保留。运行日志窗是停靠面板、
//! config 编辑器键盘语义自成一体（Ctrl+S/Ctrl+/），均不走本抽象的按键
//! 层；编辑器窗口仍计入让位门控（回车/字母在编辑器里是编辑操作）。

use super::App;

/// 一次模态对话框交互的结果：按钮点击与按键任一命中即置位。
/// 调用方按 confirm 优先于 cancel 的顺序处理（两者同帧互斥不保证，
/// confirm 语义优先）
pub(super) struct DialogOutcome {
    /// Enter / 主按钮
    pub(super) confirm: bool,
    /// Esc / 取消按钮
    pub(super) cancel: bool,
}

/// 模态对话框骨架构建器。默认无按钮（纯展示/进度窗，不收 Enter/Esc）；
/// `.confirm()` / `.cancel()` 接入按键与按钮行
pub(super) struct ModalDialog<'a> {
    title: &'a str,
    min_width: f32,
    confirm: Option<&'a str>,
    /// 确认可用性：false = 主按钮置灰、Enter 不触发（如输出路径非法时）
    confirm_enabled: bool,
    cancel: Option<&'a str>,
}

impl<'a> ModalDialog<'a> {
    pub(super) fn new(title: &'a str) -> Self {
        Self {
            title,
            min_width: 320.0,
            confirm: None,
            confirm_enabled: true,
            cancel: None,
        }
    }

    pub(super) fn min_width(mut self, w: f32) -> Self {
        self.min_width = w;
        self
    }

    pub(super) fn confirm(mut self, label: &'a str) -> Self {
        self.confirm = Some(label);
        self
    }

    pub(super) fn confirm_enabled(mut self, on: bool) -> Self {
        self.confirm_enabled = on;
        self
    }

    pub(super) fn cancel(mut self, label: &'a str) -> Self {
        self.cancel = Some(label);
        self
    }

    /// 渲染窗口 + 统一按钮行 + 统一按键层。body 只画内容（消息/输入框/
    /// 列表/进度条），不画按钮行——按钮行由本方法按配置生成
    pub(super) fn show(
        self,
        ctx: &egui::Context,
        body: impl FnOnce(&mut egui::Ui),
    ) -> DialogOutcome {
        let Self {
            title,
            min_width,
            confirm,
            confirm_enabled,
            cancel,
        } = self;
        let (mut click_confirm, mut click_cancel) = (false, false);
        egui::Window::new(title)
            // anchor 视口居中：egui 逻辑坐标下 125%/150% 缩放均保持居中
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_min_width(min_width);
                body(ui);
                if confirm.is_some() || cancel.is_some() {
                    ui.add_space(4.0);
                    // 按钮行右对齐（主按钮在最右）。先包一层 horizontal 限定
                    // 单行高度，否则 right_to_left 会占满剩余区域并把按钮
                    // 垂直居中"悬浮"在框中部
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            // right_to_left：先声明的在右侧——主按钮最右
                            if let Some(label) = confirm {
                                if ui
                                    .add_enabled(confirm_enabled, egui::Button::new(label))
                                    .clicked()
                                {
                                    click_confirm = true;
                                }
                            }
                            if let Some(label) = cancel {
                                if ui.button(label).clicked() {
                                    click_cancel = true;
                                }
                            }
                        });
                    });
                }
            });
        let mut out = DialogOutcome {
            confirm: click_confirm,
            cancel: click_cancel,
        };
        // 统一按键层（模态在场时 nav.handle_shortcuts 已让位早退，事件流
        // 原样保留，这里读得到）。Enter 需无修饰键（与全局全屏键同口径，
        // 防误触）且确认可用；Esc 仅在取消按钮存在时生效（进度窗无按钮
        // 不响应，防误触取消长任务）
        ctx.input(|i| {
            if confirm.is_some()
                && confirm_enabled
                && i.key_pressed(egui::Key::Enter)
                && i.modifiers.is_none()
            {
                out.confirm = true;
            }
            if cancel.is_some() && i.key_pressed(egui::Key::Escape) {
                out.cancel = true;
            }
        });
        out
    }
}

impl App {
    /// 模态对话框在场判定（全局快捷键让位的唯一门控，nav.rs 调用）：
    /// 密码输入 / 下一包选择 / 编码确认 / 删除确认 / config 编辑器。
    /// 进度窗（编码中 / 评级同步）不计入——两者均明示「可继续浏览」，
    /// 全局键照常（回车仍可全屏）；运行日志窗是停靠面板非模态，同不计入
    pub(super) fn modal_dialog_open(&self) -> bool {
        self.pw_prompt.is_some()
            || self.next_archive_prompt.is_some()
            || self.encode_dialog.is_some()
            || self.delete_confirm.is_some()
            || self.config_editor.is_some()
    }
}
