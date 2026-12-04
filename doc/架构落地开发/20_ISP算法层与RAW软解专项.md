> [返回目录](README.md)

## 20. ISP 算法层与 RAW 软解专项（2026-12-01 ~ 12-02：pipe 骨架 → 路由切换 → Bayer 域四站 → config 归属修正）

> 机制与链路见 [ARCHITECTURE §23](../架构设计/23_ISP算法层与RAW软解管线.md)
> （pipe 模型 / 无损 CSC / 路由即模态 / 多帧图片模型 / 统一键位 / 缓存键）；
> 本节记实现取舍、踩坑与测试方法。阶段 0 / 1 的 demosaic 内核优化历程在
> §23.5.2 已有记录，此处不重复。

### 20.1 阶段 2 落地取舍：序列二级表 + 独立 raw_lru，不动 ImgKey 元组

**需求**：软解 raw 的 N 帧 = N 张独立图片，进 ImageService 缓存体系，
帧步进走与图片翻页同构的 ±1 预取链，且所有影响像素的参数进缓存键。

**三个候选**：

| 方案 | 做法 | 结论 |
|---|---|---|
| A. 扩 `ImgKey` 元组加帧号 | `ImgKey = (u64, usize, Option<usize>)` | 否决：`ImgKey` 在 imgview / compare / panels / extract 几十处出现，全部改签名；图片 LRU / full-slot / orig-lru 的 `Copy` 语义都要跟着动 |
| B. 二级表 `HashMap<ImgKey, RawSeqState>` + 每序列 frames 表 | 序列状态与图片 LRU 并列，raw 帧纹理进图片 tex-lru | 部分采纳：二级表采纳；"进图片 tex-lru"落地时改为独立 `raw_lru` |
| C. 二级表 + 独立 `raw_lru` 队列 | 帧纹理按 `(ImgKey, frame_idx)` 存在 `RawSeqState.frames`，全局 `raw_lru: VecDeque<(ImgKey, usize)>` 控总量 | **采纳**：对图片 tex-lru 零扰动；raw 帧没有 full / orig 两档，不需要复用那套结构 |

**落地形态**（[imgview.rs](../../src/imgview.rs)）：

- `ImageSource::Raw(Arc<RawSeqInfo>)`，`RawSeqInfo { source, info: RawFrameInfo }`
  ——帧参数（w/h/pixfmt/bits/frame_bytes/frame_count）全在 `RawFrameInfo` 内
  （算法参数不在此：走全局 `[isp]`，见 20.14）；`Arc` 让对比模式 / 探针 /
  预取共享同一份；
- `RawSeqState { info, source, cursor, resolved, frames: HashMap<usize, RawFrameTex> }`，
  `RawFrameTex { contrast, isp_hash, tex, hist }`；
- `RawPending { at, decode_at, gen, token, class, isp: IspConfig, isp_hash, contrast }`
  ——在途占位**快照** `isp` 整份配置，poll 到读段完成时用快照起 worker，
  避免热重载后半途换参导致"哈希是旧的、像素是新的"；
- 请求窗口 `[cursor-1, cursor, cursor+1]`，当前帧 `IoClass::Decode`、邻帧
  `Prefetch`；幂等守卫三要素 `frame == cursor && contrast 相符 && isp_hash 相符`，
  不符则 `cancel_token` 旧占位重发。

**教训**：改一个核心类型（`ImgKey`）的签名前，先数它出现在多少个文件里——
超过一只手就换思路，用二级表旁挂而不是动主键。

### 20.2 路由即模态：`raw_soft_route_of()` 是唯一真源

**需求**（决议 #18）：走软解的 raw 整个归图片域——标签页归类、同类跳转、
显隐判据全部跟随，且随 config 热重载动态变化。

**实现**（[ui/extract.rs](../../src/ui/extract.rs)）：`raw_soft_route_of(entry_idx)
-> Option<RawLoad>` 一次完成"预设命中 → `raw_demux_opts` 解析 → `rawdec::raw_soft_route`
（`raw_pipe && soft_decodable && ≤ raw_max_pixels`）→ 不在 `img_fallback`"四步，
解析失败一律回 `None`（与"不命中"同义，不报错——mpv 路径会给出真正的错误回显）。

六个调用点全部查它，**不再各自判 `is_video_ext`**：

| 调用点 | 作用 |
|---|---|
| `play()` | 命中 → `play_raw()`（软解）；未命中 → 既有 mpv rawvideo 分支 |
| `rebuild_view`（[open.rs](../../src/ui/open.rs)） | `is_video = !entry_is_image_kind(i) && is_video_ext`，标签页归类 |
| `play_adjacent` / `playing_is_image`（[nav.rs](../../src/ui/nav.rs)） | 同类跳转序列 + 底栏显隐 |
| `prefetch_images` | 邻居命中则预取 Raw 源（流式 Stream / 落盘 File 均可，不完整则跳过） |
| `tex_image_key` | `img_fallback` 含 key → None（mpv 渲染）；否则 raw 游标存在且路由命中 → Some |
| `load_extracted` | 落盘后（7z/RAR 慢路径）同样走软解路由 |

**soft-decode 失败回退**：`poll_img` 收到 `ImgEvent::Failed` 且该 key 是 raw 序列
→ `img_fallback.insert(key)` + `img.retain_raw_seqs(&[])` + `self.play(key.1)`。
`play()` 再进 `raw_soft_route_of` 时因 `img_fallback` 命中而回 `None`，自然落到
mpv 分支——预设 opts / auto_bayer 探测 / bit_shift 流层全部复用，**零重复装载
代码**。负缓存让后续翻页不再反复尝试软解。

**走 mpv 前清空序列表**：`play()` / `load_extracted` 进 mpv 分支前
`retain_raw_seqs(&[])`，防止"上一个 raw 序列的纹理还挂在 raw_lru 里"跨模态残留。

**踩坑：默认 nv12 预设宽高为 0**。端到端测试 `raw_soft_route_is_modal` 首轮
断言失败——"默认 `raw_pipe` + nv12 + 小尺寸应命中软解路由"实得 None。根因：
内置 `*.nv12` 预设 `width = 0 / height = 0`，靠**文件名 `WxH` 兜底**解析；
测试文件名 `a.nv12` 没有尺寸 → `raw_demux_opts` 报"宽高无法确定" → 被
`raw_soft_route_of` 的 `.ok()?` 吞成 None。修法：测试文件改名 `a_64x48.nv12`
走文件名兜底。**教训**：`.ok()?` 吞错是路由层刻意的设计（不命中即回 mpv），
但排查时要先看 `tracing` 日志里的 `raw_demux_opts` 原因，不要假设"默认预设一定
能解析"。

### 20.3 统一键位：←/→ 退场后的"失效"要显式返回 false

**需求**（决议 #17）：单图态 ←/→ = 帧步进，单帧 / 普通图片时**失效**（不再翻
文件），翻文件统一 PgUp/PgDn。

**实现**（[ui/nav.rs](../../src/ui/nav.rs) `handle_shortcuts`）：`img_mode` 下
←/→ 不再直接 `play_adjacent`，而是置 `step_frame = ∓1`；消费处调
`App::raw_frame_step(delta) -> bool`——只有**多帧 raw 序列**才消费并返回 true，
否则 false 且**什么都不做**（不翻文件）。对比模式（[compare.rs](../../src/ui/compare.rs)）
含多帧 raw 栏时 Space 走 `raw_step` 而非 `compare_slide`；`slideshow_tick`
对多帧 raw 同样逐帧。

**取舍**：曾考虑"←/→ 在普通图片上保留翻文件、只在 raw 上翻帧"——否决，
那正是用户要消除的"两套心智"。失效即失效，PgUp/PgDn 在所有模态恒可用。

### 20.4 看门狗分段：raw 读段与解码段的计时起点

复用图片看门狗模型（[DEVLOG §18](18_IO调度层接入专项.md)）：`RawPending`
同时记 `at`（登记时刻）与 `decode_at`（读段完成、worker 起跑时刻）；poll 时
`decode_at` 为 None 则按 `FULL_READ_TIMEOUT`（30s）算读段超时，Some 则按
`PENDING_TIMEOUT`（10s）算解码段超时。24MP bayer gradient ≈ 0.9s，10s 余量足够；
超时释放占位并报 `Failed`（走 20.2 的回退链）。

### 20.5 阶段 3 ①（首版，已被 20.14 推翻）：`[[raw.demux]]` 内嵌 `[raw.demux.isp]` 的 TOML 归属

> **本节记录的是被否决的首版设计**，保留作取舍过程。最终形态见 20.14：
> demosaic / BLC / AWB / WBC 全部归 `[isp.*]` 全局节，本节的 `RawIspParams` /
> `[raw.demux.isp]` 已整体删除。

**需求（首版理解）**：demosaic 算法按预设独立配置（不同机型 dump 用不同算法）。

**TOML 事实**：`[[raw.demux.isp]]` 这种写法不存在；预设级子表写法是

```toml
[[raw.demux]]
match = "*.raw"
pixfmt = "bayer_auto16le"
[raw.demux.isp]       # 归属最后一个数组元素（TOML 规范：表头绑定到最近的 [[数组]] 元素）
demosaic = "bilinear"
```

serde 侧 `RawDemux { isp: RawIspParams }` 加
`#[serde(default, skip_serializing_if = "RawIspParams::is_default")]`——省略即默认、
默认不序列化（模板防漂移测试的 `to_string` 回写不会多出空 `[raw.demux.isp]`）。

**非法值容错**：首版 `DemosaicAlgo` 用 `deserialize_with = "de_demosaic"`——非法
字符串不让整份 config 反序列化失败，而是 `tracing::warn!` 后回退 gradient。
（20.14 后改为与 denoise 同款的 `algo_str: String` + `parse()` 回退 + `validate()`
加载期 WARN，反序列化函数删除。）

**为何被否决**（用户三轮递进）：
1. "AWB / WBC / BLC 的配置项要按每个模块分别属于自己的 struct" → 首版把四键
   平铺在 `RawIspParams` 一层，不符合 #25"每算法一个子节 + 独立 struct"；
2. "按 config 里已有的算法模块走，参考 isp.denoise——awb wbc blc 本质上都是 isp
   层的标准算法模块，和 raw demux 没关系" → 子表迁到 `[isp.blc]` / `[isp.awb]` /
   `[isp.wbc]`，但 demosaic 仍留在预设级；
3. "为什么 `[raw.demux.isp]` 有个 isp 段？raw demux 不是只是用来判断预设的吗？"
   → demosaic 也迁出，`[raw.demux.isp]` 整个删除。

### 20.6 config bool 键 0/1 别名：`deserialize_any` visitor

**需求**（用户 2026-12-02）：bool 配置项可写 `0` / `1` 作为 `false` / `true`。

**实现**（[config.rs](../../src/config.rs) `de_bool`）：`Deserializer::deserialize_any`
配自定义 `Visitor`，`visit_bool` 直通、`visit_i64` / `visit_u64` 只认 0 / 1、
`visit_str` 认 `"true"` / `"false"` / `"1"` / `"0"`，其余 `E::custom` 报错。
逐字段标注 `#[serde(deserialize_with = "crate::config::de_bool")]`：
`[cache]` 2 个、`[player]` 1 个、`[image]` 2 个、`[ui]` 2 个、`[isp]` 顶层
`raw_pipe` + `denoise.bypass` + `sharpen` 4 个 dump + `antiring.bypass` + `ccm.bypass`。

**为何不认 `2` / `"yes"`**：§7 格式选型明文规避 YAML 裸标量陷阱（`yes/no`
变布尔）；只开 0/1 这一个口子，语义唯一、不引入"任意非零即真"的 C 式歧义。

**为何不派生宏 / 泛型字段类型**：字段类型保持 `bool`（下游代码零改动），
只在反序列化入口放宽——比自定义 `Bool01` newtype 少一层 `.0` / `.into()`。

**测试** `bool_alias_0_1`：各节 bool 写 `0` / `1` / `"1"` 均正确解析；`2` /
`"yes"` 报错；空 toml 等于 `Config::default()`。

### 20.7 测试踩坑：并行测试共用 temp 目录竞态

**现象**：`rawseq_哈希敏感度` / `rawseq_容量逐出与失效` 单独跑通过，全量
`cargo test` 时随机超时（`spin_until` 等不到就绪）。

**根因**：`raw_svc()` helper 为每个测试建独立 `ImageService`（各自 temp 缓存
目录），但 temp 目录路径用固定名 `archview_rawseq_test`——并行测试同时
`remove_dir_all` 同一路径，一方刚写完的 nv12 夹具被另一方删掉，读段报错。

**修复**：原子计数器 `AtomicUsize` 给每个测试独立目录
`archview_rawseq_{n}`；`spin_until` 带 8s 超时并在超时时 panic 打印
pending / frames 状态便于定位。

**教训**：单测里凡是"全局唯一名"的资源（temp 目录、固定端口、注册表键），
并行测试一定撞；用进程内原子计数器 + Drop 清理。

### 20.8 覆盖矩阵（本次新增）

| 测试 | 位置 | 钉死的行为 |
|---|---|---|
| `raw_soft_route_路由矩阵` | rawdec.rs | 三入口（bayer / nv12 / gray）× `raw_pipe` 开关 × `raw_max_pixels` 边界：6000×4000 恰 24M 放行、6001×4000 回 mpv；不支持的 pixfmt 恒回 mpv |
| `raw_soft_route_is_modal` | ui/tests.rs | 端到端：目录模式 nv12 三帧 + jpg → 默认 nv12 归图片页；`play` 走软解、`img_source` 为 Raw；←/→ 步进游标；关 `raw_pipe` 后归视频页且序列表清空；`img_fallback` 含 key 归视频类 |
| `rawseq_游标与预取链` | imgview.rs | 游标 ±1 钳制；请求窗口 `[c-1, c, c+1]`；邻帧 Prefetch 类、当前帧 Decode 类 |
| `rawseq_哈希敏感度` | imgview.rs | 全局 `IspConfig` 任一字段变（含 `[isp.demosaic]` 算法）/ contrast 变 → 同帧重解（pending 重登记） |
| `rawseq_容量逐出与失效` | imgview.rs | `raw_lru` 全局帧数 ≤ cap；当前显示帧不被逐出；`invalidate` / `retain_raw_seqs` 清理 |
| `rawseq_失败事件` | imgview.rs | 游标帧读失败 → `ImgEvent::Failed`；预取帧失败静默（不报事件、不清当前帧） |
| `isp_bayer_sections_parse` | config.rs | `[isp.blc]` / `[isp.awb]` / `[isp.wbc]` / `[isp.demosaic]` 四节解析；省略默认；非法 algo 回退 gradient + `validate()` WARN；大小写不敏感；序列化往返 |
| `bool_alias_0_1` | config.rs | 全部 bool 键 `0/1/"1"` 别名（含 Bayer 四站 `bypass`）；`2` / `"yes"` 报错；空 toml = default |
| `estimate_ob_四相位分位数` | bayer/black_level.rs | 底噪 + 大幅信号场景：1% 分位落底噪桶下界（±桶宽），per-CFA 分别命中 |
| `black_level_默认不扣` / `手动扣减` / `bypass不登记` | bayer/black_level.rs | 默认像素原样 + `blc_estimate` 边车；手动统一减、saturating 钳 0；bypass 站不登记 |
| `gray_world_四排列同增益` | bayer/awb.rs | R=788 G=1108 B=672 → rgain 1.406 bgain 1.648，四排列同值；全黑恒等 |
| `awb_站开关` | bayer/awb.rs | 开 → 产边车不改像素；关 → 无边车 |
| `wbc_awb接管` / `手动与直通` / `钳满量程` / `bypass与awb依赖` | bayer/wbc.rs | AWB 边车优先（手动 9.0 被忽略）；手动直接作用；恒等直通；clamp 到 bits 满量程；WBC bypass 但 AWB 开 → 强制登记 |
| `run_bayer_黑电平与白平衡链路` | isp/mod.rs | 模拟 cmodel 四相位均值：默认偏绿 + 估计推荐；AWB 接管后 RGB 中性；手动 BLC+WBC 中性 |
| `demosaic_解析与bayer哈希` | isp/mod.rs | `DemosaicAlgo::parse` 回退（非法 / 空串）；Bayer 四站任一字段变更 → `IspConfig::hash_key` 变 |
| `build_pipe_站序列快照` | isp/mod.rs | Bayer 入口四站顺序 + `bypassed()` 含 AWB（默认关）；`demosaic.bypass = true` → build Err；`IspConfig::OFF` 下 `bypassed()` = AWB + 四 rgb 增强站 |

全量：`cargo test --bin archview` → **333 passed / 0 failed / 2 ignored**
（项目为 bin crate，`--lib` 会报 "no library targets found"）。

### 20.9 偏绿排查：demosaic 已接线，缺的是白平衡（2026-12-02）

**现象**：用户拖入 `640x360.raw`（cmodel dump，12bit 低对齐 RGGB）走软解，
画面整体绿色，与 mpv rawvideo 伪色直读"一样绿"。用户怀疑 demosaic 没接线。

**排查链**（三轮，每轮用日志 / 真实数据收敛）：

1. *路由层*：首份日志里同一文件两次打开一次「raw 软解直显」一次只有「bayer
   排列探测」（mpv 路径）——排查 `raw_soft_route_of` / `img_fallback` 污染
   全部排除（e2e 复现证明翻到邻居不写负缓存）。用户重新完整复现的日志显示
   软解链路完整：IO 入队 → 排列探测 → 读毕 → denoise/sharpen → 纹理就绪。
2. *pipe 层*：`build_pipe(Bayer16)` 恒登记 `Demosaic`，`convert_frame` 走它；
   `pixel_data_from_frame` 对 `bayer_rggb16le` 正确产出 `Bayer16{bits:12}`。
3. *数据层*：读真实文件统计——u16 范围 252~4092（12bit 低对齐，`bit_shift=4`
   正确）；CFA 四位置均值 **R=788 G=1108 B=672**；pipe 输出 RGB 均值
   R=48 G=68 B=41。手动按 G 均值做灰世界 WB 后 R=67 G=69 B=67——**绿色消失**。

**根因**：demosaic 只插值不改变通道比例，绿色来自传感器原始响应 G 显著高于
R/B。缺的是 Bayer 域 ISP 前端站（黑电平 + 白平衡），不是 demosaic 问题。

**教训**：*"两条路径一样错"是数据问题的强信号*——mpv 与软解实现完全独立，
同一偏色说明问题在输入数据而非任一实现。先统计数据（通道均值）再怀疑代码。

### 20.10 自动 OB 两轮被否：估计不可信 + 平坦场退化（2026-12-02）

**首版**：`black_level = 0` 自动估计并施加（1% 分位），真实 640x360 得
Gr=216 / R=152 / B=132——用户预期 ~60。差异来源：该 dump 无光学黑区，最暗 1%
已是信号。

**二版**：加护栏 `≤ 中位数 × 25%` 防平坦场扣光——单测立刻暴露：纯常量场
1% 分位 = 中位数，护栏只能把"全扣光"缓解为"扣 3/4"，仍不正确；且护栏阈值
本身是拍的。**用户决议**：BLC 是传感器标定量，估计不可信就不该作用像素——
改为**只推荐不施加**，`black_level = 0` 默认不扣，INFO 报估计值供手填。

**教训**：*"能算出来"不等于"该用"*。估计器在真实数据上与先验差一个量级时，
正确做法是降级为提示，不是加护栏硬凑。

### 20.11 WB 相乘 → 接管：语义二选一（2026-12-02）

首版单站 `wb.rs`：`final = manual × auto`。用户指出：填了平台标定值再开 AWB
会双重校正；且 `wb = [r, g, b]` 三元数组不符合 ISP 习惯（rgain / bgain）。
重构为 `awb.rs`（灰世界，只算 rgain / bgain 产 `Frame::awb_gains` 边车，**不
改像素**）+ `wbc.rs`（施加 `rgain` / `bgain`；`awb_gains` 边车存在则优先，
用户配的值无效）。首版字段挂在 `RawIspParams`（`awb: bool` / `rgain: f32` /
`bgain: f32`），20.14 后拆为 `AwbConfig { bypass }` + `WbcConfig { bypass, rgain,
bgain }`（开关语义与其它站对齐：`awb` 布尔键改为 `bypass`，默认 `true`）。
中间态 `WbAuto` 枚举（`"gray_world"` / `"off"` 字符串容错）随之删除——bool +
`de_bool` 的 0/1 别名已够。

### 20.12 pipe 日志统一口径（2026-12-02）

用户要求：每个模块 INFO 报是否 bypass + 耗时，DEBUG 报站内细节。

**实现**：`Pipe` 新增 `bypassed: Arc<[&'static str]>`——`build_pipe` 的增强站
统一经内部 `gate()`：登记或记名。`Pipe::run`：

```
[isp] Bayer16→Rgb8 Raw 640×360：登记 [bayer::black_level → bayer::awb → bayer::wbc → bayer::demosaic → csc::rgb8→yuv444 → yuv444::denoise[guided] → yuv444::sharpen → csc::yuv444→rgb8] ｜ bypass [rgb::ccm]
[isp]   bayer::black_level 0.8ms  BLC 未配置（不扣），估计 Gr/R/B/Gb=216/152/132/216——推荐填入 [isp.blc] black_level
[isp]   bayer::awb 0.3ms  AWB rgain=1.401 bgain=1.649
[isp]   bayer::wbc 1.2ms  rgain=1.401 bgain=1.649
[isp]   bayer::demosaic 118.7ms  Gradient
[isp]   csc::rgb8→yuv444 3.1ms
[isp]   yuv444::denoise[guided] 7.9ms
[isp]   yuv444::sharpen 14.2ms
[isp]   csc::yuv444→rgb8 2.8ms
[isp]   合计 149.0ms
```

- 边车摘录由 `stage_detail(name, frame)` 拼进站行（BLC 估计 / AWB 增益 /
  WBC 增益 / demosaic 算法）——省一行单独 debug；
- `run 期 skip [...]`（antiring 前级边车缺失等）与 `bypass [...]`（build 期
  过滤）分开报：前者是数据依赖、后者是配置决定；
- 注意 `bypassed` 只含**进入 `gate()` 的站**——`IspConfig::OFF` 下 denoise /
  sharpen 根本不在路径上（Rgb8 汇合点不做正 CSC），不会出现在 bypass 列表，
  快照测试需按此写；
- 各站原有分散的 `tracing::debug!("降噪[导向]耗时…")` 删除，避免双打。

**代价**：raw 逐帧翻页时每帧 ~10 行 INFO。用户明确要这个粒度（"看日志知道
每个模块有没有跑、花了多久"），接受。

### 20.13 warning 清理口径（阶段 2 / 3 接线后）

阶段 2 / 3 接线完成后，原 15 个 warning 中 8 个（`hash_key` ×4 / `Pipe::len` /
`Pipe::tier` / `DemosaicAlgo::parse` / `Cfa::from_mode|name`）因被真正调用而消失；
剩余纯残留按三档处理——**确定无用则删**（`DemosaicAlgo::as_str`、
`DumpFlags.shoot` 死字段、demosaic.rs 顶部未用 import）；**仅测试用则
`#[cfg(test)]`**（`demosaic_gradient::weight_q48`）；**通用访问器暂留则
`#[allow(dead_code)]` + 注释**（`Frame::size` / `Plane::get` / `Rgb8::px_mut` /
`PixelData::size|into_yuv444`）。`cargo build` 现仅剩 build.rs 复制 dll 的信息性 warning。

### 20.14 config 归属修正：删 `RawIspParams` / `[raw.demux.isp]`，Bayer 四站归 `[isp.*]`（2026-12-02）

**触发**：用户看到 20.5 / 20.11 两轮后的 config 形态——`[isp.blc]` / `[isp.awb]` /
`[isp.wbc]` 三节已迁出，但 demosaic 仍以 `[raw.demux.isp]` 表内嵌表挂在预设下。
用户三连问："`[raw.demux.isp]` 有个 isp 段？不需要这样加，raw.demux 和 ISP 算法
不要混在一起……raw demux 不是只是用来判断预设的吗？"

**决议（#32）**：`[[raw.demux]]` 只回答"这个文件是什么容器"（pixfmt / 宽高 /
fps / bit_shift）；demosaic / BLC / AWB / WBC 都是 isp 层标准算法模块，与
`[isp.denoise]` 平级、各自独立 struct 定义在站文件。设计层面站得住的理由：
①职责单一——容器解析 vs 算法参数本就两类东西；②BLC / WB 的真实取值来自**标定**
（手填）或**逐帧统计**（AWB），没有"按预设切换"的真实需求；③每算法一个 struct
才配得上 #25 的"config 编辑器按节直达站文件"。

**改动清单**（代码侧）：

| 文件 | 删 | 加 / 改 |
|---|---|---|
| `isp/mod.rs` | `RawIspParams` struct + impl、`de_demosaic`、`Frame::raw_isp` | `IspConfig` 加 `demosaic: DemosaicConfig` / `blc` / `awb` / `wbc` 四子节（`OFF` / `hash_key` / `validate` 同步）；`build_pipe` Bayer 分支四站全走 `gate()` + demosaic `bypass → Err` 守卫；`stage_detail` 改读 config |
| `isp/bayer/demosaic.rs` | — | `DemosaicConfig { bypass, algo_str }` + `algo()` + `hash_key()`（从 mod.rs 的 `de_demosaic` 容错改为 `parse()` 回退，与 denoise 同款） |
| `isp/bayer/{black_level,awb,wbc}.rs` | 读 `frame.raw_isp` | 读 `cfg.blc / awb / wbc`；`AwbConfig { bypass }` 默认 `true`（原 `awb: bool` 默认 false 极性反转——自动接管型模块显式 opt-in） |
| `config.rs` | `RawDemux.isp` 字段、模板 `[raw.demux.isp]` 说明段与示例、`raw_demux_isp_per_preset` 测试 | 模板 `[isp]` 块加四节（按管线序排在 sharpen 前）；`default_template_matches_config_default` 节头列表加四节；新测试 `isp_bayer_sections_parse`；`bool_alias_0_1` 加四站 |
| `rawdec.rs` | `RawLoad.raw_isp` / `RawFrameInfo.raw_isp` / `RawFrameInfo::isp_hash()` / 测试 4 处字面量 | `RawFrameService::request` 改 `self.isp.hash_key()` |
| `imgview.rs` | `raw_hash()` 里 `info.isp_hash()` 合成、测试 `raw_isp:` ×3 | `raw_hash()` 单源 = `self.isp.hash_key()`；`rawseq_哈希敏感度` ③ 改 `set_isp` 改 `demosaic.algo_str` 验证重发 |

**踩坑**：
- `IspConfig::OFF` 常量首版把 blc / awb / wbc 写了两遍（上一轮编辑残留），
  struct 字面量重复字段编译错——常量块没有 `..Default::default()` 兜底，加字段时
  要检查是否已存在；
- `build_pipe_站序列快照` 有一处 `bypassed()` 断言写的是 Raw 档早期版本
  （只列 `["bayer::awb", "rgb::ccm"]`），漏了 resize / antiring / contrast 三个
  Raw 档不登记的站——与本次改动无关的陈旧断言，顺手修正。

**验证**：`cargo test --bin archview` 333 passed / 0 failed；`cargo build --release`
零 warning（14:36）。

**教训**：*用户三次递进否决同一块设计，说明根因是职责划分而非细节*——第一次
（拆 struct）和第二次（迁子表）都只改了形态，第三次才把"预设 = 容器解析"
这条边界划清。设计阶段应先问"这个节回答什么问题"，再决定键放哪。

### 20.15 "人脸发蓝、黄蓝颠倒"：CFA 自动探测把 BGGR 判成 RGGB（2026-12-02）

**现象**：640x360 cmodel dump（真实 BGGR）软解后人脸发蓝、黄色变蓝。日志
`bayer 排列探测: bayer_rggb16le`，AWB `rgain=1.600 bgain=2.044`。

**排查**：先怀疑 CSC 矩阵（`csc::rgb8_to_yuv444` 有 `色度符号_bt601方向` 单测
钉死方向，排除）、demosaic 通道映射（`cfa_channels_四排列通道分布` /
`px_type_与bayer_mode_xor等价` 单测覆盖四排列，排除）——算法层四处都查不出
R/B 对调的可能，剩下的只能是**输入排列本身就错了**。回看日志：探测结果
RGGB，用户确认实为 BGGR。RGGB 与 BGGR 的 2×2 块 R/B 位置**正好互换**——
demosaic 后整幅图 R↔B 对调；灰世界 AWB 再把错位的通道拉成中性，所以看不出
"整图偏色"，只在肤色这种 R 高的物体上暴露为蓝。日志里 `rgain=1.600 >
bgain=2.044` 也不对劲——真实 cmodel 数据是 R=788 B=672，R 位更亮、增益应
更小（1.40 / 1.65），对调后才是 1.60 / 2.04。

**根因**：`detect_bayer_layout` 的 ② R/B 判别只凭"均值大者判 R"——假设自然
图像 R>B。无标定 RAW 的传感器原始响应（量子效率 + 滤色片透射率）不保证
这一点。① G 对角判别是稳健的（同通道均值差只剩涨落），② 是纯启发式。

**处置**：不改探测算法（没有可靠的无标定 R/B 判据——加启发式只会换一种
误判）。用户侧对策：**已知机型的预设显式写 `pixfmt = "bayer_bggr16le"`**，
`bayer_auto16le` 只给排列未知的场景。设计文档 23.6.3 补了这条限制说明。

**教训**：*"算法层全对"不等于"链路全对"*——排查顺序应是**输入元数据 →
算法**，而不是反过来。CFA 排列是上游断言的事实，它错了后面每一步都"正确地"
算出错的结果；日志里第一个 INFO 行（探测结果）比后面所有站行都值钱。

### 20.16 `auto_blc`：给估计器一个显式开关（2026-12-02）

20.10 把自动 OB 否决成"只推荐不施加"后，用户追加需求："加一个 auto_blc 参数，
使能时用自动探测的参数覆盖用户配置"。与 20.10 不冲突——否决的是**默认**
自动施加，现在把同一估计器降为显式 opt-in 的开关：

- `BlackLevelConfig` 加 `auto_blc: bool`（默认 false，`de_bool` 0/1 别名）；
- `run`：`auto_blc` → 施加 `estimate_ob` 的 per-CFA 四元（**不是**统一值——
  比手动的 `[black_level; 4]` 多一层相位底噪差异校正）；否则 `black_level > 0`
  → 统一值；否则不扣。三者互斥，`auto_blc` 优先级最高；
- `stage_detail` 加分支：`BLC 自动 per-CFA Gr/R/B/Gb=…`，与手动 / 未配置
  两种文案区分开；
- 哈希：`auto_blc` 进 `BlackLevelConfig::hash_key`（影响像素）。

**单测** `black_level_auto覆盖手动`：配 `black_level = 999` + `auto_blc`，断言
施加值 = 估计值且 ≠ 999；扣完后对结果再估一次，四相位 1% 分位归 0（底噪已
扣到 0 桶）。平坦场扣黑的风险在 config 注释与设计文档明示，不再加护栏。

### 20.17 `rgb::gamma` 站：RGB 域亮度调节（2026-12-02）

用户："能不能增加一个在 RGB 的 gamma 模块用来调亮度"。落地按 23.2 的文件
粒度约定：新建 `isp/rgb/gamma.rs`（站 + `GammaConfig` 同文件），
`build_pipe` rgb 域登记一行 `ccm → gamma → resize → antiring → contrast`。

- 曲线 `out = 255 × (in/255)^(1/γ)`，256 项 LUT（`run` 内按 cfg 现算 256 次
  `powf`，相对 O(n) 像素可忽略），像素侧复用 `contrast::apply_lut_rgb8`
  纯查表；
- **位置在 CCM 后、resize 前**：像素值变换与分辨率无关，放大前做 O(源像素)
  更省；在 CCM 后是因为 CCM 是线性校正、gamma 是非线性观感调整，顺序反了
  会把非线性混进 CCM 的线性假设；
- `bypass()` = `is_identity()`：`bypass || γ≈1`——γ=1 数学上就是恒等映射，
  没有 CCM 那种"矩阵内容与登记与否正交"的问题，隐式判据无歧义（决议 #34，
  #28 的唯一例外）；
- 非法 γ（NaN / ≤0）LUT 回落恒等，不报错。

**单测**：`gamma_lut_方向端点单调`（γ=2 提亮中间调、端点 0/255 不动、单调、
γ=2 → γ=0.5 往返 ±1、非法值恒等）、`gamma_站登记与改写`（γ≠1 登记 + 像素
改写、bypass 不登记、哈希敏感）；`build_pipe_站序列快照` 加 γ=2.2 的 Full
档站序（`… → rgb::gamma → rgb::resize → rgb::antiring`）与默认 γ=1 进
`bypassed` 断言；`hash_key_参数敏感` 加 gamma / bypass；config 侧模板
`[isp.gamma]` 节 + `bool_alias_0_1` 加 `bypass = 1`。

**与 contrast 的分工**（两者都是 RGB 域逐通道 LUT，用户容易混）：contrast
（W/S 快捷键，per-file，不进 config）绕 127.5 锚点拉斜率——黑还是黑白还是
白，中间调 128 不动；gamma 搬中间调，端点不动。画面"发灰"用 gamma、"太平"
用 contrast。

### 20.18 raw 软解快翻页占位文字叠字（2026-12-02）

**现象**：raw 走 isp pipe 软解时快速翻页（PgDn 连按 / 滚轮），媒体区中央两行
文字重叠——"点击左侧列表中的视频/图片开始播放"（垫底占位）与"正在解码图片…
已等待 Ns"（解码提示）同中心叠在一起。

**根因**：两个绘制判据同时成立、互不知情：

- 媒体区垫底占位文字（`panels.rs` video_area 的 `else` 分支，`!overlay_job`
  即画）**每帧无条件绘制**，设计假设"必然被后续 mpv PaintCallback / 图片
  mesh 盖住"——它自己不看播放/解码状态；
- raw 软解翻页帧：`play_raw` 已置 `playing` 并登记序列（`tex_image_key()`
  立即返回 Some），但游标帧还在 isp pipe 软解中（`frame()=None`），且 mpv
  已 `stop()` 无画面——两样覆盖物都不存在；
- 此时 `image_view` 的 `frame()=None` 分支只有 `hold_img` 快照 <2s 才画覆盖性
  画面（旧图 mesh）；快翻页时快照 `since` 早已超 2s（或首图无快照），走
  "正在解码图片…"分支——那只是一行 300×30 的裸标签，**挡不住**底下 400×30
  的垫底占位，于是两行同中心（都在 `video.center()`）叠字。

**修复**（沿用 imgview 防闪思路，不动垫底文字分支）：

1. 上一帧快照保留时长从写死 2s 提为 config `ui.decode_hold_secs`（默认 2s）
   ——下一帧就绪前持续原样显示上一帧，raw 软解逐帧的慢路径不再中途露馅；
2. 超时（或首图无快照）后退回的提示改为**覆盖层**：不透明底
   （`extreme_bg_color` 圆角矩形，420×40 盖住垫底 400×30）+ 文字；raw 序列
   文案区分"正在软解…"，普通图片维持"正在解码图片…"。

首版修复曾试图给垫底文字分支加 `playing.is_some()` 守卫（不画即无叠字），
被否：垫底文字是"无画面可挡"态的兜底，不该知道播放细节；叠字的责任在
解码提示不是覆盖性画面。教训：**依赖"后续画面覆盖"的垫底绘制，任何同区域
的提示性绘制都必须自带不透明底**，裸标签只适用于确定无垫底文字的区域。

**验证**：快翻 raw（hold 超时→覆盖层单行、无叠字；hold 内→旧图持续）；普通
图片首图解码期同覆盖层；`cargo test --bins` 337 通过。

### 20.19 raw_pipe=0 时对比模式软解走最小通路（2026-12-03，决议 #37）

**背景**：`[isp] raw_pipe = 0` 时单图态 RAW 走 mpv rawvideo 原始数据直出
（未经 ISP 增强），但对比模式的 raw 栏入口只看预设命中（不查 `raw_pipe`），
软解仍跑 `Tier::Raw` 全量 pipe（Bayer 四站 + `[isp.*]` 增强站）——同一条目
单图与对比两模态画面体验不一致。

**修复**（单点，[`decode_checkpoint`]）：

1. `decode_checkpoint` 按 `isp.raw_pipe` 路由 tier：true → `Tier::Raw`
   （原行为，单图态软解链路仅 raw_pipe=true 可达，不受影响）；false →
   `Tier::Hist` 最小通路（仅结构站 + contrast，demosaic 强制 bilinear，
   与 `hist_frame` 同款）。单图态与对比视图共用本函数，改动一处两链生效；
2. `IspConfig::hash_key()` 加 `raw_pipe`：它虽是路由开关，但决定软解 pipe
   的 tier → 像素产物随其变化。不入哈希则热重载 raw_pipe 切换后，对比帧表
   /checkpoint 按旧哈希命中，残留全量 pipe 产物。

`IspConfig::OFF`（raw_pipe=false）随之自然落入 Hist 档——与"全关档"语义
吻合，既有测试断言不受影响（OFF 下 hist 与 raw 的站序等价）。

**验证**：`cargo check` 通过；`cargo test` 339 passed（沙箱外；沙箱内
dir_vfs 两个临时目录清理测试因环境误报失败，与本次改动无关）。

### 20.20 20.19 修复不彻底：Hist 档 Bayer 域 BLC/AWB/WBC 仍在跑（2026-12-04）

**现象**：raw_pipe=0 实测对比模式日志仍见 `bayer::black_level → bayer::awb
→ bayer::wbc → bayer::demosaic` 四站全部登记执行（`BLC 自动 per-CFA`、
`AWB rgain=…`、WBC 施加增益）——用户报"对比模式还是走了 BLC AWB 一堆算法"。

**根因**：20.19 把 tier 路由到了 `Tier::Hist`，但 `build_pipe` 的 Bayer16
入口分支对 BLC/AWB/WBC 的登记只调 `gate()` → 各站 `bypass()` 只看自己的
config 开关（`_tier` 被忽略）。Hist 档当时的强制 bypass 只覆盖了 RGB 域
（denoise/sharpen 用 `enhance_tier=Base` 借道、ccm/gamma/resize/antiring
显式短路）——**Bayer 域四站里只拦了 demosaic 之外的没有拦**，即三站漏网。
路由改动换汤不换药，像素校正照跑。

**修复**（单点，`build_pipe` Bayer16 分支）：`hist_mode` 时 BLC/AWB/WBC
build 期强制 bypass（站名进 `bypassed` 供日志），只留 demosaic 转域结构站
（Bayer16→Rgb8 必需）。语义依据：mpv rawvideo 直出画面未经这些像素校正，
Hist 档"与 mpv 直出同源"就要求它们不登记——与 ccm/gamma 的 hist 强制
短路同构。与 demosaic 的"结构站不能 bypass"正交。

**测试**：
- isp 快照测试补 Hist 档 Bayer 入口断言（auto_blc + AWB 全开配置下
  `names() == [bayer::demosaic, rgb::contrast]`，bypassed 含三站；对照
  Raw 档同配置四站照常登记）；
- rawdec 新增 `decode_checkpoint_raw_pipe0_最小通路不受校正增强开关影响`：
  raw_pipe=0 时开关 on/off 产物逐位一致、raw_pipe=1 对照可区分。
  （测试数据教训：bayer 16×16 用 u16 全域随机值会让 gradient 内核 Q48
  权重×色差乘积 i64 溢出 panic——测试数据按真实 dump 12bit 量级构造）

**验证**：`cargo test --bins` 340 passed。


