# DEVLOG — 修复记录 / 需求变更细节 / 踩坑手册

> 定位：[架构设计](../架构设计/README.md)（原 ARCHITECTURE.md，按节拆分）的**落地篇**。
> 两个目录职责互斥——架构设计目录只记"为什么这么设计"（机制、决策、不变量），
> **本目录记"具体怎么做的"**：需求变更细节、代码实现细节、
> **修复记录**（现象 → 根因 → 修复 → 教训）、**踩坑点**（带回归测试钉死）、
> **排查手册**（日志关键词对照，现场 grep 对号入座）、
> **测试方法**（运行方式、覆盖矩阵、headless e2e 原理）。
> 本目录不写宏观机制设计。
>
> 交叉引用约定：架构文档引本文用 `DEVLOG §N`，本文引架构用 `ARCHITECTURE §N`。
> 文档同步维护规则见下方「维护约定」。

## 目录

| 专题 | 内容 | 对应架构章节 |
|---|---|---|
| [§1 大包性能专项](01_大包性能专项.md) | 大包性能专项修复（Phase 2）：folder 直达 / ZIP 头 / 虚拟列表四坑 / 上游预取预算收向写反（1.6）/ 解压会话批边界真暂停（1.7）/ 缓存位图失真 exists() 兜底（1.8）/ 顺序浏览前缀重解·预算含缓存+零动作守卫（1.9）/ 内容加密 RAR 密码错降级（1.10）/ **大文件解压进度停 0（1.11）**：RAR extract_to 两点式上报 → fork unrar 漏出 UCM_PROCESSDATA 逐块回调（轮询临时文件尺寸被 Prealloc 否决）+ mini bar 选段允许 cur=0 | [ARCHITECTURE §11](../架构设计/11_性能优化与虚拟列表.md) |
| [§2 渲染迁移与图片浏览器踩坑](02_渲染迁移与图片浏览器踩坑.md) | 渲染迁移与图片浏览器踩坑（十一坑，含巨图 3 路并行解码抢 CPU → 预取串行链修复） | [ARCHITECTURE §13 / §13.4](../架构设计/13_渲染架构迁移.md) |
| [§3 播放流畅性专项](03_播放流畅性专项.md) | 播放流畅性专项：mpv core 锁四轮攻坚（打开冻结 → 切换卡顿 → seek 卡顿 → 写路径 async）+ Drop 先停泵再销毁 UAF 修复（泵线程为何在纹理路径存活）+ 重播链路统一 replay_current 与控制栏重播键 | [ARCHITECTURE §13.2](../架构设计/13_渲染架构迁移.md) |
| [§4 点击状态机排查手册](04_点击状态机排查手册.md) | 点击状态机排查手册（start_extract 分支链与日志对照） | [ARCHITECTURE §11.4](../架构设计/11_性能优化与虚拟列表.md) |
| [§5 解压会话化回归测试](05_解压会话化回归测试.md) | 解压会话化回归测试细节（单测 + UI 冒烟） | [ARCHITECTURE §11.4](../架构设计/11_性能优化与虚拟列表.md) |
| [§6 测试运行方式与覆盖矩阵](06_测试运行方式与覆盖矩阵.md) | 测试运行方式与覆盖矩阵（headless e2e 原理、外部依赖、VarTidy 冒烟环境） | 全项目 |
| [§7 UI控制栏布局专项](07_UI控制栏布局专项.md) | UI 控制栏布局专项（七坑：Margin i8 / add_space 垫底 / 居组≠居键 / 面板×Aligner 反馈环 / Button 文本对齐继承 / 顶栏消息显式 \n 强制换行撑高面板 / elided 自动气泡+手动气泡双 hover） | [ARCHITECTURE §14](../架构设计/14_底部控制栏布局.md) |
| [§8 RAW媒体支持专项](08_RAW媒体支持专项.md) | RAW 媒体支持专项（pixfmt 名单计数 / imageops 签名 / END_FILE 通道三坑：STOP 伪事件 · 真"假格式" · 选项失败无 END_FILE / raw.extensions 移除——预设即唯一入口 / bayer16 低对齐发黑——bit_shift 流层修正 / 文件名 WxH 分辨率兜底 + 内置默认三预设 / bayer_auto16le Bayer 排列自动探测 / DEFAULT_TOML 节头误删与防漂移测试盲区） | [ARCHITECTURE §13.6 / §13.4](../架构设计/13_渲染架构迁移.md) |
| [§9 encode引擎e2e攻坚](09_encode引擎e2e攻坚.md) | NV12 dump→视频 encode 引擎 e2e 攻坚（vo=lavc 隐式切换不存在 / o·ovc 非运行期 / bf 命名覆写 / edit list 裁末帧 / 命令串反斜杠） | encode/mod.rs |
| [§10 encode三壳接入](10_encode三壳接入.md) | encode 三壳接入（CLI·SendTo / UI 多选右键确认窗）：egui 0.36 三处 API 实测差异 + move 闭包夺所有权 + 可操作绿条与帧首点击清除的竞态 | encode/cli.rs · ui/ |
| [§11 修饰键两条数据路径](11_修饰键两条数据路径.md) | Ctrl/Shift「间歇性不生效」根因：InputState.modifiers 跨帧状态失焦清零且 winit 不重发（事件内联快照优先修法） | [ARCHITECTURE §15.5](../架构设计/15_encode引擎.md) |
| [§12 多图对比视图专项](12_多图对比视图专项.md) | 多图对比视图（2~6 栏同步缩放）：方案 A 几何纯函数 / RawFrameService 线程模型 / source_ready 防污染闸门 / 三处防播放劫持守卫 / egui 0.36 差异 / 像素探针（orig-lru 单槽→LRU→字节预算制双护栏 `image_orig_cache_mb`；raw 栏按格式读存储原值走 rawprobe 直读磁盘）/ 对比 full 重采样使能默认关 / 无选中 X 快速对比入口 + B/N IME Text 兜底补齐 | [ARCHITECTURE §16](../架构设计/16_多图对比视图.md) |
| [§13 空闲CPU全事件驱动专项](13_空闲CPU全事件驱动专项.md) | 空闲/暂停/对比静置 CPU 趋近 0：全局心跳删除、open/extract/mpv 泵线程补 send 后唤醒、幻灯片精确排帧、对比落地 landed 缓存（消每帧 fs::metadata）、暂停逐帧图标闪烁根因（mpv frame-step pause 往返推送 → flags=1 seek 语义）与方向键长按连发排帧 | [ARCHITECTURE §13.2 / §5.5](../架构设计/13_渲染架构迁移.md) |
| [§14 直方图专项](14_直方图专项.md) | Ctrl+H 图片直方图：软解旁路方案取舍（否决显示改道）/ 位深全量程压缩到 0-255 / 非凸轮廓三角带 Mesh / Color32 预乘还原 | [ARCHITECTURE §6.5](../架构设计/06_图片预览模块.md) |
| [§15 日志与控制台子系统专项](15_控制台窗口显隐与ANSI颜色专项.md) | release 切 windows 子系统彻底无黑框（旧：console 子系统运行时隐藏，父进程判定有 PID 复用竞态）+ logsink 日志管线（600 行环形缓冲 F12 界面面板 + 5s/64KB 定时落盘 archview.log + 退出 flush_blocking 强制同步落盘 + 4MB 轮转）+ CLI Attach/AllocConsole 接入 + VT Processing 治 ANSI 乱码 | src/console.rs · src/logsink.rs · [ARCHITECTURE §7](../架构设计/07_配置文件设计.md) |
| [§16 图片高清档密度重构专项](16_图片高清档密度重构专项.md) | full 档密度 ×ppp×2→×3 + 预算制（12288/100MP）/ orig-lru 免二次解码（单槽起步，后 LRU 化见 §12）/ fast_image_resize SIMD / 锐化默认关+前移 / 观感增强链 YUV 域重构 + Y·增强量 dump；预算 clamp 取整 floor 教训 | [ARCHITECTURE §13.4 / §6.3](../架构设计/13_渲染架构迁移.md) |
| [§17 图片元数据方向与评星专项](17_图片元数据方向与评星专项.md) | EXIF 方向矫正 + R 旋转（little_exif 写，旋转不重写像素只改 tag）；2026-11-23 评级重构（17.7 取代 17.6 兼容开关）：**分格式真相矩阵**（jpg/png/webp 嵌入式 XMP img-parts 容器手术 + XMP 文本三件套；tif/RAW/bmp/gif sidecar `.xmp`；EXIF 18246 评级链彻底删除）+ **延迟批量写**（dirty 内存集 + 右键同步/退出自动保存 CancelClose 状态机 + 写失败拦截不发 Close err 常驻清单）+ 删除文件跳过语义（exists 检查不碰残留 sidecar）/ **按需评级探测**（17.8：视口惰性 ≈3×视口窗口 + mark-at-enqueue 位图去重 + 拖动穿越 debounce + 筛选补扫 inflight 门控，取代一次性全量扫描）/ 星级筛选 + trash 删除（**deleted 标记集不物理移除 entries**）；手拼 RIFF WebP 夹具三连坑、PNG eXIf 库读写不对称坑 | [ARCHITECTURE §6.7](../架构设计/06_图片预览模块.md) |
| [§18 IO调度层接入专项](18_IO调度层接入专项.md) | 统一 IO 发牌调度器接入（优先级占槽模型：解码 > 预取 > 评级，`[io]` 配置热重载）：三处手工守卫删除（extract 单在途 early-return / compare window_busy 闸门）→ 规则涌现 / 类随消息走 + fail-open 记账口径 / 评级并入发牌（`IoClass::Rating` 占槽 + App 侧派发闸门 + 文件粒度抢占，worker 阻塞收单条命令零轮询）/ 卡死排查（幂等去重优先于发牌 + PowerShell 管道缓冲掩盖进度）/ 并行编辑冲突复发教训 / 调度关键日志分级（info=排队/放行转折含等待时长，debug=开工细节） | [ARCHITECTURE §17](../架构设计/17_IO调度层.md) |
| [§19 ISO镜像支持专项](19_ISO镜像支持专项.md) | ISO 镜像 VFS 落地（ISO9660/Joliet + 纯 UDF 2.50 蓝光）：crate 调研否决记录 / type2 元数据分区映射偏移 40（规范记忆不可靠，真盘 hex dump 为准）/ BDAV 192B 节奏 0x47@+4 / bridge 与纯 UDF 双形态 / BD 菜单流 mpv 内容层限制 / L1 扩展名（老 config 不自动补项）/ ProgID Archview.Iso + 专属图标索引 4 + ps1 ASCII-only / 真盘诊断测试与排查对照表 | [ARCHITECTURE §4.3](../架构设计/04_VFS层.md) |
| [§20 ISP算法层与RAW软解专项](20_ISP算法层与RAW软解专项.md) | 阶段 2 落地取舍（二级表 `RawSeqState` + 独立 `raw_lru` 不动 ImgKey / pending 快照 isp 防热重载半途换参）/ 路由即模态唯一真源 `raw_soft_route_of` 六调用点 + 失败回退 `img_fallback` → `play()` 重路由零重复 / 默认 nv12 预设宽高 0 需文件名兜底坑 / 统一键位 ←/→ 失效显式 false / 看门狗分段 / `[raw.demux.isp]` TOML 表内嵌表（首版，被 20.14 推翻）/ bool 0/1 别名 `deserialize_any` visitor / 并行测试共用 temp 目录竞态 / **偏绿排查：demosaic 已接线缺白平衡，"两条路径一样错 = 数据问题"** / 自动 OB 两轮被否（估计不可信 + 平坦场退化 → 只推荐不施加）/ WB 相乘 → awb/wbc 拆站接管 / pipe 日志统一口径（INFO 每站去留 + 耗时 + 边车摘录）/ **config 归属修正：`[[raw.demux]]` 只管容器解析，Bayer 四站全部归 `[isp.*]`（用户三轮递进否决预设级设计）** / **"人脸发蓝"排查：CFA 自动探测 R/B 启发式把 BGGR 判成 RGGB——算法层全对 ≠ 链路全对，先查输入元数据** / `auto_blc` 显式开关（估计覆盖手动，per-CFA）/ `rgb::gamma` 站（RGB 域中间调，γ=1 不登记）/ 覆盖矩阵 | [ARCHITECTURE §23](../架构设计/23_ISP算法层与RAW软解管线.md) |

## 维护约定（强制）

**代码需求变更、新增功能、BUG 修复，都必须同步更新本目录文档**，不得只改代码。
本目录是 BUG 修复与代码实现细节的**唯一**记录处：

- **BUG 修复 / 踩坑 / 排查过程**：在已存在的对应专题文档中追加
  （现象 → 根因 → 修复 → 教训，带回归测试说明）；专题定位不变；
- **全新专项**（新子系统 / 大型需求变更自成一线）：新增一个专题文档
  （编号顺延，如 `12_新专题.md`），并回填本 README 目录表与对应架构章节列；
- **新功能 / 需求变更**：动机、实现细节、测试都落本目录对应专题；
- **代码实现细节**（模块内部行为、调试方法、性能实测数据）也落本目录；
- **本目录不写宏观机制设计**：设计 / 决策 / 不变量归
  [架构设计](../架构设计/README.md)——机制变化时同步那边的设计描述，
  本文只留一行指引。

一句话：本目录回答"具体怎么做的、坑在哪、怎么排查"；"为什么这么设计、
边界在哪、不变量是什么"一律在架构设计目录。
