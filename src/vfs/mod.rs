//! VFS 层：统一压缩包读取接口。
//! Phase 1 只实现 ZipVFS；7z/RAR 是后续 Phase，接口不变。

pub mod dir_vfs;
pub mod file_vfs;
pub mod iso_vfs;
pub mod rar_vfs;
pub mod sevenz_vfs;
pub mod zip_vfs;

use std::fmt;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 解压临时文件名自增序号：同一 dest 被并发解压（双击/孤儿线程）时互不踩踏
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 非 UTF-8 字节兜底代码页（启动时由 config.toml 的 codepage 初始化）。
/// 消费方：zip 老包文件名解码（无 UTF-8 标志且非合法 UTF-8 的名字字节）+
/// 密码候选（老工具同按系统 ANSI 编码密码）。
/// 未初始化时默认 GBK，便于单元测试直接跑
static CODEPAGE: std::sync::OnceLock<Option<&'static encoding_rs::Encoding>> =
    std::sync::OnceLock::new();

/// 设置兜底代码页（WHATWG 标签："gbk"/"big5"/"shift_jis"/"euc-kr"…；
/// "none"/空 = 不追加；utf-8 本身是默认候选无需设置；未知标签告警并保持默认）
pub fn set_codepage(name: &str) {
    let enc = if name.is_empty() || name.eq_ignore_ascii_case("none") {
        None
    } else {
        match encoding_rs::Encoding::for_label(name.as_bytes()) {
            Some(e) if e != encoding_rs::UTF_8 => Some(e),
            Some(_) => None, // utf-8：默认候选已有，无需追加
            None => {
                tracing::warn!("未知兜底代码页 [{name}]，保持默认 GBK");
                return;
            }
        }
    };
    let _ = CODEPAGE.set(enc);
}

fn extra_encoding() -> Option<&'static encoding_rs::Encoding> {
    match CODEPAGE.get() {
        Some(opt) => *opt,
        None => Some(encoding_rs::GBK), // 未初始化（测试环境）默认简中 GBK
    }
}

/// 密码候选字节编码：压缩包里的密码只是一串字节，各格式/工具的编码约定不一——
/// - 7z：UTF-16LE（规范定义，SevenzVFS 的 Password::from 已按此转换，不走候选）
/// - RAR5 / 跨平台工具（Python、Linux zip 命令）：UTF-8
/// - Windows 老工具（WinRAR/7-Zip/Bandizip）创建 zip / RAR4 时按系统 ANSI 代码页（配置项，默认 GBK）
///
/// 故生成 UTF-8 + 配置代码页两个候选，解压时依次尝试；纯 ASCII 时两者相同只留一个。
pub(crate) fn password_candidates(pw: &str) -> Vec<Vec<u8>> {
    let utf8 = pw.as_bytes().to_vec();
    if pw.is_ascii() {
        return vec![utf8];
    }
    let mut out = vec![utf8];
    if let Some(enc) = extra_encoding() {
        let (bytes, _, had_errors) = enc.encode(pw);
        if !had_errors {
            let b = bytes.into_owned();
            if b != out[0] {
                out.push(b);
            }
        }
    }
    out
}

/// 解压临时文件路径：~tmp_{pid}_{seq}_{原名}（pid+序号防踩踏）。
/// 写临时文件 + 原子改名，避免半截文件被当成有效缓存；
/// pid：两个程序实例共享缓存目录时 dest 相同，pid 区分各自的临时文件；
/// 序号：同进程内同一条目被并发解压时互不踩踏。
/// 前缀钉在文件名开头而非改写扩展名：条目本名可能就叫 xxx.part1（分卷
/// 文件收进包内），旧版 with_extension("part…") 会把它的落地缓存
/// {aid}_{idx}_xxx.part1 变成 "part" 扩展名形态——被 cleanup_partial
/// 当残留删掉、scan_cached 拒收，缓存永不命中。dest_path 的安全名只含
/// 字母数字 .-_，~ 前缀与其 {aid}_ 解析天然不冲突
pub(crate) fn tmp_path(dest: &Path) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dest
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!("~tmp_{}_{}_{}", std::process::id(), n, fname))
}

/// 压缩包内单个条目（扁平列出，含完整路径信息）
#[derive(Debug, Clone)]
pub struct VirtualEntry {
    /// 在压缩包内的完整路径（如 "dir/sub/a.mp4"）
    pub name: String,
    /// 解压后大小（字节）
    pub size: u64,
    /// 是否目录
    pub is_dir: bool,
    /// 条目内容是否加密（文件名仍明文可见；加密头的包在 open 阶段就要密码）
    pub encrypted: bool,
    /// 内容 CRC32（来自压缩包元数据，零解压成本；VarTidy 包内去重判据。
    /// 7z 个别条目无 CRC 时为 None）
    pub crc: Option<u32>,
}

/// 可读可 seek 的虚拟文件 —— mpv stream_cb 与（未来的）图片查看器共用。
pub trait VirtualFile: Read + Seek {
    fn size(&self) -> u64;
}

/// 播放策略声明
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode {
    /// seek 便宜（ZIP），流式按需读取
    FastSeek,
    /// 固态顺序流（7z / solid RAR），后台解压会话 + 滑窗预取
    Solid,
    /// 非 solid 包（非 solid RAR / 全独立 folder 的 7z）：每文件独立压缩，
    /// 随机访问只解点击项（单文件按需，不组窗）
    SingleFile,
}

#[derive(Debug)]
pub enum VfsError {
    Io(std::io::Error),
    Archive(String),
    Unsupported(String),
    Password,
    /// 解压被取消（用户切换了目标条目）：调用方静默丢弃，不报错
    Cancelled,
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VfsError::Io(e) => write!(f, "IO 错误: {e}"),
            VfsError::Archive(s) => write!(f, "压缩包错误: {s}"),
            VfsError::Unsupported(s) => write!(f, "不支持: {s}"),
            VfsError::Password => write!(f, "需要密码或密码错误"),
            VfsError::Cancelled => write!(f, "已取消"),
        }
    }
}

impl std::error::Error for VfsError {}

impl From<std::io::Error> for VfsError {
    fn from(e: std::io::Error) -> Self {
        VfsError::Io(e)
    }
}

/// solid 慢路径解压流的分段进度阶段：解压回调以 `(阶段, 已推进字节, 阶段总量)`
/// 上报，UI 据此并行绘制多条进度条（跳过段/上游段两条并行 + 目标条 + 总进度 +
/// 目标落地后下游段转顶栏 mini bar）。各段以会话抢道锚点 focus（当前 UI 期望
/// 的条目下标）为界：
/// - [`ExtractPhase::SkipUp`]：解码区起点到 focus 之间的**非目标**条目——
///   solid 流不可 seek，顺序解码后丢弃（RAR 整个前缀 / 7z focus folder 内
///   目标之前的数据）
/// - [`ExtractPhase::Upstream`]：同区间内的目标条目（上游预取，定位时顺带
///   落地，零解码增量）
/// - [`ExtractPhase::Target`]：focus 条目本体写入（用户正在等待的文件）
/// - [`ExtractPhase::Downstream`]：focus 之后到批末目标的整段解码流——目标
///   落地与段内非目标跳过**都计入推进**（段内可能夹搜索过滤条目/隐藏标签页
///   的条目/缓存命中条目，只计落地字节会在这些夹缝处停滞）；常见情形
///   （批内目标连续、无缓存命中）等价为纯落地进度
/// - [`ExtractPhase::Locate`]：解码流打开/folder 直达定位（极短，总量 0，
///   UI 显示 spinner）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractPhase {
    Locate,
    SkipUp,
    Upstream,
    Target,
    Downstream,
}

impl ExtractPhase {
    /// 阶段总数（UI 侧按 `phase as usize` 直寻的数组长度）
    pub const COUNT: usize = 5;
}

/// 固实包解码会话的共享状态（UI ↔ 后台解码线程，见 `ArchiveVFS::extract_session`）。
/// 相比 `extract_batch` 的静态批，目标集在解码过程中可被 UI 动态增删——
/// 跳转不再取消解码流：同 folder 向下游跳零成本续解，跨 folder 只 seek。
pub struct SessionState {
    /// 待解条目：条目名 → (list 顺序下标, 落地路径)。
    /// UI 点击/翻页组批时写入；解码线程每落地一个条目（临时文件 rename
    /// 完成）即持锁移除并回调 file_done
    pub targets: std::collections::HashMap<String, (usize, PathBuf)>,
    /// 解码抢道锚点 = 上次会话重定向写入的目标下标（非"当前播放"！）。
    /// 仅被解码线程消费：7z 把 focus 所在 folder 排到解码序最前（必要时
    /// 中断当前 folder），RAR 据此判定是否重启遍历（focus 在已越过的
    /// 位置才重启）。UI 侧的播放高亮/滚动跟随用的是 `App::playing`，
    /// 与本字段零耦合。回看（点击已落地的缓存命中项且位于 focus
    /// 上游）走 keep 分支完全不碰它——锚点只向下游推进不回退，保证
    /// 后台继续按原重定向计划解压
    pub focus: Option<usize>,
    /// 解码线程存活标志：线程启动前置 true；一切退出路径（cancel / 出错；
    /// 7z 真暂停驻留后"targets 解空"不再退出——批解净原地等新目标）都必须
    /// 持锁置 false。UI 侧加目标后检查它：false 说明线程已退出需重新
    /// spawn——置 false 与加目标在同一把锁下互斥，不会出现"UI 判定存活
    /// 却随即线程退出丢目标"的竞态
    pub alive: bool,
    /// 会话重定向代数：UI 每次重写 targets（重定向/滑窗）在同一把锁内
    /// 自增。解码线程每轮规划起始快照 round_gen，落地数为 0 时对比——
    /// gen 已变说明期间 UI 换了目标（如重定向到已落地的 focus 中途），
    /// 应重新规划续跑而非误报"无进展"错误
    pub gen: u64,
    /// 跳过提示：解码线程当前正在顺序消费丢弃的非目标条目
    /// `(list 下标, 条目名, 条目大小)`。每个非目标条目开始消费前刷新
    /// （短锁写完即放，绝不跨 io::copy 持锁），目标落地/批边界驻留时
    /// 清空。UI 定位转圈期（五段无比值）读它显示"正在跳过 <名>（<大小>）"
    /// ——solid 流跳过大视频也是真解码，是定位耗时的主力，让转圈期可见
    pub skip_note: Option<(usize, String, u64)>,
    /// 当前解码轮次是否为驻留唤醒顺流续解（true=接着上次解码位置继续，
    /// 无前缀重解；false=规划（重）开工，BlockDecoder 从 folder 起点直达
    /// 顺序解）。解码线程每轮规划置 false、唤醒续解臂置 true；UI 覆盖层
    /// 据此切换标题文案，让"秒级续解"与"前缀重解"在视觉上可区分
    pub resume: bool,
}

/// 会话共享句柄
pub type SharedSession = std::sync::Arc<std::sync::Mutex<SessionState>>;

/// 会话线程退出收尾：持锁置 `alive = false`（一切退出路径统一调用）
pub(crate) fn session_exit(session: &SharedSession) {
    session.lock().unwrap().alive = false;
}

// ---- 固态会话编排协议函数（7z / RAR 两 VFS 共用，纯收编不改行为）----
// 两边 loop 形态各自保留（folder 直达 vs 顺序遍历），可独立命名的共性收编
// 为自由函数：驻留睡眠 / 规划预检 / 唤醒快照 / 开工骨架 / skip_note 与落地
// 幂等。均遵守会话线程纪律：睡眠不持锁，醒来重读共享状态禁用旧快照。

/// 驻留睡眠循环（批边界/规划期真暂停的公共体）：targets 解净时原地睡眠等
/// 新目标，50ms 分片检查 cancel（硬退出）。返回 Ok = 已有新目标；醒来后
/// 必须重新持锁重读 targets/focus 决策，禁止沿用睡眠前快照
pub(crate) fn park_until_wake(
    session: &SharedSession,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), VfsError> {
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(VfsError::Cancelled);
        }
        if !session.lock().unwrap().targets.is_empty() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// 规划预检（每轮规划起始）：取消 → 置 alive=false 报 Cancelled（与 UI 加
/// 目标同锁互斥，不会"UI 判存活却随即线程退出丢目标"）；resume 复位（本轮
/// 为规划重开工，驻留唤醒臂再置 true，UI 据此切换标题文案）；快照本轮规划
/// 代数 gen。其余规划快照经 `plan` 在同一把锁内完成——gen 与 targets 快照
/// 同锁保证一致（gen 变了 ⟺ targets 换过；UI 重定向的 clear+重写同锁原子，
/// 期间不会观察到空集）。plan 内禁止再锁 session（守卫已持锁）
pub(crate) fn session_prelude<R>(
    session: &SharedSession,
    cancel: &std::sync::atomic::AtomicBool,
    plan: impl FnOnce(&mut SessionState) -> R,
) -> Result<(u64, R), VfsError> {
    let mut st = session.lock().unwrap();
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        st.alive = false;
        return Err(VfsError::Cancelled);
    }
    st.resume = false;
    let gen = st.gen;
    let planned = plan(&mut st);
    drop(st); // 显式放锁：2021 edition 守卫临时值教训，返回值使用不跨守卫
    Ok((gen, planned))
}

/// 唤醒臂快照（醒来重读纪律：暂停前快照的 focus/targets 禁沿用）：resume
/// 置位（本轮解码 = 驻留唤醒顺流续解，UI 覆盖层标题据此区分"续解"与
/// "重解"）+ 新鲜 focus（无 focus = 最小目标下标）+ 目标下标集合。同锁
/// 取齐后放锁返回，求和/发骨架均无锁依赖
pub(crate) fn wake_snapshot(
    session: &SharedSession,
) -> (usize, std::collections::HashSet<usize>) {
    let mut st = session.lock().unwrap();
    st.resume = true;
    let fresh_focus = st
        .focus
        .unwrap_or_else(|| st.targets.values().map(|(i, _)| *i).min().unwrap_or(0));
    let wake_tgt: std::collections::HashSet<usize> =
        st.targets.values().map(|(i, _)| *i).collect();
    (fresh_focus, wake_tgt)
}

/// 开工/骨架协议（规划开工与驻留唤醒臂同源同款）：Locate(0,0)（总量 0 →
/// UI 显示定位 spinner）+ 各非零段 (0, total)（UI 画空 bar 骨架，条立即
/// 出现不空窗）
pub(crate) fn emit_phase_skeleton(
    totals: &[(u64, u64); ExtractPhase::COUNT],
    progress: &dyn Fn(ExtractPhase, u64, u64),
) {
    progress(ExtractPhase::Locate, 0, 0);
    for ph in [
        ExtractPhase::SkipUp,
        ExtractPhase::Upstream,
        ExtractPhase::Target,
        ExtractPhase::Downstream,
    ] {
        let t = totals[ph as usize].1;
        if t > 0 {
            progress(ph, 0, t);
        }
    }
}

/// 跳过提示写协议：消费边界短锁刷新（写完即放，绝不跨 io::copy 持锁）。
/// None = 目标落地/驻留等待，提示过期清空
pub(crate) fn set_skip_note(session: &SharedSession, note: Option<(usize, String, u64)>) {
    session.lock().unwrap().skip_note = note;
}

/// 落地幂等协议：持锁清 skip_note（跳过提示过期）+ 从 targets 移除；移除
/// 成功才算落地（返回 true → 调用方**锁外**回调 file_done——file_done 必须
/// 锁外调用）。移除失败 = 重复落地（候选重试/唤醒改判竞态），不回调，幂等
pub(crate) fn land_target(session: &SharedSession, name: &str) -> bool {
    let mut st = session.lock().unwrap();
    st.skip_note = None;
    st.targets.remove(name).is_some()
}

/// 统一三种压缩包格式的读取接口（注册进全局注册表，跨线程共享）
pub trait ArchiveVFS: Send + Sync {
    /// 列出所有 entry
    fn list(&self) -> Vec<VirtualEntry>;
    /// 带进度的列表（后台打开期间向 UI 报告进度）。
    /// 回调参数：(进度比例 0.0~1.0（None = 不定进度阶段）， 阶段说明文字)。
    /// 默认实现忽略进度直接 list——7z/RAR 的头解析在 crate 内部，
    /// 无法细分进度；ZipVFS 覆写为 CD 顺序遍历的真实条目百分比。
    fn list_with_progress(&self, progress: &dyn Fn(Option<f32>, &str)) -> Vec<VirtualEntry> {
        let _ = progress;
        self.list()
    }
    /// 打开单个文件，返回可读可 seek 的虚拟文件（仅 FastSeek 格式支持）
    fn open_entry(&self, entry: &VirtualEntry) -> Result<Box<dyn VirtualFile>, VfsError>;
    /// 决定播放策略
    fn access_mode(&self) -> AccessMode;
    /// 解压单个文件到目标路径（固态格式的慢路径）。
    /// - `cancel`：置位后实现应尽快返回 `VfsError::Cancelled`（用户切换了目标条目，
    ///   旧任务不再需要——solid 包跳过前置文件的阶段耗时可达分钟级，不取消会
    ///   与新任务并行抢占网络盘带宽）
    /// - `progress`：(阶段, 已推进字节, 阶段总量)，分段语义见 [`ExtractPhase`]。
    ///   阶段总量 0 = 无定比分母的阶段（如 Locate），UI 显示活动指示器
    ///
    /// 默认不支持；ZipVFS/SevenzVFS/RarVFS 各自实现。
    fn extract_entry(
        &self,
        entry: &VirtualEntry,
        dest: &Path,
        cancel: &std::sync::atomic::AtomicBool,
        progress: &dyn Fn(ExtractPhase, u64, u64),
    ) -> Result<(), VfsError> {
        let _ = (entry, dest, cancel, progress);
        Err(VfsError::Unsupported("此格式不支持解压".into()))
    }

    /// 批量解压：solid 包定位目标需顺序解压前置数据（folder 内不可 seek），
    /// 一次解压流顺带解出一批条目可摊薄该固定成本（UI 用于预取后续文件，
    /// 翻页直接命中缓存）。
    /// - `targets`：(条目, 目标路径) 列表；`file_done`：第 i 个条目落地
    ///   （临时文件改名完成）时回调 i——UI 据此在目标就绪时立即播放，
    ///   不必等整批完成
    /// - 其余参数语义同 `extract_entry`
    ///
    /// 默认实现逐条调用 extract_entry（zip 等无跳过成本的格式）；
    /// 7z/RAR 覆写为单次遍历批量解出。
    fn extract_batch(
        &self,
        targets: &[(&VirtualEntry, &Path)],
        cancel: &std::sync::atomic::AtomicBool,
        progress: &dyn Fn(ExtractPhase, u64, u64),
        file_done: &dyn Fn(usize),
    ) -> Result<(), VfsError> {
        for (i, (entry, dest)) in targets.iter().enumerate() {
            self.extract_entry(entry, dest, cancel, progress)?;
            file_done(i);
        }
        Ok(())
    }

    /// 持久化解码会话：动态目标集的批量解压——固态包随机访问优化的核心。
    ///
    /// 与 `extract_batch` 的静态批不同：`session` 由调用方持有、跨线程共享，
    /// 解码期间目标集可被 UI 动态增删，**跳转不再取消解码流**：
    /// - 同 folder 向下游跳：目标就在解码流下游，零成本顺手解出
    /// - 跨 folder 跳：当前 folder 收尾后只 seek 到新 folder（不解压前置）
    /// - focus 漂移：实现方可中断当前 folder，优先解 focus 所在 folder
    ///
    /// 协议（覆盖实现必须遵守，字段语义见 `SessionState`）：
    /// - 条目落地（临时文件 rename 完成）→ 持锁从 targets 移除 → **锁外**
    ///   回调 `file_done(list 下标, 路径)`（回调可能再锁 session 加新目标，
    ///   std::Mutex 不可重入，持锁回调必死锁）
    /// - targets 解空 = 空闲：置 alive=false 返回 Ok（UI 之后加目标时据
    ///   alive=false 重新 spawn；置 false 与加目标在同一把锁下互斥，无竞态）
    /// - cancel 置位 / 出错：置 alive=false 再返回
    ///
    /// 默认实现退化为"快照 + extract_batch"循环：每轮把当前目标集转静态批
    /// 解掉，批间重读 targets（期间新加的目标进下一轮）。zip 等无跳过成本的
    /// 格式用默认即可；7z/RAR 覆写为不中断的单遍解码流
    fn extract_session(
        &self,
        session: &SharedSession,
        cancel: &std::sync::atomic::AtomicBool,
        progress: &dyn Fn(ExtractPhase, u64, u64),
        file_done: &dyn Fn(usize, &Path),
    ) -> Result<(), VfsError> {
        loop {
            // 持锁快照（空 = 空闲退出）。判空与置 alive=false 必须同一次持锁
            // 完成：与 UI 侧"加目标后查 alive 决定是否重新 spawn"互斥——
            // 若 drop 后重锁，窗口内 UI 加了目标却见 alive=true 不 spawn，目标滞留
            let snapshot: Vec<(String, usize, PathBuf)> = {
                let mut st = session.lock().unwrap();
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    st.alive = false;
                    return Err(VfsError::Cancelled);
                }
                if st.targets.is_empty() {
                    st.alive = false;
                    return Ok(());
                }
                st.targets
                    .iter()
                    .map(|(n, (i, p))| (n.clone(), *i, p.clone()))
                    .collect()
            };
            // 快照 → 静态批（按名字在 list 中定位条目）
            let entries = self.list();
            let mut batch: Vec<(&VirtualEntry, &Path)> = Vec::new();
            for (name, _, dest) in &snapshot {
                if let Some(e) = entries.iter().find(|e| e.name == name.as_str()) {
                    batch.push((e, dest.as_path()));
                }
            }
            if batch.is_empty() {
                // 快照里的名字都不在列表中（异常）：报错而非死循环重试
                session_exit(session);
                return Err(VfsError::Archive("目标条目不存在".into()));
            }
            // extract_batch 的批内下标 → 快照定位：锁内 remove 成功才外抛
            // （remove 失败 = 目标已被并发路径移除，跳过回调）
            let batch_done = |bi: usize| {
                let (name, idx, dest) = &snapshot[bi];
                let hit = session
                    .lock()
                    .unwrap()
                    .targets
                    .remove(name.as_str())
                    .is_some();
                if hit {
                    file_done(*idx, dest); // 锁已释放
                }
            };
            match self.extract_batch(&batch, cancel, progress, &batch_done) {
                // 本轮解空：外层重快照（期间 UI 新加的目标进下一轮；
                // 无人加目标则下轮快照空 → 正常收尾）
                Ok(()) => {}
                Err(e) => {
                    session_exit(session);
                    return Err(e);
                }
            }
        }
    }

    /// 定位该条目时顺序解压流的起始条目下标（list 顺序；None = 定位无前置解码）。
    /// `[start, entry_idx)` 即"上游预取免费区"：这些条目在定位目标时必然被
    /// 顺序解掉丢弃，顺带写盘零解码增量——UI 据此做上游预取
    /// （config `extract.prefetch_upstream_max_mb`，随机跳看时往回翻直接命中缓存）。
    /// - 7z：目标所在 folder 的首个条目（跨 folder 只 seek 不解压，
    ///   上游预取不得超出 folder 边界）
    /// - RAR：0（unrar 无 folder 直达，逐条 skip 定位，整个前缀都被顺序消费；
    ///   非固态包成本退化为逐条正常解压，由预算上限约束）
    /// - 默认 None（zip 快路径不走后台解压，无需上游预取）
    fn locate_start(&self, entry_idx: usize) -> Option<usize> {
        let _ = entry_idx;
        None
    }

    /// 校验密码能否解密指定条目（打开阶段密码探测用，doc/架构设计/12_VarTidy整理器.md §12.5）。
    /// - Ok(())：密码可用于该条目（或条目未加密，任意密码都通过）
    /// - Err(Password)：密码错误 / 加密但未提供密码
    ///
    /// 实现成本与格式相关：zip 构造 reader 即验 2 字节校验值（零解压）；
    /// RAR5 头带 PswCheck、RAR4 无密码哈希，实现为解压该条目到临时文件；
    /// 7z 无存储校验值，实现为解压该条目到内存 sink、靠 CRC 校验判错。
    /// 探测目标应选最小的加密条目（见 `open_with_password_probe`）
    fn verify_password(
        &self,
        entry: &VirtualEntry,
        password: Option<&str>,
    ) -> Result<(), VfsError> {
        let _ = (entry, password);
        Err(VfsError::Unsupported("此格式不支持密码校验".into()))
    }
}

/// 压缩包扩展名 → 打开路由。CBZ/CBR 是漫画书封装（Comic Book Zip / RAR），
/// 内容即普通 zip/RAR，直接复用对应 VFS，不另设实现
/// （doc/架构设计/04_VFS层.md §4.0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Sevenz,
    Rar,
    Iso,
}

/// 按扩展名判定压缩包种类（大小写不敏感；非压缩包扩展名返回 None）
pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "cbz" => Some(ArchiveKind::Zip),
        "7z" => Some(ArchiveKind::Sevenz),
        "rar" | "cbr" => Some(ArchiveKind::Rar),
        "iso" => Some(ArchiveKind::Iso),
        _ => None,
    }
}

impl ArchiveKind {
    /// 是否为「连续看包」候选（目录内相邻包切换语义只针对压缩包，ISO 镜像除外）
    pub fn is_comic_archive(self) -> bool {
        !matches!(self, ArchiveKind::Iso)
    }
}

/// 按扩展名打开压缩包（7z/RAR 走固态慢路径，ZIP 走流式快路径；
/// CBZ/CBR 漫画书封装分别复用 zip/RAR 实现）。
/// 加密头（7z/RAR 加密文件名）在打开阶段就会返回 Password，由 UI 弹密码框后带密码重开；
/// 只加密内容（文件名明文）的包 open 成功，播放加密条目时再返回 Password。
pub fn open_archive(path: &Path, password: Option<&str>) -> Result<Box<dyn ArchiveVFS>, VfsError> {
    match archive_kind(path) {
        Some(ArchiveKind::Zip) => {
            zip_vfs::ZipVFS::open(path, password).map(|v| Box::new(v) as Box<dyn ArchiveVFS>)
        }
        Some(ArchiveKind::Sevenz) => {
            sevenz_vfs::SevenzVFS::open(path, password).map(|v| Box::new(v) as Box<dyn ArchiveVFS>)
        }
        Some(ArchiveKind::Rar) => {
            rar_vfs::RarVFS::open(path, password).map(|v| Box::new(v) as Box<dyn ArchiveVFS>)
        }
        // ISO9660+Joliet 只读镜像：FastSeek 快路径（无加密概念，密码恒忽略）
        Some(ArchiveKind::Iso) => {
            iso_vfs::IsoVFS::open(path, password).map(|v| Box::new(v) as Box<dyn ArchiveVFS>)
        }
        None => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            Err(VfsError::Unsupported(format!("暂不支持的格式: .{ext}")))
        }
    }
}

/// 密码探测目标选择：最小的加密实体文件（三格式 encrypted 标志均可靠——
/// zip/RAR 来自条目头，7z 由所在 folder 是否含 AES coder 推得）。
/// 越小验证成本越低（RAR/7z 需真实解压该条目）。返回 None = 无可探测文件
fn probe_entry(entries: &[VirtualEntry]) -> Option<&VirtualEntry> {
    entries
        .iter()
        .filter(|e| !e.is_dir && e.size > 0 && e.encrypted)
        .min_by_key(|e| e.size)
}

/// 打开压缩包并在打开阶段锁定密码（规划期密码探测，doc/架构设计/12_VarTidy整理器.md §12.5）。
/// 尝试序列：无密码 → candidates 依次（绝大多数包不加密，无密码零成本直通）。
/// - 加密头包（7z/RAR）：open 即验密码，候选逐个重开
/// - 内容加密包（zip AES / 7z / RAR 明文头）：open 恒成功，对最小加密条目
///   `verify_password` 逐候选校验，命中后带密码重开
///
/// 返回 (VFS, 锁定的密码)：密码 None = 包未加密。候选全不匹配返回 Err(Password)，
/// 调用方（CLI 记失败 / UI 弹密码框）据此走兜底路径
pub fn open_with_password_probe(
    path: &Path,
    candidates: &[String],
) -> Result<(Box<dyn ArchiveVFS>, Option<String>), VfsError> {
    // ---- 加密头：open 即验，候选逐个重开 ----
    let vfs = match open_archive(path, None) {
        Ok(v) => v,
        Err(VfsError::Password) => {
            for pw in candidates {
                match open_archive(path, Some(pw)) {
                    Ok(v) => return Ok((v, Some(pw.clone()))),
                    Err(VfsError::Password) => continue,
                    // 非密码错误（损坏等）：换密码也没用，直接定性
                    Err(e) => return Err(e),
                }
            }
            return Err(VfsError::Password);
        }
        Err(e) => return Err(e),
    };

    // ---- 内容加密：encrypted 标志可靠（7z 也由 folder coder 推得），
    // 无加密条目直接零成本通过，不做任何探测 ----
    let entries = vfs.list();
    let Some(target) = probe_entry(&entries) else {
        return Ok((vfs, None));
    };
    match vfs.verify_password(target, None) {
        Ok(()) => Ok((vfs, None)),
        Err(VfsError::Password) => {
            for pw in candidates {
                match vfs.verify_password(target, Some(pw)) {
                    Ok(()) => {
                        // 命中：带密码重开，VFS 内部以该密码解压全部条目
                        let locked = open_archive(path, Some(pw))?;
                        return Ok((locked, Some(pw.clone())));
                    }
                    Err(VfsError::Password) => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(VfsError::Password)
        }
        Err(e) => Err(e),
    }
}

/// 解析分卷 RAR 文件名的族前缀：`X.part1.rar` → `Some("x")`（统一小写）。
/// 仅匹配 `.partN.rar`（N 为纯数字）；普通 rar / 其它命名返回 None。
/// VarTidy 的目录递归扫描复用（同族只整理首卷）。
pub(crate) fn split_rar_family(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".rar")?;
    let idx = stem.rfind(".part")?;
    let (prefix, tail) = stem.split_at(idx);
    let num = tail.strip_prefix(".part")?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(prefix.to_string())
}

/// 目录内所有压缩包（zip/7z/rar 及漫画书别名 cbz/cbr，与 open_archive 支持集一致，
/// ISO 镜像除外——目录内连续看包语义只针对压缩包），按文件名升序。
/// 分卷 RAR（`X.partN.rar`）每族只保留排序最前的一卷（通常为 part1）作为可打开条目，
/// 避免列表里出现同一包的多卷。目录不可读返回空。
pub fn archives_in(dir: &Path) -> Vec<PathBuf> {
    let mut items: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| {
            let path = e.path();
            if !archive_kind(&path).is_some_and(ArchiveKind::is_comic_archive) {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().to_lowercase();
            Some((name, path))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    // 同族分卷只保留排序最前的一卷（part1 < part10 < part2 的字典序保证 part1 在前）
    let mut family_seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|(name, _)| match split_rar_family(name) {
            Some(f) => family_seen.insert(f),
            None => true,
        })
        .map(|(_, p)| p)
        .collect()
}

/// 同目录所有压缩包（当前包的父目录），按文件名升序（见 [`archives_in`]）。
pub fn archives_in_dir(cur: &Path) -> Vec<PathBuf> {
    let Some(dir) = cur.parent() else {
        return Vec::new();
    };
    archives_in(dir)
}

/// 同目录中按文件名排序的下一个压缩包，已是最后一个时循环回第一个
/// （目录内只有当前一个包 / 目录不可读 / 当前包不在候选中返回 None）。
/// 当前包属于分卷族时按族的首卷定位，"下一个"不会是同包的其它分卷。
pub fn next_archive_in_dir(cur: &Path) -> Option<PathBuf> {
    let list = archives_in_dir(cur);
    if list.len() < 2 {
        return None;
    }
    let cur_name = cur.file_name()?.to_string_lossy().to_lowercase();
    let cur_family = split_rar_family(&cur_name);
    let pos = list.iter().position(|p| {
        let n = p
            .file_name()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        n == cur_name
            || cur_family
                .as_ref()
                .is_some_and(|f| split_rar_family(&n).as_deref() == Some(f.as_str()))
    })?;
    Some(list[(pos + 1) % list.len()].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 切包场景链路测试：A（加密 7z）→ B（普通 zip）→ A。
    /// 不依赖 GUI，按 App::open_path_pw / start_extract 的真实调用序列模拟：
    /// - register 返回稳定 archive_id：A 切走再切回 id 不变，B 的 id 不同
    /// - dest_path 由 id 派生：切回后缓存路径与首开一致，metadata 命中（免重新解压）
    /// - 密码命中：带记忆密码重开 A 成功（pw_memory 的 UI 逻辑只是 HashMap 查询，
    ///   此处验证的是"命中后"的打开 + 缓存复用全链路）
    #[test]
    fn switch_archive_cache_and_password_rehit() {
        use crate::cache;
        use crate::config::Config;
        use crate::player::stream_cb;
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("switch_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // ---- 造包 A：AES 内容加密的 7z ----
        let payload_a = dir.join("pa.bin");
        std::fs::write(&payload_a, vec![5u8; 60_000]).unwrap();
        let arch_a = dir.join("a.7z");
        {
            use sevenz_rust::Password;
            let mut w = sevenz_rust::SevenZWriter::create(&arch_a).unwrap();
            w.set_encrypt_header(false);
            w.set_content_methods(vec![sevenz_rust::AesEncoderOptions::new(Password::from(
                "pw123",
            ))
            .into()]);
            let e = sevenz_rust::SevenZArchiveEntry::from_path(&payload_a, "enc/pa.bin".into());
            w.push_archive_entry(e, Some(std::fs::File::open(&payload_a).unwrap()))
                .unwrap();
            w.finish().unwrap();
        }
        std::fs::remove_file(&payload_a).unwrap();

        // ---- 造包 B：普通 zip ----
        let arch_b = dir.join("b.zip");
        {
            let file = std::fs::File::create(&arch_b).unwrap();
            let mut w = zip::write::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            w.start_file("b.bin", opts).unwrap();
            w.write_all(&vec![7u8; 4096]).unwrap();
            w.finish().unwrap();
        }

        // ---- 阶段 1：首开 A（无密码）→ 解压触发 Password（UI 弹密码框的路径）----
        let vfs = open_archive(&arch_a, None).unwrap();
        let entries = vfs.list();
        assert_eq!(entries.len(), 1);
        let cfg = Config::default();
        let cdir = cache::cache_dir(&cfg);
        assert!(
            matches!(
                vfs.extract_entry(
                    &entries[0],
                    &cache::dest_path(&cdir, 0, 0, &entries[0].name),
                    &std::sync::atomic::AtomicBool::new(false),
                    &|_, _, _| {}
                ),
                Err(VfsError::Password)
            ),
            "无密码解压应报 Password"
        );
        let (id_a1, _) =
            stream_cb::register_with_progress(std::sync::Arc::from(vfs), &arch_a, &|_, _| {});
        let dest_a = cache::dest_path(&cdir, id_a1, 0, &entries[0].name);

        // ---- 阶段 2：用户输入密码后带密码重开 A，解压成功（缓存落盘）----
        let arc_a2: std::sync::Arc<dyn ArchiveVFS> =
            open_archive(&arch_a, Some("pw123")).unwrap().into();
        let (id_a2, entries2) =
            stream_cb::register_with_progress(arc_a2.clone(), &arch_a, &|_, _| {});
        assert_eq!(id_a1, id_a2, "同一路径重开 register 应返回相同稳定 id");
        arc_a2
            .extract_entry(
                &entries2[0],
                &dest_a,
                &std::sync::atomic::AtomicBool::new(false),
                &|_, _, _| {},
            )
            .unwrap();
        assert_eq!(
            std::fs::metadata(&dest_a).unwrap().len(),
            entries2[0].size,
            "解压后缓存应存在且尺寸一致"
        );

        // ---- 阶段 3：切到 B ----
        let vfs_b = open_archive(&arch_b, None).unwrap();
        let (id_b, entries_b) =
            stream_cb::register_with_progress(std::sync::Arc::from(vfs_b), &arch_b, &|_, _| {});
        assert_ne!(id_a1, id_b, "不同包的 id 不应相同");
        assert_eq!(entries_b.len(), 1);

        // ---- 阶段 4：切回 A（模拟 pw_memory 命中：直接带记忆密码重开）----
        let vfs = open_archive(&arch_a, Some("pw123")).unwrap(); // 密码命中：不弹框直接打开
        let (id_a3, entries3) =
            stream_cb::register_with_progress(std::sync::Arc::from(vfs), &arch_a, &|_, _| {});
        assert_eq!(id_a1, id_a3, "切回 A 时 id 应保持稳定");
        // 缓存命中判定（App::start_extract 的同款逻辑）
        let dest_a3 = cache::dest_path(&cdir, id_a3, 0, &entries3[0].name);
        assert_eq!(dest_a3, dest_a, "切回后缓存路径应与首开一致");
        assert!(
            std::fs::metadata(&dest_a3)
                .map(|m| m.len() == entries3[0].size)
                .unwrap_or(false),
            "切回 A 缓存应命中（存在且尺寸一致），无需重新解压"
        );

        // 记忆密码失效兜底：包被换密码时错误密码解压报 Password → UI 重新弹框
        let arc_bad: std::sync::Arc<dyn ArchiveVFS> =
            open_archive(&arch_a, Some("wrongpw")).unwrap().into();
        assert!(matches!(
            arc_bad.extract_entry(
                &entries3[0],
                &dest_a,
                &std::sync::atomic::AtomicBool::new(false),
                &|_, _, _| {}
            ),
            Err(VfsError::Password)
        ));

        // 环境清理：只删本测试的缓存文件与测试目录，不动共享缓存目录其它内容
        std::fs::remove_file(&dest_a).ok();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 漫画书别名路由：.cbz 走 zip 快路径、.cbr 走 RAR 路径——与同内容的
    /// .zip / .rar 分别打开后 access_mode / 条目 / 读出字节完全一致
    ///（CBZ/CBR 只是改名的 zip/RAR，直接复用实现，不另设 VFS）。
    /// RAR 夹具由 cargo run --bin smoke_setup 预生成于 smoke/rar/，缺失即 panic
    #[test]
    fn cbz_cbr_route_to_zip_rar() {
        use std::io::{Read, Write};

        let dir = std::env::temp_dir().join(format!("cbx_route_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // ---- cbz：同内容 zip 改名 ----
        let payload = b"comic book page";
        let zip = dir.join("plain.zip");
        {
            let mut w = zip::write::ZipWriter::new(std::fs::File::create(&zip).unwrap());
            w.start_file(
                "p001.jpg",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            w.write_all(payload).unwrap();
            w.finish().unwrap();
        }
        let cbz = dir.join("book.cbz");
        std::fs::copy(&zip, &cbz).unwrap();

        let open_read = |p: &Path| {
            let vfs = open_archive(p, None).unwrap();
            let list = vfs.list();
            let mut buf = Vec::new();
            vfs.open_entry(&list[0]).unwrap().read_to_end(&mut buf).unwrap();
            (vfs.access_mode(), list[0].name.clone(), buf)
        };
        assert_eq!(open_read(&cbz), open_read(&zip), ".cbz 应与同内容 .zip 行为一致");
        assert_eq!(open_read(&cbz).0, AccessMode::FastSeek);

        // ---- cbr：同内容 rar 改名（RAR 无流式 open_entry，走 extract_entry 读出）----
        let rar = crate::smoke::require("rar/test.rar");
        let cbr = dir.join("book.cbr");
        std::fs::copy(&rar, &cbr).unwrap();
        let extract_read = |p: &Path, tag: &str| {
            let vfs = open_archive(p, None).unwrap();
            let list = vfs.list();
            let dest = dir.join(format!("out_{tag}.bin"));
            vfs.extract_entry(
                &list[0],
                &dest,
                &std::sync::atomic::AtomicBool::new(false),
                &|_, _, _| {},
            )
            .unwrap();
            let buf = std::fs::read(&dest).unwrap();
            (vfs.access_mode(), list[0].name.clone(), buf)
        };
        let a = extract_read(&cbr, "cbr");
        let b = extract_read(&rar, "rar");
        assert_eq!(a, b, ".cbr 应与同内容 .rar 行为一致");
        assert_eq!(a.1, "a.bin");

        // ---- 扩展名判定：大小写不敏感，非压缩包返回 None ----
        assert_eq!(archive_kind(Path::new("x.CBZ")), Some(ArchiveKind::Zip));
        assert_eq!(archive_kind(Path::new("x.CbR")), Some(ArchiveKind::Rar));
        assert_eq!(archive_kind(Path::new("x.txt")), None);
        assert!(matches!(
            open_archive(Path::new("x.txt"), None),
            Err(VfsError::Unsupported(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// next_archive_in_dir / archives_in_dir：同目录按文件名排序取下一个，
    /// 末包循环回第一个；非压缩包/子目录不参与；同族分卷在列表中合并为首卷。
    #[test]
    fn next_archive_in_dir_order_and_skip() {
        let dir = std::env::temp_dir().join(format!("next_arch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 干扰项：非压缩包、子目录
        std::fs::write(dir.join("note.txt"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("subdir.zip")).unwrap();
        for name in [
            "a.zip",
            "b.7z",
            "c.rar",
            "x.part1.rar",
            "x.part2.rar",
            "y.rar",
        ] {
            std::fs::write(dir.join(name), [0u8; 8]).unwrap();
        }

        // 列表：分卷族合并（只剩 x.part1.rar），按文件名升序
        let list = archives_in_dir(&dir.join("a.zip"));
        let names: Vec<String> = list
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.zip", "b.7z", "c.rar", "x.part1.rar", "y.rar"]);

        // 基本顺序：a → b → c → x.part1 →（跳过同族 x.part2）→ y →（循环）a
        let n = |f: &str| next_archive_in_dir(&dir.join(f));
        assert_eq!(n("a.zip"), Some(dir.join("b.7z")));
        assert_eq!(n("b.7z"), Some(dir.join("c.rar")));
        assert_eq!(n("c.rar"), Some(dir.join("x.part1.rar")));
        assert_eq!(
            n("x.part1.rar"),
            Some(dir.join("y.rar")),
            "应跳过同族分卷 x.part2"
        );
        assert_eq!(
            n("x.part2.rar"),
            Some(dir.join("y.rar")),
            "从分卷族任意一卷定位结果一致"
        );
        assert_eq!(n("y.rar"), Some(dir.join("a.zip")), "末包应循环回第一个");
        // 当前包不在目录中
        assert_eq!(n("zz.zip"), None);
        // 大小写不敏感：扩展名大写也能参与排序定位
        std::fs::write(dir.join("B2.ZIP"), [0u8; 8]).unwrap();
        assert_eq!(n("a.zip"), Some(dir.join("b.7z")));
        assert_eq!(n("b2.zip"), Some(dir.join("c.rar")));

        // 漫画书别名：cbz/cbr 与 zip/rar 同等参与「连续看包」列表与定位
        std::fs::write(dir.join("d.cbz"), [0u8; 8]).unwrap();
        std::fs::write(dir.join("e.CBR"), [0u8; 8]).unwrap();
        let list = archives_in_dir(&dir.join("a.zip"));
        let names: Vec<String> = list
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            ["a.zip", "b.7z", "B2.ZIP", "c.rar", "d.cbz", "e.CBR", "x.part1.rar", "y.rar"]
        );
        assert_eq!(n("c.rar"), Some(dir.join("d.cbz")));
        assert_eq!(n("d.cbz"), Some(dir.join("e.CBR")));
        assert_eq!(n("e.CBR"), Some(dir.join("x.part1.rar")));

        let _ = std::fs::remove_dir_all(&dir);

        // 目录内只有当前一个包：没有"下一个"
        let solo = std::env::temp_dir().join(format!("next_arch_solo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&solo);
        std::fs::create_dir_all(&solo).unwrap();
        std::fs::write(solo.join("only.zip"), [0u8; 8]).unwrap();
        assert_eq!(next_archive_in_dir(&solo.join("only.zip")), None);
        assert_eq!(archives_in_dir(&solo.join("only.zip")).len(), 1);
        let _ = std::fs::remove_dir_all(&solo);
    }
}
