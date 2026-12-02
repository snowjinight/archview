//! 播放与后台解压链路：mpv 播放器管理、批次计算与磁盘预检、solid 会话解压任务提交/轮询、密码重放与已解压文件装载。

use super::*;
use crate::rawdec::{resolve_auto_bayer, RawLoad};

impl App {
    // ---- 播放 ----

    /// 确保 mpv 播放器就绪；返回 false 时已设置错误。
    /// GL/egui 上下文来自启动期 CreationContext（照搬开源参考方案：
    /// PlayerService 惰性创建，GL 句柄启动时即注入备用）
    pub(super) fn ensure_player(&mut self) -> bool {
        if self.player.is_none() {
            let Some(gl) = self.gl.as_deref() else {
                self.set_err("glow 上下文不可用（应使用 eframe glow 后端启动）");
                return false;
            };
            match PlayerService::new(&self.cfg, gl, &self.egui_ctx) {
                Ok(p) => self.player = Some(p),
                Err(e) => {
                    self.set_err(e);
                    return false;
                }
            }
        }
        true
    }

    /// raw dump 预设解析 + 不读文件的整除校验（机制与五类拦截文案见
    /// crate::rawdec::raw_demux_opts，本方法是薄委托）
    pub(super) fn raw_demux_opts(
        &self,
        name: &str,
        size: Option<u64>,
    ) -> Result<Option<RawLoad>, String> {
        crate::rawdec::raw_demux_opts(&self.cfg, name, size)
    }

    /// 条目的 raw 软解路由判定（§23.7 路由即模态的唯一真源）：命中预设
    /// && raw_pipe && 软解支持 && ≤ raw_max_pixels && 未曾回退 mpv
    ///（img_fallback 负缓存的条目按 mpv 视频态归类）→ Some(RawLoad)；
    /// 否则 None（非 raw / 不满足 / 已回退）。play / tex_image_key /
    /// playing_is_image / rebuild_view / play_adjacent 全部走这里，
    /// 分类与路由永不漂移。预设解析失败（配置错误）按 None（走 mpv 路径
    /// 由 play 的 set_err 报错）
    pub(super) fn raw_soft_route_of(&self, entry_idx: usize) -> Option<RawLoad> {
        let a = self.archive.as_ref()?;
        let e = a.entries.get(entry_idx)?;
        if self.img_fallback.contains(&(a.id, entry_idx)) {
            return None;
        }
        let rl = self
            .raw_demux_opts(&e.name, Some(e.size))
            .ok()?
            .filter(|rl| crate::rawdec::raw_soft_route(&self.cfg, rl));
        rl
    }

    pub(super) fn play(&mut self, entry_idx: usize) {
        // 对比模式中任何播放动作（列表点击/翻页快捷键/退出对比回落）=
        // 退出对比回落单图模式（exit_compare 已 take 后调 play，不触发此分支）
        if self.compare.is_some() {
            self.compare = None;
            self.img.clear_shown_multi();
            self.rawdec.retain(&[]);
        }
        // 用户/自动推进切换条目 = 翻篇：清掉上一条目的红/绿消息
        //（成功播放则无消息，失败随后 set_err 新红）
        self.error = None;
        self.notice = None;
        // 先读模式与条目标记结束借用（后续各分支需要 &mut self）
        let Some((stream, encrypted, has_pw, name, size)) = self.archive.as_ref().map(|a| {
            (
                a.stream,
                a.entries[entry_idx].encrypted,
                a.password.is_some(),
                a.entries[entry_idx].name.clone(),
                a.entries[entry_idx].size,
            )
        }) else {
            return;
        };
        // 内容加密条目（zip AES/ZipCrypto；7z/RAR 加密头已挡在打开阶段）：
        // 无密码先弹密码框，带密码重建 VFS 后再播——图片/视频同规则
        if encrypted && !has_pw {
            self.pw_prompt = Some(PwPrompt {
                kind: PwKind::Play(entry_idx),
                input: String::new(),
                wrong: false,
            });
            return;
        }
        // 切条目即摘除仍排队的旧预取（§19 取消语义扩展）：旧邻居预取在
        // Prefetch FIFO 队首，不摘会在新邻居预取前插队一个读段。在途读
        // 不摘（读毕照常落地，翻回仍可用）；同条目重播不摘（预取仍有效）
        if self.playing != Some(entry_idx) {
            let dropped = self.img.cancel_queued_prefetch();
            if dropped > 0 {
                tracing::debug!("切条目摘除排队预取 {dropped} 项");
            }
        }
        // 图片路由：流式 zip 图片（静态图含全部 webp + gif 动图，13.4 第 4 步）
        // 走纹理直显（跳过 mpv，不解压）；7z/RAR 图片仍走解压会话（批次/预取
        // 机制复用），落地后在 load_extracted 分流为纹理解码
        if stream && crate::imgview::wants_texture(&self.cfg, &name) {
            self.play_image(entry_idx);
            return;
        }
        // raw dump（§4.5）：预设解析 + 整除校验，统一在此拦（快/慢路径
        // 共用，慢路径先挡一道避免白解压）
        let mut raw_opts = match self.raw_demux_opts(&name, Some(size)) {
            Ok(o) => o,
            Err(msg) => {
                self.set_err(msg);
                return;
            }
        };
        // raw 软解路由（§23.7，决议 #27）：命中预设 && raw_pipe 总开关 &&
        // 格式软解支持 && ≤ raw_max_pixels → 走 ImageService 多帧图片模型
        //（归图片域：图片标签页 / ←/→ 翻帧 / Space 逐帧自动播放，23.8.1）。
        // 曾软解失败回退 mpv 的条目直接走 mpv（img_fallback 负缓存）；
        // 判定真源 raw_soft_route_of（与分类层同一函数，永不漂移）
        if let Some(rl) = self.raw_soft_route_of(entry_idx) {
            self.play_raw(entry_idx, rl, size);
            return;
        }
        // 走 mpv：清掉可能残留的软解序列（raw_pipe 热重载关 / 阈值变小 /
        // 回退后重播）——否则 tex_image_key 仍判图片域、mpv 画面被占位遮挡。
        // 单图态同一时刻只有一个 raw 序列在显示，整表清掉无副作用
        self.img.retain_raw_seqs(&[]);
        // 视频路径需要播放器，先就绪
        if !self.ensure_player() {
            return;
        }
        if stream {
            // 快路径：流式播放（zvf://）。bit_shift>0 时 URI 携带 s=N，
            // open_cb 在流层包 ShiftReader 修正（12bit 低对齐发黑修复）
            let Some(arch) = &self.archive else { return };
            let archive_id = arch.id;
            // 伪格式 bayer_auto16le：装载前读首帧探测排列（新开 entry 句柄，
            // mpv 稍后独立 open 不受影响；zip 头部顺序解压 ≤512KB，DirVFS 零开销）
            if let Some(r) = raw_opts.as_mut() {
                if r.auto_bayer {
                    match arch.vfs.open_entry(&arch.entries[entry_idx]) {
                        Ok(mut vf) => resolve_auto_bayer(r, &mut vf),
                        Err(e) => {
                            // 探测读失败不挡播放：按 RGGB 兜底
                            tracing::warn!("bayer 排列探测读失败，按 RGGB 兜底: {e}");
                            r.pixfmt = "bayer_rggb16le".into();
                            r.auto_bayer = false;
                        }
                    }
                }
            }
            if let Some(p) = &self.player {
                let (opts, shift) = match &raw_opts {
                    Some(r) => (r.opts(), r.bit_shift),
                    None => (String::new(), 0),
                };
                // per-file contrast 复位（先于 load：load 内部 loadfile 后还会
                // 按 Cell 幂等重发一次；mpv contrast 跨装载持续，防泄漏）
                self.sync_player_contrast((archive_id, entry_idx));
                p.load(archive_id, entry_idx, &opts, shift);
            }
            // 切视频清防闪快照与图片源：否则快照停留在视频前的旧图，下次
            // 切图解码间隙会闪现那张隔了好几条的图
            self.hold_img = None;
            self.img_source = None;
            self.playing = Some(entry_idx);
            self.dragging = false;
            tracing::info!("播放: {name}");
        } else {
            // 慢路径：后台解压（7z/RAR 固态；RAR 运行时才暴露的加密走线程反馈）
            self.start_extract(entry_idx);
        }
    }

    /// 图片纹理直显（流式包静态图含全部 webp + gif 动图）：停掉 mpv 画面，
    /// 请求后台解码（LRU 命中直接显示）。解码失败在 poll_img 中回退 mpv 兜底
    fn play_image(&mut self, entry_idx: usize) {
        // 切换条目 = 翻篇：清掉上一条目的红/绿消息（与 play() 同款）
        self.error = None;
        self.notice = None;
        let Some((key, source, name)) = self.archive.as_ref().map(|a| {
            // 本函数只服务流式包（play() 按 stream && wants_texture 门控）：
            // solid 图片走 start_extract → FileDone → load_extracted（File 源）。
            // 所有 ImageSource 发起入口同规则：按包形态选源（02 坑 12）
            (
                (a.id, entry_idx),
                ImageSource::Stream(a.vfs.clone(), a.entries[entry_idx].clone()),
                a.entries[entry_idx].name.clone(),
            )
        }) else {
            return;
        };
        // 曾经解码失败回退 mpv：直接走兜底装载，不再重复解码
        if self.img_fallback.contains(&key) {
            self.playing = Some(entry_idx);
            self.img_view = ImgView::default();
            self.img_fallback_mpv(entry_idx);
            return;
        }
        // mpv 若有画面（上一张为视频/动图），stop 清画面断音频
        if let Some(p) = &self.player {
            p.stop();
        }
        let max_dim = self.cfg.image.image_max_dim;
        // 记录解码源：放大到 1:1 附近时按需再解原图（image_view 触发）
        self.img_source = Some((key, source.clone(), name.clone()));
        if !self.img.has(key) && !self.img.is_pending(key) {
            self.img.request(key, source, max_dim, &name, IoClass::Decode);
        }
        self.playing = Some(entry_idx);
        self.dragging = false;
        // 切图即复位视图（重新适应窗口）
        self.img_view = ImgView::default();
        tracing::info!("图片直显: {name}");
        self.prefetch_images();
    }

    /// 当前纹理图片的 key (archive_id, playing)。无包/未播放/当前条目
    /// 非纹理图（视频、开关关闭、曾解码失败回退 mpv）= None。nav/panels
    /// 判定图片模式与 poll_img 匹配失败回退共用。
    /// raw 软解序列（路由即模态，§23.7）：命中即为图片域——判定不重走
    /// 预设解析（play 时已决定），查 ImageService 序列表 + 路由条件
    ///（raw_pipe 关 / 阈值变化后 replay 会把序列清掉，此处自然回 None）
    pub(super) fn tex_image_key(&self) -> Option<ImgKey> {
        let arch = self.archive.as_ref()?;
        let i = self.playing?;
        let key = (arch.id, i);
        if self.img_fallback.contains(&key) {
            return None;
        }
        if crate::imgview::wants_texture(&self.cfg, &arch.entries[i].name) {
            return Some(key);
        }
        // raw 序列：ImageService 持有序列（play_raw 登记）且路由仍成立
        //（raw_pipe 热重载关后 replay 走 mpv 并清序列，两条件同时失效）
        (self.img.raw_cursor(key).is_some() && self.raw_soft_route_of(i).is_some())
            .then_some(key)
    }

    /// raw 软解序列源构造（play_raw / prefetch_images 共用）：按包形态选
    /// 内层读源（流式 Stream / 落盘 File——后者须完整落地），帧参数由
    /// raw_frame_info 派生（含帧数）。Err = 帧参数
    /// 派生失败（尺寸/格式问题）；Ok(None) = 落盘未就绪
    fn raw_seq_source(
        &self,
        arch: &ArchiveState,
        entry_idx: usize,
        rl: &RawLoad,
        size: u64,
    ) -> Option<std::result::Result<std::sync::Arc<crate::imgview::RawSeqInfo>, String>> {
        let e = &arch.entries[entry_idx];
        let inner = if arch.stream {
            ImageSource::Stream(arch.vfs.clone(), e.clone())
        } else {
            let dest = cache::dest_path(&cache::cache_dir(&self.cfg), arch.id, entry_idx, &e.name);
            match std::fs::metadata(&dest) {
                Ok(m) if m.len() == size => ImageSource::File(dest),
                _ => return None,
            }
        };
        Some(crate::rawdec::raw_frame_info(rl, size).map(|info| {
            std::sync::Arc::new(crate::imgview::RawSeqInfo { source: inner, info })
        }))
    }

    /// raw 软解序列播放（§23.8 多帧图片模型，路由即模态）：登记序列到
    /// ImageService（`ImageSource::Raw` 携带帧参数 + 内层读源），请求
    /// 游标帧 + ±1 预取；mpv 若有画面 stop 清掉。解码失败在 poll_img
    /// 回退 mpv（与图片同款负缓存）。`size` 用于帧数派生
    fn play_raw(&mut self, entry_idx: usize, rl: crate::rawdec::RawLoad, size: u64) {
        self.error = None;
        self.notice = None;
        let Some(a) = self.archive.as_ref() else { return };
        let key = (a.id, entry_idx);
        let name = a.entries[entry_idx].name.clone();
        let built = self.raw_seq_source(a, entry_idx, &rl, size);
        let seq = match built {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                // 帧参数派生失败 = 配置/尺寸问题，走 set_err（与
                // raw_demux_opts 校验失败同口径），不进 mpv
                self.set_err(e);
                return;
            }
            // 非流式且文件未落地：不能读半截文件——改走解压会话，落地后
            // load_extracted 按同一路由分流回软解
            None => {
                self.start_extract(entry_idx);
                return;
            }
        };
        if let Some(p) = &self.player {
            p.stop();
        }
        // 记录解码源：W/S 对比度重放（refresh_contrast 对 raw 走重发）与
        // 自愈（heal）取用；与图片 img_source 同一字段
        self.img_source = Some((key, ImageSource::Raw(seq.clone()), name.clone()));
        // 首见：request_raw 登记序列；再见（重播/翻回）：刷新元数据保留游标
        let max_dim = self.cfg.image.image_max_dim;
        self.img
            .request(key, ImageSource::Raw(seq), max_dim, &name, IoClass::Decode);
        self.playing = Some(entry_idx);
        self.dragging = false;
        self.img_view = ImgView::default();
        tracing::info!("raw 软解直显: {name}（{} 帧）", self.img.raw_cursor(key).map(|(_, n)| n).unwrap_or(0));
        self.prefetch_images();
    }

    /// raw 帧步进（←/→，统一键位模型 §23.8.1）：当前纹理 key 为多帧 raw
    /// 序列时游标 ±1；返回是否消费（单帧/非 raw = false，调用方不再翻文件）
    pub(super) fn raw_frame_step(&mut self, delta: i32) -> bool {
        let Some(key) = self.tex_image_key() else { return false };
        match self.img.raw_cursor(key) {
            Some((_, n)) if n > 1 => {
                self.img_view = ImgView::default();
                self.img.raw_step(key, delta);
                true
            }
            _ => false,
        }
    }

    /// 每帧轮询图片解码结果：Ready 纹理已由服务上传进 LRU（绘制时查缓存，
    /// 无需额外处理）；Failed 清 pending，当前显示的图回退 mpv 兜底播放，
    /// 预取图只记日志（用户翻到时 mpv 不一定可用，见 img_fallback_mpv）。
    /// 任一解码结束（当前张就绪/失败、预取就绪）即补发下一个预取——
    /// 配合 prefetch_images 的让路守卫与单在途名额，构成
    /// 当前张 → +1 → -1 的预取串行链
    pub(super) fn poll_img(&mut self) {
        let events = self.img.poll();
        for ev in events.iter() {
            match ev {
                ImgEvent::Ready(key) => tracing::debug!("图片纹理就绪: {key:?}"),
                ImgEvent::Failed(key, e) => {
                    if self.tex_image_key() == Some(*key) {
                        // raw 软解序列：记负缓存后走 play() 重路由——
                        // raw_soft_route_of 对负缓存键返回 None，自然落 mpv
                        // rawvideo 分支（含 auto_bayer 探测 + bit_shift 流层
                        // 修正），与从未软解过的 raw 同一条装载路径
                        if self.img.raw_cursor(*key).is_some() {
                            tracing::error!("raw 软解失败，回退 mpv 播放: {e}");
                            self.img_fallback.insert(*key);
                            self.img.retain_raw_seqs(&[]);
                            self.play(key.1);
                            continue;
                        }
                        tracing::error!("图片解码失败，回退 mpv 播放: {e}");
                        self.img_fallback_mpv(key.1);
                    } else {
                        // 预取失败：解码错误多为确定性（坏图/格式不支持），
                        // 重试无益——记 img_fallback 负缓存防预取/自愈无限
                        // 重发；翻到该图时直接走 mpv 兜底
                        tracing::error!("图片预取解码失败，记回退负缓存: {e}");
                        if self.archive.as_ref().is_some_and(|a| a.id == key.0) {
                            self.img_fallback.insert(*key);
                        }
                    }
                }
            }
        }
        if !events.is_empty() {
            self.prefetch_images();
        }
        self.heal_current_image();
    }

    /// mpv 装载失败回显（§4.6）：END_FILE(ERROR) 经通道发到 UI，附最近
    /// 一条 error 级日志行（如 Failed to initialize a decoder，比错误码
    /// 文案信息量大）。对所有 mpv 播放失败生效（不只 raw dump）——顺带
    /// 修复普通损坏视频黑屏无提示的问题；正常播放（EOF/STOP）不触发
    pub(super) fn poll_mpv_err(&mut self) {
        // while let 条件借用与循环体 &mut 交替合法（每迭代重新借用）
        while let Some((code, log)) = self.player.as_ref().and_then(|p| p.poll_load_error()) {
            let name = self
                .archive
                .as_ref()
                .and_then(|a| self.playing.map(|i| a.entries[i].name.as_str()))
                .unwrap_or("");
            let detail = if log.trim().is_empty() {
                format!("mpv 错误码 {code}")
            } else {
                log.trim_end().to_string()
            };
            let hint = if self.cfg.raw_demux(name).is_some() {
                "请核对 [[raw.demux]] 预设（pixfmt/宽高/文件是否为裸帧数据）"
            } else {
                "文件可能损坏或编码不受支持"
            };
            self.set_err(format!("mpv 无法装载 {name}: {detail}\n{hint}"));
        }
    }

    /// 每帧自愈：当前应为纹理图，却既不在缓存也不在解码中 → 立即补发请求。
    /// 此前请求只由 nav 的 play_image 发起：条目若在他图显示/占位期间被
    /// 预取推入挤出 LRU（占位期 shown 保护的还是上一张图），回到该图必须
    /// 再翻动一次才恢复——用户停在这张图时就表现为永久"正在解码图片…"
    /// 占位符。补发幂等（已缓存/解码中直接返回），任何掉出一帧内重建；
    /// 与看门狗配合：pending 卡死 10s 剔除后也走这里重新发起
    fn heal_current_image(&mut self) {
        let Some(key) = self.tex_image_key() else {
            return;
        };
        // is_pending 在提交瞬间即落占位（调度器排队+在读统一观测，设计
        // §19 D6），排队未开工的请求不会误判"无在途"重复补发
        if self.img.has(key) || self.img.is_pending(key) {
            return;
        }
        // raw 序列：解码源已在 play_raw 记录（Raw 变体携带帧参数 + 读源），
        // 直接重发（request_raw 幂等 + 按游标帧 + ±1 预取）；不走下方图片
        // 选源（raw 无"文件整读"语义）
        if let Some((k, ImageSource::Raw(seq), name)) = self.img_source.as_ref() {
            if *k == key {
                let (seq, name) = (seq.clone(), name.clone());
                let max_dim = self.cfg.image.image_max_dim;
                tracing::warn!("当前 raw 帧不在缓存且无在途解码，补发请求: {name}");
                self.img
                    .request(key, ImageSource::Raw(seq), max_dim, &name, IoClass::Decode);
            }
            return;
        }
        let Some(arch) = self.archive.as_ref() else {
            return;
        };
        let e = &arch.entries[key.1];
        // 解码源按包形态分流（02 坑 12）：流式包（zip/DirVFS/FileVFS）Stream；
        // 7z/RAR（stream=false，solid 与否皆同）一律落盘 File 源——open_entry
        // 恒 Unsupported（流式读只有 zip/目录有实现），非 solid 同样走
        // start_extract → 缓存 → load_extracted，发 Stream = 注定失败 →
        // 负缓存 → mpv 回退。落盘文件缺失（已被逐出且未重新解出）跳过补发：
        // 不发注定失败的请求污染负缓存；用户重新点击走 start_extract 正常
        // 链路重解。与 prefetch_images / compare / panels 的选源规则同源，
        // heal 是最后一个补齐的入口
        let src = if arch.stream {
            ImageSource::Stream(arch.vfs.clone(), e.clone())
        } else {
            let dir = cache::cache_dir(&self.cfg);
            let dest = cache::dest_path(&dir, arch.id, key.1, &e.name);
            match std::fs::metadata(&dest) {
                Ok(m) if m.len() == e.size => ImageSource::File(dest),
                _ => return,
            }
        };
        let name = e.name.clone();
        let max_dim = self.cfg.image.image_max_dim;
        tracing::warn!("当前图不在缓存且无在途解码，补发请求: {name}");
        self.img_source = Some((key, src.clone(), name.clone()));
        self.img.request(key, src, max_dim, &name, IoClass::Decode);
    }

    /// 图片解码失败的 mpv 兜底：mpv 支持的图片格式更广。流式包直接 load
    /// 流 URL；7z/RAR 图片通常已解压落盘，load_path 缓存文件。
    /// 记入 img_fallback：tex_image_key 剔除该条目，mpv 画面才能显示；
    /// 再次播放同条目时直接走 mpv 不重复解码
    fn img_fallback_mpv(&mut self, entry_idx: usize) {
        if !self.ensure_player() {
            return;
        }
        let Some((stream, archive_id, name)) = self
            .archive
            .as_ref()
            .map(|a| (a.stream, a.id, a.entries[entry_idx].name.clone()))
        else {
            return;
        };
        self.img_fallback.insert((archive_id, entry_idx));
        // 回退 mpv 同切视频：清快照防隔图闪现
        self.hold_img = None;
        self.img_source = None;
        // 回退图走 mpv 显示：同样按 per-file contrast 复位（mpv contrast 属性对
        // 图片渲染同样生效）
        self.sync_player_contrast((archive_id, entry_idx));
        if let Some(p) = &self.player {
            // 回退条目为图片（raw 软解回退走 play() 重路由，不经此处），
            // 无 per-file 选项
            if stream {
                p.load(archive_id, entry_idx, "", 0);
            } else {
                let dir = cache::cache_dir(&self.cfg);
                let dest = cache::dest_path(&dir, archive_id, entry_idx, &name);
                if dest.exists() {
                    p.load_path(&dest, "");
                }
            }
        }
        self.dragging = false;
    }

    /// 图片 ±1 预取：view 中相邻条目里的图片（含 gif 动图）请求后台解码，翻页零
    /// 等待（LRU 上限自然淘汰）。7z/RAR 仅对已完整落盘的条目发起——未落盘的
    /// 归 extract 会话管（半截文件也解不出图）。
    ///
    /// 串行链（当前张 → +1 → -1）由调度器涌现：候选全部以 Prefetch 类
    /// request 入调度器队列——"当前张解码优先 → 预取让路"是 Decode >
    /// Prefetch 队列序的天然结果，读线程池按序消费，无需此处手工名额。
    /// 预取触发时机 = poll 每收到解码完成事件（见 poll_img）
    fn prefetch_images(&mut self) {
        if self.compare.is_some() {
            return;
        }
        // 阶段一（不可变借用）：收集邻居候选（位置 → key + 解码源 + 名），
        // +1 在前 -1 在后（下游优先；顺序即 deferred FIFO 的放行序）
        let cands: Vec<(ImgKey, ImageSource, String)> = {
            let Some(arch) = self.archive.as_ref() else {
                return;
            };
            let Some(cur) = self.playing else { return };
            let Some(pos) = arch.view.iter().position(|&i| i == cur) else {
                return;
            };
            let dir = cache::cache_dir(&self.cfg);
            let mut v = Vec::with_capacity(2);
            for p in [Some(pos + 1), pos.checked_sub(1)].into_iter().flatten() {
                let Some(&i) = arch.view.get(p) else { continue };
                let e = &arch.entries[i];
                // 落盘完整性（非流式）：半截文件不解（图片与 raw 同规则）
                let file_ok = || {
                    let dest = cache::dest_path(&dir, arch.id, i, &e.name);
                    std::fs::metadata(&dest)
                        .map(|m| m.len() == e.size)
                        .unwrap_or(false)
                        .then_some(dest)
                };
                // raw 软解序列邻居：按同一路由判定真源预取首帧（±1 帧预取
                // 在 request_raw 内部）；仅流式或已完整落盘
                if let Some(rl) = self.raw_soft_route_of(i) {
                    if let Some(Ok(seq)) = self.raw_seq_source(arch, i, &rl, e.size) {
                        v.push(((arch.id, i), ImageSource::Raw(seq), e.name.clone()));
                    }
                    continue;
                }
                if !crate::imgview::wants_texture(&self.cfg, &e.name) {
                    continue;
                }
                let src = if arch.stream {
                    ImageSource::Stream(arch.vfs.clone(), e.clone())
                } else {
                    match file_ok() {
                        Some(dest) => ImageSource::File(dest),
                        None => continue,
                    }
                };
                v.push(((arch.id, i), src, e.name.clone()));
            }
            v
        };
        // 阶段二（可变借用）：曾回退 mpv 的条目跳过（mpv 链路显示，不再
        // 纹理解码）；已缓存/在途的候选幂等跳过（request 提交瞬间落占位，
        // 同键去重兜底）；其余全部按序 Prefetch 类发起（读线程串行 +
        // Decode > Prefetch 队列序由调度器执行，无需此处手工名额）
        let max_dim = self.cfg.image.image_max_dim;
        for (key, src, name) in cands {
            if self.img_fallback.contains(&key) {
                continue;
            }
            if self.img.has(key) || self.img.is_pending(key) {
                continue;
            }
            self.img
                .request(key, src, max_dim, &name, IoClass::Prefetch);
        }
        let queued = self.io.queued(IoClass::Prefetch);
        if queued > 0 {
            // debug 汇总（调度器队列观测点）：排队数量含让路等待的候选
            tracing::debug!("预取 {queued} 项排队等待（让路/读线程忙碌），读毕即消费");
        }
    }

    /// 组批 = 会话窗口：目标 + view 顺序（显示顺序）下游条目
    /// （prefetch_downstream_mb 封顶）+ 定位免费区上游顺带落盘条目
    /// （prefetch_upstream_max_mb 封顶——上游是伴随量，max 只是上限非目标）。
    /// 已落地条目跳过（无需解压）但**占预
    /// 算字节**（R1）：窗口 = [锚点-预算, 锚点+预算] 随锚点整体滑动，缓存
    /// 区不再免费穿过——窗口起点永不越过上一批已解区域滑向解码头身后
    /// （身后未缓存项只能靠前缀重解取回，实测 8 项漏网曾触发 114 秒前缀
    /// 重解）。返回 (窗口条目下标, 窗口总字节)。窗口随 focus 滑动：每次
    /// 目标切换都重算对齐，连续观看跨过窗口尾界时无感续解，不必等整批
    /// 重新解压
    pub(super) fn compute_batch(
        &self,
        arch: &ArchiveState,
        entry_idx: usize,
    ) -> (Vec<usize>, u64) {
        // 判缓存：查命中位图（open 时 scan_cached 建图，FileDone 落地置位、
        // LRU 逐出/清空缓存清位）——不再逐条目 metadata 系统调用
        let on_disk = |i: usize| arch.cached.get(i).copied().unwrap_or(false);
        let cap = self
            .cfg
            .extract
            .prefetch_downstream_mb
            .saturating_mul(1024 * 1024);
        let mut batch: Vec<usize> = Vec::new();
        let mut batch_bytes: u64 = 0;
        // 目标自身：未落地才入批（调用方保证锚点未缓存才组批，R3）
        if !on_disk(entry_idx) {
            batch.push(entry_idx);
            batch_bytes = arch.entries[entry_idx].size;
        }
        // 下游预取坚持物理序 + **全量落地**（entry_idx+1 起顺包内条目收，
        // 不看 view）：solid 流不可跳，批内条目物理连续 = 每个解码字节都
        // 落缓存，浪费归零。不做 view 可见过滤的理由：夹缝条目（搜索过滤/
        // 标签页隐藏/非媒体文件）解码本来就要穿过，可见过滤只省磁盘——
        // 而磁盘成本由 LRU 上限兜底、预取 size 用户自控，过滤纯属多余。
        // 排序开启也不禁用：自然序 ≈ 物理序（7-Zip 打包本就字典序），命中
        // 即赚一次免解码；不命中的最坏情况（点未落盘项 → 会话废弃重启）
        // 与不预取完全等价，无额外代价——空间换时间，seek 代价大的 solid
        // 包上期望收益为正
        if cap > 0 {
            // 额度游标与写入量分离：额度含已缓存项（R1），写入量只计
            // 未缓存项（disk_short/evict 按实际落盘字节）。额度起点 =
            // 目标自身字节（沿用原 batch_bytes 起步语义）
            let mut cap_bytes = batch_bytes;
            for i in entry_idx + 1..arch.entries.len() {
                if cap_bytes >= cap {
                    break;
                }
                let e = &arch.entries[i];
                if e.is_dir {
                    continue;
                }
                cap_bytes += e.size;
                if on_disk(i) {
                    continue;
                }
                batch_bytes += e.size;
                batch.push(i);
            }
        }

        // 上游预取：免费区 = 定位目标时必然被顺序解掉丢弃的上游条目
        // （locate_start 起点由格式决定——7z 目标所在 folder 起点、不跨 folder；
        // RAR 整个前缀），顺带写盘零解码增量。上限 prefetch_upstream_max_mb
        // 只封顶不凑满（伴随量非配额），实取可能小于上限（folder 前缀不足时
        // 全取，不越界补齐）。
        // 同下游：全量落地不看 view。与下游批天然不重叠（下游从
        // entry_idx+1 起物理序、上游止于 entry_idx），无需去重
        let upstream_cap = self
            .cfg
            .extract
            .prefetch_upstream_max_mb
            .saturating_mul(1024 * 1024);
        if upstream_cap > 0 {
            if let Some(s) = arch.vfs.locate_start(entry_idx) {
                // 额度游标与写入量分离（同下游）：额度含已缓存项（R1），
                // 缓存区不再免费穿过——窗口起点随锚点整体滑动且被已解
                // 区域的缓存字节顶住，永不越过上一批起点收编解码头身后
                // 的漏网项（顺带落盘的前提是解码流"将来还会流过"）
                let mut upstream_bytes: u64 = 0;
                // 紧贴锚点向前收：从 entry_idx-1 逆序攒预算，落盘段 =
                // [锚点-预算, 锚点) 而非 folder 开头。解码顺序不变
                // （solid 从 folder 起点顺流）：skip 前缀 → 上游落盘
                // → 锚点，进度条顺序因此与设计意图一致
                for i in (s..entry_idx).rev() {
                    if upstream_bytes >= upstream_cap {
                        break;
                    }
                    let e = &arch.entries[i];
                    if e.is_dir {
                        continue;
                    }
                    upstream_bytes += e.size;
                    if on_disk(i) {
                        continue;
                    }
                    batch_bytes += e.size;
                    batch.push(i);
                }
            }
        }
        (batch, batch_bytes)
    }

    /// 磁盘余量预检（整批）：缓存目录所在盘放不下（留 64MB 余量）则返回
    /// 错误消息。计入 LRU 可换出量——写入本批后超出缓存上限的部分必被
    /// evict_if_needed 驱逐（删除即释放磁盘），等效于凭空多出这部分余量；
    /// 不算它会在"盘满但缓存满额可换出"时误报不足。查不到余量（目录
    /// 不可达等）返回 None，让解压错误自己暴露。
    pub(super) fn disk_short(
        dir: &Path,
        batch_len: usize,
        batch_bytes: u64,
        quota_bytes: u64,
    ) -> Option<String> {
        let free = cache::free_bytes(dir)?;
        let evictable = Self::evictable_bytes(cache::dir_usage(dir), batch_bytes, quota_bytes);
        let free = free.saturating_add(evictable);
        let need = batch_bytes.saturating_add(64 * 1024 * 1024);
        (free < need).then(|| {
            format!(
                "缓存目录所在磁盘空间不足：剩余 {:.1}GB（含可 LRU 换出 {:.1}GB），本批 {} 个条目共需 {:.1}GB（缓存目录 [{}]，可清理缓存或修改 config.toml 的 cache.dir / extract.prefetch_downstream_mb）",
                free as f64 / (1024.0 * 1024.0 * 1024.0),
                evictable as f64 / (1024.0 * 1024.0 * 1024.0),
                batch_len,
                need as f64 / (1024.0 * 1024.0 * 1024.0),
                dir.display()
            )
        })
    }

    /// 本批写入后必被 LRU 驱逐的字节数 = min(占用, 占用+本批-上限)。
    /// 删除即释放磁盘，驱逐多少等效余量就多多少
    pub(super) fn evictable_bytes(usage: u64, batch_bytes: u64, quota_bytes: u64) -> u64 {
        usage.min(
            usage
                .saturating_add(batch_bytes)
                .saturating_sub(quota_bytes),
        )
    }

    /// 当前解码会话快照：(锚点 focus, 窗口摘要)。摘要格式
    /// "N 项，物理 a..=b"（targets 的物理下标范围）；无包/空窗口为
    /// None/"空"。供日志观测"后台此刻在解哪一段"
    pub(super) fn session_snapshot(&self) -> (Option<usize>, String) {
        let Some(arch) = self.archive.as_ref() else {
            return (None, "无会话".to_string());
        };
        let st = arch.session.lock().unwrap();
        let mut idxs: Vec<usize> = st.targets.values().map(|t| t.0).collect();
        idxs.sort_unstable();
        let win = match (idxs.first(), idxs.last()) {
            (Some(&lo), Some(&hi)) => format!("{} 项，物理 {lo}..={hi}", idxs.len()),
            _ => "空".to_string(),
        };
        (st.focus, win)
    }

    /// 启动/重定向后台解压任务。R3 零动作守卫：锚点已缓存（位图命中且
    /// 磁盘 exists 复核通过）→ 纯 UI 更新立即返回——不组批、不重定向、
    /// 不起预取会话，预取全部变为"翻到未缓存项才触发"的搭车福利（停留
    /// 已缓存区后台零活动，逐出回退也不会触发无谓重定向）。锚点未缓存
    /// 才组批：窗口以 focus 为中心（目标 + 上/下游预取，预算含已缓存项
    /// 字节、随锚点整体滑动），批内切换/批外跳转共用同一条重定向路径
    /// （solid 包定位目标需顺序解压上游前置数据，一次解一批摊薄固定成
    /// 本；上游条目定位时本就要被解掉丢弃，顺带写盘即"上游预取"——随机
    /// 跳看后往回翻直接命中缓存）
    pub(super) fn start_extract(&mut self, entry_idx: usize) {
        // 去重：该条目的解压线程已在跑（双击/重复点击会瞬时触发两次 play），
        // 不再起第二个线程——两个 unrar 抢写同一个临时文件会报 "Could not create file"。
        // 批完成驻留（idle）任务不算"在跑"：其 entry_idx 停在上批锚点，同位
        // 重点击（位图失真降级为未缓存等）须照常走组批重定向
        if self
            .extract
            .as_ref()
            .is_some_and(|j| !j.idle && j.entry_idx == entry_idx)
        {
            return;
        }
        // 位图失真预检（先于组批）：位图命中而磁盘不在（外部删缓存文件、
        // 双实例共目录等应用外路径；应用内逐出与 FileDone 积压竞态已由
        // evict 回写清位 + FileDone exists 复核堵死）→ 立即清位。清位必须
        // 在 compute_batch 之前：组批按位图跳过"已缓存"条目，旧时序（清位
        // 回写放在规划块之后）会让 compute_batch 把锚点当已缓存跳过——
        // 锚点不入批不落地不播放，第二次点击才自愈
        let bitmap_miss = {
            let Some(arch) = self.archive.as_ref() else { return };
            let hit = arch.cached.get(entry_idx).copied().unwrap_or(false);
            let miss_dest = cache::dest_path(
                &cache::cache_dir(&self.cfg),
                arch.id,
                entry_idx,
                &arch.entries[entry_idx].name,
            );
            hit && !miss_dest.exists()
        };
        if bitmap_miss {
            let miss_name = self
                .archive
                .as_ref()
                .map(|a| a.entries[entry_idx].name.clone())
                .unwrap_or_default();
            tracing::warn!("缓存位图失真: [{miss_name}]（位图命中而磁盘缺失）→ 清位并走解压路径");
            if let Some(a) = self.archive.as_mut() {
                if entry_idx < a.cached.len() {
                    a.cached[entry_idx] = false;
                }
            }
        }
        // 只读规划段：借 archive 组批并产出 owned 数据。后续预检/重定向/
        // spawn 都要可变借用 self（方法调用借整个 self），须先结束 arch 借用
        let (cached, was_pending, session, vfs, dir, dest, name, targets, batch_bytes) = {
            let Some(arch) = &self.archive else { return };
            let entry = &arch.entries[entry_idx];
            let dir = cache::cache_dir(&self.cfg);
            let dest = cache::dest_path(&dir, arch.id, entry_idx, &entry.name);
            // 缓存命中：查位图（open 时扫描 + FileDone 置位，尺寸已校验）。
            // 失真预检已在上方完成并清位，此处读到 false 即正常走解压路径
            let cached = arch.cached.get(entry_idx).copied().unwrap_or(false);
            // 批内切换：新目标在当前批未完成清单里（覆盖层宽限期不清零的依据）
            let was_pending = self
                .extract
                .as_ref()
                .is_some_and(|j| j.pending.contains_key(&entry_idx));
            // 非 solid 包（AccessMode::SingleFile）：非 solid RAR 逐文件独立
            // 压缩（unrar 定位 = 廉价头跳转）；非 solid 7z 每文件独立 folder
            // （BlockDecoder 按 pack 偏移直达）。只解点击项 = 真随机访问，
            // 不组窗不预取（solid 包照旧 compute_batch 滑窗）
            let single = arch.vfs.access_mode() == AccessMode::SingleFile;
            // R3：锚点已缓存不组批——空 targets，块外零动作守卫统一处理
            //（含 single 模式；原"缓存命中起预取会话"路径随之废除）
            let (targets, batch_bytes) = if cached {
                (Vec::new(), 0)
            } else if single {
                (
                    vec![(
                        entry.name.clone(),
                        entry_idx,
                        cache::dest_path(&dir, arch.id, entry_idx, &entry.name),
                    )],
                    entry.size,
                )
            } else {
                let (batch, batch_bytes) = self.compute_batch(arch, entry_idx);
                let targets: Vec<(String, usize, PathBuf)> = batch
                    .iter()
                    .map(|&i| {
                        let e = &arch.entries[i];
                        (
                            e.name.clone(),
                            i,
                            cache::dest_path(&dir, arch.id, i, &e.name),
                        )
                    })
                    .collect();
                (targets, batch_bytes)
            };
            (
                cached,
                was_pending,
                arch.session.clone(),
                arch.vfs.clone(),
                dir,
                dest,
                entry.name.clone(),
                targets,
                batch_bytes,
            )
        };
        // R3 零动作守卫：锚点已缓存 = 纯 UI 更新——不组批、不重定向会话、
        // 不动 focus 锚点（原 keep 分支与"整窗已落地"分支在此统一，两者
        // 前提均为锚点命中）。预取变为"翻到未缓存项才触发"的搭车福利：
        // 停留已缓存区时后台零活动（会话驻留或按原计划继续解上一批），
        // 逐出导致的位图回退（点已缓存锚点、窗口却含被逐出项）也不会
        // 触发无谓重定向——用户原话"除非我点到了不在缓存里面的东西"。
        // 仅切 UI 侧任务字段：Done 兜底补播以 j.entry_idx 为准；phases
        // 不清（进度属于后台批，清零闪 mini bar）。锚点与播放解耦：列表
        // 高亮/滚动跟随 self.playing，focus 仅由解码线程消费（见
        // SessionState::focus）
        let sess_focus = session.lock().unwrap().focus;
        if cached {
            let (_, win) = self.session_snapshot();
            if let Some(j) = self.extract.as_mut() {
                j.entry_idx = entry_idx;
                j.dest = dest.clone();
                j.entry_name = name.clone();
            }
            tracing::debug!(
                "缓存命中（零动作）: {name}｜锚点 focus={:?}，playing={:?}，当前窗口 {win}",
                sess_focus,
                self.playing
            );
            self.load_extracted(&dest, entry_idx);
            return;
        }

        // 磁盘余量预检（整批）：批外目标放不下直接报错，不发起到注定失败的
        // 解压（R3 守卫后此处锚点必未缓存，无降级旁路）
        if let Some(msg) = Self::disk_short(
            &dir,
            targets.len(),
            batch_bytes,
            self.cfg.cache.max_size_mb * 1024 * 1024,
        ) {
            self.set_err(msg);
            return;
        }

        let evicted =
            cache::evict_if_needed(&dir, self.cfg.cache.max_size_mb * 1024 * 1024, batch_bytes);
        // 逐出可能删掉本包已落地条目：清位图，防命中判定指向已删文件
        if let Some(a) = self.archive.as_mut() {
            for (aid, idx) in evicted {
                if aid == a.id && idx < a.cached.len() {
                    a.cached[idx] = false;
                }
            }
        }

        // 会话重定向（三分支共用）：清空旧目标写入新窗口 + focus。批内切换/
        // 缓存命中时新窗口 ≈ 旧窗口平移（已落地头部出窗、尾部补新），批外
        // 跳转则整体重算，对解码协议是同一件事。"写目标 + 查 alive + 需要
        // 时置 true"同一次持锁完成，与解码线程的"判空退出"互斥，杜绝窗口
        // 期目标丢失（协议见 vfs/mod.rs SessionState）
        let batch_len = targets.len();
        let win_summary = {
            let mut idxs: Vec<usize> = targets.iter().map(|(_, i, _)| *i).collect();
            idxs.sort_unstable();
            match (idxs.first(), idxs.last()) {
                (Some(&lo), Some(&hi)) => format!("{batch_len} 项，物理 {lo}..={hi}"),
                _ => format!("{batch_len} 项"),
            }
        };
        let alive = {
            let mut st = session.lock().unwrap();
            st.targets.clear();
            for (n, i, d) in &targets {
                st.targets.insert(n.clone(), (*i, d.clone()));
            }
            st.focus = Some(entry_idx);
            // 「回到锚点」目标同步推进：锚点未缓存（真正需要解压）必写。
            // 缓存命中秒开已在 R3 守卫提前返回，不会污染解压锚点——否则
            // 会话退出后翻看已缓存内容会把锚点污染掉，回不到真正的解压位置
            self.last_focus = Some(entry_idx);
            // 新解压开始：旧的"解压完成待消费"提醒作废
            self.extract_ready = false;
            // 重定向代数 +1：解码线程每轮规划快照 gen，零落地时据此区分
            // "UI 换了目标"与"目标不在解码流中"（后者才报错，见 vfs/mod.rs）
            st.gen += 1;
            let alive = st.alive;
            if !alive {
                st.alive = true;
            }
            alive
        };
        let pending: std::collections::HashMap<usize, PathBuf> =
            targets.iter().map(|(_, i, d)| (*i, d.clone())).collect();
        self.next_gen += 1;
        let gen = self.next_gen;

        if alive {
            // 解码线程仍在：重定向目标集即可，解码流续跑（solid 包重启 =
            // 重新顺序解前置数据，秒到分钟级浪费）。消息通道/取消标志复用
            // 现任务；pending 重建——旧批未落项已不在 targets 永不落地，
            // 残留会让"批内切换"误判（pending 命中却等不到 FileDone）
            if let Some(j) = self.extract.as_mut() {
                j.gen = gen;
                j.entry_idx = entry_idx;
                j.dest = dest.clone();
                j.entry_name = name.clone();
                j.phases = [(0, 0); ExtractPhase::COUNT];
                j.pending = pending;
                j.batch_len = batch_len;
                // 新批开工：清除上批的批完成驻留标记（否则新批期间覆盖层
                // 不显示、下个批完成也因 !j.idle 不成立而检测不到）
                j.idle = false;
                // started 仅批内切换沿用（覆盖层宽限期不清零，立即显示进度
                // 是对的）；批外新目标重置
                if !was_pending {
                    j.started = std::time::Instant::now();
                }
                if was_pending {
                    tracing::debug!(
                        "批内切换目标: {name}（窗口滑动至 {win_summary}）｜锚点 focus {}→{entry_idx}，切换前 playing={:?}",
                        sess_focus.unwrap_or(usize::MAX),
                        self.playing
                    );
                } else {
                    tracing::debug!(
                        "会话重定向: {name}（新批 {win_summary}，解码流续跑）｜锚点 focus {}→{entry_idx}，切换前 playing={:?}",
                        sess_focus.unwrap_or(usize::MAX),
                        self.playing
                    );
                }
                return;
            }
            // 走不到（alive=true ⟺ 线程在跑 ⟺ 任务在）：防御性落到重启路径
        }

        // 解码线程已退出（空闲/出错/从未启动）：新线程 + 新通道消费会话。
        // R3 守卫后此处锚点必未缓存（已缓存零动作提前返回），起会话即
        // 真解压批；停留已缓存区不再起预取会话
        let (tx, rx) = mpsc::channel::<ExtMsg>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = cancel.clone();
        let session_for_thread = session;
        // 消息 send 后主动唤醒 UI 立即 poll：空闲时 UI 不再有心跳排帧
        // （全事件驱动），落地即播与终态套用全靠此唤醒
        let egui_ctx = self.egui_ctx.clone();
        std::thread::Builder::new()
            .name("extract".into())
            .spawn(move || {
                let r = vfs.extract_session(
                    &session_for_thread,
                    &cancel_for_thread,
                    &|phase, done, total| {
                        let _ = tx.send(ExtMsg::Progress(phase, done, total));
                        egui_ctx.request_repaint();
                    },
                    &|idx, _path| {
                        let _ = tx.send(ExtMsg::FileDone(idx));
                        egui_ctx.request_repaint();
                    },
                );
                match r {
                    Ok(()) => {
                        let _ = tx.send(ExtMsg::Done);
                        egui_ctx.request_repaint();
                    }
                    Err(_) if cancel_for_thread.load(std::sync::atomic::Ordering::Relaxed) => {
                        // 切换压缩包（cancel 置位）：会话随旧包丢弃，静默退出
                    }
                    Err(e) => {
                        let is_pwd = matches!(e, VfsError::Password);
                        let _ = tx.send(ExtMsg::Failed(e.to_string(), is_pwd));
                        egui_ctx.request_repaint();
                    }
                }
            })
            .ok();

        tracing::debug!(
            "后台解压: {name} → {}（顺带预取 {} 项）｜锚点 focus {}→{entry_idx}，切换前 playing={:?}，窗口 {win_summary}",
            dest.display(),
            batch_len - 1,
            sess_focus.unwrap_or(usize::MAX),
            self.playing
        );
        self.extract = Some(ExtractJob {
            gen,
            entry_idx,
            dest,
            entry_name: name,
            phases: [(0, 0); ExtractPhase::COUNT],
            active_phase: None,
            pending,
            batch_len,
            started: std::time::Instant::now(),
            idle: false,
            cancel,
            rx,
        });
    }

    /// 每帧轮询解压任务状态：循环排空通道内全部消息（Progress 是覆盖语义，
    /// 排空中只留最新一条；FileDone/Done/Failed 逐条即时处理）
    pub(super) fn poll_extract(&mut self) {
        loop {
            let Some(job) = &mut self.extract else { return };
            let msg = match job.rx.try_recv() {
                Ok(m) => m,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    ExtMsg::Failed(format!("解压线程中断（条目 [{}]）", job.entry_name), false)
                }
            };
            let (gen, entry_idx, dest, entry_name) = (
                job.gen,
                job.entry_idx,
                job.dest.clone(),
                job.entry_name.clone(),
            );
            match msg {
                ExtMsg::Progress(phase, done, total) => {
                if let Some(j) = &mut self.extract {
                    // 记录当前段（无比值期顶栏兜底显示用）；进度为覆盖
                    // 语义，最近上报段即当前活动段
                    j.active_phase = Some(phase);
                    // 按段直写 (当前, 总量)：总量>0 时字节封顶（上报侧
                    // min 已保证，双保险）；总量=0 的段走活动指示不写比值
                    let slot = &mut j.phases[phase as usize];
                    slot.0 = if total > 0 { done.min(total) } else { done };
                    slot.1 = total;
                }
                    // 继续排空而非 return：Progress 若每帧只消费一条（10fps
                    // ≈ 10条/秒），高速率落地时通道积压分钟级——线程退出后
                    // 浮层仍转圈（用户误判会话活着，实际 alive 已 false）、
                    // Done 延迟不达，且下一次点击 spawn 新会话换 rx 时积压
                    // 连同 Done 被整个丢弃（"会话解净空闲退出"日志消失）
                }
                ExtMsg::FileDone(i) => {
                    // 批内条目落地：是当前期望目标则立即播放（预取的留在缓存里
                    // 供后续翻页命中），否则只记账。对比模式不自动播放——
                    // compare_tick 的落地检查按栏拾取（播放会劫持对比会话）
                    // 落地即置缓存命中位图（无论是否当前期望目标）：rename
                    // 成功才会发 FileDone，位图可信；后续批扫描/命中判定零 IO。
                    // 但发送（解码线程 rename 完成）与消费（poll_extract 每帧
                    // 才排空）之间有积压窗口，期间新批的 evict_if_needed 可能
                    // 已删掉该文件——置位前 exists 复核，防滞留 FileDone 复活
                    // 已逐出条目的位图（位图失真实测根因，DEVLOG §1.8）
                    if let Some(a) = self.archive.as_mut() {
                        if i < a.cached.len() {
                            let dest = cache::dest_path(
                                &cache::cache_dir(&self.cfg),
                                a.id,
                                i,
                                &a.entries[i].name,
                            );
                            if dest.exists() {
                                a.cached[i] = true;
                            }
                        }
                    }
                    let mut play: Option<(PathBuf, usize)> = None;
                    if let Some(j) = &mut self.extract {
                        if let Some(d) = j.pending.remove(&i) {
                            // 锚点落地但用户在看别处（回看中，keep 改写了期望
                            // 目标，下面的自动播放被吞）：置"解压完成待消费"
                            // 提醒——顶栏一键回锚点，避免解压成果闲置
                            if Some(i) == self.last_focus && i != j.entry_idx {
                                self.extract_ready = true;
                            }
                            // 缓存命中路径已直接播放该条目时不重播
                            // （重播会让视频闪断、图片重置动画）
                            if i == j.entry_idx && self.playing != Some(i) && self.compare.is_none()
                            {
                                play = Some((d, i));
                            }
                        }
                    }
                    // 对比栏落地事件：置位 landed 标志（本帧 poll_extract 先于
                    // compare_tick 执行，该帧 compare_tick 即拾取），替代旧的
                    // 每帧 fs::metadata 轮询
                    if let Some(s) = &mut self.compare {
                        for p in &mut s.panes {
                            if p.idx == i && !p.landed {
                                p.landed = true;
                            }
                        }
                    }
                    if let Some((d, i)) = play {
                        self.load_extracted(&d, i);
                    }
                    // 批完成（本批 pending 全部落地）：7z 真暂停驻留后解码
                    // 线程不再退出发 Done，原 Done 兜底逻辑移至此处执行；
                    // RAR 等旧格式 Done 仍会到达，由 idle 标志防重
                    let batch_done = self
                        .extract
                        .as_ref()
                        .is_some_and(|j| j.pending.is_empty() && !j.idle);
                    if batch_done {
                        if let Some(j) = self.extract.as_mut() {
                            j.idle = true;
                        }
                        // 兜底补播（原 Done 逻辑）：目标理论上已由 FileDone
                        // 播放（gen 匹配 = 期望未被后续重定向取代且未被批内
                        // 切走）；文件在而没播过才补。回看提醒挂起时让位
                        // （强切 = 把用户从回看内容拽回锚点）；对比模式不补播
                        if !self.extract_ready
                            && gen == self.next_gen
                            && self.playing != Some(entry_idx)
                            && self.compare.is_none()
                            && std::fs::metadata(&dest).is_ok()
                        {
                            self.load_extracted(&dest, entry_idx);
                        }
                        let (focus, win) = self.session_snapshot();
                        tracing::debug!(
                            "批完成（会话驻留）: 最后目标 [{entry_name}]｜锚点 focus={focus:?}，当前窗口 {win}，playing={:?}",
                            self.playing
                        );
                    }
                }
                ExtMsg::Done => {
                    // 回看提醒挂起（锚点落地被 keep 吞、待用户消费）时兜底
                    // 补播必须让位：此刻强切 = 把用户从回看内容拽回锚点，
                    // 还会经 load_extracted 清掉提醒——表现为"预取一完成
                    // 画面被拽走、顶栏按钮消失"
                    let reviewing = self.extract_ready;
                    self.extract = None;
                    // 会话空闲退出（targets 解空，线程已置 alive=false）。
                    // 显式留痕：此后 keep 分支（要求会话存活）失效，下一次
                    // 缓存命中点击会走 ⑤d 重新拉起预取会话并重写锚点——
                    // 没有这条日志，该转折在日志流里完全不可见
                    let (focus, win) = self.session_snapshot();
                    tracing::debug!(
                        "会话解净空闲退出（窗口清空）: 最后目标 [{entry_name}]｜锚点 focus={focus:?}，当前窗口 {win}，playing={:?}",
                        self.playing
                    );
                    // 兜底：目标理论上已由 FileDone 播放（gen 匹配 = 期望
                    // 未被后续重定向取代且未被批内切走）；文件在而没播过才补播。
                    // 对比模式不补播（compare_tick 落地检查拾取，播放会劫持会话）
                    if !reviewing
                        && gen == self.next_gen
                        && self.playing != Some(entry_idx)
                        && self.compare.is_none()
                        && std::fs::metadata(&dest).is_ok()
                    {
                        self.load_extracted(&dest, entry_idx);
                    }
                }
                ExtMsg::Failed(e, is_pwd) => {
                    self.extract = None;
                    if is_pwd {
                        // 内容加密条目（7z/RAR）：弹密码框，提交后重建 VFS 重试
                        self.pw_prompt = Some(PwPrompt {
                            kind: PwKind::Play(entry_idx),
                            input: String::new(),
                            wrong: true,
                        });
                    } else {
                        // 日志带完整上下文（压缩包/条目/目标路径）；
                        // 用户可见错误直接展示 VFS 层消息（其中已含条目与路径细节）
                        let arch = self
                            .archive
                            .as_ref()
                            .map(|a| a.name.as_str())
                            .unwrap_or("<未知压缩包>");
                        tracing::error!(
                            "解压失败: 压缩包 [{arch}] 条目 [{entry_name}] → [{}]: {e}",
                            dest.display()
                        );
                        self.set_err(format!("解压失败: {e}"));
                    }
                }
            }
        }
    }

    /// 密码提交后：带密码重开压缩包（重建 VFS）并重试播放指定 entry。
    /// 重开同样走后台线程（zip 密码校验在 open_job 线程内做，错密码不替换状态、直接重弹）
    pub(super) fn replay_with_password(&mut self, entry_idx: usize, pw: String) {
        let Some(arch) = self.archive.as_ref() else {
            return;
        };
        let path = arch.path.clone();
        let entry = arch.entries[entry_idx].clone();
        self.spawn_open(path, Some(pw), Some((entry_idx, entry)));
    }

    /// 播放已解压到本地的文件。视频走 mpv load_path；图片（纹理路由）停掉
    /// mpv 画面后从落盘文件后台解码——7z/RAR 图片的公共出口（解压落地
    /// FileDone、缓存命中、锚点回放都汇到这里）
    pub(super) fn load_extracted(&mut self, dest: &Path, entry_idx: usize) {
        // 后台完成装载上屏 = 新内容翻篇：清旧条目的红/绿消息
        self.error = None;
        self.notice = None;
        // 播放到锚点 = "解压完成待消费"提醒消费完毕（start_extract 缓存
        // 命中不经 play()，提醒按钮/B 键/悬浮按钮/列表点击最终都汇到这里）
        if self.last_focus == Some(entry_idx) {
            self.extract_ready = false;
        }
        self.playing = Some(entry_idx);
        self.dragging = false;
        // 先取 owned 元组结束不可变借用；无 archive（防御）退化为 mpv 直载
        let routed = self.archive.as_ref().map(|a| {
            (
                (a.id, entry_idx),
                crate::imgview::wants_texture(&self.cfg, &a.entries[entry_idx].name),
                a.entries[entry_idx].name.clone(),
            )
        });
        // 曾解码失败回退 mpv 的条目不再走纹理解码，直接落到下方 mpv 装载
        let routed = routed.filter(|(key, _, _)| !self.img_fallback.contains(key));
        if let Some((key, true, name)) = routed {
            // 图片：停 mpv 画面（可能有上一张视频/动图），落盘文件后台解码
            if let Some(p) = &self.player {
                p.stop();
            }
            let max_dim = self.cfg.image.image_max_dim;
            let src = ImageSource::File(dest.to_path_buf());
            // 记录解码源：放大到 1:1 附近时按需再解原图（image_view 触发）
            self.img_source = Some((key, src.clone(), name.clone()));
            if !self.img.has(key) && !self.img.is_pending(key) {
                self.img.request(key, src, max_dim, &name, IoClass::Decode);
            }
            self.img_view = ImgView::default();
            tracing::info!("图片装载: {name}");
            self.prefetch_images();
            return;
        }
        // raw 软解路由（§23.7）：落盘文件经同一判定真源分流到软解序列
        //（play_raw 内部对 File 源再核落盘完整性）；负缓存 / 不满足条件
        // 落下方 mpv 装载，并清残留序列
        if let Some(rl) = self.raw_soft_route_of(entry_idx) {
            let size = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
            self.play_raw(entry_idx, rl, size);
            return;
        }
        self.img.retain_raw_seqs(&[]);
        // 落盘视频走 mpv：同流式路径清快照防隔图闪现。
        // raw dump 同样解析预设（§4.5.2）：7z/RAR 无 zvf:// 流，走解压
        // 会话落地后播放，行为与流式一致（大小用落盘文件实长校验）
        self.hold_img = None;
        self.img_source = None;
        let raw_name = self
            .archive
            .as_ref()
            .map(|a| a.entries[entry_idx].name.clone())
            .unwrap_or_default();
        let raw_len = std::fs::metadata(dest).map(|m| m.len()).ok();
        let mut raw_opts = match self.raw_demux_opts(&raw_name, raw_len) {
            Ok(o) => o,
            Err(msg) => {
                self.set_err(msg);
                return;
            }
        };
        // 伪格式 bayer_auto16le：落地文件完整可读，读首帧探测排列
        //（探测读原始容器数据，在 bit_shift 分流之前完成，不受影响）
        if let Some(r) = raw_opts.as_mut() {
            if r.auto_bayer {
                match std::fs::File::open(dest) {
                    Ok(mut f) => resolve_auto_bayer(r, &mut f),
                    Err(e) => {
                        // 探测读失败不挡播放：按 RGGB 兜底
                        tracing::warn!("bayer 排列探测读失败，按 RGGB 兜底: {e}");
                        r.pixfmt = "bayer_rggb16le".into();
                        r.auto_bayer = false;
                    }
                }
            }
        }
        if let Some(p) = &self.player {
            let (opts, shift) = match raw_opts.as_ref() {
                Some(r) => (r.opts(), r.bit_shift),
                None => (String::new(), 0),
            };
            // per-file contrast 复位（先于 load/load_path；语义与流式装载一致）
            if let Some(arch) = self.archive.as_ref() {
                self.sync_player_contrast((arch.id, entry_idx));
            }
            if shift > 0 {
                // 慢路径 bit_shift 补齐：落盘文件注册为单文件 VFS 借道
                // zvf:// 装载，流层 ShiftReader 修正位移（与 zip 快路径同
                // 源实现）；缓存文件保持忠实拷贝，位移不落盘、不进缓存键。
                // id = hash(落盘路径)：逐文件唯一、跨重启稳定；不同 shift
                // 得到不同 URI（?s=N），mpv 播放缓存天然隔离。LRU 驱逐
                // 语义与 file:// 直读逐点一致（播放中句柄存活、切回重解
                // 后同路径覆盖注册项）。注册失败兜底走 file:// 直读旧行为
                //（取舍详见 doc/架构设计/13_渲染架构迁移.md §13.6）
                match crate::vfs::file_vfs::SingleFileVFS::open(dest.to_path_buf()) {
                    Ok(vfs) => {
                        let (id, _) = crate::player::stream_cb::register_with_progress(
                            std::sync::Arc::new(vfs),
                            dest,
                            &|_, _| {},
                        );
                        p.load(id, 0, &opts, shift);
                    }
                    Err(e) => {
                        tracing::warn!("单文件 VFS 注册失败，回退 file:// 直读: {e}");
                        p.load_path(dest, &opts);
                    }
                }
            } else {
                p.load_path(dest, &opts);
            }
        }
    }
}
