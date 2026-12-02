//! ui 模块单元测试。

use super::{App, PlayMode};
use super::dialog::ModalDialog;
use egui::Widget as _;

/// 磁盘预检的 LRU 换出量计算：缓存未满不换出；超限部分换出但
/// 不超过缓存本身占用（盘上就这么多可删）
#[test]
fn disk_evictable_accounting() {
    const G: u64 = 1 << 30;
    // 缓存远未满（1GB/8GB）：无换出，预检退化为纯磁盘剩余判定
    assert_eq!(App::evictable_bytes(G, G, 8 * G), 0);
    // 缓存满额（8GB/8GB）：本批 2GB 把超限 2GB 全部换出腾盘
    assert_eq!(App::evictable_bytes(8 * G, 2 * G, 8 * G), 2 * G);
    // 本批大于整个配额：换出量被缓存占用封顶
    assert_eq!(App::evictable_bytes(G, 8 * G, 8 * G), G);
}

/// Done 兜底补播与"回看提醒"的让位关系。回归：锚点落地落在 keep
/// 生效期（用户回看中）时置顶栏提醒，预取完成（Done）的瞬间兜底
/// 把画面从回看内容拽回锚点、还经 load_extracted 清掉提醒——表现
/// 为"预取一完成按钮直接消失"。钉死两条规则：
/// - 提醒挂起（extract_ready）时 Done 一律不兜底、不清提醒
/// - 无提醒挂起时兜底照常补救（文件在而没播过 → 补播）
#[test]
fn done_fallback_yields_to_extract_ready() {
    let dir = std::env::temp_dir().join(format!("ui_done_fb_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dest = dir.join("anchor.jpg");
    std::fs::write(&dest, b"x").unwrap(); // 锚点已落地

    // 手造任务+通道：entry_idx=2 是 keep 改写后的期望目标（回看锚点
    // 场景下 ≠ 实际在播的 0）；无需 archive——session_snapshot 对
    // None 安全返回"无会话"，player 为 None 时 load_extracted 只记账
    let mk_job = |rx: std::sync::mpsc::Receiver<super::ExtMsg>| super::ExtractJob {
        gen: 1,
        entry_idx: 2,
        dest: dest.clone(),
        entry_name: "anchor.jpg".into(),
        phases: [(0, 0); crate::vfs::ExtractPhase::COUNT],
        active_phase: None,
        pending: std::collections::HashMap::new(),
        batch_len: 1,
        started: std::time::Instant::now(),
        idle: false,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        rx,
    };
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();

    // 正面：提醒挂起时 Done 让位——不抢画面、不清提醒、任务正常收尾
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(super::ExtMsg::Done).unwrap();
    let mut app = App::new_for_test(cfg.clone());
    app.last_focus = Some(2);
    app.extract_ready = true;
    app.playing = Some(0);
    app.next_gen = 1;
    app.extract = Some(mk_job(rx));
    app.poll_extract();
    assert_eq!(app.playing, Some(0), "提醒挂起时 Done 兜底不得抢画面");
    assert!(app.extract_ready, "提醒应保留待用户消费");
    assert!(app.extract.is_none(), "任务本身应正常收尾");

    // 反面：无提醒挂起时兜底照常补救——把画面切到已落地锚点
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(super::ExtMsg::Done).unwrap();
    let mut app = App::new_for_test(cfg);
    app.last_focus = Some(2);
    app.extract_ready = false;
    app.playing = Some(0);
    app.next_gen = 1;
    app.extract = Some(mk_job(rx));
    app.poll_extract();
    assert_eq!(app.playing, Some(2), "无提醒时兜底应补播已落地锚点");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 仿生产媒体名谓词（等价匹配 mp4/jpg 扩展名）——DirVFS 收集层适配
fn media_pred() -> impl Fn(&str) -> bool {
    |n: &str| {
        let ext = n.rsplit('.').next().unwrap_or("");
        ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("jpg")
    }
}

/// 目录 = 媒体集合模式（doc/架构设计/04_VFS层.md §4.2）的打开链路回归：
/// 1) spawn_open 目录分支走真实后台线程（DirVFS::open → stream_cb 注册），
///    Done 消息携带全部媒体条目、VFS 为 FastSeek、无密码概念
/// 2) apply_open_done 状态迁移：stream=true（流式快路径）、视图重建
/// 3) 空目录：打开成功但视图为空 → 统一提示"没有可播放的视频/图片"
#[test]
fn dir_mode_open_pipeline() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ui_dir_mode_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);
    let sub = root.join("子目录");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(root.join("b.mp4"), b"v").unwrap();
    std::fs::write(sub.join("a.jpg"), b"i").unwrap();
    std::fs::write(root.join("skip.zip"), b"z").unwrap(); // 压缩包跳过
    std::fs::write(root.join("skip.txt"), b"t").unwrap(); // 非媒体跳过

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);

    // 1) 真实 spawn_open 线程：目录 → DirVFS → Done（Progress 消息越过）
    app.open_path(root.clone());
    let super::OpenJob { rx, .. } = app.open_job.take().expect("open_job 应已建立");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (vfs, entries, id, pw) = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(super::OpenMsg::Progress { .. }) => continue,
            Ok(super::OpenMsg::Done {
                vfs,
                id,
                entries,
                pw,
                ..
            }) => break (vfs, entries, id, pw),
            Ok(super::OpenMsg::NeedPw { .. }) => panic!("目录打开不应要求密码"),
            Ok(super::OpenMsg::Failed(e)) => panic!("目录打开失败: {e}"),
            Err(e) => panic!("打开线程消息异常: {e}"),
        }
    };
    assert_eq!(pw, None, "目录集合无密码概念");
    assert_eq!(vfs.access_mode(), super::AccessMode::FastSeek);
    let mut names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["b.mp4", "子目录/a.jpg"],
        "递归收集媒体（含子目录）且跳过压缩包/非媒体"
    );

    // 2) 状态迁移：stream=true（FastSeek → 流式快路径）、视图含全部媒体
    assert_eq!(
        app.apply_open_done(root.clone(), None, vfs, id, entries, None, None, false),
        None
    );
    let a = app.archive.as_ref().unwrap();
    assert!(a.stream, "目录集合应走流式快路径");
    assert_eq!(a.path, root);
    assert_eq!(a.view.len(), 2, "视图应含 2 个媒体条目");
    assert!(app.notice.is_none(), "非空目录不应有提示");

    // 3) 空目录：DirVFS 打开成功但零条目 → 统一提示
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let vfs2: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&empty, media_pred(), 0).unwrap());
    let entries2 = vfs2.list();
    app.apply_open_done(empty, None, vfs2, 7, entries2, None, None, false);
    assert_eq!(app.notice.as_deref(), Some("没有可播放的视频/图片"));

    let _ = std::fs::remove_dir_all(&root);
}

/// 多选语义（§15.5）：普通点击=单选+换锚点+播放；Ctrl/Shift 只改选区
/// **恒不播放**（play 开头清 error/notice——无 archive 测试环境下以此
/// 观测 play 是否被调）；Ctrl=toggle 独立加选/移除；Shift=从锚点连选
/// （含反向、整段替换）；锚点是代际残留（不在当前行缓存）时退化单行
/// 不 panic；无锚点 Shift = 单选+锚点落地、不播放
#[test]
fn row_click_multi_select_semantics() {
    let mut app = App::new_for_test(crate::config::Config::default());
    app.list_rows = (0..5)
        .map(|i| super::ListRow {
            idx: i,
            label: format!("f{i}.raw"),
        })
        .collect();
    let sel = |a: &App| a.selected.iter().copied().collect::<Vec<_>>();

    // 普通点击 = 纯播放：不写入选区、不清选区、不动锚点
    app.set_err("x");
    app.apply_row_click(1, egui::Modifiers::NONE);
    assert!(sel(&app).is_empty(), "普通点击是播放不是选择");
    assert_eq!(app.select_anchor, None, "普通点击不落锚点");
    assert!(app.error.is_none(), "普通点击应触发播放（play 清消息）");

    // Ctrl 加选：只选显式 Ctrl 过的行，锚点移到最新操作行，不播放
    app.set_err("x");
    app.apply_row_click(3, egui::Modifiers::CTRL);
    assert_eq!(sel(&app), vec![3]);
    assert_eq!(app.select_anchor, Some(3));
    assert!(app.error.is_some(), "Ctrl 点击不应触发播放");

    // Ctrl 再点已选行：toggle 移除（锚点跟随被点击行——与资源管理器一致）
    app.apply_row_click(3, egui::Modifiers::CTRL);
    assert!(sel(&app).is_empty());
    assert_eq!(app.select_anchor, Some(3));

    // 普通点击播放不破坏既有选区也不动锚点（播放与选区/锚点完全解耦）
    app.apply_row_click(1, egui::Modifiers::CTRL); // 选区 [1]，锚点 1
    app.set_err("x");
    app.apply_row_click(2, egui::Modifiers::NONE);
    assert_eq!(sel(&app), vec![1], "预览播放不得清空/改动选区");
    assert_eq!(app.select_anchor, Some(1), "锚点不随播放移动");
    assert!(app.error.is_none(), "普通点击应触发播放");

    // Shift 反向连选（锚点 1 → 点 0）：整段替换为 0..=1，不播放
    app.set_err("x");
    app.apply_row_click(0, egui::Modifiers::SHIFT);
    assert_eq!(sel(&app), vec![0, 1]);
    assert!(app.error.is_some(), "Shift 点击不应触发播放");

    // Shift 正向（锚点仍是 1 → 点 4）：替换为 1..=4
    app.apply_row_click(4, egui::Modifiers::SHIFT);
    assert_eq!(sel(&app), vec![1, 2, 3, 4]);

    // 锚点残留旧代际（不在行缓存）：Shift 退化单行
    app.select_anchor = Some(99);
    app.apply_row_click(2, egui::Modifiers::SHIFT);
    assert_eq!(sel(&app), vec![2]);

    // 无锚点 Shift：单选+锚点落地，不播放
    app.select_anchor = None;
    app.set_err("x");
    app.apply_row_click(4, egui::Modifiers::SHIFT);
    assert_eq!(sel(&app), vec![4]);
    assert_eq!(app.select_anchor, Some(4));
    assert!(app.error.is_some(), "无锚点 Shift 也不应触发播放");
}

/// 切包清空多选（§15.5）：entry 下标对新包是错位引用，apply_open_done
/// 必须清空 selected 与范围锚点
#[test]
fn archive_switch_clears_selection() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ui_sel_clear_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("b.mp4"), b"v").unwrap();

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    let vfs: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&root, media_pred(), 0).unwrap());
    let entries = vfs.list();
    assert!(!entries.is_empty(), "前置：目录应收集到 1 个媒体");

    // 预置旧包的选择状态后切包
    app.selected = [1, 2, 4].into_iter().collect();
    app.select_anchor = Some(2);
    app.apply_open_done(root.clone(), None, vfs, 7, entries, None, None, false);
    assert!(app.selected.is_empty(), "切包必须清空多选（下标错位引用）");
    assert_eq!(app.select_anchor, None, "范围锚点一并清除");

    let _ = std::fs::remove_dir_all(&root);
}

/// 单媒体文件入口（拖入文件/SendTo/命令行/「打开…」选中媒体文件）回归：
/// 1) open_path 分流：媒体文件 → 打开父目录 + 记 pending_focus（保留磁盘写法）
/// 2) spawn_open 按 media.file_open_depth（默认 1）收集：只含目标同级条目
/// 3) apply_open_done 焦点消费：返回目标 entry 下标（ASCII 大小写不敏感——
///    Windows 文件系统不区分大小写，收集名与拖入名可能写法不同）；
///    图片目标预切图片标签页（混合内容目录否则跳转落空）；
///    找不到同名条目静默不播；压缩包路径不吃焦点（防旧焦点串播）
#[test]
fn media_file_entry_focus_jump() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ui_media_focus_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);
    let media = root.join("media");
    let deep = media.join("sub");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(media.join("X.MP4"), b"v").unwrap(); // 拖入目标（大写扩展名）
    std::fs::write(media.join("a.jpg"), b"i").unwrap(); // 同级图片
    std::fs::write(deep.join("d.mp4"), b"v").unwrap(); // depth=1 收不到

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);

    // 1) 分流：媒体文件 → 父目录 + 焦点
    app.open_path(media.join("X.MP4"));
    assert_eq!(app.pending_focus.as_deref(), Some("X.MP4"));
    let super::OpenJob { path, rx, .. } = app.open_job.take().expect("open_job 应已建立");
    assert_eq!(path, media, "打开目标应为父目录");

    // 2) 后台线程：file_open_depth=1 → 只收集同级媒体（sub/d.mp4 不进）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (vfs, entries, id, pw) = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(super::OpenMsg::Progress { .. }) => continue,
            Ok(super::OpenMsg::Done {
                vfs,
                id,
                entries,
                pw,
                ..
            }) => break (vfs, entries, id, pw),
            Ok(super::OpenMsg::NeedPw { .. }) => panic!("目录打开不应要求密码"),
            Ok(super::OpenMsg::Failed(e)) => panic!("目录打开失败: {e}"),
            Err(e) => panic!("打开线程消息异常: {e}"),
        }
    };
    assert_eq!(pw, None);
    let mut names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["X.MP4", "a.jpg"], "depth=1 只收集同级媒体");

    // 3) 焦点消费（视频目标）：返回 X.MP4 的 entry 下标、留在视频页、焦点清零
    let idx_v = entries
        .iter()
        .position(|e| e.name.eq_ignore_ascii_case("x.mp4"))
        .unwrap();
    assert_eq!(
        app.apply_open_done(media.clone(), None, vfs, id, entries, pw, None, false),
        Some(idx_v)
    );
    assert_eq!(app.pending_focus, None, "焦点消费后应清零");
    assert_eq!(app.list_tab, super::ListTab::Video, "视频目标应留在视频页");

    // 4) 图片目标 + 大小写变体：预切图片页、行缓存只含图片行
    let vfs2: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&media, media_pred(), 1).unwrap());
    let entries2 = vfs2.list();
    let idx_i = entries2
        .iter()
        .position(|e| e.name.eq_ignore_ascii_case("a.jpg"))
        .unwrap();
    app.pending_focus = Some("A.JPG".into()); // 模拟分流置位（写法与收集名不同）
    assert_eq!(
        app.apply_open_done(media.clone(), None, vfs2, 9, entries2, None, None, false),
        Some(idx_i),
        "大小写不同写法应命中同名条目"
    );
    assert_eq!(app.list_tab, super::ListTab::Image, "图片目标应预切图片页");
    assert_eq!(app.list_rows.len(), 1, "图片页行缓存只含图片行");
    assert!(app.list_rows[0].label.contains("a.jpg"));

    // 5) 找不到同名条目：静默不播（视图照常），无报错无空集合提示
    let vfs3: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&media, media_pred(), 1).unwrap());
    let entries3 = vfs3.list();
    app.pending_focus = Some("nope.mp4".into());
    assert_eq!(
        app.apply_open_done(media.clone(), None, vfs3, 10, entries3, None, None, false),
        None,
        "找不到目标应静默不播"
    );
    assert!(app.notice.is_none(), "视图非空不应有空集合提示");
    assert!(app.error.is_none());

    // 6) 压缩包路径不吃焦点：pending_focus 保留待后续目录打开消费/重置
    //    （竞态防线：焦点未消费时用户又开了个压缩包，不得误播同名条目）
    let vfs4: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&media, media_pred(), 1).unwrap());
    let entries4 = vfs4.list();
    app.pending_focus = Some("a.jpg".into());
    assert_eq!(
        app.apply_open_done(media.join("X.MP4"), None, vfs4, 11, entries4, None, None, false),
        None,
        "非目录路径不应消费焦点"
    );
    assert_eq!(
        app.pending_focus.as_deref(),
        Some("a.jpg"),
        "压缩包打开应保留待消费焦点"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 自然序排序管线（rebuild_view 同款：小写键 + alphanumeric_sort::compare_str）。
/// 钉死语义：数字段按数值（1/2/10 而非字典序 1/10/2）、大小写不敏感、
/// 同值前导零 tie-break（少零在前）、CJK+数字混合名按数值排。
/// 只在同脚本组内断言相对顺序，不依赖 crate 的跨脚本比较规则
#[test]
fn natural_sort_pipeline_semantics() {
    fn sort(mut v: Vec<&str>) -> Vec<&str> {
        v.sort_by(|a, b| alphanumeric_sort::compare_str(a.to_lowercase(), b.to_lowercase()));
        v
    }
    // 纯编号：1/2/9/10/12（字典序会给出 1/10/12/2/9）
    assert_eq!(
        sort(vec!["10.jpg", "2.jpg", "1.jpg", "12.jpg", "9.jpg"]),
        vec!["1.jpg", "2.jpg", "9.jpg", "10.jpg", "12.jpg"]
    );
    // 字符+数字混合 + 大小写不敏感：IMG_2 在 img_10 前
    assert_eq!(
        sort(vec!["img_10.jpg", "IMG_2.jpg"]),
        vec!["IMG_2.jpg", "img_10.jpg"]
    );
    // CJK+数字：第2话 在 第10话 前
    assert_eq!(
        sort(vec!["第10话.jpg", "第2话.jpg"]),
        vec!["第2话.jpg", "第10话.jpg"]
    );
    // 同值前导零 tie-break：2.jpg 在 02.jpg 前（少零在前，结果稳定）
    assert_eq!(sort(vec!["02.jpg", "2.jpg"]), vec!["2.jpg", "02.jpg"]);
    // 完整相对路径为排序键的两原则：同子目录条目连成一片（前缀先比较），
    // 目录名与夹内文件名的数字段都按数值排
    assert_eq!(
        sort(vec![
            "第2话/10.jpg",
            "第10话/1.jpg",
            "第2话/1.jpg",
            "第1话/1.jpg",
            "第2话/2.jpg",
        ]),
        vec![
            "第1话/1.jpg",
            "第2话/1.jpg",
            "第2话/2.jpg",
            "第2话/10.jpg",
            "第10话/1.jpg",
        ]
    );
}

/// 后台预排序基序语义（排序已移入打开后台线程，rebuild_view 按基序过滤、
/// UI 线程零排序）：
/// 1) Done 携带自然序基序 → view 严格按基序遍历，而非 entries 物理序
/// 2) 失配兜底（补排序）：基序为恒等序但当前需求要自然序（stream 强制）→
///    rebuild_view 就地补排序并置位 disp_is_natural（热重载罕见路径）
/// 3) 失配兜底（重置）：基序为自然序但当前需求是物理序（stream=false 且
///    sort_files=false）→ 重置恒等序，显示恢复 entries 物理序
#[test]
fn disp_order_background_presort_semantics() {
    use crate::vfs::dir_vfs::DirVFS;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // 独立空目录仅作 vfs 句柄（rebuild_view 只消费 archive 字段，不读盘）
    let root = std::env::temp_dir().join(format!("ui_disp_order_{}_{}", std::process::id(), uniq));
    std::fs::create_dir_all(&root).unwrap();
    let vfs: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(DirVFS::open(&root, |_| false, 0).unwrap());
    // 物理序 10/2/1，自然序应为 1/2/10（基序 = [2, 0, 1]）
    let mk_entries = || {
        ["10.jpg", "2.jpg", "1.jpg"]
            .iter()
            .map(|n| crate::vfs::VirtualEntry {
                name: n.to_string(),
                size: 1,
                is_dir: false,
                encrypted: false,
                crc: None,
            })
            .collect::<Vec<_>>()
    };
    let mk_app = |stream: bool, disp: (Option<Vec<usize>>, bool)| -> App {
        let mut cfg = crate::config::Config::default();
        cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
        let mut app = App::new_for_test(cfg);
        let disp_order = disp.0.unwrap_or_else(|| (0..3).collect());
        app.archive = Some(super::ArchiveState {
            id: 7,
            name: "pkg".into(),
            path: root.clone(),
            single_media: None,
            password: None,
            entries: mk_entries(),
            view: Vec::new(),
            vfs: vfs.clone(),
            stream,
            session: std::sync::Arc::new(std::sync::Mutex::new(super::SessionState {
                targets: Default::default(),
                focus: None,
                alive: false,
                gen: 0,
                skip_note: None,
                resume: false,
            })),
            ratings: std::collections::HashMap::new(),
            deleted: std::collections::HashSet::new(),
            cached: vec![false; 3],
            dir_mode: false,
            disp_order,
            disp_is_natural: disp.1,
        });
        app
    };
    let view_names = |app: &App| -> Vec<String> {
        let a = app.archive.as_ref().unwrap();
        a.view.iter().map(|&i| a.entries[i].name.clone()).collect()
    };

    // 1) 打开后台线程预排序产物：view 严格按基序（物理序 10/2/1 → 自然序 1/2/10）
    let mut app = mk_app(true, (Some(vec![2, 1, 0]), true));
    app.rebuild_view();
    assert_eq!(
        view_names(&app),
        vec!["1.jpg", "2.jpg", "10.jpg"],
        "view 应按预排序基序输出自然序"
    );

    // 2) 失配兜底（补排序）：恒等基序 + stream 强制自然序 → 就地补排序置位
    let mut app = mk_app(true, (None, false));
    app.rebuild_view();
    let a = app.archive.as_ref().unwrap();
    assert!(a.disp_is_natural, "兜底应置位 disp_is_natural");
    assert_eq!(a.disp_order, vec![2, 1, 0], "兜底应重建自然序基序");
    assert_eq!(view_names(&app), vec!["1.jpg", "2.jpg", "10.jpg"]);

    // 3) 失配兜底（重置）：自然序基序 + 需求物理序（stream=false，sort_files
    // 默认关）→ 重置恒等序，显示恢复 entries 物理序
    let mut app = mk_app(false, (Some(vec![2, 1, 0]), true));
    app.rebuild_view();
    let a = app.archive.as_ref().unwrap();
    assert!(!a.disp_is_natural, "兜底应复位 disp_is_natural");
    assert_eq!(a.disp_order, vec![0, 1, 2], "兜底应重置恒等基序");
    assert_eq!(
        view_names(&app),
        vec!["10.jpg", "2.jpg", "1.jpg"],
        "物理序显示 = entries 原样（固态包下游预取命中前提不可破坏）"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// 虚拟化列表（show_viewport 手动行范围）关键行为的回归测试。
///
/// 注意：__run_test_ui 默认装的是空字体（文本不换行、行高全被钳成 18），
/// 必须显式 set_fonts 装真字体，否则测不出"长文本换行破坏等高"类问题
/// （真实应用里 selectable_label 换行曾把行撑成 2 行高，导致渲染范围
/// 按虚高 step 缩水 → 首页底部空隙 + 翻页时行高双稳态来回翻转）。
#[test]
fn virtual_list_scroll_to_row_and_fill() {
    let total = 1000usize;
    let target_row = 500usize;
    // (最终 offset, 实测行高, item_spacing, 视口高, 末行底部, 可视区底部)
    let mut result: Option<(f32, f32, f32, f32, f32, f32)> = None;
    egui::__run_test_ui(|ui| {
        ui.ctx().set_fonts(egui::FontDefinitions::default());
        let spacing = ui.spacing().item_spacing.y;
        let mut row_h: Option<f32> = None;
        for frame in 0..2 {
            let h = row_h.unwrap_or(18.0);
            // 两帧各占一块 200x300 的区域（互不重叠）；200px 宽足够让
            // 不截断的长标签换行——截断修复失效时此测试会变红
            let rect = egui::Rect::from_min_size(
                egui::pos2(0.0, frame as f32 * 310.0),
                egui::vec2(200.0, 300.0),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                let mut measured_h = 0.0f32;
                let mut last_bottom = 0.0f32;
                let out = egui::ScrollArea::vertical()
                    .id_salt("test_list")
                    .auto_shrink([false, false])
                    .animated(false)
                    .show_viewport(ui, |ui, viewport| {
                        let step = h + spacing;
                        ui.set_height(step * total as f32 - spacing);
                        // 与 file_list 相同的手动行范围计算（含 3 行余量）
                        let mut min_row = (((viewport.min.y / step).floor() as isize - 3).max(0)
                            as usize)
                            .min(total);
                        let mut max_row = (viewport.max.y / step).ceil() as usize + 3;
                        if max_row > total {
                            let diff = max_row - min_row;
                            max_row = total;
                            min_row = total.saturating_sub(diff);
                        }
                        let range = min_row..max_row;
                        let y_min = ui.max_rect().top() + min_row as f32 * step;
                        let y_max = ui.max_rect().top() + max_row as f32 * step;
                        let rect =
                            egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);
                        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                            ui.skip_ahead_auto_ids(min_row);
                            if frame == 1 {
                                // 修复后的换算：闭包 ui 的 max_rect.top 是
                                // 内容顶 + min_row*step，行 pos 屏幕坐标 =
                                // top + (pos - range.start) * step
                                let y =
                                    ui.max_rect().top() + (target_row - range.start) as f32 * step;
                                ui.scroll_to_rect(
                                    egui::Rect::from_min_size(
                                        egui::pos2(ui.max_rect().left(), y),
                                        egui::vec2(ui.available_width().max(1.0), h),
                                    ),
                                    Some(egui::Align::Center),
                                );
                            }
                            for i in range.clone() {
                                // 与 file_list 相同的截断渲染：若去掉 .truncate()，
                                // 第 0 行的长标签会换行抬高行高，铺满断言变红
                                let label = if i == 0 {
                                    "这是一个非常长的文件名，宽度超过两百像素，会把行撑成两行高"
                                        .to_string()
                                } else {
                                    format!("[{i}] 短名")
                                };
                                let resp = egui::Button::selectable(i == target_row, label)
                                    .truncate()
                                    .ui(ui);
                                if i == range.start {
                                    measured_h = resp.rect.height();
                                }
                                last_bottom = resp.rect.bottom();
                            }
                        });
                    });
                if frame == 0 {
                    row_h = Some(measured_h); // 行高自校正
                } else {
                    result = Some((
                        out.state.offset.y,
                        measured_h,
                        ui.spacing().item_spacing.y,
                        300.0,
                        last_bottom,
                        out.inner_rect.bottom(),
                    ));
                }
            });
        }
    });
    let (offset, natural_h, spacing, view_h, last_bottom, view_bottom) =
        result.expect("应完成两帧");
    // 说明：测试上下文没有真实字体数据（文本不换行、行高恒 18），
    // "换行破坏等高"无法在此复现，靠上面的 truncate 调用 + 真实应用验证；
    // 此处断言保留坐标换算与铺满行为的覆盖
    assert!(
        natural_h < 26.0,
        "截断后行高应约 18px（实测 {natural_h}），超过则长标签仍在换行"
    );
    // 期望：目标行居中 → offset ≈ 行号×步长 + 行高/2 - 视口/2（±一行内即可）
    let step = natural_h + spacing;
    let expected = target_row as f32 * step + natural_h * 0.5 - view_h * 0.5;
    assert!(
        (offset - expected).abs() < step,
        "滚动 offset={offset} 应接近居中期望 {expected}（step={step}）"
    );
    // 铺满：行高校正后，渲染的最后一行底边应盖到可视区底部（留一行容差）
    assert!(
        view_bottom - last_bottom < step,
        "末行底部 {last_bottom} 距可视区底 {view_bottom} 超过一行，列表未铺满"
    );
}

/// 高亮追踪滚动回归测试（用户报告的 BUG）：
/// 列表已手动滚动到远处（~200 行），此时 playing 切到 51 行触发
/// scroll_to_rect 高亮居中——列表应回到 51 行附近，而不是跳到底部。
///
/// 多帧多 pass 模拟真实时序（滚轮事件 → 动画收敛），区别于上面的
/// 单 pass 两帧测试：这里 ScrollArea 是默认 animated（应用未关闭动画）。
#[test]
fn virtual_list_track_scroll_from_manually_scrolled_position() {
    let total = 10_000usize;
    let target = 51usize;
    let ctx = egui::Context::default();
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(400.0, 300.0),
        )),
        ..Default::default()
    };
    let mut row_h: Option<f32> = None;
    let mut offsets: Vec<f32> = Vec::new();
    let mut scroll_to = false;

    let mut t = 0.0;
    for frame in 0..160 {
        t += 0.016;
        raw.time = Some(t);
        if (5..45).contains(&frame) {
            // 鼠标悬停列表，滚轮向下翻（看后面的行）
            raw.events
                .push(egui::Event::PointerMoved(egui::pos2(100.0, 150.0)));
            raw.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -8.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::default(),
            });
        } else if frame >= 45 {
            // 鼠标移到列表外（模拟回到视频区滚轮翻页；列表不 hover，
            // 滚轮惯性尾巴才不会每帧清掉 scroll_to_rect 的动画目标）
            raw.events
                .push(egui::Event::PointerMoved(egui::pos2(2000.0, 150.0)));
        }
        if frame == 50 {
            // 模拟 playing 变化触发高亮滚动（视频区滚轮翻页 → 解压完成 → playing 更新）
            scroll_to = true;
        }
        let output = ctx.run_ui(raw.take(), |ui| {
            let h = row_h.unwrap_or(18.0);
            let spacing = ui.spacing().item_spacing.y;
            let step = h + spacing;
            let mut measured = 0.0f32;
            let out = egui::ScrollArea::vertical()
                .id_salt("track_list")
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    ui.set_height(step * total as f32 - spacing);
                    let mut min_row =
                        (((viewport.min.y / step).floor() as isize - 3).max(0) as usize).min(total);
                    let mut max_row = (viewport.max.y / step).ceil() as usize + 3;
                    if max_row > total {
                        let diff = max_row - min_row;
                        max_row = total;
                        min_row = total.saturating_sub(diff);
                    }
                    let range = min_row..max_row;
                    let y_min = ui.max_rect().top() + min_row as f32 * step;
                    let y_max = ui.max_rect().top() + max_row as f32 * step;
                    let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        ui.skip_ahead_auto_ids(min_row);
                        if scroll_to {
                            // 与 file_list 相同的换算（isize 防下溢 wrap）
                            let y = ui.max_rect().top()
                                + (target as isize - range.start as isize) as f32 * step;
                            ui.scroll_to_rect(
                                egui::Rect::from_min_size(
                                    egui::pos2(ui.max_rect().left(), y),
                                    egui::vec2(ui.available_width().max(1.0), h),
                                ),
                                Some(egui::Align::Center),
                            );
                        }
                        for i in range.clone() {
                            let resp = egui::Button::selectable(i == target, format!("[{i}] 短名"))
                                .truncate()
                                .ui(ui);
                            if i == min_row {
                                measured = resp.rect.height();
                            }
                        }
                    });
                });
            if row_h.is_none() && measured > 0.0 {
                row_h = Some(measured);
            }
            offsets.push(out.state.offset.y);
        });
        output.drop_without_applying_deltas();
        scroll_to = false;
    }

    let step = row_h.unwrap_or(18.0) + 3.0; // item_spacing.y 默认 3
    let before = offsets[49]; // 触发滚动前
    let final_offset = *offsets.last().unwrap();
    assert!(
        before > 100.0 * step,
        "前置条件不满足：滚轮后 offset={before} 应已滚到 100 行以外"
    );
    let expected = target as f32 * step + row_h.unwrap_or(18.0) * 0.5 - 150.0;
    assert!(
        (final_offset - expected).abs() < 5.0 * step,
        "高亮追踪失败：最终 offset={final_offset}，期望 ≈{expected}（target 居中），\
         触发前 offset={before}，step={step}，轨迹尾部={:?}",
        &offsets[140..]
    );
}

/// 滑动窗口冒烟测试（UI 层端到端）：模拟用户在批内来回跳动，验证
/// 窗口随 focus 滑动、解码流不重启、缓存命中即时播放。
///
/// 造包：6 × 1MB 伪随机 jpg 压进同一 folder（solid）；
/// 下游预取 3MB（窗口 = 目标 + 2 个下游条目，恰好 3MB）、上游预取
/// 关闭（聚焦下游滑动）。跳动链 0 → 1 → 0 →（等解净）→ 4 → 1 → 0
/// →（等解净）→ 4（回锚点零动作）→ 3 →（删 5 模拟逐出）→ 5 → 0，
/// 逐步断言：
/// - 批内切换（步骤 2）：窗口 [0,1,2]→[1,2,3] 平移（0 位图命中出窗、
///   3 进窗），cancel 句柄不变（解码线程不重启）、started 不重置、
///   画面停在旧目标
/// - 回跳缓存命中（步骤 3）：keep——立即播放但会话纹丝不动（批集合/
///   focus/gen/pending 全保持，后台续解不受回看干扰）
/// - 向下游点击真未落地项（步骤 4b）：先等批解净再点从未进过任何批的
///   4 → 重定向滑窗 [4,5]、锚点向下游推进、gen 自增
/// - keep 连击（步骤 4c）：回看中连点 1→0 仍全 keep——绝不像旧 focus
///   踩踏那样触发窗口重建
/// - 回看提醒（步骤 5）：锚点 4 落地时用户在回看 0 → extract_ready 置位
/// - 回锚点零动作（步骤 5b）：R3——立即播放、不组批、复用线程、清提醒
/// - 逐出后点已缓存项零动作 + 点未缓存项才补解（步骤 5c）
/// - 整窗已落地（步骤 7）：不重定向会话，直接播放
/// - 终态：全部条目落地且内容无误、无错误、会话驻留待命
///
/// 时序纪律（flake 根治，2026-11-29）：解码线程落地 1MB 条目是毫秒级，
/// 与断言并发——凡窗口断言一律用 `assert_window_suffix`（solid 流按
/// 物理序落地并同步移出 targets，正确实现下窗口恒为期望批序列的后缀，
/// 机器快慢只改变后缀起点，不改变性质）；凡位图/画面（playing/
/// extract_ready/pending）断言只依赖本测试自己 poll 消费过的消息
/// （无 poll 即无变化，天然确定性）；"点击未落地项"的前提必须靠
/// wait_drained 解净静止点 + 从未进批的条目构造，不赌线程进度
#[test]
fn sliding_window_smoke_in_batch_back_and_forth() {
    use crate::vfs::sevenz_vfs::SevenzVFS;
    use crate::vfs::{ArchiveVFS, SessionState};
    use std::sync::Arc;

    // xorshift64 伪随机数据：内容互异，落地后逐字节比对可捕获错位
    fn prng_vec(seed: u64, len: usize) -> Vec<u8> {
        let mut s = seed | 1;
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            v.extend_from_slice(&s.to_le_bytes());
        }
        v.truncate(len);
        v
    }

    let dir = std::env::temp_dir().join(format!("ui_slide_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let srcs: Vec<(String, Vec<u8>)> = (0..6)
        .map(|i| {
            (
                format!("p{i:02}.jpg"),
                prng_vec(i as u64 + 0x9E37, 1024 * 1024),
            )
        })
        .collect();

    // solid 7z：全部条目压进同一 folder（顺序解压流，滑动窗口的主战场）
    let arch = dir.join("slide.7z");
    {
        let mut paths = Vec::new();
        for (name, data) in &srcs {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            paths.push(p);
        }
        let mut w = sevenz_rust::SevenZWriter::create(&arch).unwrap();
        let entries: Vec<sevenz_rust::SevenZArchiveEntry> = paths
            .iter()
            .map(|p| {
                sevenz_rust::SevenZArchiveEntry::from_path(
                    p,
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        let readers: Vec<sevenz_rust::SourceReader<std::fs::File>> = paths
            .iter()
            .map(|p| sevenz_rust::SourceReader::new(std::fs::File::open(p).unwrap()))
            .collect();
        w.push_archive_entries(entries, sevenz_rust::SeqReader::new(readers))
            .unwrap();
        w.finish().unwrap();
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
    }

    // 独立缓存目录 + 窗口参数：下游预取 3MB → 窗口恰为 [目标, +1, +2]
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    cfg.cache.max_size_mb = 4096;
    cfg.extract.prefetch_downstream_mb = 3;
    cfg.extract.prefetch_upstream_max_mb = 0;
    let mut app = super::App::new_for_test(cfg);

    let vfs: Arc<dyn ArchiveVFS> = Arc::new(SevenzVFS::open(&arch, None).unwrap());
    let entries = vfs.list();
    assert_eq!(entries.len(), 6);
    let session: crate::vfs::SharedSession = Arc::new(std::sync::Mutex::new(SessionState {
        targets: Default::default(),
        focus: None,
        alive: false,
        gen: 0,
        skip_note: None,
        resume: false,
    }));
    // 独立缓存目录尚无落地文件：位图全空（真实流程由 FileDone 逐个置位）
    let cached = vec![false; entries.len()];
    app.archive = Some(super::ArchiveState {
        id: 7,
        name: "slide.7z".into(),
        path: arch.clone(),
        single_media: None,
        password: None,
        entries,
        view: (0..6).collect(),
        vfs,
        stream: false,
        session,
        ratings: std::collections::HashMap::new(),
        deleted: std::collections::HashSet::new(),
        cached,
        dir_mode: false,
        disp_order: (0..6).collect(),
        disp_is_natural: false,
    });

    // 会话当前窗口（下标升序）
    fn window_of(app: &super::App) -> Vec<usize> {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        let mut v: Vec<usize> = st.targets.values().map(|(i, _)| *i).collect();
        v.sort_unstable();
        v
    }
    // 窗口后缀断言（机器速度无关）：解码线程落地即同步把条目移出
    // targets（rename 后 targets.remove 与测试断言并发），solid 流按物理序
    // 落地，故正确实现下 window() 恒为期望批序列减去已落地前缀 = 期望序列
    // 的**后缀**。快机器断言时可能已多落地几项、慢机器少几项，后缀匹配让
    // 两种时序都 PASS；若 keep/去重误改批集合（引入非期望条目或乱序），
    // 后缀断言照样失败——回归检测能力不丢
    fn assert_window_suffix(app: &super::App, expected: &[usize], what: &str) {
        let got = window_of(app);
        assert!(
            got.len() <= expected.len(),
            "{what}: 窗口 {got:?} 超出期望批 {expected:?}（混入不该在批内的条目）"
        );
        assert!(
            got.as_slice() == &expected[expected.len() - got.len()..],
            "{what}: 窗口 {got:?} 不是期望批 {expected:?} 的后缀（批内容/顺序错位）"
        );
    }
    // 模拟 UI 主循环：轮询消息直到目标开播（60s 兜底防死等）
    fn wait_playing(app: &mut super::App, idx: usize, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while app.playing != Some(idx) {
            if std::time::Instant::now() > deadline {
                panic!("等待 {what}（entry {idx}）播放超时");
            }
            if let Some(e) = &app.error {
                panic!("等待 {what} 时出错: {e}");
            }
            app.poll_extract();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    // 等批解净驻留（确定性静止点）：targets 清空 + idle + alive——批内全部
    // 落地且 FileDone 已被本循环排空。此后"已落地/位图置位/画面停留"类
    // 断言不再与解码线程竞争时序
    fn wait_drained(app: &mut super::App, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            app.poll_extract();
            let drained = {
                let st = app.archive.as_ref().unwrap().session.lock().unwrap();
                app.extract.as_ref().is_some_and(|j| j.idle)
                    && st.alive
                    && st.targets.is_empty()
            };
            if drained {
                return;
            }
            assert!(std::time::Instant::now() <= deadline, "{what}超时");
            if let Some(e) = &app.error {
                panic!("{what}时出错: {e}");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    // ---- 步骤 1：批外首发（spawn 解码线程，首窗 [0,1,2]）----
    app.start_extract(0);
    let j = app.extract.as_ref().expect("首发应有解压任务");
    let cancel1 = j.cancel.clone();
    let started1 = j.started;
    assert_eq!(j.entry_idx, 0);
    assert_eq!(j.batch_len, 3);
    assert_window_suffix(&app, &[0, 1, 2], "首窗应为 [0,1,2]");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(0));
        assert!(st.alive, "线程启动后 alive 应为 true");
    }
    wait_playing(&mut app, 0, "p00 首播");

    // ---- 步骤 2：批内跳动 0→1（解码流续跑，窗口平移 [0,1,2]→[1,2,3]）----
    app.start_extract(1);
    let j = app.extract.as_ref().expect("批内切换后任务应仍在");
    assert_eq!(j.entry_idx, 1);
    assert_eq!(j.batch_len, 3);
    assert_eq!(app.next_gen, 2);
    assert!(
        Arc::ptr_eq(&j.cancel, &cancel1),
        "批内跳动不应重启解码线程（cancel 句柄应复用）"
    );
    assert_eq!(
        j.started, started1,
        "批内切换（was_pending）不应重置覆盖层宽限起点"
    );
    assert_window_suffix(&app, &[1, 2, 3], "窗口应滑动：0 位图命中出窗、3 进窗");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(1));
        assert!(st.alive, "解码线程应仍在跑");
    }
    assert_eq!(app.playing, Some(0), "新目标落地前画面应停在旧目标");
    wait_playing(&mut app, 1, "批内切换后 p01 落地自动播放");

    // ---- 步骤 3：回跳 0（缓存命中 → keep：会话纹丝不动）----
    // 线程正在异步落地 2/3：窗口随时收缩、FileDone(2) 可能与 (1) 同拍被
    // poll 排空（位图提前置位）——两种时序下 keep 断言都必须成立：窗口用
    // 后缀断言容忍落地进度；位图/画面断言只依赖已被本测试 poll 消费过的
    // 消息（无 poll 即无变化，确定性）。keep 误改批集合（旧 focus 踩踏病）
    // 会引入非期望条目，后缀断言照样失败——回归检测能力不丢
    let pend3 = app.extract.as_ref().unwrap().pending.clone();
    app.start_extract(0);
    assert_eq!(app.playing, Some(0), "keep 缓存命中应立即播放");
    assert_window_suffix(&app, &[1, 2, 3], "keep 不碰会话：批集合保持 [1,2,3]");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(1), "锚点只向下游推进：keep 不改 focus");
        assert!(st.alive, "解码线程照常在跑原计划");
    }
    assert_eq!(app.next_gen, 2, "keep 不重定向（gen 不自增）");
    {
        let j = app.extract.as_ref().expect("keep 应保有原任务");
        assert_eq!(j.entry_idx, 0, "j 目标切到点击项（Done 兜底以它为准）");
        assert_eq!(j.pending, pend3, "pending 不重建（后台剩余量如实）");
        assert!(Arc::ptr_eq(&j.cancel, &cancel1), "keep 不重启解码线程");
    }
    app.start_extract(0); // 再点同项：去重早退，会话仍不动
    assert_window_suffix(&app, &[1, 2, 3], "去重早退不动会话");
    assert_eq!(app.next_gen, 2);

    // ---- 步骤 4：等批 [1,2,3] 解净驻留（给"点真未落地项"造稳定前提）----
    // 旧版此处直接点批内活跃目标 2 断言"未落地重定向"，但 2 是当前批目标、
    // 落地只差几毫秒：快机器上 FileDone(2) 与 (1) 在 wait_playing 的同一
    // 次 poll 里被排空 → 位图提前置位 → 点击走 R3 零动作而非重定向 →
    // 断言随机器快慢概率炸。改为先解净，再点从未进过任何批的 4——位图必
    // false，前提与机器速度无关
    wait_drained(&mut app, "等待批 [1,2,3] 解净");
    assert_eq!(app.playing, Some(0), "解净后画面应停在回看项 p00");

    // ---- 步骤 4b：向下游点击真未落地项 4（重定向 [4,5]、锚点推进）----
    app.start_extract(4);
    assert_window_suffix(&app, &[4, 5], "点击未落地项应重定向滑窗 [4,5]");
    assert_eq!(app.playing, Some(0), "4 落地前画面不动（无 poll 即无消费）");
    assert_eq!(app.next_gen, 3, "重定向自增 gen");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(4), "锚点随向下游点击推进");
    }
    assert!(Arc::ptr_eq(&app.extract.as_ref().unwrap().cancel, &cancel1));

    // ---- 步骤 4c：keep 连击（用户场景：回看中连点多个缓存项）----
    // 0/1 均已落地且在锚点 focus=4 上游：点 1 → keep，紧接着再点 0 →
    // 仍 keep——绝不像旧 focus 踩踏那样"点完 10 再点 11 触发窗口重建"
    app.start_extract(1);
    assert_eq!(app.playing, Some(1), "keep 应立即播放");
    assert_window_suffix(&app, &[4, 5], "连点缓存项不应动窗口");
    assert_eq!(app.next_gen, 3, "keep 不自增 gen");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(4), "连点缓存项不让锚点回退上游");
    }
    app.start_extract(0);
    assert_eq!(app.playing, Some(0));
    assert_window_suffix(&app, &[4, 5], "连点缓存项不应动窗口");
    assert_eq!(app.next_gen, 3);

    // ---- 步骤 5：等批 [4,5] 解净（批完成驻留：真暂停后线程不退出）----
    // 锚点 4 落地时用户在回看 0（keep 改写了 j.entry_idx）：自动播放被吞
    // → 应置"解压完成待消费"提醒（顶栏一键回锚点的依据）。FileDone(4)/(5)
    // 全部由本循环消费，提醒置位与画面停留均为确定性终态
    wait_drained(&mut app, "等待窗口 [4,5] 解净");
    assert_eq!(app.playing, Some(0), "解净后画面应停在回看项 p00");
    assert!(
        app.extract_ready,
        "回看中锚点落地应置解压完成提醒（顶栏提醒的依据）"
    );

    // ---- 步骤 5b：批完成驻留后跳回锚点 4（R3 零动作 + 点未缓存项才组批）----
    // 驻留会话 alive=true。锚点 4 已落地 → R3 零动作守卫：立即播放、
    // 不组批、不重定向、gen 不自增
    assert_eq!(
        app.last_focus,
        Some(4),
        "批完成后 last_focus 应保留（回到锚点的依据）"
    );
    assert_eq!(
        app.archive.as_ref().unwrap().session.lock().unwrap().focus,
        Some(4),
        "批完成后 focus 锚点应保留"
    );
    app.start_extract(4);
    let cancel2 = app
        .extract
        .as_ref()
        .expect("5b 应保有驻留任务（零动作复用）")
        .cancel
        .clone();
    assert!(
        Arc::ptr_eq(&cancel2, &cancel1),
        "回锚点零动作应复用解码线程（cancel 句柄不变）"
    );
    assert_eq!(app.playing, Some(4), "锚点已落地应立即播放");
    assert!(!app.extract_ready, "跳回锚点播放后提醒应清除");
    assert!(
        window_of(&app).is_empty(),
        "锚点已缓存零动作：批已解净，无未落地项搭车预取"
    );
    assert_eq!(app.next_gen, 3, "零动作不自增 gen");
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert_eq!(st.focus, Some(4), "回到锚点不改锚点");
        assert!(st.alive, "驻留会话应继续待命");
    }
    assert_eq!(app.last_focus, Some(4), "回到锚点后 last_focus 保持");

    // ---- 步骤 5c：删 5 模拟逐出 → 点已缓存项零动作 + 点未缓存项才补解 ----
    // 真实流程里 5 变缺失只有 LRU 逐出/手动清缓存两条路，二者都会同步
    // 清命中位图（evict_if_needed 返回值/clean_all 后 fill(false)）——
    // 这里等价模拟逐出效果：删文件 + 清位。随后点已缓存的 3：目标秒开 +
    // 零动作不补解——用户点的是已缓存项，不该为被逐出的下游项触发
    // 重定向（用户原话"除非我点到了不在缓存里面的东西"）。last_focus
    // 保持 4，"回到锚点"仍指向真正的解压位置
    let dest5 = crate::cache::dest_path(&dir.join("cache"), 7, 5, &srcs[5].0);
    assert_eq!(
        std::fs::metadata(&dest5).unwrap().len(),
        srcs[5].1.len() as u64,
        "批 [4,5] 应把下游 5 解压落地"
    );
    std::fs::remove_file(&dest5).unwrap();
    app.archive.as_mut().unwrap().cached[5] = false;
    app.start_extract(3);
    assert_eq!(app.playing, Some(3), "已缓存目标应立即播放");
    assert!(
        window_of(&app).is_empty(),
        "点已缓存项零动作：缺失的下游 5 不触发预取重定向"
    );
    assert_eq!(app.next_gen, 3, "零动作不自增 gen");
    assert_eq!(
        app.last_focus,
        Some(4),
        "零动作不推进 last_focus（保持批 [4,5] 的解压锚点）"
    );
    assert!(!app.extract_ready, "缓存命中不应置位提醒");
    // 点到未缓存的 5 才补解（R3 后预取的唯一触发路径）；last_focus 推进到 5
    app.start_extract(5);
    assert_window_suffix(&app, &[5], "未缓存 5 应进预取窗口");
    assert_eq!(app.next_gen, 4, "预取重定向自增 gen");
    assert_eq!(app.last_focus, Some(5), "重复点击同项补解不改变锚点");
    assert!(
        Arc::ptr_eq(&app.extract.as_ref().unwrap().cancel, &cancel1),
        "驻留会话重定向应复用解码线程（cancel 句柄不变）"
    );
    wait_drained(&mut app, "5c 预取收尾");
    // 补解的 5 应重新落地（内容在终态统一比对）；5 是当前期望目标
    //（j.entry_idx=5，用户点击项），FileDone 落地即播
    assert_eq!(
        std::fs::metadata(&dest5).unwrap().len(),
        srcs[5].1.len() as u64,
        "预取批应把下游 5 重新解压落地"
    );
    assert_eq!(app.playing, Some(5), "落地即播：画面切到点击项 5");

    // ---- 步骤 7：再点 0（整包已落地：不重定向会话，直接播放）----
    app.start_extract(0);
    assert_eq!(app.playing, Some(0), "整窗已落地应直接播放");
    assert!(
        window_of(&app).is_empty(),
        "整窗已落地不应重定向（空 targets 会误杀解码线程）"
    );
    assert_eq!(app.next_gen, 4, "直接播放不重定向（gen 不自增）");

    // ---- 终态：全部落地 + 内容无误 + 批完成驻留（会话活着待命）----
    for (i, (name, expect)) in srcs.iter().enumerate() {
        let dest = crate::cache::dest_path(&dir.join("cache"), 7, i, name);
        let data = std::fs::read(&dest).unwrap_or_else(|e| panic!("条目 {name} 应落地: {e}"));
        assert_eq!(data, *expect, "条目 {name} 内容错位");
    }
    {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        assert!(st.alive, "终态会话应驻留（真暂停语义下不退出）");
        assert!(st.targets.is_empty(), "终态 targets 应为空");
    }
    assert!(
        app.extract.as_ref().is_some_and(|j| j.idle),
        "终态任务应标记批完成驻留"
    );
    assert!(app.error.is_none(), "全程不应有错误");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 位图失真当批生效（4fe8221 审查 #2 回归）：位图命中而磁盘缺失时，
/// 清位必须发生在 compute_batch 之前——否则组批仍按旧位图把锚点当
/// 已缓存跳过，锚点不入批不落地不播放（首次点击无反馈），第二次
/// 点击才自愈。修复后：清位前置 → 锚点入当批 → 首次点击即解压即播放。
/// 触发面 = 外部删缓存文件 / 双实例共目录（应用内逐出与 FileDone 积压
/// 竞态已由 evict 回写清位 + FileDone exists 复核堵死）
#[test]
fn bitmap_miss_anchor_enters_batch_on_first_click() {
    use crate::vfs::sevenz_vfs::SevenzVFS;
    use crate::vfs::{ArchiveVFS, SessionState};
    use std::sync::Arc;

    // xorshift64 伪随机数据：落地后逐字节比对可捕获错位
    fn prng_vec(seed: u64, len: usize) -> Vec<u8> {
        let mut s = seed | 1;
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            v.extend_from_slice(&s.to_le_bytes());
        }
        v.truncate(len);
        v
    }

    let dir = std::env::temp_dir().join(format!("ui_bitmap_miss_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let srcs: Vec<(String, Vec<u8>)> = (0..3)
        .map(|i| {
            (
                format!("p{i:02}.jpg"),
                prng_vec(i as u64 + 0x9E37, 1024 * 1024),
            )
        })
        .collect();

    // solid 7z：全部条目同一 folder（组批滑窗主战场）
    let arch = dir.join("miss.7z");
    {
        let mut paths = Vec::new();
        for (name, data) in &srcs {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            paths.push(p);
        }
        let mut w = sevenz_rust::SevenZWriter::create(&arch).unwrap();
        let entries: Vec<sevenz_rust::SevenZArchiveEntry> = paths
            .iter()
            .map(|p| {
                sevenz_rust::SevenZArchiveEntry::from_path(
                    p,
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        let readers: Vec<sevenz_rust::SourceReader<std::fs::File>> = paths
            .iter()
            .map(|p| sevenz_rust::SourceReader::new(std::fs::File::open(p).unwrap()))
            .collect();
        w.push_archive_entries(entries, sevenz_rust::SeqReader::new(readers))
            .unwrap();
        w.finish().unwrap();
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
    }

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    cfg.cache.max_size_mb = 4096;
    cfg.extract.prefetch_downstream_mb = 3;
    cfg.extract.prefetch_upstream_max_mb = 0;
    let mut app = super::App::new_for_test(cfg);

    let vfs: Arc<dyn ArchiveVFS> = Arc::new(SevenzVFS::open(&arch, None).unwrap());
    let entries = vfs.list();
    assert_eq!(entries.len(), 3);
    let session: crate::vfs::SharedSession = Arc::new(std::sync::Mutex::new(SessionState {
        targets: Default::default(),
        focus: None,
        alive: false,
        gen: 0,
        skip_note: None,
        resume: false,
    }));
    // 位图污染：p00 标记已缓存，但缓存目录没有任何落地文件（模拟外部
    // 删缓存文件 / 双实例共目录后的陈旧位图）
    let cached = vec![true, false, false];
    app.archive = Some(super::ArchiveState {
        id: 8,
        name: "miss.7z".into(),
        path: arch.clone(),
        single_media: None,
        password: None,
        entries,
        view: (0..3).collect(),
        vfs,
        stream: false,
        session,
        ratings: std::collections::HashMap::new(),
        deleted: std::collections::HashSet::new(),
        cached,
        dir_mode: false,
        disp_order: (0..3).collect(),
        disp_is_natural: false,
    });

    let window = |app: &super::App| -> Vec<usize> {
        let st = app.archive.as_ref().unwrap().session.lock().unwrap();
        let mut v: Vec<usize> = st.targets.values().map(|(i, _)| *i).collect();
        v.sort_unstable();
        v
    };

    // 首次点击锚点 0：位图说在、磁盘说不在 → 清位前置，锚点入当批
    app.start_extract(0);
    assert!(
        !app.archive.as_ref().unwrap().cached[0],
        "失真位图应已清位"
    );
    assert_eq!(
        window(&app),
        vec![0, 1, 2],
        "锚点必须入当批窗口（旧时序 compute_batch 先跑，窗口只剩 [1,2]）"
    );

    // 首次点击即落地即播放（旧 bug：锚点不入批 → FileDone(0) 永不到来）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while app.playing != Some(0) {
        assert!(std::time::Instant::now() < deadline, "锚点 0 首次点击未播放");
        assert!(app.error.is_none(), "解压过程不应有错误");
        app.poll_extract();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let data = std::fs::read(crate::cache::dest_path(&dir.join("cache"), 8, 0, &srcs[0].0))
        .expect("锚点应落地");
    assert_eq!(data, srcs[0].1, "锚点内容错位");
    let _ = std::fs::remove_dir_all(&dir);
}

/// raw dump 预设校验（方案 §4.5/§8）：raw_demux_opts 的五类拦截文案与
/// 通过拼参（含 bit_shift 流层参数带出）。校验必须在 loadfile 之前——
/// rawvideo demuxer 对尾部零头字节不报错、画面错位难排查，故报错均
/// 引导核对 [[raw.demux]] 预设
#[test]
fn raw_demux_opts_validation() {
    let mk = |pixfmt: &str, w: u32, h: u32, s: u32| crate::config::RawDemux {
        r#match: "sensor_a_*.bin".into(),
        pixfmt: pixfmt.into(),
        width: w,
        height: h,
        fps: 10.0,
        bit_shift: s,
        ..Default::default()
    };
    let mut cfg = crate::config::Config::default();
    cfg.raw.demux = vec![mk("nv12", 64, 48, 0)];

    // 1) 标准容器（无预设命中）→ 不带选项直接播
    let app = App::new_for_test(cfg.clone());
    assert_eq!(
        app.raw_demux_opts("movie.mp4", Some(1234)).unwrap(),
        None,
        "标准容器不应挂 raw 选项"
    );

    // 2) 预设命中 + 大小整除（10 帧 × 4608B）→ 拼参格式与 e2e 测试同源
    let r = app
        .raw_demux_opts("sensor_a_0.bin", Some(10 * 64 * 48 * 12 / 8))
        .unwrap()
        .expect("校验通过应给选项");
    assert_eq!(
        r.opts(),
        "demuxer=rawvideo,demuxer-rawvideo-w=64,demuxer-rawvideo-h=48,\
         demuxer-rawvideo-mp-format=nv12,demuxer-rawvideo-fps=10"
    );
    assert_eq!(r.bit_shift, 0, "未配置 bit_shift 默认 0（不位移）");

    // 3) pixfmt 不在名单：报错须带常用格式速览 + 指向 README raw 格式表
    let mut bad = cfg.clone();
    bad.raw.demux[0] = mk("notafmt", 64, 48, 0);
    let err = App::new_for_test(bad)
        .raw_demux_opts("sensor_a_0.bin", None)
        .unwrap_err();
    assert!(
        err.contains("不被支持") && err.contains("yuv420p") && err.contains("raw 格式表"),
        "pixfmt 报错应引导查表: {err}"
    );

    // 4) 宽高为 0 且文件名无内嵌分辨率：宽高无法确定
    let mut bad = cfg.clone();
    bad.raw.demux[0] = mk("nv12", 0, 48, 0);
    let err = App::new_for_test(bad)
        .raw_demux_opts("sensor_a_0.bin", None)
        .unwrap_err();
    assert!(
        err.contains("宽高无法确定") && err.contains("WxH"),
        "宽高 0 报错: {err}"
    );

    // 5) 大小不整除：报文件大小与尝试过的候选分辨率（文件名无 WxH →
    //    仅预设宽高 64x48 一个候选）
    let err = app
        .raw_demux_opts("sensor_a_0.bin", Some(46081))
        .unwrap_err();
    assert!(
        err.contains("46081") && err.contains("64x48") && err.contains("不整除"),
        "整除报错应带核对数字: {err}"
    );
    // size 未知（None）时跳过整除校验，不拦装载
    assert!(
        app.raw_demux_opts("sensor_a_0.bin", None)
            .unwrap()
            .is_some(),
        "size 未知不应误拦"
    );

    // 6) 无预设命中的非标扩展名：不拦截，按普通文件交给 mpv（用户手动
    //    加进 media.video_extensions 时才会到这——装载失败走 END_FILE
    //    通道回显，见 poll_mpv_err）
    let plain = App::new_for_test(crate::config::Config::default());
    assert_eq!(plain.raw_demux_opts("clip.yuv", None).unwrap(), None);

    // 7) bit_shift 越界（9）：报错带取值域与填写指引
    let mut bad = cfg.clone();
    bad.raw.demux[0] = mk("bayer_rggb16le", 64, 48, 9);
    let err = App::new_for_test(bad)
        .raw_demux_opts("sensor_a_0.bin", None)
        .unwrap_err();
    assert!(
        err.contains("bit_shift") && err.contains("0~8"),
        "bit_shift 越界报错: {err}"
    );

    // 8) bit_shift>0 但 pixfmt 非 le（yuv420p 为 1 字节采样，位移会毁数据）
    let mut bad = cfg.clone();
    bad.raw.demux[0] = mk("yuv420p", 64, 48, 4);
    let err = App::new_for_test(bad)
        .raw_demux_opts("sensor_a_0.bin", None)
        .unwrap_err();
    assert!(err.contains("le"), "非 le 格式应拒绝位移: {err}");

    // 9) 合法组合：bayer_rggb16le + shift 4 → 通过并带出流层参数
    //    （每帧 64×48×2 B，3 帧 = 18432 B）
    let mut ok = cfg.clone();
    ok.raw.demux[0] = mk("bayer_rggb16le", 64, 48, 4);
    let r = App::new_for_test(ok)
        .raw_demux_opts("sensor_a_0.bin", Some(3 * 64 * 48 * 2))
        .unwrap()
        .expect("合法 bit_shift 不应拦截");
    assert_eq!(r.bit_shift, 4);
    assert!(r.opts().contains("bayer_rggb16le"));

    // 10) 文件名分辨率兜底：预设宽高 0 + 文件名内嵌 WxH → 用文件名打开
    //     （FPGA dump 命名模式：fpga_in_s%d_%dx%d_%02d_%lu.raw）
    let mut ok = cfg.clone();
    ok.raw.demux[0] = mk("nv12", 0, 0, 0);
    ok.raw.demux[0].r#match = "*.bin".into();
    let r = App::new_for_test(ok)
        .raw_demux_opts(
            "fpga_in_s0_1920x1080_00_1.bin",
            Some(10 * 1920 * 1080 * 12 / 8),
        )
        .unwrap()
        .expect("文件名兜底应通过");
    assert_eq!((r.w, r.h), (1920, 1080));
    assert!(r.opts().contains("demuxer-rawvideo-w=1920"));
    assert!(r.opts().contains("demuxer-rawvideo-h=1080"));

    // 11) 预设宽高配错（整除失败）→ 文件名候选救回（预设配成远大于
    //     文件的大分辨率，单帧字节数超过整包 → 不整除）
    let mut ok = cfg.clone();
    ok.raw.demux[0] = mk("nv12", 3840, 2160, 0);
    ok.raw.demux[0].r#match = "*.bin".into();
    let r = App::new_for_test(ok)
        .raw_demux_opts(
            "fpga_in_s0_1280x720_00_1.bin",
            Some(5 * 1280 * 720 * 12 / 8),
        )
        .unwrap()
        .expect("文件名候选应通过");
    assert_eq!((r.w, r.h), (1280, 720));

    // 12) 预设宽高有效时优先于文件名候选（兜底仅在失败时介入）
    let mut ok = cfg.clone();
    ok.raw.demux[0] = mk("nv12", 64, 48, 0);
    ok.raw.demux[0].r#match = "*.bin".into();
    let r = App::new_for_test(ok)
        .raw_demux_opts("fpga_in_s0_1280x720_00_1.bin", Some(10 * 64 * 48 * 12 / 8))
        .unwrap()
        .expect("预设宽高有效应直接通过");
    assert_eq!((r.w, r.h), (64, 48));

    // 13) 伪格式 bayer_auto16le：通过校验并带 auto_bayer 标记（排列在
    //     装载前由 resolve_auto_bayer 探测替换，opts 暂含伪格式名）
    let mut ok = cfg.clone();
    ok.raw.demux[0] = mk("bayer_auto16le", 64, 48, 4);
    let r = App::new_for_test(ok)
        .raw_demux_opts("sensor_a_0.bin", Some(3 * 64 * 48 * 2))
        .unwrap()
        .expect("伪格式应通过校验");
    assert!(r.auto_bayer);
    assert!(r.opts().contains("bayer_auto16le"));
}

/// Bayer 排列探测：对四种排列各合成已知通道布局的帧（R/G/B 值分离 +
/// 渐变扰动），断言判定一一对应；纯灰数据 / 帧过小返回 None（调用方
/// 按 RGGB 兜底）
#[test]
fn bayer_layout_detection() {
    use crate::rawdec::detect_bayer_layout;
    let (w, h) = (32u32, 16u32);
    // (r,c) 位置 → 通道值：R=3000 G=2000 B=1000（12bit 域内）+ 渐变扰动
    let make = |p00: u16, p01: u16, p10: u16, p11: u16| -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let g = ((x + y) % 32) as u16;
                let val = match (y % 2, x % 2) {
                    (0, 0) => p00,
                    (0, 1) => p01,
                    (1, 0) => p10,
                    _ => p11,
                } + g;
                v.extend_from_slice(&val.to_le_bytes());
            }
        }
        v
    };
    let (r, g, b) = (3000u16, 2000u16, 1000u16);
    assert_eq!(
        detect_bayer_layout(&mut make(r, g, g, b).as_slice(), w, h),
        Some("bayer_rggb16le")
    );
    assert_eq!(
        detect_bayer_layout(&mut make(b, g, g, r).as_slice(), w, h),
        Some("bayer_bggr16le")
    );
    assert_eq!(
        detect_bayer_layout(&mut make(g, b, r, g).as_slice(), w, h),
        Some("bayer_gbrg16le")
    );
    assert_eq!(
        detect_bayer_layout(&mut make(g, r, b, g).as_slice(), w, h),
        Some("bayer_grbg16le")
    );
    // 纯灰（各通道等值）：对角差全 0 不可判 → None
    assert_eq!(
        detect_bayer_layout(&mut make(2048, 2048, 2048, 2048).as_slice(), w, h),
        None
    );
    // 帧过小（<8 宽 / <4 高）→ None
    assert_eq!(
        detect_bayer_layout(&mut make(r, g, g, b).as_slice(), 4, 2),
        None
    );
}

/// 「关于」下拉面板文案：版本行取 CARGO_PKG_VERSION（防手写硬编码漂移）、
/// 作者/版权行与仓库 LICENSE 一致（Copyright + MIT）。
#[test]
fn about_lines_content() {
    let lines = crate::ui::dialogs::about_lines();
    assert_eq!(lines[0], "Archive Media Player（archview）", "应用名行");
    assert_eq!(
        lines[1],
        format!("版本 {}", env!("CARGO_PKG_VERSION")),
        "版本行应随 Cargo.toml 自动同步"
    );
    assert_eq!(lines[2], "作者 snowjinight", "作者行");
    let cr = &lines[3];
    assert!(
        cr.contains("Copyright (c) 2026 snowjinight") && cr.contains("MIT"),
        "版权行应含作者与 MIT: {cr}"
    );
}

// ===================== 播放模式三态 + 顶栏消息单槽 =====================

/// T1 三态播放模式：默认定格（Hold）；cycle_play_mode 顺序
/// Hold → List → Loop → Hold 完整闭环；每次切换置互斥绿提示（文案
/// 可辨模式）；无播放器在场不触碰 mpv（安全路径）
#[test]
fn play_mode_three_state_cycle() {
    let mut app = App::new_for_test(crate::config::Config::default());
    assert_eq!(app.play_mode, PlayMode::Hold, "默认应为定格模式");
    app.cycle_play_mode();
    assert_eq!(app.play_mode, PlayMode::List);
    assert_eq!(app.notice.as_deref(), Some("列表播放（播完自动下一个）"));
    assert!(app.error.is_none());
    app.cycle_play_mode();
    assert_eq!(app.play_mode, PlayMode::Loop);
    assert_eq!(app.notice.as_deref(), Some("单视频循环"));
    app.cycle_play_mode();
    assert_eq!(app.play_mode, PlayMode::Hold, "三次切换应回到起点");
    assert_eq!(app.notice.as_deref(), Some("单文件播放（播完停在末帧）"));
}

/// T2 eof_tick 三态门控：未开包/未播放（player 与 playing 皆空）的
/// 边界组合下三种模式各轮询一次——门控在读 eof 之前早退，不 panic、
/// 不产生消息
#[test]
fn video_eof_tick_gates_no_panic() {
    let mut app = App::new_for_test(crate::config::Config::default());
    for m in [PlayMode::Hold, PlayMode::List, PlayMode::Loop] {
        app.play_mode = m;
        app.video_eof_tick();
    }
    assert!(app.error.is_none());
    assert!(app.notice.is_none(), "门控早退不应产生消息");
}

/// T3 红绿互斥单槽：set_err 清绿写红；set_notice 清红写绿——
/// 任一时刻顶栏至多一条消息，新消息覆盖旧消息
#[test]
fn set_err_set_notice_mutually_exclusive() {
    let mut app = App::new_for_test(crate::config::Config::default());
    app.set_notice("绿提示");
    assert_eq!(app.notice.as_deref(), Some("绿提示"));
    assert!(app.error.is_none());
    app.set_err("红错误");
    assert_eq!(app.error.as_deref(), Some("红错误"));
    assert!(app.notice.is_none(), "写红应清绿");
    app.set_notice("绿提示2");
    assert_eq!(app.notice.as_deref(), Some("绿提示2"));
    assert!(app.error.is_none(), "写绿应清红");
}

/// T4 play 入口清槽：切换条目 = 翻篇，旧红/绿消息清空。走图片纹理
/// 路由验证（stream 目录模式 jpg——new_for_test 无 glow 上下文，
/// 视频路径 ensure_player 必失败，图片路由不需要播放器）
#[test]
fn play_clears_top_messages() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ui_play_clear_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.jpg"), b"i").unwrap();

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    let vfs: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&root, media_pred(), 0).unwrap());
    let entries = vfs.list();
    assert_eq!(entries.len(), 1);
    app.apply_open_done(root.clone(), None, vfs, 3, entries, None, None, false);
    assert!(
        app.archive.as_ref().is_some_and(|a| a.stream),
        "目录集合应走流式路径（图片路由前提）"
    );

    app.set_notice("旧消息"); // 预置在场消息（绿在场即可验证清除）
    app.play(0); // jpg + stream + image_texture 默认开 → play_image 路由
    assert_eq!(app.playing, Some(0));
    assert!(app.error.is_none(), "play 入口应清红色错误");
    assert!(app.notice.is_none(), "play 入口应清绿色提示");

    let _ = std::fs::remove_dir_all(&root);
}

/// T5 帧首点击清绿：任意鼠标点击清绿色提示（用户操作了=看过了）；
/// 红色错误不被无关点击消除（操作失败的真相不因点击失效）；纯移动
/// 不算点击。同帧注入 press+release（egui 判定 click 的最小事件对）
#[test]
fn click_clears_notice_but_not_error() {
    let mut app = App::new_for_test(crate::config::Config::default());
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
    let click_raw = |t: f64| {
        let mut raw = egui::RawInput {
            time: Some(t),
            screen_rect: Some(screen),
            ..Default::default()
        };
        let pos = egui::pos2(10.0, 10.0);
        for pressed in [true, false] {
            raw.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        raw
    };

    // 1) 绿提示 + 点击 → 清
    app.set_notice("待读提示");
    ctx.run_ui(click_raw(0.1).take(), |_| app.clear_notice_on_click(&ctx))
        .drop_without_applying_deltas();
    assert!(app.notice.is_none(), "点击应清掉绿色提示");

    // 2) 红错误 + 点击 → 保留
    app.set_err("红错误");
    ctx.run_ui(click_raw(0.2).take(), |_| app.clear_notice_on_click(&ctx))
        .drop_without_applying_deltas();
    assert_eq!(app.error.as_deref(), Some("红错误"), "点击不得清红色错误");

    // 3) 绿提示 + 纯移动 → 保留
    app.set_notice("另一条绿");
    let mut raw = egui::RawInput {
        time: Some(0.3),
        screen_rect: Some(screen),
        ..Default::default()
    };
    raw.events
        .push(egui::Event::PointerMoved(egui::pos2(5.0, 5.0)));
    ctx.run_ui(raw.take(), |_| app.clear_notice_on_click(&ctx))
        .drop_without_applying_deltas();
    assert_eq!(app.notice.as_deref(), Some("另一条绿"), "纯移动不应清提示");
}

/// T6 切换内容源清双槽 + 空集合提示保留：apply_open_done 帧首先清
/// 旧包遗留红/绿（翻篇），再对空视图给统一提示——先清后写保证提示
/// 不被自己清掉（清槽与提示写入的顺序回归）
#[test]
fn open_done_clears_messages_and_keeps_empty_hint() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let empty = std::env::temp_dir().join(format!("ui_open_clear_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&empty);
    std::fs::create_dir_all(&empty).unwrap();

    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = empty.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    app.set_err("旧包错误"); // 旧包遗留红在场
    let vfs: std::sync::Arc<dyn super::ArchiveVFS> =
        std::sync::Arc::new(super::DirVFS::open(&empty, media_pred(), 0).unwrap());
    let entries = vfs.list();
    assert!(entries.is_empty());
    app.apply_open_done(empty.clone(), None, vfs, 5, entries, None, None, false);
    assert!(app.error.is_none(), "切换内容源应清掉旧包红色错误");
    assert_eq!(
        app.notice.as_deref(),
        Some("没有可播放的视频/图片"),
        "空集合统一提示应保留（不被清槽误伤）"
    );

    let _ = std::fs::remove_dir_all(&empty);
}

/// 修饰键读取路径回归（doc/架构落地开发/11_修饰键两条数据路径.md §11 根因）：多选点击的修饰键必须取
/// PointerButton 事件的**内联快照**，不能只依赖跨帧 `i.modifiers`——
/// 后者窗口失焦即清零且 winit 焦点恢复不重发，按住 Ctrl/Shift 切窗
/// 再回来修饰键静默丢失（历史「Ctrl/Shift 间歇性不生效」）。
/// 钉死三场景：内联快照优先（跨帧状态为空也取到）/ 事件缺失回退
/// 跨帧状态 / press 与 release 修饰不同时取帧末（点击判定时刻）
#[test]
fn click_modifiers_prefers_inline_snapshot() {
    let ctx = egui::Context::default();
    // 场景 1：PointerButton 内联 Ctrl，跨帧状态为空（失焦清零后未恢复
    // 的根因现场）→ 应取到 ctrl
    let mut raw = egui::RawInput::default();
    for pressed in [true, false] {
        raw.events.push(egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::CTRL,
        });
    }
    ctx.run_ui(raw.take(), |ui| {
        let m = ui.input(App::click_modifiers);
        assert!(
            m.ctrl && !m.shift,
            "内联快照应生效（跨帧状态为空也能取到 Ctrl）"
        );
    })
    .drop_without_applying_deltas();

    // 场景 2：帧 A 建立跨帧状态（ModifiersChanged(SHIFT)），帧 B 无
    // PointerButton 事件 → 回退读跨帧状态
    let mut raw = egui::RawInput::default();
    raw.events
        .push(egui::Event::ModifiersChanged(egui::Modifiers::SHIFT));
    ctx.run_ui(raw.take(), |_| {})
        .drop_without_applying_deltas();
    ctx.run_ui(egui::RawInput::default().take(), |ui| {
        let m = ui.input(App::click_modifiers);
        assert!(m.shift && !m.ctrl, "事件缺失时应回退跨帧状态 i.modifiers");
    })
    .drop_without_applying_deltas();

    // 场景 3：press 带 Ctrl、release 无修饰（按下后松开前放掉 Ctrl）
    // → 取帧末 release 的快照（egui click 判定时刻）
    let mut raw = egui::RawInput::default();
    for (pressed, modifiers) in [
        (true, egui::Modifiers::CTRL),
        (false, egui::Modifiers::default()),
    ] {
        raw.events.push(egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        });
    }
    ctx.run_ui(raw.take(), |ui| {
        let m = ui.input(App::click_modifiers);
        assert!(
            !m.ctrl,
            "press 与 release 修饰不同时应取帧末（release）快照"
        );
    })
    .drop_without_applying_deltas();
}

/// 生成真实 PNG 的媒体目录（重播冒烟共用）：解码必须可成功，否则图片
/// 走 mpv 兜底偏离纹理路径。返回 (目录, 文件名列表)
fn make_png_dir(tag: &str, names: &[&str]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ui_replay_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (i, name) in names.iter().enumerate() {
        // 尺寸取 1200×900：full 档 ×3 放大 ≈ 10MP，build_full 耗时百 ms 级
        // ——request_full 后立即重播时 worker 大概率仍在途，稳定命中
        // invalidate 的"full 在途"分支（代次守卫）
        let img = image::RgbaImage::from_fn(1200, 900, |x, y| {
            image::Rgba([((x + i as u32 * 64) % 256) as u8, (y % 256) as u8, 128, 255])
        });
        img.save_with_format(dir.join(name), image::ImageFormat::Png).unwrap();
    }
    dir
}

/// 手造流式目录集合（DirVFS，png 谓词）注入 app.archive
fn png_archive(
    app: &mut App,
    id: u64,
    dir: &std::path::Path,
    n: usize,
) -> std::sync::Arc<dyn crate::vfs::ArchiveVFS> {
    use crate::vfs::dir_vfs::DirVFS;
    use crate::vfs::{ArchiveVFS, SessionState};
    let vfs: std::sync::Arc<dyn ArchiveVFS> =
        std::sync::Arc::new(DirVFS::open(dir, |nm: &str| nm.to_ascii_lowercase().ends_with(".png"), 0).unwrap());
    let entries = vfs.list();
    assert_eq!(entries.len(), n, "目录应收集全部 png");
    let session: crate::vfs::SharedSession = std::sync::Arc::new(std::sync::Mutex::new(SessionState {
        targets: Default::default(),
        focus: None,
        alive: false,
        gen: 0,
        skip_note: None,
        resume: false,
    }));
    app.archive = Some(super::ArchiveState {
        id,
        name: format!("replay_{id}.dir"),
        path: dir.to_path_buf(),
        single_media: None,
        password: None,
        entries,
        view: (0..n).collect(),
        vfs: vfs.clone(),
        stream: true,
        session,
        ratings: std::collections::HashMap::new(),
        deleted: std::collections::HashSet::new(),
        cached: vec![false; n], // 目录模式直读文件，缓存位图不参与
        dir_mode: true,
        disp_order: (0..n).collect(),
        disp_is_natural: false,
    });
    vfs
}

/// 等待纹理就绪（轮询 poll_img，出错即 panic）
fn wait_texture(app: &mut App, key: super::ImgKey, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !app.img.has(key) {
        assert!(
            std::time::Instant::now() < deadline,
            "等待 {what} 纹理就绪超时"
        );
        assert!(
            app.error.is_none(),
            "{what} 时出错: {}",
            app.error.as_deref().unwrap_or("")
        );
        app.poll_img();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// heal 补发按包形态选源（落地开发 02 坑 12 回归）：非流式包（solid 同型）
/// 补发一律走落盘 File 源（size 校验一致才发）；落盘缺失跳过不发——
/// 绝不发注定失败的 Stream（solid open_entry 必失败 → 负缓存 → mpv 回退）
#[test]
fn heal_solid_package_uses_file_source_and_skips_when_missing() {
    let dir = make_png_dir("heal", &["photo.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);

    let _vfs = png_archive(&mut app, 10, &dir, 1);
    // 改成非流式包形态（solid 7z/RAR 同型）：heal 必须走落盘 File 源
    app.archive.as_mut().unwrap().stream = false;
    app.playing = Some(0);
    let key: super::ImgKey = (10, 0);

    // 落盘缺失：跳过补发，不发起任何解码请求（旧实现发 Stream → 必失败）
    app.poll_img();
    assert!(
        !app.img.is_pending(key) && !app.img.has(key),
        "落盘缺失不应补发解码请求"
    );

    // 落盘在场且 size 一致：补发 File 源，解码进入在途并成功出纹理
    let dest = crate::cache::dest_path(&dir.join("cache"), 10, 0, "photo.png");
    std::fs::copy(dir.join("photo.png"), &dest).unwrap();
    let size = app.archive.as_ref().unwrap().entries[0].size;
    assert_eq!(std::fs::metadata(&dest).unwrap().len(), size, "缓存副本与条目 size 应一致");
    app.poll_img();
    wait_texture(&mut app, key, "heal 补发");
}

/// 重播链路冒烟（纹理图路径，控制栏「重播」按钮与配置重载共用
/// replay_current）：解码就绪 → 记 per-file 亮度 → 深放大发起高清升级
/// （full worker 在途）→ 立即重播。钉死三点（对应"高清放大中改锐化
/// 参数保存重放"的实测崩溃场景）：
/// - 重播丢显示缓存后 play 重发全新解码，新纹理就绪（has 重新命中）
/// - full 在途被 invalidate 打断：迟到 FullReady 按代次/无 pending 丢弃，
///   绝不进槽顶掉新请求（陈旧配置产物上屏 = 当年 full_epoch 修复的回归）
/// - per-file 对比度（contrast_map）跨重播保留（重放装载自动对齐）
#[test]
fn replay_current_full_upgrade_inflight_and_contrast_kept() {
    use crate::imgview::ImageSource;
    use crate::isp::IspConfig;

    let dir = make_png_dir("tex", &["photo.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);

    let vfs = png_archive(&mut app, 9, &dir, 1);
    let key: super::ImgKey = (9, 0);

    // 首播：等纹理就绪
    app.play(0);
    wait_texture(&mut app, key, "首播");

    // per-file 对比度（图片 LUT 路径，与 ImageService 共享 contrast_map）
    app.contrast_map.borrow_mut().insert(key, 3);

    // 深放大：发起高清升级（worker 在途，产物尚未 poll）
    let e = app.archive.as_ref().unwrap().entries[0].clone();
    app.img.request_full(
        key,
        ImageSource::Stream(vfs.clone(), e),
        "photo.png",
        IspConfig::OFF,
    );
    assert!(app.img.is_full_pending(key), "full 请求应在途");

    // 立即重播（配置重载/控制栏按钮同一链路）
    app.replay_current();
    assert_eq!(app.playing, Some(0), "重播后仍停在当前条目");

    // 重放重发解码：等新纹理就绪
    wait_texture(&mut app, key, "重播");

    // 排空迟到消息：旧 full worker 的 FullReady 必须被丢弃（invalidate 已
    // 清 pending/槽位，消息按代次或无 pending 判定落空）
    app.poll_img();
    assert!(!app.img.has_full(key), "迟到 full 产物不得进槽（代次守卫）");
    assert!(!app.img.is_full_pending(key), "full 槽应保持空闲");
    assert_eq!(
        app.contrast_map.borrow().get(&key).copied(),
        Some(3),
        "per-file 对比度跨重播保留"
    );
    assert!(app.error.is_none(), "重播全程无错误");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 重播链路冒烟（对比模式 + 空态防御）：对比会话在场时重播走 compare_replay
/// = **留在对比模式**、栏位按当前配置原地重建（key 不变、显示缓存双清）；
/// 未播放/无包时 replay_current 为安全 no-op（按钮未播放态根本不出现，此处
/// 钉死防御语义：不 panic、不动状态）
#[test]
fn replay_routes_compare_reload_and_noop_safe() {
    // 空态 1：全新 app（无包无播放）——replay 仅尝试销毁播放器（本为
    // None），无重放动作，不 panic
    let mut cfg = crate::config::Config::default();
    let dir = make_png_dir("cmp", &["p0.png", "p1.png"]);
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut empty = App::new_for_test(cfg.clone());
    empty.replay_current();
    assert_eq!(empty.playing, None, "无播放时重播不得触发重放");
    assert!(empty.player.is_none());

    // 空态 2：有包无播放——play 无目标可放，同样 no-op 不 panic
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 11, &dir, 2);
    app.replay_current();
    assert_eq!(app.playing, None);

    // 对比模式重播：留在对比模式 + 栏位重建 + 缓存双清（控制栏 ↺ 与
    // 配置热重载共用同一链路 compare_replay）
    let pane = |i: usize| super::compare::ComparePane {
        idx: i,
        key: (11, i),
        name: format!("p{i}.png"),
        source: crate::imgview::ImageSource::File(dir.join(format!("p{i}.png"))),
        kind: super::compare::PaneKind::Image,
        landed: true,
    };
    app.compare = Some(super::compare::CompareSession {
        domain: vec![0, 1],
        panes: vec![pane(0), pane(1)],
        ..Default::default()
    });
    app.img.set_shown_multi(vec![(11, 0), (11, 1)]);
    app.compare_replay();
    let s = app.compare.as_ref().expect("对比重播必须留在对比模式");
    assert_eq!(s.panes.len(), 2, "栏数不变");
    assert_eq!(s.panes[0].key, (11, 0), "栏位 key 不变（原地重建）");
    assert_eq!(s.panes[1].key, (11, 1));
    assert!(s.panes.iter().all(|p| p.landed), "重建栏位重查落地态");
    assert!(app.error.is_none(), "重播全程无错误");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 对比模式预取让路（窗口优先）：窗口变更瞬间窗口栏读请求已全部提交
/// 调度器（pending 占位提交瞬间落，排队+在读统一观测）；预取候选
/// （含流式）不立即发起——窗口栏纹理全部就绪后 compare_tick 统一补发
/// （Prefetch 类，Decode > Prefetch 队列序保证让路），滑动就绪闸门的
/// 零等待换屏前置条件保持
#[test]
fn compare_prefetch_deferred_until_window_ready() {
    let dir = make_png_dir("cmppf", &["p0.png", "p1.png", "p2.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 11, &dir, 3);
    // 选中 p0/p1 入栏（2 栏窗口），domain 全集含 p2 = 前进方向预取候选
    app.selected = [0, 1].into_iter().collect();
    app.try_enter_compare();
    assert!(app.compare.is_some(), "2 张合格静态图应放行进入对比");
    // 窗口栏读请求已提交调度器：p0/p1 均在途或已就绪（排队占位统一观测）
    assert!(
        app.img.is_pending((11, 0)) || app.img.has((11, 0)),
        "窗口栏 0 应立即提交读请求"
    );
    assert!(
        app.img.is_pending((11, 1)) || app.img.has((11, 1)),
        "窗口栏 1 应提交读请求（读线程串行排队，不丢弃窗口栏）"
    );
    // 预取候选未发起（tick 才补发；此刻既不在途也不排队）
    assert!(
        !app.img.is_pending((11, 2)) && !app.img.has((11, 2)),
        "窗口未就绪时预取候选不得发起解码"
    );
    // 窗口栏纹理就绪 → tick 补发预取候选（Prefetch 类：窗口栏读若仍在
    // 途，Decode > Prefetch 队列序保证预取读排队等待）
    wait_texture(&mut app, (11, 0), "对比栏0");
    wait_texture(&mut app, (11, 1), "对比栏1");
    app.compare_tick();
    assert!(
        app.img.is_pending((11, 2)) || app.img.has((11, 2)),
        "窗口就绪后预取候选应被 tick 补发（在途或排队）"
    );
    wait_texture(&mut app, (11, 2), "对比预取候选");
    app.exit_compare();
    assert!(app.compare.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

/// 快速对比入口（2026-11-24）：无选中按 X = 当前播放条目 + 视图序下一个
/// 合格条目，2 栏进入对比（主栏 = 播放条目）；末项回绕到第一个合格条目；
/// 未播放 / 播放标准视频（谓词不含）提示不放行；有选中时 X 不响应（选中
/// 集入口是 C，两入口语义不交叠）
#[test]
fn quick_compare_playing_plus_next_wraps_at_end() {
    let dir = make_png_dir("qcmp", &["p0.png", "p1.png", "p2.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 16, &dir, 3);
    // 常规：playing = p1 → 2 栏 [p1, p2]
    app.playing = Some(1);
    app.try_quick_compare();
    {
        let s = app.compare.as_ref().expect("playing 图片应放行进入对比");
        assert_eq!(s.panes.len(), 2);
        assert_eq!(s.panes[0].idx, 1, "首栏 = 当前播放条目");
        assert_eq!(s.panes[1].idx, 2, "次栏 = 视图序下一个合格条目");
        assert_eq!(s.master, 0, "主栏 = 当前播放条目");
        assert_eq!(s.domain, vec![0, 1, 2], "domain = view ∩ 谓词快照");
    }
    app.exit_compare();
    // 末尾回绕：playing = p2（最后一个合格）→ 次栏回绕到 p0
    app.playing = Some(2);
    app.try_quick_compare();
    let s = app.compare.as_ref().expect("末项应回绕进入对比");
    assert_eq!(s.panes[0].idx, 2);
    assert_eq!(s.panes[1].idx, 0, "下一个回绕到第一个合格条目");
    app.exit_compare();

    // 未播放：提示不放行
    app.playing = None;
    app.try_quick_compare();
    assert!(app.compare.is_none());
    assert!(app.notice.is_some(), "未播放应有提示");

    // 播放标准视频（对比谓词不含）：提示不放行
    app.archive
        .as_mut()
        .unwrap()
        .entries
        .push(crate::vfs::VirtualEntry {
            name: "v0.mp4".into(),
            size: 100,
            is_dir: false,
            encrypted: false,
            crc: None,
        });
    app.playing = Some(3);
    app.try_quick_compare();
    assert!(app.compare.is_none(), "标准视频不参与对比");

    // 有选中：X 不响应（选中集入口是 C）
    app.playing = Some(0);
    app.selected = [1].into_iter().collect();
    app.try_quick_compare();
    assert!(app.compare.is_none(), "有选中时 X 不响应");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 选择快捷键（2026-11-24）：Ctrl+A 全选 / Ctrl+Q 清除全部选中。
/// selection_shortcuts 独立成方法（handle_shortcuts 携 eframe::Frame
/// 构不出测试态），经 ctx.run_ui 注入真实 Key 事件钉死语义
#[test]
fn selection_shortcuts_ctrl_a_select_all_and_ctrl_q_clear() {
    let dir = make_png_dir("selsc", &["p0.png", "p1.png", "p2.png"]);
    let mut app = App::new_for_test(crate::config::Config::default());
    png_archive(&mut app, 14, &dir, 3);
    app.rebuild_view();
    let ctx = egui::Context::default();
    let key_raw = |key: egui::Key| {
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key,
            pressed: true,
            repeat: false,
            // 必须用 COMMAND（ctrl+command 双置位）：选择快捷键匹配
            // modifiers.command（winit 桥在 Windows 上把 Ctrl 映射为
            // command），egui::Modifiers::CTRL 常量不含 command 标志
            modifiers: egui::Modifiers::COMMAND,
            physical_key: None,
        });
        raw
    };
    // Ctrl+A 全选
    ctx.run_ui(key_raw(egui::Key::A).take(), |ctx| app.selection_shortcuts(ctx))
        .drop_without_applying_deltas();
    assert_eq!(app.selected.len(), 3, "Ctrl+A 应全选当前列表");
    // Ctrl+Q 清除全部选中
    ctx.run_ui(key_raw(egui::Key::Q).take(), |ctx| app.selection_shortcuts(ctx))
        .drop_without_applying_deltas();
    assert!(app.selected.is_empty(), "Ctrl+Q 应清除全部选中");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ctrl+S 门控修复（2026-11-24）：评级同步入口原先排在对比模态分派
/// （短路 return）之后，对比模式 Ctrl+S 永远失联——对比模式评主栏同样
/// 会积累评级脏表，同步入口必须两模态可达。rating_sync_shortcut 抽出
/// 独立方法 + 调用点前移后钉死"对比态按 Ctrl+S 启动同步"
#[test]
fn rating_sync_shortcut_works_in_compare_mode() {
    let dir = make_png_dir("syncsc", &["p0.png", "p1.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 15, &dir, 2);
    app.rebuild_view();
    // 预置评级脏表（对比模式评主栏积累的同款状态）
    app.rating_dirty.insert(dir.join("p0.png"), 3);
    app.selected = [0, 1].into_iter().collect();
    app.try_enter_compare();
    assert!(app.compare.is_some());
    let ctx = egui::Context::default();
    let mut raw = egui::RawInput::default();
    raw.events.push(egui::Event::Key {
        key: egui::Key::S,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::CTRL,
        physical_key: None,
    });
    ctx.run_ui(raw.take(), |ctx| app.rating_sync_shortcut(ctx))
        .drop_without_applying_deltas();
    assert!(
        app.rating_sync.is_some(),
        "对比模式 Ctrl+S 应启动评级同步（门控修复回归）"
    );
    // 收尾：同步 worker 后台跑完即退（文件不存在 → Skipped，无残留）
    for _ in 0..200 {
        app.poll_rating_sync();
        if app.rating_sync.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(app.rating_sync.is_none(), "同步 job 应收敛退出");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 退出同步写失败拦截（2026-11-26）：exiting 同步遇写失败 → 不发 Close
/// 放行退出，err 常驻失败清单。修复前该路径静默吞失败直接关窗（webp
/// 简单格式事件实证：用户感知"退出不保存评级"，且 logsink 5s 落盘把
/// exiting=true 记录一并吞掉，排障无凭据）。失败不回灌 dirty（确认后
/// 再次点 X 即退出，与手动同步语义一致）
#[test]
fn exiting_sync_blocks_close_on_write_failure() {
    let dir = make_png_dir("syncfail", &["p0.png"]);
    // 坏 PNG：文件存在（过 exists 检查）但容器解析必败 → write_rating
    // Err；Skipped 语义只覆盖"文件不存在"，不适用
    let bad = dir.join("bad.png");
    std::fs::write(&bad, b"not a png").unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    // 直接挂脏表并启动退出同步（不经 close_requested 拦截注入——拦截
    // 门控依赖 winit 事件流，测试里不可达；拦截本身已有 CancelClose
    // 状态机，此处聚焦 poll 收尾分支）
    app.rating_dirty.insert(bad.clone(), 5);
    app.start_rating_sync(true);
    assert!(app.rating_sync.is_some(), "退出同步应已启动");

    let ctx = egui::Context::default();
    let mut close_sent = false;
    for _ in 0..200 {
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| app.poll_rating_sync());
        if app.rating_sync.is_none() {
            close_sent = out
                .viewport_output
                .values()
                .any(|v| v.commands.contains(&egui::ViewportCommand::Close));
        }
        // 测试不做渲染端纹理上载，每次清 delta 防析构 panic
        out.textures_delta.clear();
        if app.rating_sync.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(app.rating_sync.is_none(), "同步 job 应收敛");
    assert!(!close_sent, "写失败必须拦住退出（不得发 Close）");
    let err = app.error.as_deref().expect("失败清单应常驻 err 位");
    assert!(err.contains("写入失败"), "err 需指明失败: {err}");
    assert!(
        app.rating_dirty.is_empty(),
        "失败不回灌 dirty（与手动同步语义一致）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 对比模式空格自动翻页（2026-11-24）：开关随会话记忆（CompareSession 内，
/// 不泄漏回单图幻灯片）；tick 到期整组前滑 1（复用 compare_slide 就绪闸门
/// ——流式 Incoming 未就绪挂起、就绪补滑），窗口换血重置锚点（手动滑动
/// 重置计时与单图幻灯片一致），末组停住且锚点重置（不逐帧重试风暴），
/// 精确排帧 rest() 开才有值关为 None
#[test]
fn compare_autoplay_tick_slides_and_resets_anchor() {
    let dir = make_png_dir("cmpauto", &["p0.png", "p1.png", "p2.png", "p3.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 16, &dir, 4);
    app.selected = [0, 1].into_iter().collect();
    app.try_enter_compare();
    assert!(app.compare.is_some());
    let secs = app.cfg.ui.slideshow_secs;
    let ctx = egui::Context::default();
    let raw_at = |t: f64| egui::RawInput {
        time: Some(t),
        ..Default::default()
    };
    let run = |app: &mut App, t: f64| {
        ctx.run_ui(raw_at(t).take(), |ctx| app.compare_autoplay_tick(ctx))
            .drop_without_applying_deltas()
    };
    // 关（初始）：rest None、tick 无动作
    assert!(app.compare_autoplay_rest(0.5).is_none());
    run(&mut app, 0.6);
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 0);
    // 开启（模拟空格臂落点状态：锚点 = 开启时刻 + 窗口首栏条目）
    {
        let s = app.compare.as_mut().unwrap();
        s.autoplay = true;
        s.autoplay_anchor = 1.0;
        s.autoplay_idx = Some(0);
    }
    assert_eq!(
        app.compare_autoplay_rest(1.5).map(|d| d.as_secs_f64() < secs),
        Some(true),
        "开启后 rest 应有值且未到期"
    );
    // 未到期：不滑
    run(&mut app, 1.0 + secs * 0.5);
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 0);
    // 到期：发起整组前滑——流式 Incoming（p2）未就绪 → 就绪闸门挂起不换屏
    run(&mut app, 1.0 + secs + 0.05);
    assert!(app.compare.as_ref().unwrap().pending_slide.is_some());
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 0);
    // Incoming 就绪 → tick 补滑：窗口 [1,2]，窗口换血 → 锚点重置
    wait_texture(&mut app, (16, 2), "自动翻页 Incoming");
    app.compare_tick();
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 1);
    let t_landed = 1.0 + secs + 0.3;
    run(&mut app, t_landed);
    assert_eq!(
        app.compare.as_ref().unwrap().autoplay_anchor,
        t_landed,
        "窗口落地（首栏条目变化）应重置计时锚点"
    );
    // 第二个间隔到期：发起前滑 [2,3]。p3 可能已被预取候选收口提前解码
    // （立即滑动）或仍在途（闸门挂起 → wait + tick 补滑）——两路都收敛
    // 到窗口 [2,3]
    let t2 = t_landed + secs + 0.05;
    run(&mut app, t2);
    if app.compare.as_ref().unwrap().pending_slide.is_some() {
        wait_texture(&mut app, (16, 3), "自动翻页第二组 Incoming");
        app.compare_tick();
    }
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 2);
    // 末组 [2,3] 再到期：domain 尽头无滑动（不跨包）且锚点重置——不逐帧
    // 重试风暴（立即路径在本 tick 走 elapsed 分支；闸门路径上一次 run 已
    // 走 idx 变化分支重置，此处断言同一收敛值）
    let t_end = t2 + secs + 0.1;
    run(&mut app, t_end);
    assert_eq!(app.compare.as_ref().unwrap().panes[0].idx, 2);
    assert_eq!(
        app.compare.as_ref().unwrap().autoplay_anchor,
        t_end,
        "末组停住也应重置锚点防逐帧重试"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 对比模式列表追踪焦点 + 评主栏（2026-11-24）：
/// 1) 列表高亮/滚动追踪焦点 = 主栏条目（list_focus_idx）：初始/单击设
///    主栏/加栏/整组滑动后焦点随主栏推进；playing 在对比态恒 None；
/// 2) 1-5/Q 评主栏：目录模式 rating_dirty + a.ratings 即时，Q 清除；
/// 3) X/Z = 栏数 ±1 步进，2 栏再减（Z）自然退出对比并回落播放主栏条目
#[test]
fn compare_list_focus_and_master_rating() {
    let dir = make_png_dir("cmpfocus", &["p0.png", "p1.png", "p2.png", "p3.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 13, &dir, 4);
    app.selected = [0, 1].into_iter().collect();
    app.try_enter_compare();
    assert!(app.compare.is_some(), "2 张合格静态图应放行进入对比");
    // 焦点 = 主栏条目（初始 master = 0）
    assert_eq!(app.list_focus_idx(), Some(0));
    // 单击语义等价（主栏切到栏 1）→ 焦点即时跟随
    app.compare.as_mut().unwrap().master = 1;
    assert_eq!(app.list_focus_idx(), Some(1));
    // X 加一栏（domain 前进方向有 p2/p3）→ 3 栏，主栏位置保持 → 焦点不变
    app.compare_step_count(1);
    assert_eq!(app.compare.as_ref().unwrap().panes.len(), 3);
    assert_eq!(app.list_focus_idx(), Some(1));
    // 整组滑动：主栏位置保持 → 焦点推进 1。流式 Incoming（p3）未就绪时
    // 滑动被就绪闸门挂起（当场发起解码），tick 轮询就绪后自动滑
    app.compare_slide(1);
    if app.compare.as_ref().unwrap().pending_slide.is_some() {
        wait_texture(&mut app, (13, 3), "对比滑动 Incoming");
        app.compare_tick();
    }
    assert!(app.compare.as_ref().unwrap().pending_slide.is_none());
    assert_eq!(app.compare.as_ref().unwrap().panes[2].idx, 3);
    assert_eq!(app.list_focus_idx(), Some(2));
    // 评主栏（目录模式：ratings 即时 + rating_dirty 延迟落盘）
    let idx = app.list_focus_idx().unwrap();
    app.compare_rate_image(4);
    assert_eq!(app.archive.as_ref().unwrap().ratings.get(&idx), Some(&4));
    assert!(
        app.rating_dirty.iter().any(|(_, r)| *r == 4),
        "目录模式评级应进延迟落盘表"
    );
    // Q 清除主栏评级
    app.compare_rate_image(0);
    assert_eq!(app.archive.as_ref().unwrap().ratings.get(&idx), None);
    assert!(app.rating_dirty.iter().any(|(_, r)| *r == 0), "0 = 清除语义");
    // Z 逐步减栏：3→2；2 栏再减 = 自然退出对比并回落播放主栏条目
    app.compare_step_count(-1);
    assert_eq!(app.compare.as_ref().unwrap().panes.len(), 2);
    let master_idx = {
        let s = app.compare.as_ref().unwrap();
        s.panes[s.master].idx
    };
    app.compare_step_count(-1);
    assert!(app.compare.is_none(), "2 栏再减应自然退出对比模式");
    assert_eq!(app.playing, Some(master_idx), "退出对比回落播放主栏条目");
    let _ = std::fs::remove_dir_all(&dir);
}

/// **路由即模态**（§23.7，决议 #18/#27）端到端：目录模式下 raw dump
///（nv12 三帧）与普通图片同在——
/// ① 默认 raw_pipe=true：raw 归**图片**标签页；play 走软解序列
///（tex_image_key 命中、playing_is_image=true、is_video_playing=false、
/// 帧游标 (0,3)）；←/→ 帧步进游标 +1；软解产物就绪进 ImageService
/// ② raw_pipe=false 热重载：rebuild_view 把 raw 归回**视频**页；
///    replay_current 走 mpv 分支（测试无 GL → ensure_player 报错），
///    序列清掉、tex_image_key 回 None
/// ③ 软解失败回退负缓存：raw_soft_route_of 对该条目返回 None（归视频类）
#[test]
fn raw_soft_route_is_modal() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("ui_rawroute_{}_{}", std::process::id(), uniq));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // 64×48 nv12 三帧（整除校验通过；分辨率靠文件名内嵌 WxH 兜底——默认
    // *.nv12 预设宽高为 0）+ 一张 jpg
    std::fs::write(root.join("a_64x48.nv12"), vec![128u8; 64 * 48 * 3 / 2 * 3]).unwrap();
    std::fs::write(root.join("b.jpg"), b"i").unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = root.join("cache").to_string_lossy().into_owned();
    assert!(cfg.isp.raw_pipe, "默认总开关开");
    let mut app = App::new_for_test(cfg);

    // 打开目录（真实 spawn_open 线程）
    app.open_path(root.clone());
    let super::OpenJob { rx, .. } = app.open_job.take().expect("open_job 应已建立");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (vfs, entries, id) = loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(super::OpenMsg::Progress { .. }) => continue,
            Ok(super::OpenMsg::Done { vfs, id, entries, .. }) => break (vfs, entries, id),
            Ok(super::OpenMsg::NeedPw { .. }) => panic!("目录打开不应要求密码"),
            Ok(super::OpenMsg::Failed(e)) => panic!("目录打开失败: {e}"),
            Err(e) => panic!("打开线程消息异常: {e}"),
        }
    };
    assert_eq!(app.apply_open_done(root.clone(), None, vfs, id, entries, None, None, false), None);
    let raw_idx = app.archive.as_ref().unwrap().entries.iter().position(|e| e.name == "a_64x48.nv12").expect("nv12 应被收集");
    let jpg_idx = app.archive.as_ref().unwrap().entries.iter().position(|e| e.name == "b.jpg").unwrap();

    // ① 路由判定真源：raw 命中软解路由；jpg 不命中（非 raw）
    let rl = app.raw_soft_route_of(raw_idx).expect("默认 raw_pipe + nv12 + 小尺寸应命中软解路由");
    assert_eq!((rl.w, rl.h), (64, 48));
    assert!(app.raw_soft_route_of(jpg_idx).is_none());
    // 分类：raw 与 jpg 同归图片类（路由即模态）
    assert!(app.entry_is_image_kind(raw_idx) && app.entry_is_image_kind(jpg_idx));
    // 两个条目都在图片标签页（当前标签页自动切到图片——无视频类条目）
    app.list_tab = super::ListTab::Image;
    app.rebuild_view();
    assert_eq!(app.list_counts, (0, 2), "图片页 2 项（含 raw），视频页 0 项");
    assert_eq!(app.archive.as_ref().unwrap().view.len(), 2);
    // 同类跳转序列：raw 与 jpg 互为邻居（同图片类）
    app.playing = Some(raw_idx);
    app.play_adjacent(1, false);
    assert_eq!(app.playing, Some(jpg_idx), "raw 的下一个 = jpg（同图片类序列）");

    // play(raw)：走软解序列——无需 mpv（测试无 GL 也不报错）
    app.play(raw_idx);
    assert!(app.error.is_none(), "软解路径不依赖播放器: {:?}", app.error);
    let key = (id, raw_idx);
    assert_eq!(app.tex_image_key(), Some(key), "raw 归图片域");
    assert!(app.playing_is_image());
    assert!(!app.is_video_playing(), "图片域不显示 seekbar/音量组");
    assert_eq!(app.img.raw_cursor(key), Some((0, 3)), "游标 0 / 共 3 帧");
    assert!(app.img.is_pending(key), "游标帧在途");
    // 产物就绪（自旋 poll_img：读线程 + 解码 worker 毫秒级）
    let t0 = std::time::Instant::now();
    while !app.img.has(key) {
        app.poll_img();
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "软解就绪超时");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(app.img.histogram(key).is_some(), "直方图随帧同源");
    // ←/→ 帧步进：游标 +1（多帧序列消费按键）
    assert!(app.raw_frame_step(1));
    assert_eq!(app.img.raw_cursor(key), Some((1, 3)));
    // 单帧序列 / 非 raw 不消费：jpg 条目 raw_frame_step 返回 false
    app.playing = Some(jpg_idx);
    assert!(!app.raw_frame_step(1), "非 raw 条目按键失效");

    // ② raw_pipe 热重载关：rebuild_view 把 raw 归回视频页；replay 走 mpv
    app.playing = Some(raw_idx);
    app.cfg.isp.raw_pipe = false;
    app.rebuild_view();
    assert!(!app.entry_is_image_kind(raw_idx), "关算法 raw 回视频类");
    assert!(app.raw_soft_route_of(raw_idx).is_none());
    assert_eq!(app.list_counts, (1, 1), "视频页 1（raw）/ 图片页 1（jpg）");
    app.replay_current();
    // mpv 分支：测试无 GL → ensure_player 报错；但序列必须已清、模态切回视频
    assert!(app.img.raw_cursor(key).is_none(), "回 mpv 时序列清掉");
    assert_eq!(app.tex_image_key(), None, "不再判图片域");
    assert!(!app.playing_is_image(), "模态随路由切回视频");
    assert!(app.error.is_some(), "测试环境无 GL：mpv 装载报错是预期");

    // ③ 负缓存：开回 raw_pipe 但标记曾回退 → 路由判 None（归视频类）
    app.cfg.isp.raw_pipe = true;
    app.img_fallback.insert(key);
    assert!(app.raw_soft_route_of(raw_idx).is_none(), "回退过的条目不再软解");
    assert!(!app.entry_is_image_kind(raw_idx));
    let _ = std::fs::remove_dir_all(&root);
}

/// 预取链（当前张 → +1 → -1）：候选全部以 Prefetch 类 request 直接提交
/// 调度器（pending 占位提交瞬间落）——读线程按 Decode > Prefetch 队列序
/// 消费，当前张读优先、±1 排队等待（"预取让路"由优先级队列涌现）；读毕
/// 各自 spawn 纯 CPU 解码 worker，解码段不再受调度约束。三张 1200×900 png
/// 走真实解码链（读毕 → Buffer → 解码 → Ready → poll 上传）钉死整链语义
#[test]
fn prefetch_serial_chain_current_first_then_plus1_then_minus1() {
    let dir = make_png_dir("chain", &["p0.png", "p1.png", "p2.png"]);
    let mut cfg = crate::config::Config::default();
    cfg.cache.dir = dir.join("cache").to_string_lossy().into_owned();
    let mut app = App::new_for_test(cfg);
    png_archive(&mut app, 12, &dir, 3);

    let key = |app: &App, i: usize| (app.archive.as_ref().unwrap().id, i);
    let (k_cur, k_plus, k_minus) = (key(&app, 1), key(&app, 2), key(&app, 0));

    // 1) 三路读请求全部提交（占位统一观测）：当前张 Decode 类先读，
    //    ±1 Prefetch 类排队等待——读线程串行 + 优先级队列序保证当前张
    //    出图不被预取读抢道（8192 级巨图实测 5s+ 的根因治理）
    app.play(1);
    assert!(app.img.is_pending(k_cur), "当前张应立即提交读请求");
    assert!(
        app.img.is_pending(k_plus) && app.img.is_pending(k_minus),
        "预取候选应直接提交排队（Decode > Prefetch 队列序保证让路，不丢弃）"
    );

    // 2) 当前张就绪 → ±1 读毕各自 spawn 解码 worker：本地小图读段极快，
    //    观察窗口内单路可能已读毕解码，以"pending 或已就绪"为准
    wait_texture(&mut app, k_cur, "当前张");
    let started = |app: &App, k: super::ImgKey| app.img.is_pending(k) || app.img.has(k);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !(started(&app, k_plus) && started(&app, k_minus)) {
        assert!(
            std::time::Instant::now() < deadline,
            "±1 预取放行超时"
        );
        assert!(app.error.is_none(), "预取放行时出错: {}", app.error.as_deref().unwrap_or(""));
        app.poll_img();
    }

    // 3) 两路预取先后到齐 → 全链收敛
    wait_texture(&mut app, k_plus, "+1 预取");
    wait_texture(&mut app, k_minus, "-1 预取");
    assert!(app.error.is_none(), "串行链全程无错误");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 模态对话框统一按键层（dialog.rs ModalDialog）：Enter=确认 / Esc=取消，
/// 经 ctx.run_ui 注入真实 Key 事件钉死语义。四条规则：
/// - 有确认/取消按钮：Enter 置 confirm、Esc 置 cancel
/// - confirm_enabled=false：主按钮与 Enter 一同失效（防非法输入提交）
/// - 纯展示窗（无按钮）：Enter/Esc 均不置位（进度窗防误触）
#[test]
fn modal_dialog_enter_confirm_escape_cancel() {
    let ctx = egui::Context::default();
    let key_raw = |key: egui::Key| {
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
            physical_key: None,
        });
        raw
    };
    // run_ui 闭包须返回 ()，结果落到外层变量
    let mut out = None;
    let mut probe = false;
    // Enter=确认
    ctx.run_ui(key_raw(egui::Key::Enter).take(), |ctx| {
        out = Some(ModalDialog::new("t").confirm("确定").cancel("取消").show(ctx, |_| {}))
    })
    .drop_without_applying_deltas();
    let o = out.take().unwrap();
    assert!(o.confirm && !o.cancel, "Enter 应确认");
    // Esc=取消
    ctx.run_ui(key_raw(egui::Key::Escape).take(), |ctx| {
        out = Some(ModalDialog::new("t").confirm("确定").cancel("取消").show(ctx, |_| {}))
    })
    .drop_without_applying_deltas();
    let o = out.take().unwrap();
    assert!(o.cancel && !o.confirm, "Esc 应取消");
    // confirm_enabled=false：Enter 不触发（取消仍可达）
    ctx.run_ui(key_raw(egui::Key::Enter).take(), |ctx| {
        out = Some(
            ModalDialog::new("t")
                .confirm("开始")
                .confirm_enabled(false)
                .cancel("取消")
                .show(ctx, |_| {}),
        )
    })
    .drop_without_applying_deltas();
    let o = out.take().unwrap();
    assert!(!o.confirm && !o.cancel, "禁用态 Enter 不得确认");
    // 纯展示窗（进度窗形态）：Enter/Esc 均不置位
    ctx.run_ui(key_raw(egui::Key::Escape).take(), |ctx| {
        out = Some(ModalDialog::new("t").show(ctx, |_| {}));
        probe = ctx.input(|i| i.key_pressed(egui::Key::Enter));
    })
    .drop_without_applying_deltas();
    let o = out.take().unwrap();
    assert!(!o.confirm && !o.cancel && !probe, "无按钮窗不收 Enter/Esc");
}

/// 模态对话框在场判定（App::modal_dialog_open，nav.rs 全局快捷键让位的
/// 唯一门控）：密码/下一包选择/编码确认/删除确认计入；进度窗（编码中）
/// 不计入——明示「可继续浏览」，全局键照常（回车仍可全屏）
#[test]
fn modal_dialog_open_matrix() {
    let mut app = App::new_for_test(crate::config::Config::default());
    assert!(!app.modal_dialog_open(), "无对话框 = 不在场");
    // 密码输入（打开阶段形态）
    app.pw_prompt = Some(super::PwPrompt {
        kind: super::PwKind::Open(std::path::PathBuf::from("a.7z")),
        input: String::new(),
        wrong: false,
    });
    assert!(app.modal_dialog_open(), "密码窗在场应让位");
    app.pw_prompt = None;
    // 下一包选择
    app.next_archive_prompt = Some(super::NextArchivePrompt {
        archives: vec![std::path::PathBuf::from("b.7z")],
        sel: 0,
        at_end: false,
    });
    assert!(app.modal_dialog_open(), "下一包选择窗在场应让位");
    app.next_archive_prompt = None;
    // 删除确认
    app.delete_confirm = Some(super::DeleteConfirm { targets: vec![0] });
    assert!(app.modal_dialog_open(), "删除确认窗在场应让位");
    app.delete_confirm = None;
    // 编码进度窗（EncodeJob）：纯展示，全局键照常
    let (tx, rx) = std::sync::mpsc::channel();
    drop(tx);
    app.encode_job = Some(super::EncodeJob {
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        rx,
        out: std::path::PathBuf::from("out.mp4"),
        started: std::time::Instant::now(),
        progress: 0.0,
    });
    assert!(!app.modal_dialog_open(), "进度窗不拦截全局键");
}
