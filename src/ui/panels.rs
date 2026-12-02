//! 各面板绘制：顶栏（菜单/标签页/搜索/提示）、左侧文件列表（虚拟化）、中央媒体区（mpv 纹理 blit/解压进度覆盖层）、底部控制栏与进度条。

use super::*;
use crate::rawdec;
use crate::vfs::ExtractPhase;
use egui::AtomExt;

/// 进度条/播放头主题色
/// 主题强调色（进度条/播放头共用）
const ACCENT: egui::Color32 = egui::Color32::from_rgb(64, 156, 255);

/// 主题感知琥珀（dark 亮琥珀 / light 深琥珀）：hover 气泡目录段与
/// 列表选中标志 S 共用——同色相的视觉语言（文件夹联想/选中定位）
const AMBER_DARK: egui::Color32 = egui::Color32::from_rgb(224, 172, 76);
const AMBER_LIGHT: egui::Color32 = egui::Color32::from_rgb(146, 102, 12);

/// BT.601 RGB→YUV（0~255，U/V +128 偏移），像素探针信息显示用；
/// 亮度定义与直方图/imgview 增强链的 Y 同一系数
fn yuv_from_rgb(rgb: [u8; 3]) -> (i32, i32, i32) {
    let (r, g, b) = (i32::from(rgb[0]), i32::from(rgb[1]), i32::from(rgb[2]));
    let y = (r * 299 + g * 587 + b * 114) / 1000;
    let u = (-169 * r - 331 * g + 500 * b) / 1000 + 128;
    let v = (500 * r - 419 * g - 81 * b) / 1000 + 128;
    (y, u, v)
}

// ---- 帧呈现节奏探针（常驻诊断，debug 级默认静默） ----
// PaintCallback 闭包每帧重建，跨帧状态放 thread_local（回调恒在 UI/GL 线程）。
// 每 5s 汇总：绘制次数与间隔 avg/max、>25ms 长帧归因（render 侧/UI 侧）、
// mpv 换帧数、render 单次最重耗时。诊断时开启（二选一）：
//   RUST_LOG 环境变量：$env:RUST_LOG="info,archview::ui::panels=debug"
//   config.toml：log_level = "info,archview::ui::panels=debug"
// 判读：
//   avg≈16.7ms 且 gaps=0  → 连续重绘成立，卡顿在呈现之外（如刷新率不整除 fps）
//   avg 正常但 gaps 多（ui侧）→ UI 偶发长帧（debug 构建/布局/OS 调度底噪，~2 个/5s 属正常）
//   gaps 多（render侧）   → render 撞 mpv core 锁（属性轮询未短路）；
//                           首帧 1~2 个 70~90ms = 首帧 GLSL 编译（进程生命周期一次，可接受）
//   avg≈100ms             → video_live 条件未生效（回落慢节拍）
//   render最重 > 30ms     → BLOCK_FOR_TARGET_TIME=0 未生效（仍在阻塞）
#[derive(Default)]
struct Cadence {
    last: Option<std::time::Instant>,
    log_mark: Option<std::time::Instant>,
    n: u32,
    sum_ms: f64,
    max_ms: f64,
    /// >25ms 长帧且该帧 render>10ms：mpv render 侧（core 锁竞争或 GL 首编译）
    gaps_render: u32,
    /// >25ms 长帧且 render 正常：egui 布局/驱动 swap/OS 调度侧
    gaps_ui: u32,
    new_frames: u32,
    render_ms_max: f64,
}
thread_local! {
    static CAD: std::cell::RefCell<Cadence> = std::cell::RefCell::new(Cadence::default());
}

impl App {
    // ---- 各面板 ----

    pub(super) fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            // ---- 「文件」菜单：打开文件（压缩包/ISO/媒体文件）/ 打开目录 ----
            // rfd 对话框阻塞 UI 线程，动作在菜单闭包外执行（闭包内只置标志）
            let mut open_file = false;
            let mut open_dir = false;
            ui.menu_button("文件", |ui| {
                let b = ui.button("打开…");
                if b.clicked() {
                    open_file = true;
                    ui.close();
                }
                b.on_hover_text("压缩包（zip/7z/rar，漫画书 cbz/cbr 同支持）/ ISO 镜像 / 视频或图片文件（媒体文件 → 打开其所在目录集合并跳转播放）");
                if ui.button("打开目录…").clicked() {
                    open_dir = true;
                    ui.close();
                }
            });
            if open_file {
                self.open_dialog();
            }
            if open_dir {
                self.open_dir_dialog();
            }
            // ---- 「缓存」菜单：打开缓存目录 / 清理缓存 ----
            let mut open_cache = false;
            let mut clean_cache = false;
            ui.menu_button("缓存", |ui| {
                if ui.button("打开缓存目录").clicked() {
                    open_cache = true;
                    ui.close();
                }
                if ui.button("清理缓存").clicked() {
                    clean_cache = true;
                    ui.close();
                }
            });
            if open_cache {
                // 打开缓存目录（系统文件管理器；缓存目录本身不存在则先创建）
                let dir = cache::cache_dir(&self.cfg);
                let _ = std::fs::create_dir_all(&dir);
                // explorer 打开目录不占用等待（spawn 后立刻返回）
                if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
                    self.set_notice(format!("打开缓存目录失败: {e}"));
                }
            }
            if clean_cache {
                let freed = cache::clean_all(&cache::cache_dir(&self.cfg));
                // 缓存文件已全部删除：当前包命中位图同步清零，防命中判定
                // 指向已删文件（其余包的位图随各自 ArchiveState 存活）
                if let Some(a) = self.archive.as_mut() {
                    a.cached.fill(false);
                }
                self.set_notice(format!("已清理缓存 {:.1} MB", freed as f64 / 1048576.0));
                tracing::info!("手动清理缓存: {:.1} MB", freed as f64 / 1048576.0);
            }
            // ---- 「配置」菜单：内嵌编辑 / 外部编辑器打开 / 热重载 / 重开当前项 ----
            let mut edit_config = false;
            let mut open_config = false;
            let mut reload_config = false;
            let mut reopen_current = false;
            ui.menu_button("配置", |ui| {
                let edit = ui.button("编辑 config.toml");
                if edit.clicked() {
                    edit_config = true;
                    ui.close();
                }
                edit.on_hover_text("内嵌编辑器：# 注释灰色，Ctrl+C/V/A/Z 可用，保存即热生效");
                if ui.button("打开 config 目录").clicked() {
                    open_config = true;
                    ui.close();
                }
                let reload = ui.button("重载配置");
                if reload.clicked() {
                    reload_config = true;
                    ui.close();
                }
                reload.on_hover_text(
                    "重读 config.toml，按变更项的最高级别生效：\n\
                     即时项直接生效；播放器参数自动重播当前项；\n\
                     密码/码页/缓存目录/收集深度对下次打开生效；\n\
                     mpv dll 路径需重启",
                );
                let reopen = ui.add_enabled(
                    self.archive.is_some(),
                    egui::Button::new("重开当前媒体源"),
                );
                if reopen.clicked() {
                    reopen_current = true;
                    ui.close();
                }
                reopen.on_hover_text(
                    "按当前配置重开当前媒体源（单文件/压缩包/ISO/目录）并恢复播放条目：\n\
                     「下次打开」级配置（密码/码页/缓存目录/收集深度）立即生效；\n\
                     待写入评级会先自动落盘（与退出保存同链路）",
                );
            });
            if edit_config {
                self.config_editor = Some(config_editor::ConfigEditor::load());
            }
            if open_config {
                self.open_config_dir();
            }
            if reload_config {
                self.reload_config();
            }
            if reopen_current {
                self.reopen_current();
            }
            // 快捷键帮助（弹出面板，不占常驻空间；egui 0.36 用 from_toggle_button_response 自管开关）
            let help_btn = ui.button("快捷键 ?");
            egui::Popup::from_toggle_button_response(&help_btn).show(|ui| {
                ui.set_min_width(280.0);
                ui.strong("快捷键");
                ui.separator();
                // 分四组：通用在前，视频 / 图片 / 对比模式各成一块。
                // 文案面向最终用户：只说操作和结果，不暴露内部术语
                // （主栏 / 滑动域 / 帧游标 / mpv 等一律不出现）
                let groups: &[(&str, &[(&str, &str)])] = &[
                    (
                        "通用",
                        &[
                            ("PgUp / PgDn", "上一个 / 下一个（对比时整组一起翻）"),
                            ("鼠标滚轮（预览窗口内）", "上一个 / 下一个"),
                            ("N", "打开下一个压缩包"),
                            ("回车", "全屏 / 退出全屏"),
                            ("Esc", "退出全屏"),
                            ("W / S", "显示对比度 ×1.25 / ×0.8（当前文件记忆）"),
                        ],
                    ),
                    (
                        "视频",
                        &[
                            ("← / →", "快退 / 快进 5 秒"),
                            ("← / →（暂停时）", "上一帧 / 下一帧"),
                            ("↑ / ↓", "音量加大 / 减小"),
                            ("M", "静音 / 取消静音"),
                            ("L", "播放模式：播完即停 → 自动连播 → 单个循环"),
                        ],
                    ),
                    (
                        "图片",
                        &[
                            ("← / →", "上一张 / 下一张"),
                            ("滚轮", "图片非适应窗口模式时以鼠标位置为中心缩放"),
                            ("Ctrl + 滚轮", "以鼠标位置为中心缩放"),
                            ("+ / - / ↑ / ↓", "放大 / 缩小"),
                            ("Ctrl + H", "直方图 开 / 关"),
                            ("Alt + 左键", "取点查看像素值"),
                            ("0", "按原始尺寸显示"),
                            ("Home", "适应窗口"),
                            ("鼠标拖拽", "移动放大的图片"),
                            ("双击图片", "切换 100%显示 / 适应窗口模式"),
                            ("R", "顺时针旋转 90°"),
                            ("1 ~ 5", "图片评级（星级）"),
                            ("Q", "清除评级"),
                            ("space", "幻灯片播放")
                        ],
                    ),
                    (
                        // 键位与图片模式大面积同构（↑↓/+/−/Home/滚轮/拖拽
                        // 同义），只列差异——避免帮助面板越长越没人看；
                        // PgUp/PgDn 是通用键，见通用组
                        "对比模式（其余按键同图片模式）",
                        &[
                            ("C", "以当前所选图片开始分栏对比"),
                            ("单击某一栏", "设置为主栏"),
                            ("← / →", "多帧raw帧步进"),
                            ("0", "主栏按原始尺寸显示"),
                            ("双击任意一栏", "全栏适应窗口"),
                            ("1 ~ 5 / Q", "主栏评级 / 清除主栏评级"),
                            ("Z / X", "减少 / 增加对比栏位"),
                            ("Esc", "退出分栏对比模式"),
                        ],
                    ),
                ];
                // 分组配色：通用原色，视频金黄，图片亮蓝（蓝取应用
                // 现有 ACCENT，黄与对话框提示同款），对比琥珀（主栏同款）
                const HELP_YELLOW: egui::Color32 = egui::Color32::from_rgb(232, 178, 72);
                const HELP_BLUE: egui::Color32 = egui::Color32::from_rgb(64, 156, 255);
                let help_amber = if ui.visuals().dark_mode {
                    AMBER_DARK
                } else {
                    AMBER_LIGHT
                };
                let colors = [None, Some(HELP_YELLOW), Some(HELP_BLUE), Some(help_amber)];
                // 单一 Grid 渲染四组：列宽全表统一（键列 = 全部组里
                // 最宽的键），各组描述垂直对齐；组间用空行分隔
                egui::Grid::new("help_grid")
                    .num_columns(2)
                    .spacing([8.0, 2.0])
                    .show(ui, |ui| {
                        for (gi, (title, rows)) in groups.iter().enumerate() {
                            let color = colors[gi];
                            if gi > 0 {
                                // 组间空行分隔（两格都占，保持列数）
                                ui.label("");
                                ui.label("");
                                ui.end_row();
                            }
                            // 组标题：专属组着色，通用保持默认
                            let mut t = egui::RichText::new(*title).strong();
                            if let Some(c) = color {
                                t = t.color(c);
                            }
                            ui.label(t);
                            ui.label("");
                            ui.end_row();
                            for (k, v) in rows.iter().copied() {
                                let mut key = egui::RichText::new(k).strong();
                                let mut val = egui::RichText::new(v);
                                if let Some(c) = color {
                                    key = key.color(c);
                                    val = val.color(c);
                                }
                                ui.label(key);
                                ui.label(val);
                                ui.end_row();
                            }
                        }
                    });
            });
            // 关于（偶发信息入口，与「快捷键」相邻）：下拉面板（与快捷键 ?
            // 同款 Popup，再点按钮或点外部自动收起）——名称/版本/作者/版权行
            let about_btn = ui.button("关于");
            egui::Popup::from_toggle_button_response(&about_btn).show(|ui| {
                ui.set_min_width(240.0);
                let lines = dialogs::about_lines();
                // 信息层级：应用名加粗 > 版本/作者正常 > 版权行弱化
                ui.strong(&lines[0]);
                ui.label(&lines[1]);
                ui.label(&lines[2]);
                ui.add_space(6.0);
                ui.weak(&lines[3]);
            });
            // 消息单槽覆盖（无超时）：绿色提示任意鼠标点击即清（用户看过
            // 了，见 update 帧首 clear_notice_on_click）；红色错误代表操作
            // 失败，仅被新消息或成功播放新内容覆盖（play/play_image/
            // load_extracted/切换内容源）
            // 编码完成绿条整条可点：点击=打开输出所在目录（§15.5）。
            // clone 文本先释放借用——点击回调里还要 take 伴随字段并消条
            if let Some(n) = self.notice.clone() {
                let clickable = self.encode_done_dir.is_some();
                // 顶栏单行钉死：truncate 只限宽度，管不住显式换行（永远强制
                // 换行，撑高面板推走预览区）——先把换行折叠掉：\r 先剥
                // （\r\n 是两字符，egui 不视 \r 为换行会残留乱字形），\n 再
                // 换空格；超宽时截断到右缘，全文由 elided 自动悬停气泡展示
                // （Label 自带，勿再手动 on_hover_text——会出现第二个气泡）
                let n = n.replace('\r', "").replace('\n', " ");
                let lbl =
                    egui::Label::new(egui::RichText::new(&n).color(egui::Color32::LIGHT_GREEN))
                        .truncate()
                        .sense(if clickable {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        });
                let resp = ui.add(lbl);
                if clickable {
                    resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() {
                        if let Some(dir) = self.encode_done_dir.take() {
                            let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                        }
                        self.notice = None;
                    }
                }
            }
            if let Some(e) = &self.error {
                // 单行钉死（同 notice）：显式换行撑高顶栏，先折叠（剥 \r、\n
                // 换空格）；超宽截断后全文由 elided 自动悬停气泡展示（勿手动
                // 加第二个）
                let one_line = e.replace('\r', "").replace('\n', " ");
                ui.add(
                    egui::Label::new(egui::RichText::new(&one_line).color(egui::Color32::RED))
                        .truncate()
                        .selectable(false),
                );
            }
            let buffering = self.player.as_ref().map(|p| p.buffering()).unwrap_or(false);
            if buffering {
                // 主题感知的警示色：浅色主题下 YELLOW 不可读
                ui.colored_label(ui.visuals().warn_fg_color, "Buffering…");
            }
            // 解压/打开的详细进度不放顶栏：一行放不下长文件名（曾被截断），
            // 改在媒体区居中显示（见 video_area，超过宽限期还会隐藏视频窗口）。
            // 这里只留一个短标记（无长文本不会截断），且常显——keep 回看上游
            // 缓存、等待新文件等所有场景下后台剩余量都可见；与媒体区覆盖层
            // 信息重复无妨，视频正被观看绝不能遮挡
            // 打开中短标记（与解压标记同理常显）：边看图/视频边开新包时，
            // 媒体区居中文案会被画面纹理/PaintCallback 盖住——顶栏槽位恒
            // 可见（ISO/目录打开全程 + 排序进度均在）。长包名截断，全文
            // 悬停气泡
            if let Some(j) = &self.open_job {
                let name = j
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let text = match &self.open_progress {
                    Some((Some(f), stage)) => format!(
                        "{stage} {:.0}% — {name}…",
                        (f.clamp(0.0, 1.0) * 100.0).round()
                    ),
                    Some((None, stage)) => format!("{stage} — {name}…"),
                    None => format!("正在打开 {name}…"),
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text).color(ui.visuals().weak_text_color()),
                    )
                    .truncate()
                    .selectable(false),
                );
            }
            if let Some(j) = &self.extract {
                // 批完成驻留（idle）：会话活着但没有在解的批——不显示"进行
                // 中"标记，否则批解完后顶栏永远挂着"剩余 0 项"
                if j.idle {
                    // 驻留提示：保留一行弱标记说明会话在（顺序翻页零成本续解）
                    ui.colored_label(ui.visuals().weak_text_color(), "解压会话驻留中");
                } else {
                    let left = j.pending.len();
                    // 续解标志（解码线程每轮规划置 false/唤醒续解臂置 true）：
                    // 与媒体区覆盖层标题同口径，区分两种推进方式
                    let resume = self
                        .archive
                        .as_ref()
                        .and_then(|a| a.session.lock().ok().map(|st| st.resume))
                        .unwrap_or(false);
                    ui.colored_label(
                        ui.visuals().weak_text_color(),
                        if resume {
                            format!("续解中…（剩余 {left} 项）")
                        } else {
                            format!("后台解压中…（剩余 {left} 项）")
                        },
                    );
                    // 当前活动段 mini bar：固定槽位 140×6 + 2 字段名前缀。
                    // 解压五段顺序推进（跳前置→上游预取→目标→下游），只画
                    // Downstream 会在跳前置/上游预取阶段长时间停 0——用户误以
                    // 为卡死。选段规则：
                    //   ① 倒序找第一个 cur>0 且 t>0 的段（后段开工说明前段
                    //      完成；cur>0 保证"真在动"，多段交替上报时不会来回
                    //      闪跳——骨架一次性把全部段标 (0,t)，仅凭 t>0 分不出
                    //      谁在动）
                    //   ② 全部段 cur=0（目标刚开工：前段走完、目标段字节还没
                    //      攒到 4MB 节流边界）→ 取最近上报段 active_phase，
                    //      t>0 即画（**允许 cur=0**：这正是"刚点了 1GB 视频"
                    //      的窗口，用户需要看到条已出现、标签已是"目标"，
                    //      而不是 spinner 让人以为卡在定位）
                    //   ③ 无比值可画时兜底显最近上报段名 + spinner（见下）
                    // hover 显精确字节进度
                    const PHASE_LABELS: [&str; ExtractPhase::COUNT] =
                        ["定位", "跳过", "上游", "目标", "下游"];
                    let mut active = None;
                    for p in (0..ExtractPhase::COUNT).rev() {
                        if j.phases[p].0 > 0 && j.phases[p].1 > 0 {
                            active = Some(p);
                            break;
                        }
                    }
                    if active.is_none() {
                        active = j.active_phase.map(|p| p as usize).filter(|&p| j.phases[p].1 > 0);
                    }
                    if let Some(p) = active {
                        let (c, t) = j.phases[p];
                        ui.monospace(
                            egui::RichText::new(PHASE_LABELS[p])
                                .small()
                                .color(ui.visuals().weak_text_color()),
                        );
                        let bar = ui.add(
                            egui::ProgressBar::new((c as f32 / t as f32).clamp(0.0, 1.0))
                                .desired_width(140.0)
                                .desired_height(6.0),
                        );
                        bar.on_hover_text(format!(
                            "{}阶段：{:.1} / {:.1} MB",
                            PHASE_LABELS[p],
                            c as f64 / 1048576.0,
                            t as f64 / 1048576.0
                        ));
                    } else if let Some(p) = j.active_phase {
                        // 无比值期（定位 Locate(0,0)、段骨架 (0,total)、真暂停
                        // 唤醒续解段游标清零后 (cur,0)）画不了比值条——曾整段
                        // 留白，实测被用户误读为"卡在定位"。兜底显最近上报段名
                        // + spinner 活动指示（进度覆盖语义，最近段即当前段）
                        ui.monospace(
                            egui::RichText::new(PHASE_LABELS[p as usize])
                                .small()
                                .color(ui.visuals().weak_text_color()),
                        );
                        ui.add(egui::Spinner::new().size(10.0))
                            .on_hover_text("该阶段暂无定比信息（定位/骨架/唤醒续解），转动 = 后台解压在推进");
                    }
                }
            }
            // 评级按需探测扫描中（提交/完成计数差 >0，含在途读——队列深度
            // 漏算已出队在读的段）：顶栏短标记 + 百分比。基数 = 提交计数；
            // 归零即消失。仅扫描期每帧 O(1) 计数比较，平时零开销
            if self.rating_submitted > self.rating_done
            {
                let pct = self.rating_done * 100 / self.rating_submitted;
                ui.colored_label(
                    ui.visuals().weak_text_color(),
                    format!("评级扫描中… {pct}%"),
                );
            }
            // 跳至解压锚点的唯一入口（原列表底部/媒体区左下角悬浮按钮合并
            // 至此——两处悬浮跟随滚动或遮画面，顶栏槽位恒定可见且与解压
            // 进度标记同位，动线自然）：锚点落地即可点（无需等整批解完），
            // 提醒已消费/回看期间仍可随时跳回。文案按提醒挂起与否分流，
            // 快捷键 B
            if let Some(f) = self.last_focus {
                if self.playing != Some(f) {
                    let name = self
                        .archive
                        .as_ref()
                        .map(|a| a.entries[f].name.clone())
                        .unwrap_or_default();
                    // 按钮只显感知序号（当前标签页 list_rows 位置+1，与顶栏
                    // [n/total] 同源）——万级条目长名会挤爆顶栏；完整文件名
                    // 在 hover 提示。目标不在当前标签页（被过滤/切页）时不带
                    // 序号。统一带"跳至解压处"字样保证可辨识
                    let pos = self
                        .list_rows
                        .iter()
                        .position(|r| r.idx == f)
                        .map(|p| p + 1);
                    let label = match pos {
                        Some(n) => format!("跳至解压处 [{n}]"),
                        None => "跳至解压处".to_owned(),
                    };
                    let hover = if self.extract_ready {
                        format!("{name}｜当前锚点已解压完成，点击观看（快捷键 B）")
                    } else {
                        format!(
                            "{name}｜已解压则立即播放，未完成则跳回等待（快捷键 B）"
                        )
                    };
                    let btn = ui.button(label);
                    if btn.clicked() {
                        self.play(f);
                    }
                    btn.on_hover_text(hover);
                }
            }
        });
    }

    /// 「配置 → 打开 config 目录」：资源管理器打开 config.toml 所在目录。
    /// spawn 失败回退：资源管理器定位并选中 config 文件
    pub(super) fn open_config_dir(&mut self) {
        let path = Config::config_path();
        let dir = path
            .parent()
            .filter(|p| p.exists())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| path.clone());
        if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
            let sel = format!("/select,{}", path.display());
            if std::process::Command::new("explorer")
                .arg(sel)
                .spawn()
                .is_err()
            {
                self.set_notice(format!("打开配置目录失败: {e}"));
            }
        }
    }

    /// 「配置 → 重载配置」：重读 config.toml，按 diff 取最高级别执行动作阶梯
    /// （Config::reload_diff，分级见 config.rs ReloadLevel）：
    /// - Immediate（恒做）：使用点现读项 + 组件热更（codepage 全局量/字体链/
    ///   图片 LRU 容量/IO 线程/log_level 热换 sort_files 兜底补排序在
    ///   rebuild_view 内失配自愈）
    /// - NextPlayback：hit 且播放中 → 自动重播当前项（对比态 compare_replay）；
    ///   未播放仅销毁播放器，下次播放按新配置重建
    /// - NextOpen：不自动重开——对下次打开生效，提示可用「配置 → 重开当前
    ///   媒体源」立即应用（passwords/codepage/cache.dir/file_open_depth）
    /// - Restart：cache.dll_dir 变化仅顶栏提示重启（libmpv LoadLibrary 一次）
    /// 解析失败保留旧配置继续运行（编辑出错不必杀进程），错误显示在顶栏
    pub(super) fn reload_config(&mut self) {
        let new_cfg = match Config::load_or_create() {
            Ok(c) => c,
            Err(e) => {
                self.set_err(format!("重载配置失败（保留旧配置）: {e}"));
                return;
            }
        };
        // 先 diff 再替换：分级动作依据旧→新的字段级变化
        let d = self.cfg.reload_diff(&new_cfg);
        // 全局 codepage：zip 老包文件名解码 + 密码候选编码
        crate::vfs::set_codepage(&new_cfg.codepage);
        // 字体链（ui.font_path 变化）：重装
        Self::install_cjk_font(&new_cfg, &self.egui_ctx);
        // 图片 LRU 容量：收缩在下次推入时生效
        self.img.set_cap(new_cfg.image.image_cache_count.max(1));
        self.img.set_orig_budget(new_cfg.image.image_orig_cache_mb);
        // ISP 参数（resize 开关）：下次解码生效；增强算法变更由重放当前项重解。
        // raw 软解 / mpv 直方图两个服务同份参数（决议 #14：同一帧两处观感一致）
        self.img.set_isp(new_cfg.isp.clone());
        self.rawdec.set_isp(new_cfg.isp.clone());
        self.hist_raw.set_isp(new_cfg.isp.clone());
        // IO 调度预算：整体替换（已在途请求不受影响，超发只在新发牌时收回）
        self.io.reload(&new_cfg.io);
        // 日志级别热换（tracing reload::Layer）；非法值回退 warn 并提示
        let log_ok = crate::set_log_level(&new_cfg.log_level);
        self.cfg = new_cfg;
        // 扩展名分类 / sort_files 变化 → 重建列表视图（失配兜底补排序在
        // rebuild_view 内）
        self.rebuild_view();
        // 动作阶梯：NextPlayback 才重播（高级别 diff 已含在 hit 里，低级别
        // 动作恒做，高级别追加提示）
        let mut notes: Vec<String> = Vec::new();
        if d.hit[ReloadLevel::Restart as usize] {
            notes.push("mpv dll 路径已变更，重启程序生效".into());
        }
        if d.hit[ReloadLevel::NextOpen as usize] {
            notes.push(
                "密码/码页/缓存目录/收集深度对下次打开生效（可用「配置 → 重开当前媒体源」立即应用）"
                    .into(),
            );
        }
        if d.hit[ReloadLevel::NextPlayback as usize] {
            let replayed = self.playing.is_some();
            if self.compare.is_some() {
                // 对比模式走 compare_replay（原地重建全部栏位并留在对比模式，
                // replay_current 在对比态是空转路径：playing=None 早退）
                self.compare_replay();
                notes.push("对比栏位已按新配置重载".into());
            } else {
                self.replay_current();
                if replayed {
                    notes.push("播放参数已对当前项重载".into());
                }
            }
        }
        if !log_ok {
            notes.push("日志级别非法，已回退 warn".into());
        }
        let note = if notes.is_empty() {
            "配置已重载".to_string()
        } else {
            format!("配置已重载；{}", notes.join("；"))
        };
        self.set_notice(note.clone());
        tracing::info!("配置已重载（菜单触发）{note}");
    }

    /// 重播当前播放项（控制栏「重播」按钮与配置重载共用链路，对比模式由
    /// 调用方改道 compare_replay）：销毁播放器（下次装载按当前配置重建，
    /// mpv vo/hwdec 等启动期选项全量生效）+ 图片态丢当前条目显示缓存
    /// （request 幂等会跳过已缓存条目，不丢则新解码配置不生效）+ play 重放。
    /// per-file 对比度随 contrast_map 记忆保留（装载点/上传期自动对齐）。
    /// 未播放时仅销毁播放器（下次播放按当前配置重建），无重放动作
    pub(super) fn replay_current(&mut self) {
        if let Some(gl) = self.gl.as_deref() {
            if let Some(p) = self.player.as_mut() {
                p.shutdown_render(gl);
            }
        }
        self.player = None;
        let Some(idx) = self.playing else { return };
        if let Some(k) = self.tex_image_key() {
            self.img.invalidate(k);
        }
        self.play(idx);
    }

    /// 点击时刻的修饰键（列表多选语义）。取当帧 PointerButton 事件的
    /// **内联 modifiers**——egui-winit 生成事件瞬间的原子快照；事件缺失
    /// 时退回 `i.modifiers` 跨帧状态。不能只用 `i.modifiers`：它由
    /// ModifiersChanged 事件流维护，窗口失焦即清零且 winit 焦点恢复
    /// **不重发**——按住 Ctrl/Shift 期间切窗再回来修饰键就静默丢失，
    /// 即历史「Ctrl/Shift 间歇性不生效」的根因（doc/架构落地开发/11_修饰键两条数据路径.md §11）
    pub(super) fn click_modifiers(i: &egui::InputState) -> egui::Modifiers {
        i.events
            .iter()
            .rev()
            .find_map(|e| match e {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    modifiers,
                    ..
                } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(i.modifiers)
    }

    /// 列表高亮/滚动追踪焦点：单图态 = playing；对比态 = 主栏条目（主栏
    /// 语义 = 最后点击的栏，翻页时位置保持 → 高亮每页推进 1，单击设主栏/
    /// B 键回锚点即时跟随；退出对比回放主栏条目后 playing 无缝接管）。
    /// playing 在对比模式恒 None，不能直接用
    pub(super) fn list_focus_idx(&self) -> Option<usize> {
        self.playing.or_else(|| {
            let s = self.compare.as_ref()?;
            s.panes.get(s.master).map(|p| p.idx)
        })
    }

    pub(super) fn file_list(&mut self, ui: &mut egui::Ui) {
        // 压缩包名（仅文件名，无路径；完整路径悬停显示）
        if let Some(a) = &self.archive {
            ui.add(
                egui::Label::new(egui::RichText::new(&a.name).strong())
                    .truncate()
                    .selectable(false),
            )
            .on_hover_text(a.path.display().to_string());
        } else {
            ui.weak("未打开媒体源");
        }
        ui.horizontal(|ui| {
            ui.label("Search:").on_hover_text(
                "高级搜索语法：\n\
                 空格 = 与（a b 同时包含）\n\
                 | = 或（a|b 任一包含）\n\
                 ! = 排除（!a 不包含）\n\
                 \"...\" = 精确短语（含空格）\n\
                 * ? = 通配符（多字符/单字符）\n\
                 <...> = 分组（a <b|c>、!<a|b>）\n\
                 组合示例：aem num !temp | tnr block",
            );
            let mut picked: Option<String> = None;
            // 本帧点了「清空历史」（该点击同样使搜索框失焦，需跳过记录回写）
            let mut cleared = false;
            let resp = egui::TextEdit::singleline(&mut self.search)
                .id(search_box_id())
                .hint_text("a b 与 | 或 ! 排除 \"短语\" *? 通配 <分组>")
                .show(ui)
                .response;
            if resp.changed() {
                self.search_dirty = true;
                self.search_last_edit = Some(std::time::Instant::now());
            }
            // 搜索框内右侧一键清空「×」：有内容才出现，覆盖在输入框右端内部
            // （后于 TextEdit 创建，点击命中优先于文本编辑区）
            if !self.search.is_empty() {
                let side = resp.rect.height() - 4.0;
                let btn_rect = egui::Rect::from_center_size(
                    egui::pos2(resp.rect.right() - side * 0.5 - 2.0, resp.rect.center().y),
                    egui::vec2(side, side),
                );
                let clear_btn = ui.put(
                    btn_rect,
                    egui::Button::new(egui::RichText::new("×").size(14.0)).frame(false),
                );
                if clear_btn.clicked() {
                    // 立即清空过滤，不等 200ms 防抖
                    self.search.clear();
                    self.rebuild_view();
                }
            }
            // 搜索历史弹层（最多 15 条）：点击搜索框进入输入模式时展开；
            // 没有历史不显示。开关状态由 egui memory 持有，关闭全部走
            // Popup 内置行为，无手动判断：
            //   - 点历史项 / 「清空历史」→ 显式 close_id（弹层内部点击
            //     不触发 CloseOnClickOutside）
            //   - 点其他任何位置（含再点一次搜索框 = toggle 收起）
            //     → CloseOnClickOutside
            //   - Esc → Popup 内置收起
            //   - 回车 / Tab 离开输入状态 → lost_focus 收起
            // 打开只在 resp.clicked()（抬起帧）触发而非 gained_focus（按下帧）：
            // 若按下帧就打开，同一轮点击在抬起帧完成时会被 CloseOnClickOutside
            // 判成「点击弹层外部」而立刻收起（历史栏闪现即灭的根因）
            if resp.gained_focus() {
                self.search_history = crate::search::history::load_search_history();
            }
            let popup_id = egui::Popup::default_response_id(&resp);
            // lost_focus 预关闭必须排除「有点击的帧」：egui 默认
            // SurrenderFocusOn::Clicks——点击完成帧若点击不在 TextEdit 上，
            // 它当场交出焦点（lost_focus=true）。若此时预关闭弹层，弹层
            // 在本帧被跳过渲染，按钮 clicked() 永远收不到 = 点不中。
            // 有点击的帧交给上面的 CloseOnClickOutside 在绘制后再判定
            let any_click = ui.input(|i| i.pointer.any_click());
            if self.search_history.is_empty() || (resp.lost_focus() && !any_click) {
                egui::Popup::close_id(ui.ctx(), popup_id);
            } else {
                let set_open = resp.clicked().then_some(egui::SetOpenCommand::Bool(true));
                // 半透明底色：跟随主题 window_fill 只压 alpha，深浅色主题都不突兀
                let popup_fill = {
                    let w = ui.visuals().window_fill;
                    egui::Color32::from_rgba_unmultiplied(w.r(), w.g(), w.b(), 214)
                };
                let frame = egui::Frame::popup(ui.style()).fill(popup_fill);
                // 弹层与搜索框等宽：Area 的 default_width 只是首帧约束，
                // 内容最小宽度须显式设为「搜索框宽度 - Frame 左右内边距」，
                // 否则弹层收缩为最长历史项的自然宽度（比搜索框窄得多）
                let inner_w = (resp.rect.width() - frame.inner_margin.sum().x).max(0.0);
                egui::Popup::from_response(&resp)
                    .open_memory(set_open)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .layout(egui::Layout::top_down_justified(egui::Align::Min))
                    .width(resp.rect.width())
                    .frame(frame)
                    .show(|ui| {
                        ui.set_min_width(inner_w);
                        // 历史项：无底色按钮，只保留文字（半透明弹层上不叠色块）
                        for q in self.search_history.iter().take(15) {
                            if ui.add(egui::Button::new(q.as_str()).frame(false)).clicked() {
                                picked = Some(q.clone());
                                egui::Popup::close_id(ui.ctx(), popup_id);
                            }
                        }
                        ui.separator();
                        if ui.add(egui::Button::new("清空历史").frame(false)).clicked() {
                            crate::search::history::clear_search_history();
                            self.search_history.clear();
                            cleared = true;
                            // 历史已空 = 不再显示弹层
                            egui::Popup::close_id(ui.ctx(), popup_id);
                        }
                    });
            }
            if let Some(q) = picked {
                // 点选历史：填入搜索框并立即按该查询重建列表（跳过防抖等待）
                self.search = q;
                self.rebuild_view(); // 内部清 search_dirty
            } else if resp.lost_focus() && !cleared && !self.search.trim().is_empty() {
                // 失焦（含回车确认，单行 TextEdit 回车即失焦）才记录，
                // 输入中途的未完成查询不会被防抖逻辑误记进历史。
                // cleared：点「清空历史」也会触发失焦，此时不回写当前查询
                egui::Popup::close_id(ui.ctx(), popup_id);
                self.search_history =
                    crate::search::history::add_search_history(self.search.trim());
            }
            // 防抖：停顿 cfg.ui.search_debounce_ms 后才重建（0 = 本帧立即，
            // 等价不防抖）。脏了但未到期时 request_repaint_after 预订到期帧
            // ——egui 按需重绘，不预订的话停手后没人唤醒这一帧
            if self.search_dirty {
                let debounce = std::time::Duration::from_millis(self.cfg.ui.search_debounce_ms);
                let since = self
                    .search_last_edit
                    .map(|t| t.elapsed())
                    .unwrap_or_default();
                if since >= debounce {
                    self.rebuild_view(); // 内部统一清 dirty
                } else {
                    ui.ctx().request_repaint_after(debounce - since);
                }
            }
        });
        ui.separator();

        // 标签页切换（视频 N | 图片 M）——计数来自 rebuild_view 的缓存
        ui.horizontal(|ui| {
            let tab = |ui: &mut egui::Ui, cur: ListTab, want: ListTab, title: &str| {
                let text = if cur == want {
                    egui::RichText::new(title).strong()
                } else {
                    egui::RichText::new(title).weak()
                };
                ui.selectable_label(cur == want, text).clicked()
            };
            let mut switch = None;
            if tab(
                ui,
                self.list_tab,
                ListTab::Video,
                &format!("视频 ({})", self.list_counts.0),
            ) {
                switch = Some(ListTab::Video);
            }
            if tab(
                ui,
                self.list_tab,
                ListTab::Image,
                &format!("图片 ({})", self.list_counts.1),
            ) {
                switch = Some(ListTab::Image);
            }
            // 行缓存按标签页过滤，切换时重建
            if let Some(t) = switch {
                if t != self.list_tab {
                    self.list_tab = t;
                    self.rebuild_view();
                }
            }
            // 多选计数（§15.5）：有选择时右侧弱提示（编码对象个数一目了然）
            if !self.selected.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // right_to_left 布局先加的控件靠右：数字（红色醒目，
                    // 用户指定）在"已选"标签右侧
                    ui.label(
                        egui::RichText::new(format!("{}", self.selected.len()))
                            .color(egui::Color32::RED),
                    );
                    ui.weak("已选");
                });
            }
        });
        ui.separator();

        // 星级筛选（图片标签页；PLAN_image_meta.md §5E）：评级 = 后台 EXIF/
        // XMP 扫描合并 + 会话评星快捷键即时写入。下拉菜单收窄 UI 宽度
        //（None=全部、Some(0)=未评、Some(n)=≥n）。**切换筛选即清空当前
        // 选中**——选中集是跨筛选状态，旧选中在新筛选下可能不可见，
        // 留着易误删；删除入口在右键菜单（按选中集，目录模式）
        if self.list_tab == ListTab::Image {
            ui.horizontal(|ui| {
                ui.weak("星级:");
                let opts: [(Option<u8>, &str); 7] = [
                    (None, "全部"),
                    (Some(0), "未评"),
                    (Some(1), "≥1"),
                    (Some(2), "≥2"),
                    (Some(3), "≥3"),
                    (Some(4), "≥4"),
                    (Some(5), "≥5"),
                ];
                let before = self.rating_filter;
                let cur_label = opts
                    .iter()
                    .find(|(v, _)| *v == self.rating_filter)
                    .map(|(_, l)| *l)
                    .unwrap_or("全部");
                egui::ComboBox::from_id_salt("rating_filter")
                    // 显式收窄：egui 默认宽 = interact_size.x×3 ≈ 120px，
                    // 内容最长仅两字（"全部"/"≥5"），40px 即可
                    .width(40.0)
                    .selected_text(cur_label)
                    .show_ui(ui, |ui| {
                        for (v, label) in opts {
                            ui.selectable_value(&mut self.rating_filter, v, label);
                        }
                    });
                if self.rating_filter != before {
                    self.selected.clear();
                    self.select_anchor = None;
                    // 按需探测补扫：只扫未探测的剩余图片条目（insert-noop，
                    // 已入队/已完成的不会重发）
                    self.rating_probe_scan_rest();
                    self.rebuild_view();
                }
            });
            ui.separator();
        }

        // ---- 虚拟化列表：只布局可见行（万级条目从每帧 O(n) 降到 O(可见行数)）----
        let mut action: Option<usize> = None;
        // 右键菜单动作（菜单闭包内不能借 &mut self——外置 flag，闭包外统一消费）
        let mut menu_encode: Option<usize> = None;
        let mut menu_all = false;
        let mut menu_clear = false;
        let mut menu_compare: Option<usize> = None;
        // 删除选中（进回收站）：仅目录模式可达（压缩包内无磁盘路径）。
        // dir_mode 为打开时缓存——每帧 is_dir() 在 NFS 上是 ~70ms 网络往返
        let menu_delete_ok = self.archive.as_ref().is_some_and(|a| a.dir_mode);
        let mut menu_delete = false;
        // 同步评级到文件：目录模式 + dirty 非空（有未落盘的评级改动）
        let menu_sync_ok = menu_delete_ok && !self.rating_dirty.is_empty();
        let mut menu_sync = false;
        let mut scrolled = false;
        // 高亮跟踪：焦点条目变化（快捷键/箭头切换/点击/锚点落地自动播放/
        // 对比模式翻页换主栏）时滚动到该行（居中）。虚拟化下行可能不在
        // 渲染范围内，用行号×行高换算矩形再 scroll_to_rect
        let focus = self.list_focus_idx();
        let scroll_pending = self.scrolled_to != focus;
        let target_row = scroll_pending
            .then(|| focus.and_then(|p| self.list_rows.iter().position(|r| r.idx == p)))
            .flatten();
        let mut measured: Option<f32> = None;
        // 评级探测钩子：视口闭包只收集本帧探测窗口（可见 ±1 个视口行），
        // 真正入队在闭包外（debounce 判定需要 &mut self，见 show_viewport 后）
        let mut probe_want: Option<(usize, usize)> = None;
        // 行高：上一帧的实测值（滚动换算与实际布局零漂移）；首帧用 interact_size 估计
        let row_h = self.row_h.unwrap_or_else(|| ui.spacing().interact_size.y);
        // 预收集不可变数据，避免渲染闭包内借用 self
        let rows = &self.list_rows;
        // 多选集（§15.5 行高亮）与预设探测（右键菜单 enable 判定）
        let sel = &self.selected;
        let cfg = &self.cfg;
        // hover 气泡要完整包内路径（含目录段），与 rows 一样预取引用进闭包
        let entries = self.archive.as_ref().map(|a| &a.entries);
        // 缓存命中位图（行前缀 C 判定）：与 entries 同为不可变预收集
        let cached_list = self.archive.as_ref().map(|a| &a.cached);
        let playing = focus;
        let has_archive = self.archive.is_some();
        let item_spacing_y = ui.spacing().item_spacing.y;
        // auto_shrink=false：滚动区域宽度固定占满面板，滚动条钉在右边界（不随文件名长度缩进）
        // （原列表底部悬浮按钮用 sa.inner_rect 定位；按钮迁媒体区后仅留返回值占位）
        let _sa = egui::ScrollArea::vertical()
            .auto_shrink(egui::Vec2b::new(false, false))
            .show_viewport(ui, |ui, viewport| {
                let total = rows.len();
                let step = row_h + item_spacing_y;
                ui.set_height((step * total as f32 - item_spacing_y).max(0.0));
                if total == 0 {
                    ui.weak(if has_archive {
                        "（无匹配媒体文件）"
                    } else {
                        "打开媒体源后，媒体列表显示在这里"
                    });
                    return;
                }
                // 手动算可视行范围，上下各多渲染 3 行余量。
                // 不用 show_rows：它按行高估算值精确 floor/ceil，对亚像素级
                // 行高偏差敏感——累积 ~20 行少算一行（底部空隙），滚动时
                // 小数偏移令 floor/ceil 轮番进位（铺满/不铺满交替闪烁）。
                // 多余的行被 clip_rect 自动裁掉，无视觉副作用
                let mut min_row =
                    (((viewport.min.y / step).floor() as isize - 3).max(0) as usize).min(total);
                let mut max_row = (viewport.max.y / step).ceil() as usize + 3;
                if max_row > total {
                    let diff = max_row - min_row;
                    max_row = total;
                    min_row = total.saturating_sub(diff);
                }
                let range = min_row..max_row;
                // 评级探测窗口：绘制范围每侧再外扩 vh×(倍数-1)/2（倍数 3
                // 时即 1 个视口行，总窗 ≈RATING_PROBE_VIEWPORT_MULT×视口）。
                // 只记意图不入队——入队在闭包外 debounce 判定（拖动穿越
                // 零 IO，停在哪探测哪）
                let vh = (((viewport.max.y - viewport.min.y) / step).ceil() as usize).max(1);
                let margin = vh * (RATING_PROBE_VIEWPORT_MULT - 1) / 2;
                let pw0 = min_row.saturating_sub(margin);
                let pw1 = (max_row + margin).min(total);
                probe_want = Some((pw0, pw1));
                // 与 show_rows 相同的布局方式：按行范围圈出矩形再渲染，
                // skip_ahead_auto_ids 保证行 widget Id 跨帧稳定（虚拟化必须）
                let y_min = ui.max_rect().top() + min_row as f32 * step;
                let y_max = ui.max_rect().top() + max_row as f32 * step;
                let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);
                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                    ui.skip_ahead_auto_ids(min_row);
                    if let Some(pos) = target_row {
                        // scroll_to_rect 的矩形必须用闭包 ui 的屏幕坐标系：
                        // 此处 max_rect().top() = 内容顶 + min_row*step，
                        // 目标行屏幕 y = top + (pos - range.start) * step。
                        // egui 消费端（ScrollArea::end）按屏幕坐标换算；若用
                        // (0, 行号×步长) 的内容相对坐标，误差 = 面板顶 - 滚动偏移，
                        // 切歌时列表会跳到错误位置（见 ui::tests 回归测试）。
                        // 必须用 isize：目标行在当前渲染范围之前（手动前翻列表后
                        // 触发高亮追踪）时 pos < range.start，usize 减法在 release
                        // 下 wrap 成天文数字 → 滚动目标被钳到列表底部
                        let y = ui.max_rect().top()
                            + (pos as isize - range.start as isize) as f32 * step;
                        let target_rect = egui::Rect::from_min_size(
                            egui::pos2(ui.max_rect().left(), y),
                            egui::vec2(ui.available_width().max(1.0), row_h),
                        );
                        ui.scroll_to_rect(target_rect, Some(egui::Align::Center));
                        scrolled = true;
                    }
                    for r in &rows[range] {
                        // truncate：超长文件名截断显示（完整路径在悬停气泡里）。
                        // 必须截断——selectable_label 默认换行会把长名行撑成 2 行高，
                        // 行高不均匀破坏虚拟化的等高前提：首行实测高被钉在 2 行值上，
                        // 渲染范围按虚高 step 缩水 → 底部空隙 + 翻页时 step 双稳态翻转
                        // 多选指示（§15.5）：大写 S 前缀 + 主题感知琥珀着色
                        //（同 hover 气泡目录段 AMBER，视觉语言一致）。
                        // 底色方案两试皆废——egui Button 显式 fill 受
                        // `state != Inactive || frame_when_inactive` 守卫
                        //（widgets/button.rs）：非播放行 selectable 选中态
                        // frame_when_inactive=false，Inactive 帧被剥成无填充
                        // Frame，**fill 根本不渲染**（仅 hover/按住瞬间可见，
                        // 表现为"点住才变色、松手就恢复"），这也是初版
                        // fill(selection.bg_fill) 从未生效的原因；调
                        // frame_when_inactive(true) 则全员常驻按钮底色。
                        // 文字显式色则无条件优先（widget_text.rs
                        // `text_color.unwrap_or_else(...)`），不受该守卫影响。
                        // 缓存命中指示（对勾 ✓ 前缀，弱化灰）：条目已解压
                        // 落地、点击秒开。"已缓存"三字太宽（挤压文件名/可能
                        // 撑行破坏虚拟化等高前提），单字母 C 语义不明 → 沿用
                        // S 的前缀写法改用对勾 ✓（微软雅黑注入 Proportional
                        // 族，U+2713 在字库内渲染无忧）。
                        // S/★/✓ 三个条件前缀用 Atoms::push_right 动态拼装
                        // 替代旧二元 match（组合数 8，match 不可维护）。
                        // 不放大前缀字号（AtomLayout 行高取各段 max，放大破
                        // 坏等高前提）；playing 行仍由 selectable 选中态着主
                        // 题蓝，前缀色不变
                        // ⚠ atom_shrink 必须钉在文件名段：egui 的 wrap_mode
                        //（truncate）只作用于 shrink 原子，多原子未显式指定时
                        // egui 自动选中**第一个**文本原子（= "S " 前缀），文件
                        // 名段被 atom.rs 强制 Extend（全宽不截断）→ 行期望宽
                        // 度=完整文件名宽 → 溢出内容撑宽左面板的 PanelState
                        //（resizable 面板宽=上一帧内容矩形），表现为"一选中
                        // 列表就被文件名撑开"。完整文件名在悬停气泡查看。
                        let star = self
                            .archive
                            .as_ref()
                            .and_then(|a| a.ratings.get(&r.idx).copied())
                            .filter(|&s| s > 0);
                        let star_txt = star.map(|s| format!("★{s} "));
                        let label = egui::RichText::new(r.label.as_str()).atom_shrink(true);
                        let sel_c = if ui.visuals().dark_mode {
                            AMBER_DARK
                        } else {
                            AMBER_LIGHT
                        };
                        let mut atoms = egui::Atoms::default();
                        if sel.contains(&r.idx) {
                            atoms.push_right(egui::RichText::new("S ").color(sel_c));
                        }
                        if let Some(st) = star_txt {
                            atoms.push_right(egui::RichText::new(st));
                        }
                        // 弱化灰：缓存命中是"背景事实"，不与琥珀（多选）争注意力
                        if cached_list
                            .and_then(|c| c.get(r.idx))
                            .copied()
                            .unwrap_or(false)
                        {
                            atoms.push_right(
                                egui::RichText::new("✓ ").color(ui.visuals().weak_text_color()),
                            );
                        }
                        atoms.push_right(label);
                        let btn =
                            egui::Button::selectable(playing == Some(r.idx), atoms).truncate();
                        // 行全宽热区：Button 默认收缩到文本宽，短文件名必须点中文字
                        // 才有效。min_size 抬宽下限到整行（高度 0 保持内容行高，
                        // 不破坏虚拟化等高前提）。宽度 = 内容区 available_width，
                        // egui 计算 inner_rect 时已扣除滚动条条带（scroll_area.rs
                        // begin_pass），不会与滚动条重叠；即使重叠，hit-test 同层
                        // tie 取后注册者，滚动条在 ScrollArea::end 才注册必胜。
                        let btn =
                            btn.min_size(egui::vec2(ui.available_width().max(1.0), 0.0));
                        let mut resp = btn.ui(ui);
                        // 悬停气泡：完整包内路径。render API 后整个窗口只有 egui
                        // 一个平面，气泡盖在视频画面上不再被 mpv 原生子窗口遮挡
                        //（wid 时代因此禁用过 hover，见 doc/架构设计/11_性能优化与虚拟列表.md §11.2）。
                        // 目录段/文件名双色显示，一眼区分
                        if let Some(es) = entries {
                            let name = es[r.idx].name.as_str();
                            let (dir, file) = match name.rfind('/') {
                                Some(p) => (&name[..p + 1], &name[p + 1..]),
                                None => ("", name),
                            };
                            resp = resp.on_hover_ui(|ui| {
                                // egui 0.36：LayoutJob/TextFormat 在 egui::text 模块下。
                                // 两种颜色拼进同一个 LayoutJob → 单 Label 渲染，
                                // 长路径按气泡宽度自然换行（两个 Label 横排则不换行）。
                                // 真彩色而非主题强弱色（用户反馈强弱色对比不够明显）：
                                // 目录段琥珀（文件夹联想）、文件名主题蓝（与进度条
                                // ACCENT 同源）；深浅主题各配一档亮度保证对比度
                                let (dir_c, file_c) = if ui.visuals().dark_mode {
                                    (AMBER_DARK, ACCENT)
                                } else {
                                    (AMBER_LIGHT, egui::Color32::from_rgb(24, 98, 200))
                                };
                                let mut job = egui::text::LayoutJob::default();
                                if !dir.is_empty() {
                                    job.append(
                                        dir,
                                        0.0,
                                        egui::text::TextFormat::simple(
                                            egui::FontId::default(),
                                            dir_c,
                                        ),
                                    );
                                }
                                job.append(
                                    file,
                                    0.0,
                                    egui::text::TextFormat::simple(egui::FontId::default(), file_c),
                                );
                                ui.label(job);
                            });
                        }
                        // 右键菜单（§15.5）：编码为视频 / 全选 / 清除选择。
                        // 编码项 enable：行命中 raw 预设 ∨ 已有多选（入口必可达，
                        // 校验语义在 open_encode_dialog：未命中/混族红字报错）
                        resp.context_menu(|ui| {
                            let enc_ok = entries
                                .and_then(|es| es.get(r.idx))
                                .is_some_and(|e| cfg.raw_demux(&e.name).is_some())
                                || !sel.is_empty();
                            if ui
                                .add_enabled(enc_ok, egui::Button::new("编码为视频…"))
                                .clicked()
                            {
                                menu_encode = Some(r.idx);
                            }
                            // 对比显示：入口判定宽松（选中集非空或右键行为合格
                            // 条目即可点击）——合格数不足时 try_enter_compare
                            // 统一弹提示，菜单不必复刻校验逻辑
                            let cmp_ok = !sel.is_empty()
                                || entries
                                    .and_then(|es| es.get(r.idx))
                                    .is_some_and(|e| compare_eligible(cfg, &e.name));
                            if ui
                                .add_enabled(
                                    cmp_ok,
                                    egui::Button::new(if sel.is_empty() {
                                        "分栏对比显示（C）：暂无文件选中"
                                    } else {
                                        "分栏对比显示（C）"
                                    }),
                                )
                                .clicked()
                            {
                                menu_compare = Some(r.idx);
                            }
                            ui.separator();
                            if ui
                                .add_enabled(
                                    menu_delete_ok && !sel.is_empty(),
                                    egui::Button::new(if sel.is_empty() {
                                        "删除所选媒体（Ctrl+Del）：暂无文件选中"
                                    } else {
                                        "删除所选媒体（Ctrl+Del）"
                                    }),
                                )
                                .on_hover_text("删除当前选中的全部媒体文件")
                                .clicked()
                            {
                                menu_delete = true;
                            }
                            // 同步评级到文件（延迟批量写的手动入口；1-5/Q 评级
                            // 只进内存 dirty，这里一次写盘。带进度窗）
                            if ui
                                .add_enabled(
                                    menu_sync_ok,
                                    egui::Button::new(if menu_sync_ok {
                                        "写入评级到文件（Ctrl+S）"
                                    } else {
                                        "写入评级到文件（Ctrl+S）：暂无待写入评级"
                                    }),
                                )
                                .on_hover_text(
                                    "把本次会话的评级改动写入文件（嵌入式 XMP / sidecar，切换目录或者程序退出时会自动保存）",
                                )
                                .clicked()
                            {
                                menu_sync = true;
                            }
                            if ui.button("全选列表（Ctrl+A）").clicked() {
                                menu_all = true;
                            }
                            if ui
                                .add_enabled(!sel.is_empty(), egui::Button::new("取消全部选择（Ctrl+Q）"))
                                .clicked()
                            {
                                menu_clear = true;
                            }
                        });
                        if measured.is_none() {
                            measured = Some(resp.rect.height());
                        }
                        if resp.clicked() {
                            action = Some(r.idx);
                        }
                    }
                });
            });
        if scrolled {
            self.scrolled_to = focus;
        }
        // 评级探测视口钩子（目录模式 job 存在才跑）：窗口与上次已入队窗口
        // 比较（每帧一次元组比较，没移动零开销），移动了记意图窗口；意图
        // 稳定 RATING_PROBE_DEBOUNCE 才真正入队（拖动穿越万级行时每帧都
        // 在变，立即入队 = 结构上全量入队）。首帧例外：从未入队过
        // （rating_probe_window None）立即入队——保住"打开即探列表头部
        // 第一批"不引入 debounce 延迟。入队内容 = 窗口内视图行映射的
        // entry idx（mark-at-enqueue 位图去重）
        if self.rating_probe.is_some() {
            if let Some(w) = probe_want {
                if self.rating_probe_window != Some(w) {
                    match &self.rating_probe_intent {
                        Some((_, iw)) if *iw == w => {}
                        _ => {
                            self.rating_probe_intent = Some((std::time::Instant::now(), w));
                        }
                    }
                }
            }
            if let Some((t, w)) = self.rating_probe_intent {
                if self.rating_probe_window.is_none()
                    || t.elapsed() >= RATING_PROBE_DEBOUNCE
                {
                    self.rating_probe_intent = None;
                    self.rating_probe_window = Some(w);
                    let end = w.1.min(rows.len());
                    let start = w.0.min(end);
                    let idxs: Vec<usize> = rows[start..end].iter().map(|r| r.idx).collect();
                    self.rating_probe_enqueue_rows(&idxs);
                } else {
                    self.egui_ctx
                        .request_repaint_after(RATING_PROBE_DEBOUNCE.saturating_sub(t.elapsed()));
                }
            }
        }
        // 跳至解压处入口已合并进顶栏槽位（顶栏"解压完成/跳至解压处"按钮，
        // 不在播锚点即显示）：列表/媒体区不再放置悬浮按钮
        // 行高自校正：与估计值偏差超阈值时更新（DPI/主题变化后首帧即可收敛）
        if let Some(h) = measured {
            if self.row_h.is_none() || (self.row_h.unwrap() - h).abs() > 0.01 {
                self.row_h = Some(h);
            }
        }
        if let Some(idx) = action {
            // 多选语义分治（§15.5）：无修饰=单选+播放 / Ctrl=toggle / Shift=范围。
            // 修饰键走 PointerButton 事件内联快照（click_modifiers，doc/架构落地开发/11_修饰键两条数据路径.md §11）
            let mods = ui.input(Self::click_modifiers);
            self.apply_row_click(idx, mods);
        }
        // 右键菜单动作（闭包内 flag，此处统一消费）
        if let Some(idx) = menu_encode {
            self.open_encode_dialog(Some(idx));
        }
        // 对比显示：右键行不在选中集时先补选入（右键语义 = 含该行参与对比）
        if let Some(idx) = menu_compare {
            self.selected.insert(idx);
            self.try_enter_compare();
        }
        if menu_all {
            self.selected = self.list_rows.iter().map(|r| r.idx).collect();
        }
        // 删除选中：确认窗（数量/体积）二次确认后 trash::delete
        if menu_delete {
            self.open_delete_confirm_for_selection();
        }
        // 同步评级到文件：直接启动 worker（进度窗居中弹出）
        if menu_sync {
            self.start_rating_sync(false);
        }
        if menu_clear {
            self.selected.clear();
            self.select_anchor = None;
        }
    }

    /// 文件列表行点击的多选语义（§15.5）。无修饰 = 纯播放，**不写入也
    /// 不清空选区，也不动锚点**——选区为批量编码服务，预览播放不应伪造/
    /// 破坏选区（否则"播放 A 后右键 B"会因 sel 非空误亮编码入口）；
    /// 锚点也不跟随播放：高亮会追踪"下一个"自动推进，锚点若跟着走，
    /// Shift 连选会以隐形陈旧位置为基准拉出意外大范围；Ctrl+点击 =
    /// toggle 该行并落锚点；Shift+点击 = 锚点到该行的范围（list_rows
    /// 显示序连续段；锚点或目标行被搜索过滤掉 → 退化为单行）。
    /// **Ctrl/Shift 只改选区、恒不播放**——多选通常为批量编码服务，
    /// 点一下就切歌反而打断当前播放；无锚点 Shift = 单选+锚点落地
    ///（下续 Shift 有范围基准）。
    /// 锚点 = 最近一次 Ctrl 点击（或无锚点 Shift 落地）的行，
    /// Shift 不移动锚点（连续扩展），无修饰点击不碰锚点
    pub(super) fn apply_row_click(&mut self, idx: usize, mods: egui::Modifiers) {
        if mods.shift {
            let Some(anchor) = self.select_anchor else {
                // 无锚点：单选+锚点落地，不播放
                self.selected.clear();
                self.selected.insert(idx);
                self.select_anchor = Some(idx);
                return;
            };
            let range = self
                .list_rows
                .iter()
                .position(|r| r.idx == anchor)
                .zip(self.list_rows.iter().position(|r| r.idx == idx))
                .map(|(a, b)| {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    self.list_rows[lo..=hi]
                        .iter()
                        .map(|r| r.idx)
                        .collect::<Vec<_>>()
                });
            self.selected.clear();
            match range {
                Some(idxs) => self.selected.extend(idxs),
                None => {
                    self.selected.insert(idx);
                }
            }
        } else if mods.ctrl {
            if !self.selected.insert(idx) {
                self.selected.remove(&idx);
            }
            self.select_anchor = Some(idx);
        } else {
            // 纯播放：不动 selected 也不动 select_anchor——两者都只由
            // 显式选择动作（Ctrl/Shift）驱动，与播放状态完全解耦
            self.play(idx);
        }
    }

    pub(super) fn video_area(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // 顶部一行：当前正在预览的文件名（图片/视频通用）。
        // 放视频区上方（顶栏之下）：视频区宽，长名大多能完整放下；
        // 超出时截断。全屏不显示（全屏=纯视频+进度条）；
        // Frame::show 分配高度推进光标，video 取其后剩余区域，与子窗口零重叠
        if !self.fullscreen {
            if let Some(i) = self.playing {
                if let Some(a) = &self.archive {
                    // 序号 [index/total]（当前标签页内位置，与文件列表一致）；
                    // 放文件名前面——长名截断时序号仍可见
                    let pos = self
                        .list_rows
                        .iter()
                        .position(|r| r.idx == i)
                        .map(|p| format!("[{}/{}] ", p + 1, self.list_rows.len()));
                    let text = match pos {
                        Some(p) => format!("{p}{}", a.entries[i].name),
                        None => a.entries[i].name.clone(),
                    };
                    // 琥珀黄：灰色弱化色太不显眼；与列表 S 标志/悬停气泡
                    // 目录段同色相（dark 亮琥珀 / light 深琥珀，保对比度）
                    let amber = if ui.visuals().dark_mode {
                        AMBER_DARK
                    } else {
                        AMBER_LIGHT
                    };
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(6, 1))
                        .show(ui, |ui| {
                            egui::Label::new(egui::RichText::new(text).small().color(amber))
                                .truncate()
                                .ui(ui);
                        });
                }
            }
        }
        // 视频画面占满整个中央面板剩余区域（render API 纹理 blit，无原生子窗口）
        let video = ui.available_rect_before_wrap();

        // 媒体区；click_and_drag 为图片拖拽平移准备（视频无副作用）
        let resp = ui.allocate_rect(video, egui::Sense::click_and_drag());
        // 对比模态：整个媒体区交给网格布局绘制（mpv 占位分支全部让位）
        if self.compare.is_some() {
            self.compare_view(ui, &resp, video);
            return;
        }
        // 当前条目是否纹理直显图片（视频/动图/开关关闭 = None，走 mpv 分支）
        let img_key = self.tex_image_key();
        // 解压覆盖层显示条件：
        // - 目标 == 正在播放条目 = 预取场景：不打扰播放，走顶栏短标记
        // - 目标 ≠ 正在播放 = 用户在等新文件：
        //   · 未在播放：无画面可挡，直接显示（无闪烁问题）
        //   · 正在播 A 等 B：超过宽限期（ui.extract_overlay_delay_ms）
        //     才停绘视频帧显示覆盖层——快速解压全程不打扰 A，避免闪烁
        let extract_wait = self.extract.as_ref().is_some_and(|j| {
            !j.idle
                && self.playing != Some(j.entry_idx)
                && (self.playing.is_none()
                    || j.started.elapsed()
                        >= std::time::Duration::from_millis(self.cfg.ui.extract_overlay_delay_ms))
        });
        // 批完成驻留（idle）：无在解的批，覆盖层不画（playing 也为 None 时
        // 会走 else 分支显示无画面占位，不能被驻留任务的陈旧 phases 拦住）
        let overlay_job = self
            .extract
            .as_ref()
            .is_some_and(|j| !j.idle && (extract_wait || self.playing.is_none()));
        if overlay_job {
            if let Some(j) = &self.extract {
                // 解压覆盖层：媒体区居中多行显示。顶栏一行放不下长文件名
                // （曾被截断、进度条看不见），这里空间充足：完整文件名换行 +
                // 总进度条 + 三条分段并行小bar（跳过前置 / 上游预取落地 /
                // 目标写入；Downstream 段画在顶栏 mini bar，见顶栏绘制）。
                // 全段总量为 0（定位期/静态批无分母）→ spinner 活动指示
                let rect = egui::Rect::from_center_size(
                    video.center(),
                    egui::vec2(video.width().min(760.0), 250.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                    ui.vertical_centered(|ui| {
                        // 续解标志（解码线程每轮规划置 false / 唤醒续解臂置
                        // true）：区分"接着上次解码位置续解"与"folder 直达
                        // 从起点顺序解（前缀重解）"
                        let resume = self
                            .archive
                            .as_ref()
                            .and_then(|a| a.session.lock().ok().map(|st| st.resume))
                            .unwrap_or(false);
                        ui.label(
                            egui::RichText::new(if resume {
                                "续解中（接着上次解码位置继续，不重解前缀）"
                            } else {
                                "正在后台解压（固态包需顺序解压到目标位置）"
                            })
                            .color(ui.visuals().warn_fg_color),
                        );
                        ui.add_space(6.0);
                        // 完整文件名（自动换行，不截断）
                        egui::Label::new(egui::RichText::new(&j.entry_name).small())
                            .wrap()
                            .selectable(false)
                            .ui(ui);
                        ui.add_space(8.0);
                        let human = |b: u64| {
                            if b >= 1024 * 1024 * 1024 {
                                format!("{:.1} GB", b as f64 / 1024.0 / 1024.0 / 1024.0)
                            } else {
                                format!("{:.0} MB", b as f64 / 1024.0 / 1024.0)
                            }
                        };
                        let (skip, up, tgt, down) = (
                            j.phases[ExtractPhase::SkipUp as usize],
                            j.phases[ExtractPhase::Upstream as usize],
                            j.phases[ExtractPhase::Target as usize],
                            j.phases[ExtractPhase::Downstream as usize],
                        );
                        let sum_total = skip.1 + up.1 + tgt.1 + down.1;
                        // 跳过提示：读会话跳过注记——solid 流跳过大视频也是真
                        // 解码（每目录末尾的视频是定位耗时主力）。无比值期与
                        // 转圈文案同排；有分母期画在分段行下（目标落地时注记
                        // 被解码线程清空，自动消失）。路径目录/文件名拆行着色
                        // （目录主题蓝 / 文件名主题琥珀）+ 自动换行，长路径
                        // 完整可见
                        let note = self.archive.as_ref().and_then(|a| {
                            a.session.lock().ok().and_then(|st| st.skip_note.clone())
                        });
                        let amber = if ui.visuals().dark_mode {
                            AMBER_DARK
                        } else {
                            AMBER_LIGHT
                        };
                        let skip_note_lines = |ui: &mut egui::Ui,
                                               note: Option<&(usize, String, u64)>,
                                               amber: egui::Color32| {
                            if let Some((_, name, _)) = note {
                                // 意图前缀：裸路径用户不知道显示意图，先声明
                                // "跳过此文件"（弱色），再跟目录蓝/文件名琥珀
                                ui.label(
                                    egui::RichText::new("跳过此文件：")
                                        .small()
                                        .color(ui.visuals().weak_text_color()),
                                );
                                let (dir, file) = match name.rsplit_once('/') {
                                    Some((d, f)) => (Some(format!("{d}/")), f),
                                    None => (None, name.as_str()),
                                };
                                if let Some(d) = dir {
                                    egui::Label::new(
                                        egui::RichText::new(d).small().color(ACCENT),
                                    )
                                    .wrap()
                                    .ui(ui);
                                }
                                egui::Label::new(egui::RichText::new(file).small().color(amber))
                                    .wrap()
                                    .ui(ui);
                            }
                        };
                        if sum_total == 0 {
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new());
                                match &note {
                                    Some((_, _, size)) => {
                                        ui.label(format!("正在定位…跳过（{}）", human(*size)))
                                    }
                                    None => ui.label("正在定位目标…"),
                                };
                            });
                            skip_note_lines(ui, note.as_ref(), amber);
                        } else {
                            let sum_done = skip.0 + up.0 + tgt.0 + down.0;
                            ui.add(
                                egui::ProgressBar::new(
                                    (sum_done as f32 / sum_total as f32).clamp(0.0, 1.0),
                                )
                                .text(format!("{} / {}", human(sum_done), human(sum_total)))
                                .desired_width(420.0),
                            );
                            // 分段行：总量 0 的段不画（无分母，未开工或无该段）
                            let row = |ui: &mut egui::Ui, label: &str, seg: (u64, u64)| {
                                if seg.1 == 0 {
                                    return;
                                }
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(label)
                                            .small()
                                            .color(ui.visuals().weak_text_color()),
                                    );
                                    ui.add(
                                        egui::ProgressBar::new(
                                            (seg.0 as f32 / seg.1 as f32).clamp(0.0, 1.0),
                                        )
                                        .text(human(seg.0))
                                        .desired_width(300.0),
                                    );
                                });
                            };
                            row(ui, "跳过前置文件", skip);
                            row(ui, "上游预取落地", up);
                            row(ui, "目标写入", tgt);
                            let _ = down; // Downstream 在顶栏 mini bar 展示
                            // 跳过中的条目名（目标落地注记即清空，只显在跳过期）
                            skip_note_lines(ui, note.as_ref(), amber);
                        }
                        if j.batch_len > 1 {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "完成后将顺带解压后续 {} 个文件，连续翻页无需再等",
                                    j.batch_len - 1
                                ))
                                .small()
                                .color(ui.visuals().weak_text_color()),
                            );
                        }
                    });
                });
            }
        } else {
            // 打开中/无画面占位文案。注意归属：此 else 必须配对外层
            // `if overlay_job`（曾误挂在 `if let Some(j) = &self.extract` 上
            // 成为死分支——overlay_job 为 true 蕴含 extract 是 Some，else 永不
            // 执行，媒体区在启动/打开期/无画面态全程白屏无文案，实测截图实锤）
            let text = if let Some(j) = &self.open_job {
                let name = j
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match &self.open_progress {
                    Some((Some(f), stage)) => {
                        format!(
                            "{stage} {:.0}% — {name}",
                            (f.clamp(0.0, 1.0) * 100.0).round()
                        )
                    }
                    Some((None, stage)) => format!("{stage} — {name}…"),
                    None => format!("正在打开 {name}…"),
                }
            } else if self.archive.is_some() {
                "点击左侧列表中的视频/图片开始播放".to_string()
            } else {
                // 宽度受 put 矩形（400px）约束，文案需保持单行可容纳
                "先打开媒体源（ZIP / 7Z / RAR / ISO / 目录 / 视频 / 图片）".to_string()
            };
            ui.put(
                egui::Rect::from_center_size(video.center(), egui::vec2(400.0, 30.0)),
                egui::Label::new(egui::RichText::new(text).weak()).selectable(false),
            );
        }
        // mpv render API 纹理渲染（doc/架构设计/13_渲染架构迁移.md，照搬开源参考实现的
        // PaintCallback 模式）：离屏 FBO ← mpv 绘制 → blit 到 egui 画布。
        // extract_wait 期间该帧不提交画面，覆盖层自然露出（取代旧"隐藏子窗口"）；
        // 图片模式 mpv 已 stop（idle），不提交 PaintCallback（避免黑帧盖住纹理）
        if !extract_wait && self.playing.is_some() && img_key.is_none() {
            // mpv 装载窗口 60fps 轮询：帧就绪后 mpv 不触发 update 回调、靠
            // 200ms 内部超时推进（实测切换含两段 ~200ms 空洞）。主动高频
            // repaint 让 PaintCallback 无条件 render 立即解除 mpv 的 VO 等待，
            // 检出真实首帧（render_context_update 的 FRAME 位）即停，不影响稳态功耗
            if let Some(p) = &self.player {
                if !p.has_painted_since_load() {
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                }
            }
            let ppp = ctx.pixels_per_point();
            let phys_w = ((video.width() * ppp).round() as i32).max(1);
            let phys_h = ((video.height() * ppp).round() as i32).max(1);
            // blit 目标矩形（物理像素；GL 默认帧缓冲 y 轴向上，需用表面高度翻转）
            let surf_h =
                (ctx.input(|i| i.raw.screen_rect.map_or(0.0, |r| r.height())) * ppp).round() as i32;
            let x0 = (video.min.x * ppp).round() as i32;
            let y0 = surf_h - (video.max.y * ppp).round() as i32;
            let x1 = (video.max.x * ppp).round() as i32;
            let y1 = surf_h - (video.min.y * ppp).round() as i32;
            if let (Some(gl), Some(p)) = (&self.gl, self.player.as_mut()) {
                if let Some(info) = p.render_info(gl, phys_w, phys_h) {
                    let cb = eframe::egui_glow::CallbackFn::new(move |_cb_info, painter| {
                        let gl = painter.gl();
                        use glow::HasContext as _;
                        unsafe {
                            // egui_glow 不代管回调内的 GL 状态：进入时 BLEND（premultiplied）
                            // 与 SCISSOR_TEST 处于开启态，而 mpv 渲染与 blit 都要求干净状态
                            // ——blit 若开着 BLEND，FBO 黑边（mpv 清屏为 alpha=0）会把下层/
                            // 上一帧内容透进画面，产生套娃虚影与闪烁。全程关闭，事后还原。
                            let prev_fbo = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
                            let prev_blend = gl.is_enabled(glow::BLEND);
                            let prev_scissor = gl.is_enabled(glow::SCISSOR_TEST);
                            gl.disable(glow::BLEND);
                            gl.disable(glow::SCISSOR_TEST);
                            // bind FRAMEBUFFER 同时设置 read+draw（mpv 需要两者都指向目标 FBO）
                            gl.bind_framebuffer(
                                glow::FRAMEBUFFER,
                                Some(glow::NativeFramebuffer(
                                    std::num::NonZeroU32::new(info.fbo).unwrap(),
                                )),
                            );
                            gl.viewport(0, 0, info.w, info.h);
                            // update() 用于消费/清除待渲染标志（避免 update 回调
                            // 反复唤醒），FRAME 位同时作为真实首帧检出信号
                            // （has_painted_since_load 据此停 16ms 轮询）；
                            // render 必须无条件执行：切文件的时序下 FRAME
                            // 标志可能被上一次 UI 忙帧的 update() 提前消费（读到 0），
                            // 若据此跳过 render，mpv 单帧 Image 会互相死等——直到
                            // image-display-duration 超时 EOF 的下一次 update 才补画
                            // （实测 webp 切换黑屏 5 秒）。重复 render 只是重画当前帧
                            let flags = mpv_ffi::render_context_update(info.rctx.as_ptr());
                            if flags & mpv_ffi::MPV_RENDER_UPDATE_FRAME != 0 {
                                info.first_frame
                                    .store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            // [诊断] render 单次耗时：BLOCK=0 生效应 <2ms
                            let t_render = std::time::Instant::now();
                            let _ = mpv_ffi::render_gl_render(
                                info.rctx.as_ptr(),
                                info.fbo as i32,
                                info.w,
                                info.h,
                            );
                            let render_ms = t_render.elapsed().as_secs_f64() * 1000.0;
                            // FBO → egui 默认帧缓冲 blit（FBO 数据已被 mpv 翻转，
                            // 目标矩形上下对调即与屏幕坐标一致）。
                            // read 必须显式锁定到视频 FBO：mpv 内部渲染可能把 read
                            // 绑定留在别处（如屏幕），src 读到屏幕会造成"屏幕自我拷贝"
                            // 的套娃反馈（进度条/时间/暂停按钮逐级缩小的虚影 + 闪烁）
                            gl.bind_framebuffer(
                                glow::READ_FRAMEBUFFER,
                                Some(glow::NativeFramebuffer(
                                    std::num::NonZeroU32::new(info.fbo).unwrap(),
                                )),
                            );
                            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                            gl.blit_framebuffer(
                                0,
                                0,
                                info.w,
                                info.h,
                                x0,
                                y0,
                                x1,
                                y1,
                                glow::COLOR_BUFFER_BIT,
                                glow::LINEAR,
                            );
                            // egui_glow 约定：回调必须把 FRAMEBUFFER 成对恢复（read 不允许
                            // 残留指向本 FBO，否则污染后续依赖 read 绑定的 GL 操作）
                            match std::num::NonZeroU32::new(prev_fbo as u32) {
                                Some(id) => gl.bind_framebuffer(
                                    glow::FRAMEBUFFER,
                                    Some(glow::NativeFramebuffer(id)),
                                ),
                                // 0 = 默认帧缓冲（egui 画布）
                                None => gl.bind_framebuffer(glow::FRAMEBUFFER, None),
                            }
                            if prev_blend {
                                gl.enable(glow::BLEND);
                            }
                            if prev_scissor {
                                gl.enable(glow::SCISSOR_TEST);
                            }
                            // [诊断] 帧间隔统计（含本帧 render 耗时），每 5s 汇总一次
                            CAD.with(|c| {
                                let mut c = c.borrow_mut();
                                let now = std::time::Instant::now();
                                // 首次进入回调即打点：确认闭包真的在执行
                                if c.log_mark.is_none() {
                                    tracing::debug!("[cadence] PaintCallback 已激活");
                                }
                                if let Some(l) = c.last {
                                    let d = now.duration_since(l).as_secs_f64() * 1000.0;
                                    c.n += 1;
                                    c.sum_ms += d;
                                    c.max_ms = c.max_ms.max(d);
                                    // 长帧归因：本帧 render 侧重还是 UI 侧
                                    if d > 25.0 {
                                        if render_ms > 10.0 {
                                            c.gaps_render += 1;
                                        } else {
                                            c.gaps_ui += 1;
                                        }
                                    }
                                }
                                c.last = Some(now);
                                if flags & mpv_ffi::MPV_RENDER_UPDATE_FRAME != 0 {
                                    c.new_frames += 1;
                                }
                                c.render_ms_max = c.render_ms_max.max(render_ms);
                                let mark = *c.log_mark.get_or_insert(now);
                                if now.duration_since(mark).as_secs() >= 5 {
                                    let avg = if c.n > 0 { c.sum_ms / c.n as f64 } else { 0.0 };
                                    tracing::debug!(
                                        "[cadence] paints={} avg={:.1}ms max={:.0}ms gaps>25ms={}（render侧{} ui侧{}） mpv新帧={} render最重={:.1}ms",
                                        c.n,
                                        avg,
                                        c.max_ms,
                                        c.gaps_render + c.gaps_ui,
                                        c.gaps_render,
                                        c.gaps_ui,
                                        c.new_frames,
                                        c.render_ms_max
                                    );
                                    // 保留 last/log_mark：间隔连续、已激活只打一次
                                    let last = c.last;
                                    let log_mark = Some(now);
                                    *c = Cadence {
                                        last,
                                        log_mark,
                                        ..Cadence::default()
                                    };
                                }
                            });
                        }
                    });
                    ui.painter().add(egui::PaintCallback {
                        rect: video,
                        callback: Arc::new(cb),
                    });
                }
            }
        }
        if let Some(key) = img_key {
            // ---- 图片分支：纹理直显（缩放/平移/双击），全屏走回车/Esc ----
            self.image_view(ui, &resp, video, key, !extract_wait);
        } else {
            // ---- 视频分支：全屏只走回车/Esc（双击全屏已取消：与图片双击
            // 适应窗口↔100% 的看图习惯统一，避免误触全屏）----

            // 滚轮=上一个/下一个（悬停视频区时）：以真实滚轮事件触发（帧内多事件合并
            // 方向），间隔内（config: ui.wheel_switch_secs）的后续操作忽略（防触控板连跳）。
            // 不用 smooth_scroll_delta：那是平滑插值量，一次滚轮后惯性尾巴持续多帧非零，
            // 节流窗口一过就误触发第二次切换——刚翻到末项就弹出"下一个压缩包"询问
            if resp.hovered() {
                let dy = ui.input(|i| {
                    i.events.iter().fold(0.0_f32, |acc, e| match e {
                        egui::Event::MouseWheel { delta, .. } => acc + delta.y,
                        _ => acc,
                    })
                });
                if dy != 0.0 {
                    let now = ui.input(|i| i.time);
                    if now - self.wheel_last >= self.cfg.ui.wheel_switch_secs {
                        self.wheel_last = now;
                        let dir = if dy > 0.0 { -1 } else { 1 }; // 上滚=上一个
                        self.play_adjacent(dir, dir > 0);
                    }
                }
            }
        }
        // 直方图覆盖层（Ctrl+H）：跨图片/视频两分支绘制——render API 单平面下
        // 本函数内的 shape 在 PaintCallback 之后提交，天然盖在画面上
        self.paint_histogram(ui, video);
        // 跳至解压处入口已合并进顶栏槽位（"解压完成/跳至解压处"按钮，不在播
        // 锚点即显示）——列表底部与媒体区左下角的悬浮按钮均已迁走
    }

    /// 直方图覆盖层（Ctrl+H 开关）：按当前条目分流取直方图。
    /// - 标准图片（纹理直显）：imgview 解码 worker 顺手算好，LRU 直接取
    /// - raw dump（mpv dump 播放，GPU 侧无 CPU 像素）：HistService 按需
    ///   旁路软解第 0 帧（幂等 ensure，事件驱动——完成时 request_repaint）
    /// - 标准视频 / mpv 兜底图：状态文案"不可用"
    /// 覆盖层是纯绘制：不发心跳，仅随既有帧渲染；软解在后台线程不阻塞
    fn paint_histogram(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        if !self.histogram_on {
            return;
        }
        // 当前条目快照（借用分离：先取数据，后做 &mut 服务调用）
        let cur = self.archive.as_ref().and_then(|a| {
            self.playing
                .map(|i| (a.id, a.stream, a.entries[i].name.clone(), a.entries[i].size))
        });
        if let Some(key) = self.tex_image_key() {
            // 标准图片：直方图随解码就绪（动图 = 首帧）
            match self.img.histogram(key) {
                Some(h) => draw_histogram(ui, area, hist_rect_single(area), h, "直方图"),
                None => {
                    let text = if self.img.is_pending(key) {
                        "直方图：解码中…"
                    } else {
                        "直方图：不可用"
                    };
                    paint_hist_status(ui, area, text);
                }
            }
        } else if let Some((id, stream, name, size)) = cur {
            // mpv 分支（raw dump / 标准视频 / 兜底图）：raw 预设命中才软解
            let key = (id, self.playing.expect("cur 存在则 playing 存在"));
            let source = if stream {
                let arch = self.archive.as_ref().expect("cur 存在则 archive 存在");
                ImageSource::Stream(arch.vfs.clone(), arch.entries[key.1].clone())
            } else {
                let dir = crate::cache::cache_dir(&self.cfg);
                ImageSource::File(crate::cache::dest_path(&dir, id, key.1, &name))
            };
            // Ctrl+H 旁路（决议 #36）：独立 HistService，Tier::Hist 专用 pipe
            //（仅格式转换结构站 + contrast）——mpv 画面是原始数据直出未经
            // ISP 增强，直方图必须与所见同源；不与帧链路（全量 pipe）混用
            self.hist_raw.retain(&[key]);
            let contrast = self.contrast_map.borrow().get(&key).copied().unwrap_or(0);
            self.hist_raw
                .request(key, &source, &name, Some(size), &self.cfg, contrast);
            match self.hist_raw.histogram(key) {
                None => paint_hist_status(ui, area, "直方图：软解中…"),
                Some(Ok(h)) => {
                    draw_histogram(ui, area, hist_rect_single(area), h, "直方图（raw f0）")
                }
                Some(Err(msg)) => paint_hist_status(ui, area, &format!("直方图：{msg}")),
            }
        }
    }

    /// 图片纹理直显分支：Mesh + UV 绘制（zoom/pan），拖拽平移、滚轮分层
    /// （适应窗口=翻页，放大=锚光标缩放）、双击 适应窗口↔100%
    /// （Honeyview 等主流看图软件习惯；原双击全屏改为回车/Esc）。
    /// visible=false（解压覆盖层期间）只处理视图状态不绘制
    fn image_view(
        &mut self,
        ui: &mut egui::Ui,
        resp: &egui::Response,
        video: egui::Rect,
        key: ImgKey,
        visible: bool,
    ) {
        // 记录视口（缩放快捷键 img_zoom_step 需要视口几何，绘制区域随面板拖动变化）
        self.img_viewport = video;
        // ---- 滚轮先于 frame() 处理：占位期间（解码中/缓存被挤）必须仍可翻页，
        // 否则异常态下滚轮失灵，只能靠文件列表救回 ----
        // 模式感知：fit 态裸滚轮=翻页（与视频同款节流）；缩放态（或按住
        // Ctrl 任意态）=锚光标缩放（上滚放大），缩小触底自动落回 fit——
        // 继续滚即翻页，无需先双击退出。缩放需基础纹理落地当前倍率
        // （fit 态），推迟到下方交互段处理
        let mut wheel_zoom = 0.0_f32;
        let mut wheel_anchor = None;
        if resp.hovered() {
            let (dy, cursor, ctrl) = ui.input(|i| {
                // 滚轮事件内联 modifiers（原子快照）优先 + 跨帧状态兜底
                // （同 click_modifiers，免疫失焦清零——doc/架构落地开发/11_修饰键两条数据路径.md §11）
                let mut dy = 0.0_f32;
                let mut ctrl = i.modifiers.ctrl;
                for e in &i.events {
                    if let egui::Event::MouseWheel {
                        delta, modifiers, ..
                    } = e
                    {
                        dy += delta.y;
                        ctrl |= modifiers.ctrl;
                    }
                }
                (dy, i.pointer.latest_pos(), ctrl)
            });
            if dy != 0.0 {
                if ctrl || self.img_view.zoom.is_some() {
                    wheel_zoom = dy;
                    wheel_anchor = cursor.filter(|p| video.contains(*p));
                } else {
                    let now = ui.input(|i| i.time);
                    if now - self.wheel_last >= self.cfg.ui.wheel_switch_secs {
                        self.wheel_last = now;
                        let dir = if dy > 0.0 { -1 } else { 1 }; // 上滚=上一个
                        self.play_adjacent(dir, dir > 0);
                    }
                }
            }
        }
        // frame() 同时推进动画时钟（动图到点切帧）；Some(rest) = 距下次切帧，
        // 定时 repaint 驱动播放（静态图 rest=None，不加轮询开销）
        // 滚轮翻页发生在本函数内（上方），而 key 是调用方进入前算好的旧值：
        // 翻页帧仍拿旧 key 调 frame，shown 会停在上一张——刚翻到、还在 LRU
        // 尾部的图在下一次预取完成挤出时不受保护（自愈虽能一帧内补发，但
        // 白解码一遍且 warn 刷屏），故翻页后重取当前 key
        let key = self.tex_image_key().unwrap_or(key);
        let Some((tex, rest)) = self.img.frame(key) else {
            // 解码未就绪（raw 软解 / 非 solid 大图解压+解码可达数秒）：优先原样
            // 重画上一张（HoldImg 快照）——下一帧就绪前画面保持上一帧不闪不叠字
            // （保留时长 config: ui.decode_hold_secs，覆盖 raw 软解逐帧的慢路径）；
            // 无快照（首图）或等待超时（疑似无限解压/卡死，用户需明确感知）
            // 才退回"正在解码"覆盖层
            if visible {
                let hold = self
                    .hold_img
                    .as_ref()
                    .filter(|h| {
                        h.since.elapsed() < std::time::Duration::from_secs(self.cfg.ui.decode_hold_secs)
                    });
                match hold {
                    Some(h) => {
                        let mut mesh = egui::Mesh::with_texture(h.tex.id());
                        mesh.add_rect_with_uv(
                            h.rect,
                            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                        ui.painter_at(video).add(egui::Shape::mesh(mesh));
                        // 新图随时可能就绪：高频轮询缩短替换延迟
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(50));
                    }
                    None => {
                        let wait = self
                            .hold_img
                            .as_ref()
                            .map(|h| h.since.elapsed())
                            .unwrap_or_default();
                        // 覆盖层（非裸标签）：垫底占位文字每帧无条件画在本分支
                        // 之下（video_area else 分支，靠画面覆盖才不可见），此处
                        // 若只画一行小标签会与之同中心叠字（raw 快翻实测）——
                        // 用不透明底整块盖住垫底矩形再放文字。raw 序列文案区分
                        let text = if self.img.raw_cursor(key).is_some() {
                            format!("正在软解… 已等待 {:.1}s", wait.as_secs_f64())
                        } else {
                            format!("正在解码图片… 已等待 {:.1}s", wait.as_secs_f64())
                        };
                        let rect =
                            egui::Rect::from_center_size(video.center(), egui::vec2(420.0, 40.0));
                        ui.painter()
                            .rect_filled(rect.expand(8.0), 8.0, ui.visuals().extreme_bg_color);
                        ui.put(
                            rect,
                            egui::Label::new(egui::RichText::new(text).weak()).selectable(false),
                        );
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(200));
                    }
                }
            }
            return;
        };
        if let Some(rest) = rest {
            ui.ctx().request_repaint_after(rest);
        }
        let native = tex.size_vec2();
        let fit = fit_scale(video, native);
        let zoom = self.img_view.zoom.unwrap_or(fit);
        // ---- 高清纹理升级（full 单槽，×ppp×3 clamp 预算制）：深放大时从
        // 原图（base worker 留存的单槽缓存命中即复用，无则二次解码）换
        // 高密度纹理。资格：基础纹理最长边 ≤ image_max_dim
        // ——恒等于原图 ≤ image_max_dim（阈值型预放大的图必有 base=
        // 原图×ppp ≤ 上限；超大图原尺寸直进后 base=原图 > 上限自动出
        // 局，二次解码秒级 + 300MB 级显存不值当）。触发判据与下方换画
        // 判据一致（zoom×ppp > image_full_threshold，config 可调、默认
        // 2.0）：full 是 ×3 密度纹理，badge 300%（采样比 zoom×ppp/3 = 1）
        // 起逐纹素直出、Lanczos 特征完整；200%~300% 为 0.67~1× 轻微缩
        // 采样（静止图无感）；判据用 >，若恰取落地档值会因浮点表示踩
        // 空，留余量防临界抖动。
        // 就绪后下帧无缝换画。img_source 由
        // play_image/load_extracted/heal 记录，切视频即清（见 extract）----
        let native_max = native.max_elem() as u32;
        let ppp = ui.ctx().pixels_per_point();
        if native_max <= self.cfg.image.image_max_dim
            && zoom * ppp > self.cfg.image.image_full_threshold
            && self.img.is_static(key)
            && !self.img.has_full(key)
            && !self.img.is_full_pending(key)
            && !self.img.is_full_failed(key)
        {
            if let Some((src_key, source, name)) = self.img_source.as_ref() {
                if *src_key == key {
                    let (source, name) = (source.clone(), name.clone());
                    // 预放大倍率（ppp×3）由 ImageService 按屏幕 DPI 内部取值；
                    // 观感增强 = [isp.*] 配置（默认开：full 档跑完整链
                    // csc→降噪（算法可切换）→锐化→csc→放大→防振铃，见 isp::Tier）
                    crate::isp::set_dump_dir(&crate::cache::cache_dir(&self.cfg));
                    self.img.request_full(key, source, &name, self.cfg.isp.clone());
                }
            }
        }

        // ---- 交互：先改 zoom/pan，绘制时统一 clamp ----
        // 拖拽平移（fit 模式图像不大于视口，clamp 会归零，无副作用）
        if resp.dragged() {
            self.img_view.pan += resp.drag_delta();
        }
        // 滚轮缩放（上滚放大；fit 态先落地为当前倍率再乘，与快捷键缩放
        // 同款语义——zoom 已 unwrap_or(fit)；锚光标）。缩小方向触底落地：
        // 下一步倍率 ≤ fit 直接回适应窗口并闪现提示。fit_scale 不封顶
        // （小图 fit>1 放大铺满）→ 判据对任何图统一成立；max(MIN_ZOOM)
        // 兜底病态小视口（fit < MIN_ZOOM）下永不触发的卡死
        if wheel_zoom != 0.0 {
            if let Some(pos) = wheel_anchor {
                // ×1.25 与键盘 +/−（nav.rs）同档；1.25×0.8=1 一步精确抵消
                let factor = if wheel_zoom > 0.0 { 1.25 } else { 1.0 / 1.25 };
                if factor < 1.0 && (zoom * factor).max(MIN_ZOOM) <= fit {
                    self.img_view = ImgView::default();
                    self.img_fit_flash = Some(std::time::Instant::now());
                } else {
                    self.img_zoom_at(zoom, factor, pos, video);
                }
            }
        }
        // 双击：适应窗口 ↔ 100%（锚光标；非全屏——全屏走回车/Esc）
        if resp.double_clicked() {
            let cursor = ui
                .input(|i| i.pointer.latest_pos())
                .unwrap_or_else(|| video.center());
            match self.img_view.zoom {
                // fit → 100%：光标下的图像点保持不动。
                // 100% = 纹素:物理像素 1:1（zoom=1/ppp）——zoom 是相对
                // 基础纹理像素的倍率，显示物理尺寸 = 纹理×zoom×ppp；
                // 写 1.0 会在高 DPI 屏过扫 ×ppp 且误触 full 升级
                None => {
                    let z100 = 1.0 / ppp;
                    let pan = zoom_pan(self.img_view.pan, fit, z100, cursor - video.center());
                    self.img_view = ImgView {
                        zoom: Some(z100),
                        pan,
                    };
                }
                // 100%（或任意倍率）→ 适应窗口
                Some(_) => {
                    self.img_view = ImgView::default();
                    self.img_fit_flash = Some(std::time::Instant::now());
                }
            }
        }

        // 交互段（拖拽/滚轮/双击）刚更新过 self.img_view：此处必须重取
        // zoom。函数开头取的局部 zoom 是交互前旧值，拿"旧 zoom × 新 pan"
        // 绘制会几何错位一帧（每次缩放画面跳动一下的根因），下一帧才恢复
        // （上方触发块用旧值仅晚一帧发起解码，无碍）
        let zoom = self.img_view.zoom.unwrap_or(fit);
        // ---- 绘制：图像中心 clamp 在视口内（拖不丢，总有部分可见）----
        self.img_view.pan = clamp_pan(self.img_view.pan, native * zoom, video);
        if !visible {
            return;
        }
        // full 纹理选画：矩形/UV 按基础纹理算（同宽高比 → 屏幕矩形与
        // 全图 UV 对两种分辨率通用，切换无缩放跳变）。仅当屏幕物理像素
        // 超过基础纹理 image_full_threshold 倍（与上方触发判据一致）才换
        // full 纹理——默认 2.0 即 badge 200% 起由 ×ppp×3 的 full 接管，
        // badge 300%（采样比 = 1）处逐纹素直出；200%~300% 轻微缩采样
        // 静止图无感。屏幕密度按物理像素算：DPI 缩放下
        // 1 逻辑像素 = ppp 物理像素
        let ppp = ui.ctx().pixels_per_point();
        let screen_px = (native * zoom * ppp).max_elem();
        // 换画阈值同触发阈值：image_full_threshold 配置（默认 2.0 =
        // badge 200% 滚轮档），两处判据必须一致否则触发/换画错位
        let want_full = screen_px > native.max_elem() * self.cfg.image.image_full_threshold;
        let full = want_full.then(|| self.img.full_tex(key)).flatten();
        // 换画事件：同 key 下 base↔full 切换时才打印一条（切图时新 key
        // 静默重置，不逐帧刷屏），与"发起高清解码/纹理上传 full"串联成链
        let pick = (key, full.is_some());
        if self.img_pick_full.is_some_and(|(k, _)| k == key) && self.img_pick_full != Some(pick) {
            let desc = full.as_ref().map_or_else(
                || "→ base".to_string(),
                |t| {
                    format!(
                        "→ full {}x{}",
                        t.size_vec2().x as i32,
                        t.size_vec2().y as i32
                    )
                },
            );
            tracing::debug!(
                "换画[{key:?}] badge={:.0}% base={}x{} {desc}",
                zoom * ppp * 100.0,
                native.x as i32,
                native.y as i32
            );
        }
        self.img_pick_full = Some(pick);
        let tex = full.unwrap_or(tex);
        // 物理像素对齐：100%（纹素:物理像素 1:1）下矩形若落在分数物理
        // 坐标（逻辑坐标 ×ppp 常见 .5），双线性把每个输出像素变成相邻
        // 纹素的加权混合 → 整幅均匀发糊；尺寸的 f32 误差（如
        // 3392/1.5×1.5=3391.9995）还会让 LOD 微偏混入 mip1。egui 只对
        // 文字自动像素对齐，自绘 mesh 必须自己 snap：物理空间取整换回
        // 逻辑坐标——100% 即严格 1 纹素 = 1 物理像素；其余倍率仅产生
        // <0.5px 偏移（顺带消除拖拽时的亚像素爬动）。
        let raw = egui::Rect::from_center_size(video.center() + self.img_view.pan, native * zoom);
        let snapped =
            egui::Rect::from_min_max((raw.min * ppp).round() / ppp, (raw.max * ppp).round() / ppp);
        let rect = if snapped.width() > 0.0 && snapped.height() > 0.0 {
            snapped
        } else {
            raw
        };
        let mut mesh = egui::Mesh::with_texture(tex.id());
        mesh.add_rect_with_uv(
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        // painter_at 以媒体区裁剪：放大后超出部分不画到面板外
        ui.painter_at(video).add(egui::Shape::mesh(mesh));
        // 成功绘制即刷新防闪快照（纹理 Arc 克隆，廉价）：下次切换在解码间隙
        // 原样重画此画面。since=now → elapsed 重新从 0 计"等待下一张"时长
        self.hold_img = Some(HoldImg {
            tex: tex.clone(),
            rect,
            since: std::time::Instant::now(),
        });
        // ---- Alt+左键像素探针（原图像素值，非显示纹理插值）----
        // 切图即清除（探针锚定 key）；base↔full 纹理切换与缩放平移不漂移
        // （uv 归一化坐标，rect 同宽高比变化下映射不变）
        if self.probe.as_ref().is_some_and(|p| p.key != key) {
            self.probe = None;
        }
        if resp.clicked() && ui.input(Self::click_modifiers).alt {
            if let Some(pos) = resp.interact_pointer_pos().filter(|p| rect.contains(*p)) {
                self.probe = Some(PixelProbe {
                    uv: (pos - rect.min) / rect.size(),
                    key,
                });
            }
        }
        let probe = self.probe.clone().filter(|p| p.key == key);
        if let Some(p) = probe {
            // raw 软解序列：探针走 rawdec 读源取**存储原值**（与对比模式 raw
            // 栏同一链路：Alt+点击 → request_probe → poll → RawProbe 读数），
            // 不走 orig-lru（raw 无"原图"纹理）；帧号 = 当前游标
            let raw_kind = self.img.raw_seq(key).map(|seq| PaneKind::Raw(seq.info.clone()));
            if let Some(PaneKind::Raw(info)) = &raw_kind {
                let (seq, info) = (self.img.raw_seq(key).unwrap(), info.clone());
                let idx = self.img.raw_cursor(key).map(|c| c.0).unwrap_or(0);
                self.rawdec.request_probe(key, &seq.source, &info, idx, p.uv);
                self.paint_probe(ui, video, rect, &p, p.key, &PaneKind::Raw(info));
            } else {
                self.paint_probe(ui, video, rect, &p, p.key, &PaneKind::Image);
            }
        }
        // ---- 模式指示徽标（媒体区右下角）：缩放态常驻倍率百分比（100% =
        // 纹素:物理像素 1:1 基准，故乘 ppp）；落回适应窗口闪现"适应窗口"
        // 约 1s（提示"再滚=翻页"）；fit 阅读态无徽标。闪现期内驱动重绘，
        // 到期徽标才消失。
        // 多帧 raw 帧位置"帧 3/12"（§23.8.1，与对比模式帧徽标同心智）拼在
        // 同一徽标前段——单帧 raw / 普通图片不显示
        let frame_tag = self
            .img
            .raw_cursor(key)
            .filter(|(_, n)| *n > 1)
            .map(|(cur, n)| format!("帧 {}/{}  ", cur + 1, n))
            .unwrap_or_default();
        if let Some(z) = self.img_view.zoom {
            self.paint_badge(ui, video, &format!("{frame_tag}{}%", (z * ppp * 100.0).round()));
        } else if !frame_tag.is_empty() {
            self.paint_badge(ui, video, frame_tag.trim_end());
        } else if let Some(t) = self.img_fit_flash {
            if t.elapsed() < std::time::Duration::from_secs(1) {
                self.paint_badge(ui, video, "适应窗口");
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
    }

    /// 多图对比视图（compare.rs 会话渲染）：网格分栏 + 共享 zoom/center +
    /// 每栏独立交互（点击换主栏、拖拽平移、滚轮锚缩放）。raw 栏走软解
    /// 纹理服务，帧徽标显示游标错位。
    /// 交互语义（方案 A）：zoom = 相对各栏 fit 的倍率（None=适应窗口），
    /// center = 视口中心指向的归一化图像坐标——不同分辨率图内容对齐；
    /// 滚轮 fit 态=整组滑动（与单图翻页习惯一致），缩放态/Ctrl=悬停栏锚缩放
    pub(super) fn compare_view(
        &mut self,
        ui: &mut egui::Ui,
        _resp: &egui::Response,
        video: egui::Rect,
    ) {
        let n = match self.compare.as_ref() {
            Some(s) => s.panes.len(),
            None => return,
        };
        let cells = grid_cells(video, n);
        // 探针清理：锚定图已不在当前窗口（整组滑动/改栏数）即失效
        let probe_alive = self.probe.as_ref().is_some_and(|p| {
            self.compare
                .as_ref()
                .is_some_and(|s| s.panes.iter().any(|sp| sp.key == p.key))
        });
        if !probe_alive {
            self.probe = None;
        }
        let ppp = ui.ctx().pixels_per_point();
        let amber = if ui.visuals().dark_mode {
            AMBER_DARK
        } else {
            AMBER_LIGHT
        };
        // ---- 滚轮先取（fit 态=整组滑动，缩放态留给栏内锚缩放）----
        // 闸门必须是"矩形含指针"而非父响应 hovered()：对比各栏
        // allocate_rect(click_and_drag) 是交互子控件，会把父控件 hover 劫走
        // （单图模式图片是纯 Mesh 无交互子控件，故无此问题）
        let mut wheel = 0.0f32;
        let mut wheel_pos = None;
        if ui.rect_contains_pointer(video) {
            let (dy, pos, ctrl) = ui.input(|i| {
                let mut dy = 0.0_f32;
                let mut ctrl = i.modifiers.ctrl;
                for e in &i.events {
                    if let egui::Event::MouseWheel {
                        delta, modifiers, ..
                    } = e
                    {
                        dy += delta.y;
                        ctrl |= modifiers.ctrl;
                    }
                }
                (dy, i.pointer.latest_pos(), ctrl)
            });
            let zoomed = ctrl || self.compare.as_ref().is_some_and(|s| s.zoom.is_some());
            if dy != 0.0 && !zoomed {
                // fit 态裸滚轮 = 整组滑动（上滚=上一个，与单图模式同向），
                // 节流同款（wheel_switch_secs）
                let now = ui.input(|i| i.time);
                if now - self.wheel_last >= self.cfg.ui.wheel_switch_secs {
                    self.wheel_last = now;
                    let dir = if dy > 0.0 { -1 } else { 1 };
                    self.compare_slide(dir);
                }
            } else if dy != 0.0 {
                wheel = dy;
                wheel_pos = pos;
            }
        }
        let master0 = self.compare.as_ref().map(|s| s.master).unwrap_or(0);
        let wheel_used = std::cell::Cell::new(false);
        for i in 0..n {
            let Some(cell) = cells.get(i) else { break };
            // 栏内数据快照（会话借用随即结束，绘制/交互段要 &mut）
            let (key, kind) = {
                let s = self.compare.as_ref().unwrap();
                let p = &s.panes[i];
                (p.key, p.kind.clone())
            };
            let pr = ui.allocate_rect(*cell, egui::Sense::click_and_drag());
            let mut set_master = false;
            let mut probe_click: Option<egui::Pos2> = None;
            let mut drag = egui::Vec2::ZERO;
            if pr.clicked() {
                set_master = true;
                // Alt+左键像素探针取点（原始屏幕坐标，uv 换算在栏内图像
                // 矩形算出后做；图像栏读 orig-lru、raw 栏走 rawdec 按需读源）
                if ui.input(Self::click_modifiers).alt {
                    probe_click = pr.interact_pointer_pos();
                }
            }
            if pr.dragged() {
                drag = pr.drag_delta();
            }
            // 双击 = 整组回适应（单图模式双击是"适应↔100%"切换；对比无
            // 单一 100% 语义，双击只承担回适应一职，0 键负责主栏 100%）
            if pr.double_clicked() {
                if let Some(s) = self.compare.as_mut() {
                    s.zoom = None;
                    s.center = egui::vec2(0.5, 0.5);
                }
            }
            let (zoom_s, center_s) = {
                let s = self.compare.as_ref().unwrap();
                (s.zoom, s.center)
            };
            match &kind {
                PaneKind::Image => {
                    // frame_ex：主栏 true（拥有 full 槽、可弃旧槽），非主栏
                    // false（每帧轮流 frame 若人人弃槽会把主栏 full 抖掉）
                    let Some((tex, rest)) = self.img.frame_ex(key, i == master0) else {
                        self.draw_pane_text(ui, cell, "正在解码图片…（非流式包等待解压落地）");
                        if set_master {
                            self.compare.as_mut().unwrap().master = i;
                        }
                        continue;
                    };
                    if let Some(rest) = rest {
                        ui.ctx().request_repaint_after(rest);
                    }
                    let native = tex.size_vec2();
                    let fit = fit_scale(*cell, native);
                    // 主栏 fit 记录（0 键"主栏 100%"换算依据；每帧覆盖）
                    if i == master0 {
                        if let Some(s) = self.compare.as_mut() {
                            s.master_fit = Some((native * fit, native));
                        }
                    }
                    // full 纹理选画 + 升级触发（仅主栏，判据同单图 image_view；
                    // 对比视图受 image_compare_full_resample_enable 开关控制，
                    // 默认关——对比的目的是同屏看差异，base 档纹理已够用，
                    // full 档主栏与 base 档副栏锐度不一致反而干扰判断）
                    let zoom = zoom_s.unwrap_or(fit);
                    let native_max = native.max_elem() as u32;
                    if self.cfg.image.image_compare_full_resample_enable
                        && i == master0
                        && native_max <= self.cfg.image.image_max_dim
                        && zoom * ppp > self.cfg.image.image_full_threshold
                        && self.img.is_static(key)
                        && !self.img.has_full(key)
                        && !self.img.is_full_pending(key)
                        && !self.img.is_full_failed(key)
                    {
                        let s = self.compare.as_ref().unwrap();
                        let p = &s.panes[i];
                        let (source, name2) = (p.source.clone(), p.name.clone());
                        crate::isp::set_dump_dir(&crate::cache::cache_dir(&self.cfg));
                        self.img.request_full(key, source, &name2, self.cfg.isp.clone());
                    }
                    let screen_px = (native * zoom * ppp).max_elem();
                    let want_full = self.cfg.image.image_compare_full_resample_enable
                        && screen_px > native_max as f32 * self.cfg.image.image_full_threshold;
                    let full = if want_full {
                        self.img.full_tex(key)
                    } else {
                        None
                    };
                    let tex = full.unwrap_or(tex);
                    let tid = tex.id();
                    self.draw_pane_and_interact(
                        ui,
                        cell,
                        &pr,
                        i,
                        key,
                        &tid,
                        native,
                        zoom_s,
                        center_s,
                        set_master,
                        drag,
                        &wheel,
                        wheel_pos,
                        &wheel_used,
                        probe_click,
                        ppp,
                        video.width(),
                        &kind,
                    );
                }
                PaneKind::Raw(info) => {
                    let native = egui::vec2(info.w as f32, info.h as f32);
                    // 主栏 fit 记录（raw 栏也可为主栏；0 键换算依据）
                    if i == master0 {
                        let fit = fit_scale(*cell, native);
                        if let Some(s) = self.compare.as_mut() {
                            s.master_fit = Some((native * fit, native));
                        }
                    }
                    let tid = self.rawdec.frame(key).map(|t| t.tex.id());
                    match tid {
                        Some(tid) => {
                            self.draw_pane_and_interact(
                                ui,
                                cell,
                                &pr,
                                i,
                                key,
                                &tid,
                                native,
                                zoom_s,
                                center_s,
                                set_master,
                                drag,
                                &wheel,
                                wheel_pos,
                                &wheel_used,
                                probe_click,
                                ppp,
                                video.width(),
                                &kind,
                            );
                        }
                        None => {
                            // 解码失败（确定性）显示错误；否则解码中占位
                            let msg = self.rawdec.err(key).cloned();
                            match msg {
                                Some(e) => self.draw_pane_text(ui, cell, &format!("解码失败：{e}")),
                                None => self.draw_pane_text(ui, cell, "解码中…"),
                            }
                            if set_master {
                                self.compare.as_mut().unwrap().master = i;
                            }
                        }
                    }
                    // 帧徽标：多帧 raw 栏右下角显示"游标钳制后帧号/总帧数"
                    if info.frame_count > 1 {
                        let s = self.compare.as_ref().unwrap();
                        let cur = s.cursor.min(info.frame_count - 1) + 1;
                        self.paint_badge(ui, *cell, &format!("{}/{}", cur, info.frame_count));
                    }
                }
                PaneKind::RawErr(msg) | PaneKind::Unsupported(msg) => {
                    // 错误/不参与文案直接占整栏（raw 配置错误 / 动画 webp）
                    let rect = egui::Rect::from_min_size(
                        cell.left_top() + egui::vec2(4.0, 18.0),
                        egui::vec2(cell.width() - 8.0, cell.height() - 22.0),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        ui.label(
                            egui::RichText::new(msg)
                                .small()
                                .color(ui.visuals().warn_fg_color),
                        );
                    });
                    if set_master {
                        self.compare.as_mut().unwrap().master = i;
                    }
                }
            }
        }
        // 名称徽标统一压栈绘制（在纹理之上）：主栏琥珀、其余弱化
        let master = self.compare.as_ref().map(|s| s.master).unwrap_or(0);
        for i in 0..n {
            let Some(cell) = cells.get(i) else { break };
            // 主栏琥珀描边标识当前主栏（Inside 收边防被相邻栏裁剪；
            // 与徽标同色系，覆盖全部栏型——占位/错误栏也可为主栏）
            if i == master {
                ui.painter_at(*cell).rect_stroke(
                    *cell,
                    0.0,
                    egui::Stroke::new(1.0, amber),
                    egui::StrokeKind::Inside,
                );
            }
            let name = self.compare.as_ref().unwrap().panes[i].name.clone();
            let prefix = if i == master { "★ " } else { "" };
            ui.painter_at(*cell).text(
                cell.left_top() + egui::vec2(4.0, 2.0),
                egui::Align2::LEFT_TOP,
                format!("{prefix}{name}"),
                egui::TextStyle::Small.resolve(ui.style()),
                if i == master {
                    amber
                } else {
                    ui.visuals().weak_text_color()
                },
            );
        }
    }

    /// 对比栏的纹理绘制 + 共享 zoom/center 交互（图像栏与 raw 栏共用：
    /// 两者都以 (native, tex_id) 抽象，差异只在纹理来源）
    #[allow(clippy::too_many_arguments)]
    fn draw_pane_and_interact(
        &mut self,
        ui: &mut egui::Ui,
        cell: &egui::Rect,
        pr: &egui::Response,
        i: usize,
        key: ImgKey,
        tex_id: &egui::TextureId,
        native: egui::Vec2,
        zoom_in: Option<f32>,
        center_in: egui::Vec2,
        set_master: bool,
        drag: egui::Vec2,
        wheel: &f32,
        wheel_pos: Option<egui::Pos2>,
        wheel_used: &std::cell::Cell<bool>,
        probe_click: Option<egui::Pos2>,
        ppp: f32,
        media_w: f32,
        kind: &PaneKind,
    ) {
        let fit = fit_scale(*cell, native);
        // ---- 交互先于绘制（同 image_view：改完 zoom/center 绘制统一 clamp）----
        if set_master {
            self.compare.as_mut().unwrap().master = i;
        }
        // 拖拽平移：图像跟手 → 视口中心指向的图像坐标反向移动，
        // 按本栏 clamp（用户看到的即所限，其它栏绘制时各自 clamp）
        if drag != egui::Vec2::ZERO {
            // zoom 语义 = 相对各栏 fit 的倍率（Some(1.0)=fit，与
            // sync_zoom_step 底界一致）；此前误用 native*z（100% 基准），
            // 多栏小 fit 时第一档就跳到原生大小
            let disp = native * fit * zoom_in.unwrap_or(1.0);
            let c = center_in - drag / disp;
            self.compare.as_mut().unwrap().center = clamp_center(c, disp, cell.size());
        }
        // 滚轮锚缩放：悬停栏为交互栏（fit 态滚轮已在 compare_view 顶部
        // 消费为整组滑动，这里只收缩放态/Ctrl 的量）
        if *wheel != 0.0 && !wheel_used.get() && pr.hovered() {
            if let Some(pos) = wheel_pos.filter(|p| cell.contains(*p)) {
                let factor = if *wheel > 0.0 { 1.25 } else { 1.0 / 1.25 };
                if let Some(nz) = sync_zoom_step(zoom_in, factor) {
                    let disp_b = native * fit * zoom_in.unwrap_or(1.0);
                    let disp_a = native * fit * nz;
                    let delta = pos - cell.center();
                    let c = sync_zoom_center(center_in, delta, disp_b, disp_a);
                    let s = self.compare.as_mut().unwrap();
                    s.zoom = Some(nz);
                    s.center = clamp_center(c, disp_a, cell.size());
                } else {
                    // 缩小触底（≤fit）落回适应窗口
                    let s = self.compare.as_mut().unwrap();
                    s.zoom = None;
                    s.center = egui::vec2(0.5, 0.5);
                }
                wheel_used.set(true);
            }
        }
        // ---- 绘制：交互段可能刚改过 zoom/center，重取最新值 ----
        let (zoom_v, center_v) = {
            let s = self.compare.as_ref().unwrap();
            (s.zoom, s.center)
        };
        let disp = native * fit * zoom_v.unwrap_or(1.0);
        let center = clamp_center(center_v, disp, cell.size());
        let mut raw = pane_image_rect(*cell, disp, center);
        // 物理像素 snap（同 image_view：100% 态防双线性发糊/拖拽亚像素爬动）
        let snapped =
            egui::Rect::from_min_max((raw.min * ppp).round() / ppp, (raw.max * ppp).round() / ppp);
        if snapped.width() > 0.0 && snapped.height() > 0.0 {
            raw = snapped;
        }
        let mut mesh = egui::Mesh::with_texture(*tex_id);
        mesh.add_rect_with_uv(
            raw,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        ui.painter_at(*cell).add(egui::Shape::mesh(mesh));
        // ---- 直方图覆盖层（Ctrl+H，与单图模式共用开关）：每栏各画缩小版 ----
        // 尺寸按 栏宽/媒体区宽 比例缩放——直方图占所在区域的显示比例与单图
        // 模式一致（单图 320/媒体宽），2~6 栏自然逐级缩小、6 栏最小；下限
        // 64px 防小窗下完全不可读。未就绪静默跳过（多栏不堆状态文案）
        if self.histogram_on {
            let hw = (cell.width() * 320.0 / media_w).clamp(64.0, 320.0);
            let hh = hw * (150.0 / 320.0);
            let rect = egui::Rect::from_min_size(
                cell.left_bottom() + egui::vec2(6.0, -(hh + 6.0)),
                egui::vec2(hw, hh),
            );
            match kind {
                PaneKind::Image => {
                    if let Some(h) = self.img.histogram(key) {
                        draw_histogram(ui, *cell, rect, h, "直方图");
                    }
                }
                PaneKind::Raw(_) => {
                    // 与显示纹理同源同帧（保留旧帧期间直方图同旧，无错位）
                    if let Some(t) = self.rawdec.frame(key) {
                        draw_histogram(ui, *cell, rect, &t.hist, "直方图");
                    }
                }
                _ => {}
            }
        }
        // ---- Alt+左键像素探针（单图/对比共用）：取点 + 绘制 ----
        // uv 归一化坐标在栏内图像矩形上换算；图像栏读 orig-lru，raw 栏走
        // rawdec 按需读源解析（rawprobe 线程，读存储原值不做转换）
        if let Some(pos) = probe_click.filter(|_| raw.width() > 0.0 && raw.height() > 0.0) {
            self.probe = Some(PixelProbe {
                uv: (pos - raw.min) / raw.size(),
                key,
            });
        }
        // 绘制条件：本栏是发起栏恒显示；跨栏同步 = 同类栏且分辨率相同——
        // 图像↔图像按 orig-lru native 尺寸、raw↔raw 按 RawFrameInfo 尺寸
        // （同分辨率下同一 uv 即同一像素坐标）；图像与 raw 读数语义不同
        // （RGB/YUV 插值产物 vs 存储原值），互不同步
        let probe = self.probe.clone().filter(|p| {
            if p.key == key {
                return true;
            }
            let s = self.compare.as_ref().unwrap();
            let Some(ka) = s
                .panes
                .iter()
                .find(|q| q.key == p.key)
                .map(|q| q.kind.clone())
            else {
                return false;
            };
            match (&ka, kind) {
                (PaneKind::Image, PaneKind::Image) => {
                    self.img.native_size(p.key).is_some()
                        && self.img.native_size(p.key) == self.img.native_size(key)
                }
                (PaneKind::Raw(a), PaneKind::Raw(b)) => a.w == b.w && a.h == b.h,
                _ => false,
            }
        });
        if let Some(p) = probe {
            // raw 栏探针按需读源（异步）：帧游标或取样点变化即重发，未
            // 就绪期间显示"读取中…"；同步显示的 raw 栏各取各的文件像素
            if let PaneKind::Raw(info) = kind {
                let idx = self.rawdec.frame(key).map(|t| t.idx).unwrap_or(0);
                if !self
                    .rawdec
                    .probe(key)
                    .is_some_and(|e| e.idx == idx && e.uv == p.uv)
                {
                    let source = self.compare.as_ref().unwrap().panes[i].source.clone();
                    self.rawdec.request_probe(key, &source, info, idx, p.uv);
                }
            }
            self.paint_probe(ui, *cell, raw, &p, key, kind);
        }
    }

    /// 对比栏等待/占位绘制：栏内居中一行弱化文案（解码中/解码失败/错误）
    fn draw_pane_text(&self, ui: &mut egui::Ui, cell: &egui::Rect, text: &str) {
        ui.put(
            egui::Rect::from_center_size(cell.center(), egui::vec2(cell.width() - 12.0, 24.0)),
            egui::Label::new(egui::RichText::new(text).weak()),
        );
    }

    /// 媒体区右下角小徽标（黑底半透明圆角 + 白字）：缩放模式指示用
    fn paint_badge(&self, ui: &egui::Ui, area: egui::Rect, text: &str) {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_string(), font, egui::Color32::WHITE);
        let pad = 6.0;
        let size = galley.size() + egui::vec2(pad * 2.0, pad);
        let margin = 8.0;
        let rect = egui::Rect::from_min_size(
            area.right_bottom() - size - egui::vec2(margin, margin),
            size,
        );
        let painter = ui.painter_at(area);
        painter.rect_filled(rect, 4.0, egui::Color32::from_black_alpha(160));
        painter.galley(
            rect.left_top() + egui::vec2(pad, pad * 0.5),
            galley,
            egui::Color32::WHITE,
        );
    }

    /// 像素探针绘制（单图媒体区 / 对比栏共用）：小十字光标 + 悬浮信息文字。
    /// 像素值按栏类型取真实值：图像栏读 orig-lru（`ImageService::original_pixel`
    /// 非显示纹理插值）；raw 栏读 rawdec 按需读源的**存储原值**（未位移
    /// 未插值，帧游标/取样点变化即重取，在途显示"读取中…"）。
    /// pane_key = **当前绘制栏**的 key——跨栏同步时各栏用同一个 uv 各取
    /// 各的原图像素（发起栏的 probe.key 只提供 uv，不提供读数来源）。
    /// 文字固定白字 + 黑色 8 向包边（不探测背景亮度——任何背景都可读），
    /// 锚定探针右下 10px 尽量贴近，超界折回左/上。clip = 裁剪区（媒体区
    /// 或栏）
    fn paint_probe(
        &self,
        ui: &egui::Ui,
        clip: egui::Rect,
        rect: egui::Rect,
        probe: &PixelProbe,
        pane_key: ImgKey,
        target: &PaneKind,
    ) {
        let pos = rect.min + probe.uv * rect.size();
        let painter = ui.painter_at(clip);
        // 小十字光标：过点小十字（臂长 9px，不贯穿整栏避免"分割图片"观感）；
        // 黑衬底 + 白线保证任意背景可见
        let under = egui::Stroke::new(2.5, egui::Color32::BLACK.gamma_multiply(0.7));
        let stroke = egui::Stroke::new(1.5, egui::Color32::WHITE.gamma_multiply(0.95));
        let arm = 9.0;
        for s in [under, stroke] {
            painter.line_segment(
                [egui::pos2(pos.x - arm, pos.y), egui::pos2(pos.x + arm, pos.y)],
                s,
            );
            painter.line_segment(
                [egui::pos2(pos.x, pos.y - arm), egui::pos2(pos.x, pos.y + arm)],
                s,
            );
        }
        // 信息文字按栏类型分流：图像栏 = 原图坐标 + RGB + YUV（BT.601）；
        // raw 栏 = 存储原值按格式分流（NV12/YUV420→YUV / GRAY→亮度 /
        // RGB24→RGB / BAYER→2×2）
        let text = match target {
            PaneKind::Raw(info) => {
                let (w, h) = (info.w.max(1) as f32, info.h.max(1) as f32);
                let x = ((probe.uv.x * w) as u32).min(info.w.saturating_sub(1));
                let y = ((probe.uv.y * h) as u32).min(info.h.saturating_sub(1));
                match self
                    .rawdec
                    .probe(pane_key)
                    .and_then(|e| e.res.as_ref().cloned())
                {
                    Some(Ok(rawdec::RawProbe::Nv12 { y: yv, u, v })) => {
                        format!("[{x}, {y}]  4:2:0\nY({yv}) U({u}) V({v})")
                    }
                    Some(Ok(rawdec::RawProbe::Rgb { r, g, b })) => {
                        format!("[{x}, {y}]  RGB888\nR({r}) G({g}) B({b})")
                    }
                    Some(Ok(rawdec::RawProbe::Gray { v, bits })) => {
                        format!("[{x}, {y}]  {bits}bit\nGRAY({v})")
                    }
                    Some(Ok(rawdec::RawProbe::Bayer {
                        layout,
                        block,
                        bits,
                    })) => format!(
                        "[{x}, {y}]  {layout} {bits}bit\n[{} {}]\n[{} {}]",
                        block[0][0],
                        block[0][1],
                        block[1][0],
                        block[1][1]
                    ),
                    Some(Err(e)) => format!("探针失败：{e}"),
                    None => "读取中…".to_string(),
                }
            }
            _ => match self.img.original_pixel(pane_key, probe.uv) {
                Some(((x, y), rgb)) => {
                    let (ty, tu, tv) = yuv_from_rgb(rgb);
                    // 三行紧凑：坐标 / RGB / YUV（BT.601）
                    format!(
                        "[{x}, {y}]\nR({}) G({}) B({})\nY({ty}) U({tu}) V({tv})",
                        rgb[0], rgb[1], rgb[2]
                    )
                }
                None => "原图未保留".to_string(),
            },
        };
        let font = egui::TextStyle::Monospace.resolve(ui.style());
        let galley =
            painter.layout_no_wrap(text.clone(), font.clone(), egui::Color32::WHITE);
        let mut anchor = pos + egui::vec2(10.0, 10.0);
        if anchor.x + galley.size().x > clip.right() {
            anchor.x = (pos.x - 10.0 - galley.size().x).max(clip.left() + 2.0);
        }
        if anchor.y + galley.size().y > clip.bottom() {
            anchor.y = (pos.y - 10.0 - galley.size().y).max(clip.top() + 2.0);
        }
        // 黑色 8 向包边（±1px）：白字任何背景可读，无需探测底色
        let outline =
            painter.layout_no_wrap(text, font, egui::Color32::BLACK.gamma_multiply(0.8));
        for (dx, dy) in [
            (-1.0, 0.0),
            (1.0, 0.0),
            (0.0, -1.0),
            (0.0, 1.0),
            (-1.0, -1.0),
            (1.0, -1.0),
            (-1.0, 1.0),
            (1.0, 1.0),
        ] {
            painter.galley(anchor + egui::vec2(dx, dy), outline.clone(), egui::Color32::BLACK);
        }
        painter.galley(anchor, galley, egui::Color32::WHITE);
    }

    /// 锚点缩放：保持锚点下的图像点不动（锚点 rel 相对视口中心）。
    /// 滚轮/快捷键共用；倍率 clamp 在 [MIN_ZOOM, MAX_ZOOM]
    fn img_zoom_at(
        &mut self,
        cur_zoom: f32,
        factor: f32,
        anchor: egui::Pos2,
        viewport: egui::Rect,
    ) {
        let new_zoom = (cur_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.img_view.pan = zoom_pan(
            self.img_view.pan,
            cur_zoom,
            new_zoom,
            anchor - viewport.center(),
        );
        self.img_view.zoom = Some(new_zoom);
    }

    /// 快捷键缩放一步（锚视口中心）：factor > 1 放大，< 1 缩小。
    /// fit 模式先落地为当前 fit 倍率再乘（视口变化时 fit 是实时值）
    pub(super) fn img_zoom_step(&mut self, factor: f32) {
        let Some(key) = self.tex_image_key() else {
            return;
        };
        let viewport = self.img_viewport;
        if !viewport.is_finite() || viewport.width() <= 0.0 || viewport.height() <= 0.0 {
            return;
        }
        let Some((tex, _)) = self.img.frame(key) else {
            return;
        };
        let fit = fit_scale(viewport, tex.size_vec2());
        let cur = self.img_view.zoom.unwrap_or(fit);
        self.img_zoom_at(cur, factor, viewport.center(), viewport);
    }

    /// 快捷键直接设倍率：Some(z)=逻辑倍率（1.0=100%，锚视口中心。内部
    /// 换算为纹素 1:1 的 1/ppp，与双击同语义）；None = 适应窗口
    pub(super) fn img_zoom_to(&mut self, target: Option<f32>) {
        let Some(key) = self.tex_image_key() else {
            return;
        };
        let viewport = self.img_viewport;
        if !viewport.is_finite() {
            return;
        }
        match target {
            None => {
                self.img_view = ImgView::default();
                self.img_fit_flash = Some(std::time::Instant::now());
            }
            Some(z) => {
                let Some((tex, _)) = self.img.frame(key) else {
                    return;
                };
                let z = z / self.img.ppp();
                let fit = fit_scale(viewport, tex.size_vec2());
                let cur = self.img_view.zoom.unwrap_or(fit);
                self.img_view.pan = zoom_pan(
                    self.img_view.pan,
                    cur,
                    z,
                    viewport.center() - viewport.center(),
                );
                self.img_view.zoom = Some(z);
            }
        }
    }

    pub(super) fn controls(&mut self, ui: &mut egui::Ui) {
        #[derive(Default)]
        struct Act {
            /// 重播当前项（销毁播放器/丢图片缓存后重新装载，replay_current）
            replay: bool,
            /// < > 按钮的方向步进（±1；对比模式 = 整组滑动）
            step: i32,
            /// 未播放态中键 ▶「从第一项开始播放」——与 step 分立的动作
            /// （step 在对比模式被重映射为组滑动，播放启动不能捎带）
            start: bool,
            toggle: bool,
            slide: bool,
            loop_toggle: bool,
            /// 对比模式中键 ▶/||「整组自动翻页开关」——与空格快捷键
            /// 共用 compare_toggle_autoplay（同动作同状态，不会漂移）
            compare_autoplay: bool,
        }
        let mut act = Act::default();

        // seekbar 已拆为独立底部面板（mod.rs，仅视频播放中 show）：图片模式
        // 下整个 seekbar 面板不显示，controls 面板内只剩按钮行，不再需要旧
        // 单面板方案的 18px 隐形占位；面板高度恒定 6+34+6=46。
        //
        // 下部：按钮行——播放/暂停按钮在整行内水平居中（按钮中心=窗口中
        // 线），音量组右对齐到行右缘。居中用 egui_alignments 的 Aligner +
        // Bounds::max_rect()：以整行（max_rect）为参照居中，忽略行内已被
        // 音量组占用的剩余空间——音量组先画也不影响按钮组落点。
        //
        // 居中原理＝egui 官方 sizing-pass 两遍布局（egui 面板/窗口自动定宽
        // 的同款机制）：首帧隐形测量按钮组实际宽度并丢弃该帧，次帧起按实测
        // 宽度精确定位；组宽变化（字体/DPI/按钮尺寸）时自动重测。无手估
        // 像素、无逐帧反馈计算。
        //
        // ⚠ 行带用 allocate_ui_with_layout 固定 34px 高，而非 ui.horizontal：
        // 自动高度面板的"当帧可用高度"来自上一帧面板高度，若行高放任自流，
        // 会与 Aligner 的记忆尺寸形成收缩反馈（实测图片模式面板被压矮
        // 8px、按钮溢出绘制）。
        // 子项一律显式 34px 等高；行带交叉轴 Min/Center 对 rect 无影响
        // （子项撑满行高），但子 ui 若自行指定交叉轴会传导给 Button 的
        // 文本对齐（见音量组 ⚠ 注释）。
        // 图片↔视频模式按钮组都保持五槽等宽（见组内注释），切模式零位移。
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 34.0),
            egui::Layout::left_to_right(egui::Align::Min),
            |row| {
                // selected=true 时图标着色加粗（激活态高亮，如图片翻页开关开启中）
                let icon_btn =
                    |ui: &mut egui::Ui, txt: &str, tip: &str, selected: bool| -> egui::Response {
                        let mut rt = egui::RichText::new(txt).size(20.0);
                        if selected {
                            rt = rt.color(ACCENT).strong();
                        }
                        ui.add(egui::Button::new(rt).min_size(egui::vec2(48.0, 34.0)))
                            .on_hover_text(tip)
                    };
                let vol_w = 150.0;

                // 右侧音量组先画（常态显示，任意模式含未打开）：right_to_left
                // 从行右缘向左排，光标停在组左缘；Aligner 的 MaxRect 参照只看
                // max_rect 不看已占空间，故不影响按钮组居中。音量/静音有
                // 预设语义（真相在 cfg，播放器创建时统一应用），不按模式隐藏。
                // ⚠ 交叉轴必须 Center：egui 0.36 Button 内部文本对齐默认继承
                // 所在 ui 的 layout 交叉轴（atom_layout.rs align2 回退）——用
                // Min 会让 ♪ 在 34px 按钮内贴顶（字形上移 ~6px）。膨胀反馈
                // 的真凶是行带不固定高，已由上方 34px 行带切断，Center 安全。
                // ♪ 用雅黑字形（🔊🔇 emoji 雅黑无字形且 egui 不光栅化彩色
                // emoji → 豆腐块）。静音真相在 cfg.player.muted：未播放/未开
                // 文件也可预设，播放器在场才下发、创建时统一应用；静音时 ♪ 叠
                // 删除线，拖动滑条即解除
                row.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let mut vol = self.cfg.player.volume;
                    // 右到左布局先加在最右：音量数字只读 label 占位（不可
                    // 输入，文本在滑条更新后画到该槽，即滑条右侧）
                    // 高度 34 与行带等高（数字画在槽的 left_center，天然居中）
                    let (num_rect, _) =
                        ui.allocate_exact_size(egui::vec2(26.0, 34.0), egui::Sense::hover());
                    // 高度固定 34：不用 available_height()——它取自上一帧面板
                    // 高度，自动高度面板下会反馈放大（同上 ⚠）；轨道在 34px
                    // 槽内垂直居中，观感与按钮一致
                    let resp = ui.add_sized(
                        [vol_w - 40.0 - 26.0, 34.0],
                        egui::Slider::new(&mut vol, 0..=100).show_value(false),
                    );
                    if resp.changed() {
                        self.cfg.player.volume = vol;
                        if let Some(p) = &self.player {
                            p.set_volume(vol); // 内部会顺带解除静音
                        }
                        // 拖动即解除静音：cfg 真相同步清（set_volume 已对
                        // mpv 下发 mute=no，此处只管 cfg 与 UI 图标一致）
                        self.cfg.player.muted = false;
                    }
                    // 数字 label：只读展示（本帧最新值，无输入框交互）
                    ui.painter().text(
                        num_rect.left_center(),
                        egui::Align2::LEFT_CENTER,
                        vol.to_string(),
                        egui::FontId::proportional(12.5),
                        egui::Color32::GRAY,
                    );
                    // ♪ 独立 toggle 按钮（滑条左侧）：点击翻转静音，
                    // 未播放也可用（只改 cfg，播放器创建时生效）。
                    // fill 全透明：不显示按钮底色方框，只留字形
                    let muted = self.cfg.player.muted;
                    let mut icon = egui::RichText::new("♪").size(18.0);
                    if muted {
                        icon = icon.strikethrough();
                    }
                    let tip = if muted {
                        "已静音：点击恢复声音（M）"
                    } else {
                        "静音（M）"
                    };
                    if ui
                        .add(
                            egui::Button::new(icon)
                                .fill(egui::Color32::TRANSPARENT)
                                .min_size(egui::vec2(36.0, 34.0)),
                        )
                        .on_hover_text(tip)
                        .clicked()
                    {
                        self.cfg.player.muted = !self.cfg.player.muted;
                        if let Some(p) = &self.player {
                            p.set_muted(self.cfg.player.muted);
                        }
                    }
                });

                // 按钮组：整行居中（默认 AllocateType::Content 只占实测组宽，不撑
                // 行宽；首帧测量帧被 request_discard 丢弃，不可见）。
                // 槽序 [重播/隐形][<][播放][>][播放模式] 五槽等宽 48：播放键两侧各
                // 两槽，恰为组的几何中心——Aligner 居组＝播放键中心落在窗口中线。
                // 首槽在播放中/对比模式是重播键（对比=退出对比），未播放时隐形
                // 配重（无笔画、无交互）；
                // 末槽播放模式键恒实显（视频/图片/对比一致），组宽恒定，
                // 切模式零位移。中间键按当前模式分流：视频=播放/暂停、
                // 图片=自动翻页开关、对比=整组自动翻页开关、未打开=开始播放。
                // 视频↔图片/对比的唯一区别：视频播放中额外显示 seekbar
                // （音量组常态显示，任意模式一致）
                egui_alignments::Aligner::center()
                    .bounds(egui_alignments::Bounds::max_rect())
                    .show_horizontal(row, |ui| {
                        // 首槽（原隐形配重）：重播当前项——销毁播放器/丢图片
                        // 缓存后按当前配置重新装载（与配置重载的重播链路同一
                        // 代码 replay_current，见 reload_config）。对比模式重
                        // 播 = 按当前配置重载全部栏位（compare_replay，留在
                        // 对比模式）。未播放时保持隐形槽：两种形态都是 48×34，
                        // 组宽恒定，切模式零位移
                        if self.playing.is_some() || self.compare.is_some() {
                            let (txt, tip) = if self.compare.is_some() {
                                (
                                    "↺",
                                    "重载全部栏位：清缓存后按当前配置重新解码（保留对比会话）",
                                )
                            } else {
                                (
                                    "↺",
                                    "重播当前项：销毁播放器并按当前配置重新装载（图片重新解码，视频重建播放器）",
                                )
                            };
                            if icon_btn(ui, txt, tip, false).clicked() {
                                act.replay = true;
                            }
                        } else {
                            ui.allocate_exact_size(egui::vec2(48.0, 34.0), egui::Sense::hover());
                        }
                        if icon_btn(ui, "<", "上一个", false).clicked() {
                            act.step = -1;
                        }
                        if self.playing_is_image() {
                            // 图片：中间按钮=自动翻页开关（PPT 式）
                            let (txt, tip) = if self.slideshow_on {
                                ("||", "停止自动播放")
                            } else {
                                ("▶", "自动播放（翻页）")
                            };
                            if icon_btn(ui, txt, tip, self.slideshow_on).clicked() {
                                act.slide = true;
                            }
                        } else if let Some(s) = &self.compare {
                            // 对比模式：中键=整组自动翻页开关（▶/|| 状态同
                            // 空格；开时高亮与图片自动翻页按钮一致）
                            let (txt, tip) = if s.autoplay {
                                ("||", "停止整组自动翻页")
                            } else {
                                ("▶", "整组自动翻页（翻整组换下一组）")
                            };
                            if icon_btn(ui, txt, tip, s.autoplay).clicked() {
                                act.compare_autoplay = true;
                            }
                        } else if let Some(p) = &self.player {
                            let (txt, tip) = if p.paused() {
                                ("▶", "播放")
                            } else {
                                ("||", "暂停")
                            };
                            if icon_btn(ui, txt, tip, false).clicked() {
                                act.toggle = true;
                            }
                        } else {
                            // 未播放：播放按钮=开始当前标签页第一项
                            // （与 < > 的 act.step 分立——播放启动不与组
                            // 滑动捎带；对比模式在上面分支已拦截，走不到这）
                            if icon_btn(ui, "▶", "播放（从第一项开始）", false).clicked()
                            {
                                act.start = true;
                            }
                        }
                        if icon_btn(ui, ">", "下一个", false).clicked() {
                            act.step = 1;
                        }
                        // 播放模式键恒显示（视频/图片/对比/未打开一致——五槽
                        // 恒实显，组宽恒定零位移）：定格（默认，播完停末帧）→
                        // 列表（自动下一个）→ 循环。三态同色不高亮（↻ 与重播
                        // 键 ↺ 形近，图标带上标 1 = "单文件"循环区分，颜色与
                        // 其它按钮统一）。点击循环 play_mode 记忆态，与 L 键
                        // 同口径全模式通用（不按模式门控）：视频=实时切换，
                        // 图片/对比/未打开=预置下一个视频的播放模式
                        let (icon, tip) = match self.play_mode {
                            PlayMode::Hold => {
                                // ▶I：播完即停（剪辑"播到出点"隐喻）。
                                // 竖线选形两轮实测（doc/架构落地开发/07_UI控制栏布局专项.md §7.6 第三轮）：
                                // ❚ 一族上飘 1.5px；▮ 同心但宽 12 显胖；
                                // I 宽 3、顶缘与 ▶ 齐平（Δcy -0.5）定稿
                                ("▶I", "单文件播放：播完停在末帧（不循环、不自动下一个）｜点击切为列表播放（L）")
                            }
                            PlayMode::List => {
                                ("≡", "列表播放中：播完自动下一个｜点击切为循环（L）")
                            }
                            PlayMode::Loop => {
                                // ↻¹：单文件循环（上标 1 表"单文件"，与重播
                                // 键 ↺ 区分；¹ U+00B9 雅黑有字形）。原蓝色
                                // 高亮弃用：按钮组统一无 ACCENT 色
                                ("↻¹", "循环播放中：单视频无限重播｜点击切为单文件播放（L）")
                            }
                        };
                        if icon_btn(ui, icon, tip, false).clicked() {
                            act.loop_toggle = true;
                        }
                    });
            },
        );

        // 闭包外应用动作（避免嵌套借用 self）。
        // 对比模式感知：act.step = 整组滑动（与 PgUp/PgDn 同语义，
        // play_adjacent → play() 会清掉对比会话）；act.toggle 不响应——
        // 空格在对比模态被独立键表全权接管（主键表 return，无落点），
        // 按钮与空格严格同义 = 完全不响应（toggle_pause 会翻转缓存
        // 暂停态，导致 ▶/|| 图标假切换）
        if act.replay {
            // 视频/图片：重播 = 销毁播放器/丢图片缓存后重放当前项；对比模式：
            // 按当前配置重载全部栏位并留在对比模式（同一"重播 = 重新装载
            // 当前内容"语义）
            if self.compare.is_some() {
                self.compare_replay();
            } else {
                self.replay_current();
            }
        }
        if act.step != 0 {
            if self.compare.is_some() {
                self.compare_slide(act.step);
            } else {
                self.play_adjacent(act.step, act.step > 0);
            }
        }
        if act.start && self.compare.is_none() {
            self.play_adjacent(1, true);
        }
        if act.toggle && self.compare.is_none() {
            if let Some(p) = &self.player {
                p.toggle_pause();
            }
        }
        if act.slide {
            // 与空格快捷键共用同一动作（toggle_slideshow，两入口不漂移）
            self.toggle_slideshow();
        }
        // 对比模式整组自动翻页开关（控制栏 ▶/|| 中键与空格共用同一动作；
        // 非对比态内部静默返回）
        if act.compare_autoplay {
            self.compare_toggle_autoplay(ui.ctx());
        }
        // loop_toggle 语义 = 触发一次播放模式循环（L 键与按钮共用同一动作）
        if act.loop_toggle {
            self.cycle_play_mode();
        }
    }

    /// 底部进度条面板内容（独立于 controls 面板，仅视频播放中 show；
    /// 播放器已销毁的边界态只画空轨道）。内部内容相对 18px 带上下居中。
    /// 点击直接跳转；拖动实时预览、松手才 seek（避免拖动中频繁 seek 卡顿）
    pub(super) fn seek_bar(&mut self, ui: &mut egui::Ui) {
        let (dur, pos) = match &self.player {
            Some(p) => (p.duration().unwrap_or(0.0), p.time_pos().unwrap_or(0.0)),
            None => (0.0, 0.0),
        };
        let cur = if self.dragging { self.drag_pos } else { pos };

        let bar_rect =
            egui::Rect::from_min_size(ui.max_rect().min, egui::vec2(ui.available_width(), 18.0));
        // dur==0（重播重建窗口 / demux 未就绪）无 seek 可言：只 hover 不响应，
        // 也不给手型光标误导可点
        let resp = if dur > 0.0 {
            ui.allocate_rect(bar_rect, egui::Sense::click_and_drag())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            ui.allocate_rect(bar_rect, egui::Sense::hover())
        };
        let painter = ui.painter_at(bar_rect);
        let y = bar_rect.center().y;
        // 两侧时间标签各预留固定宽度，轨道占中间全部剩余宽度
        let label_w = 64.0;
        let track = egui::Rect::from_min_max(
            egui::pos2(bar_rect.left() + label_w + 8.0, y - 3.0),
            egui::pos2(bar_rect.right() - label_w - 8.0, y + 3.0),
        );
        let font = egui::FontId::proportional(12.5);
        painter.text(
            egui::pos2(bar_rect.left(), y),
            egui::Align2::LEFT_CENTER,
            fmt_time(cur),
            font.clone(),
            egui::Color32::GRAY,
        );
        painter.text(
            egui::pos2(bar_rect.right(), y),
            egui::Align2::RIGHT_CENTER,
            fmt_time(dur),
            font,
            egui::Color32::GRAY,
        );
        // 轨道背景 + 已播进度 + 播放头旋钮
        painter.rect_filled(track, 2.0, egui::Color32::from_gray(70));
        if dur > 0.0 {
            let frac = (cur / dur).clamp(0.0, 1.0) as f32;
            let knob_x = track.left() + track.width() * frac;
            let filled = egui::Rect::from_min_max(track.min, egui::pos2(knob_x, track.bottom()));
            painter.rect_filled(filled, 2.0, ACCENT);
            painter.circle(egui::pos2(knob_x, y), 5.0, ACCENT, egui::Stroke::NONE);
        }

        // 交互
        if dur > 0.0 {
            let ptr_val =
                |x: f32| ((x - track.left()) / track.width().max(1.0)).clamp(0.0, 1.0) as f64 * dur;
            if resp.drag_started() || resp.clicked() {
                self.dragging = true;
                if let Some(pt) = resp.interact_pointer_pos() {
                    self.drag_pos = ptr_val(pt.x);
                }
            }
            if resp.dragged() {
                if let Some(pt) = resp.interact_pointer_pos() {
                    self.drag_pos = ptr_val(pt.x);
                }
            }
            if resp.drag_stopped() || resp.clicked() {
                self.dragging = false;
                if let Some(p) = &self.player {
                    p.seek(self.drag_pos);
                }
            }
        }
    }
}

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0) as u64;
    let (h, m, s) = (t / 3600, t % 3600 / 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// 直方图覆盖层状态文案（媒体区左下角小字，黑底半透明圆角底板）
fn paint_hist_status(ui: &egui::Ui, area: egui::Rect, text: &str) {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(format!("  {text}"), font, egui::Color32::GRAY);
    let rect = egui::Rect::from_min_size(
        area.left_bottom() + egui::vec2(8.0, -galley.size().y - 8.0),
        galley.size() + egui::vec2(4.0, 4.0),
    );
    let painter = ui.painter_at(area);
    painter.rect_filled(rect, 4.0, egui::Color32::from_black_alpha(170));
    painter.galley(rect.left_top(), galley, egui::Color32::GRAY);
}

/// 单图模式直方图覆盖层矩形：媒体区左下角固定 320×150 + 8px 边距
/// （对比模式不用此函数——按栏宽比例算，见 draw_pane_and_interact）
fn hist_rect_single(area: egui::Rect) -> egui::Rect {
    const W: f32 = 320.0;
    const H: f32 = 150.0;
    const MARGIN: f32 = 8.0;
    egui::Rect::from_min_size(
        area.left_bottom() + egui::vec2(MARGIN, -(H + MARGIN)),
        egui::vec2(W, H),
    )
}

/// 直方图覆盖层绘制：左下角半透明底板 + 亮度填充 + RGB 折线。
/// 归一化用四通道全局最大 bin（各通道相对幅度可比）；
/// 空图（max=0）由 Histogram::max_bin 兜底为 1。
/// area = 裁剪区（单图媒体区 / 对比栏），rect = 覆盖层矩形（调用方按
/// 场景算尺寸：单图固定 320×150，对比栏按栏宽比例缩小，见 compare 侧）
fn draw_histogram(
    ui: &egui::Ui,
    area: egui::Rect,
    rect: egui::Rect,
    h: &crate::imgview::Histogram,
    title: &str,
) {
    let painter = ui.painter_at(area);
    painter.rect_filled(rect, 6.0, egui::Color32::from_black_alpha(180));
    // 标题行
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(title.to_string(), font, egui::Color32::WHITE);
    painter.galley(
        rect.left_top() + egui::vec2(8.0, 4.0),
        galley,
        egui::Color32::WHITE,
    );
    // 绘图区（标题下方留白）
    let plot = egui::Rect::from_min_max(
        rect.left_top() + egui::vec2(6.0, 20.0),
        rect.right_bottom() - egui::vec2(6.0, 6.0),
    );
    let max = h.max_bin() as f32;
    let step = plot.width() / 255.0;
    let points = |ci: usize| -> Vec<egui::Pos2> {
        (0..=255)
            .map(|b| {
                egui::Pos2::new(
                    plot.left() + b as f32 * step,
                    plot.bottom() - (h.ch[ci][b] as f32 / max) * plot.height(),
                )
            })
            .collect()
    };
    // 亮度 = 白色低透明填充（直方图轮廓非凸，convex_polygon 会错剪；
    // 用逐 bin 三角带 Mesh：2 顶点/bin + 相邻四边形索引，无纹理纯色）
    let mut fill = egui::Mesh::default();
    for b in 0..=255 {
        let x = plot.left() + b as f32 * step;
        let y = plot.bottom() - (h.ch[3][b] as f32 / max) * plot.height();
        fill.colored_vertex(egui::pos2(x, y), egui::Color32::from_white_alpha(38));
        fill.colored_vertex(
            egui::pos2(x, plot.bottom()),
            egui::Color32::from_white_alpha(38),
        );
    }
    for b in 0..255u32 {
        let (a, b1, c, d) = (2 * b, 2 * b + 1, 2 * b + 2, 2 * b + 3);
        fill.indices.extend_from_slice(&[a, b1, c, b1, d, c]);
    }
    painter.add(egui::Shape::mesh(fill));
    // R/G/B 折线：红/绿/蓝高对比（半透明防叠色刺眼）
    let channels = [
        (0, egui::Color32::from_rgb(255, 80, 80)),
        (1, egui::Color32::from_rgb(80, 255, 110)),
        (2, egui::Color32::from_rgb(100, 150, 255)),
    ];
    for (ci, color) in channels {
        painter.add(egui::Shape::line(
            points(ci),
            egui::Stroke::new(1.2, color.gamma_multiply(0.86)),
        ));
    }
}
