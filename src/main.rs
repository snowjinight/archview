//! 压缩包媒体预览播放器 — Phase 1 MVP
//! ZIP 流式播放 + egui 列表/搜索 + 进度条 seek。

// release 用 windows 子系统：不分配控制台，日志走 logsink（环形缓冲 +
// archview.log 落盘 + F12 界面面板）；CLI 子命令的控制台接入见 console.rs
// 模块文档。debug 保持 console 子系统，cargo run 终端直接可见日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
// Windows 控制台工具：VT 颜色开启、致命错误弹窗（debug 无隐藏逻辑——
// release 直接不分配控制台）
mod config;
mod console;
// encode 引擎（dump 序列→视频）+ CLI 壳；UI 壳（多选/右键/确认窗/后台进度）
// 在 ui/ 内接入，三壳共用 encode::mod（doc/架构设计/15_encode引擎.md §15.5）
mod encode;
mod imgview;
// 统一 IO 代理读调度层：优先级队列 + 读线程池（解码 > 预取 > 评级，
// doc/架构设计/19_IO代理读重构.md；17 号为历史发牌模型档案）
mod iosched;
// 日志管线：内存环形缓冲（F12 面板）+ 后台线程定时落盘 archview.log
mod logsink;
mod meta;
mod player;
// 任务栏「最近」列表登记：打开成功后 SHAddToRecentDocs（拖入/SendTo/目录
// 入口 Shell 不自动登记，见模块文档）
mod recent_docs;
// raw 裸数据媒体层：预设校验 / Bayer 探测 / 软解帧提取（mpv 播放与对比视图两路消费）
mod rawdec;
// 冒烟测试夹具定位（#[cfg(test)]）：require 系列，夹具缺失即 panic 禁止静默跳过
#[cfg(test)]
mod smoke;
// 高级搜索：语法引擎 + 搜索历史（AND/OR/NOT/短语/通配/分组）
mod search;
// 全局单实例：带可打开目标启动且已有实例运行时，把目标经 WM_COPYDATA
// 转发给旧实例并退出（旧实例直接替换当前打开内容）；裸启动开新实例
mod single_instance;
mod ui;
mod vartidy;
mod vfs;

use tracing_subscriber::prelude::*;

/// 日志级别热更句柄：`reload::Layer` 包住启动期 EnvFilter，重载配置时
/// 热换运行中级别（config.rs 分级热重载 Immediate 档调用）。
/// Box<dyn Fn> 存 OnceLock——Handle 的订阅者具体类型（Layered 嵌套栈）
/// 拼不出来，闭包装箱后只剩 Fn 签名。RUST_LOG 仍仅启动期优先
static SET_LOG_LEVEL: std::sync::OnceLock<Box<dyn Fn(&str) -> bool + Send + Sync>> =
    std::sync::OnceLock::new();

/// 热更日志级别（EnvFilter 语法）。非法值回退 warn 并返回 false（调用方提示）
pub fn set_log_level(spec: &str) -> bool {
    SET_LOG_LEVEL.get().is_some_and(|f| f(spec))
}

fn main() -> eframe::Result<()> {
    // ANSI 颜色：tracing 默认无条件输出转义序列，legacy conhost 需先开
    // Virtual Terminal Processing 才能渲染（否则显示 ←[32m 乱码）。
    // 尽早调用，CLI 子命令与 GUI 日志都受益
    console::enable_ansi();

    // CLI 子命令分发：`archview tidy ...` = var 资源包增量整理（doc/架构设计/12_VarTidy整理器.md），
    // `archview encode ...` = 帧序列 dump → 视频（doc/架构设计/15_encode引擎.md §15.5），
    // 无参数 = GUI 播放器（行为不变）。
    // GUI 模式下命令行中的压缩包/目录作为初始打开目标
    // （SendTo「Archview player」快捷方式 / 拖到 exe 上 / 文件关联）
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("tidy") {
        let code = vartidy::cli_main(&args[1..]);
        std::process::exit(code);
    }
    if args.first().map(String::as_str) == Some("encode") {
        let code = encode::cli::cli_main(&args[1..]);
        std::process::exit(code);
    }

    // config 需在 tracing 初始化前加载（日志级别来自配置）——此时日志管线
    // 尚未建立，失败信息走弹窗（windows 子系统下 eprintln/panic 不可见）
    let cfg = match config::Config::load_or_create() {
        Ok(c) => c,
        // 解析失败即 panic（用户要求）：但先弹明确原因——
        // TOML 错误带行列号，常见于字符串没加双引号、反斜杠没双写等转义问题
        Err(e) => {
            eprintln!("config.toml 加载失败: {e}");
            console::fatal_msgbox(
                "配置加载失败",
                &format!("config.toml 加载失败:\n{e}\n\n（TOML：字符串必须双引号；路径写正斜杠 D:/dir 或双反斜杠 D:\\\\dir）"),
            );
            panic!("配置加载失败: {e}");
        }
    };
    // 初始打开目标在 config 之后解析（媒体文件判定用 config 扩展名列表）
    let initial = initial_archive(&args, &cfg);
    // 半单实例转发：带可打开目标启动且已有实例运行时，把目标转发给旧
    // 实例（接收方走与任务栏拖入相同的队列 → open_path 替换当前内容），
    // 前置旧实例窗口后本进程退出；裸启动不参与单实例（保持开新窗口）。
    // 放 mpv/日志初始化之前：转发实例秒退，无窗口闪烁
    single_instance::forward_if_exists(initial.as_deref());
    // 任务栏「最近」列表归属的 AppUserModelID：须在窗口创建前设置
    //（winit 不设置 AUMID，缺了它最近项无法归入本应用的任务栏按钮）
    recent_docs::init_app_id();
    // 日志级别优先级：RUST_LOG 环境变量 > config.toml log_level > 默认 info。
    // 均走 EnvFilter 解析：级别名单（info/debug/…）或按模块指令都接受；
    // 非法值回退 info
    let log_filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| Some(cfg.log_level.clone()))
        .and_then(|s| tracing_subscriber::EnvFilter::try_new(&s).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"));
    // reload::Layer 包住 EnvFilter：new 返回 (Layer, Handle)，订阅器装好后
    // 句柄存入 SET_LOG_LEVEL，「重载配置」热换运行中级别（log_level 从
    // 重启档改造为即时档）
    let (filter_layer, filter_handle) = tracing_subscriber::reload::Layer::new(log_filter);
    // 日志出口（windows 子系统无控制台）：logsink 层（环形缓冲供 F12 面板 +
    // 定时落盘 archview.log）为主出口，纯文本无 ANSI；debug 构建追加 stderr
    // 层（console 子系统，cargo run 终端彩色直显）
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("archview.log")))
        .unwrap_or_else(|| "archview.log".into());
    let sink = logsink::LogSink::start(log_path.clone());
    // panic 钩子：windows 子系统下 panic 输出（stderr）不可见，进程死亡
    // 无任何痕迹（实测：评级洪峰 + 点击播放场景静默退出，日志戛然而止）。
    // 钩子把 panic 现场同步直写 archview.log + 环形缓冲（不等 5s 落盘
    // 线程），下一帧可能就死，钩子自身不能再 panic
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".into());
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<非字符串 payload>".into());
        let t = std::thread::current();
        logsink::push_panic(&format!(
            "PANIC thread={} at {loc}: {msg}",
            t.name().unwrap_or("<unnamed>")
        ));
    }));
    let registry = tracing_subscriber::registry()
        .with(filter_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(logsink::SinkWriter(sink)),
        );
    #[cfg(debug_assertions)]
    let registry = registry.with(tracing_subscriber::fmt::layer());
    registry.init();
    // 热更句柄入槽（订阅器已 init，reload 必然命中本进程订阅器栈）
    SET_LOG_LEVEL
        .set(Box::new(move |spec| {
            match tracing_subscriber::EnvFilter::try_new(spec) {
                Ok(f) => filter_handle.reload(f).is_ok(),
                Err(_) => {
                    // 非法值回退 warn（启动期语义是回退 info，此处取保守的 warn）
                    let _ = filter_handle.reload(tracing_subscriber::EnvFilter::new("warn"));
                    false
                }
            }
        }))
        .ok();
    tracing::info!(
        "archview v{} 启动，日志文件: {}",
        env!("CARGO_PKG_VERSION"),
        log_path.display()
    );
    if let Err(e) = player::mpv_ffi::init(&cfg.dll_path()) {
        // mpv 不可用时仍可浏览列表，播放功能在 UI 内提示错误
        tracing::error!("{e}");
    }

    // 编译期内嵌 PNG 图标：标题栏 + 任务栏 + Alt+Tab 共用（eframe 在 Windows 上
    // 自动按系统尺寸缩放为 ICON_BIG/ICON_SMALL），只支持 PNG、需透明通道
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("assets/icon.png 解码失败");

    let opts = eframe::NativeOptions {
        // glow 渲染器：mpv render API 需要 GL 上下文（wgpu 默认下无 glow painter）
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            // 高度 900：快捷键帮助面板约需 860pt（41 行 × 20pt + 顶栏锚点），
            // 800 会把面板底缘裁掉两三行；多留余量容纳后续新增键位
            .with_inner_size([1280.0, 850.0])
            .with_title("Archive Media Player")
            .with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        "archview",
        opts,
        Box::new(move |cc| Ok(Box::new(ui::App::new(cfg, cc, initial)))),
    )
}

/// GUI 启动参数解析：压缩包文件直接打开；目录即媒体集合（递归收集图片/视频，
/// 跳过压缩包——与拖放/打开目录对话框同一条规则，doc/架构设计/04_VFS层.md §4.2）；
/// 单个媒体文件（视频/图片，按 config 扩展名判定）也接受——open_path 会
/// 分流为"其所在目录集合 + 跳转播放该文件"（doc/架构设计/04_VFS层.md §4.2 单文件入口）。
/// 混合多选（目录+压缩包同时"发送到"）按参数顺序取第一个有效项，其余忽略。
/// 非路径/非压缩包/非媒体文件参数忽略——保持无参数启动行为完全不变
fn initial_archive(args: &[String], cfg: &config::Config) -> Option<std::path::PathBuf> {
    let is_archive = |p: &std::path::Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .is_some_and(|e| matches!(e.as_str(), "zip" | "7z" | "rar" | "iso"))
    };
    for a in args {
        let p = std::path::Path::new(a);
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_media = cfg.is_video_ext(name) || cfg.is_image_ext(name);
        if (p.is_file() && (is_archive(p) || is_media)) || p.is_dir() {
            return Some(p.to_path_buf());
        }
    }
    None
}
