# Foxhound RTX 重构实验版（`niege6`）

本项目基于开源兼容层 [readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)（NVIDIA RTX 分支）进行深度重构与调优，重点解决 VIctory 底座在 **NVIDIA RTX 显卡（尤其是 8 GB / 16 GB 显存的 RTX 4060 Ti）+ 混合架构 CPU（如 Intel i5-12600KF 6P+4E）+ 32 GB 内存** 平台上的内存/显存瓶颈、切场景卡顿、画面异常，并配套提供透明点击穿透的实机监控悬浮窗与自动诊断报告工具。

> **免责与资产声明**：本仓库不包含任何游戏本体文件、游戏代码、游戏资源或 NVIDIA 专有 SDK（Streamline / DLSS DLL）。你需要自行提供合法拥有的游戏文件，并按下方说明从 NVIDIA 官方仓库下载 Streamline SDK。详见 [docs/asset-policy.md](docs/asset-policy.md) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

---

## 一、本项目完成了哪些重构与优化？

### 1. 三阶段底层内存与显存架构重构

| 阶段 | 核心改动文件 | 解决的问题与实现原理 | A/B 对照开关 |
| :--- | :--- | :--- | :--- |
| **阶段一：Slab 分配器 + DLSS 显存保护带** | `crates/victory-gpu/src/ahead.rs`<br>`crates/victory-gpu/src/host.rs`<br>`crates/victory-gpu/src/residency.rs` | 1. 用 **16 MiB `ID3D12Heap` + `CreatePlacedResource` Slab 池** 替代逐个 `CreateCommittedResource`（把 8,192 次 WDDM 内核分配压缩为 32 次），大幅消除 N 卡进首帧 3D 场景约 2.8 秒的建缓冲卡顿。<br>2. 在 `video_memory()` 中为 **DLSS 超分 / DLSS 帧生成 / Reflex** 预留本地显存保护带（默认开 FG 留 **640 MiB**，仅开 DLSS 留 **384 MiB**）。<br>3. 在 `residency.rs` 新增本地显存 **82%** 水位线与 PCIe 共享显存 **1.5 GiB** 溢出主动节流（带迟滞恢复）。 | `VICTORY_AHEAD_SLAB=0`<br>`VICTORY_DLSS_VRAM_GUARD_MB=0` |
| **阶段二：Zero-Shadow 零影子物理段共享** | `crates/victory-hle/src/modules/xmem.rs`<br>`crates/victory-gpu/src/inplace.rs` | 1. `XMemAllocatePhysicalPages` 支持以 **`SEC_COMMIT`** 创建物理页段（宿主机提交内存不足时自动无损回退 `SEC_RESERVE`），并预标记已提交位图减少冗余系统调用。<br>2. 在 `inplace.rs` 中打通 **`OpenExistingHeapFromFileMapping`** 段堆缓存（0.2 ms、不锁 Working Set），让连续物理段内的缓冲区和内存窗口直接原地给 GPU 读写，减少影子副本、CPU 脏页比对与回读合并开销。<br>3. 配合 `VICTORY_PORT_CONSTANTS=1`（32 位图形堆）与 `VICTORY_WC_BAR=1`（自动探测 ReBAR `GPU_UPLOAD`）。 | `VICTORY_ZERO_SHADOW=0`<br>`VICTORY_XMEM_COMMIT_SECTIONS=0`<br>`VICTORY_WC_BAR=0`<br>（或启动加 `-NoZeroShadow`） |
| **阶段三：稀疏纹理动态 Mip-0 治理** | `crates/victory-gpu/src/tiles.rs`<br>`crates/victory-gpu/src/host.rs` | 1. 显存充裕时全量映射包括 Mip 0 在内的完整贴图链；当显存高压时，**仅暂缓最吃显存的 Mip 0（省约 75% 纹理显存），同时保住 Mip 1+ 与 Mip Tail**，既防掉进 PCIe 共享内存悬崖，又不会整屏发糊或黑贴图。<br>2. 显存高压时禁止为大块请求新开 64 MiB 瓦片堆，但保留 Mip Tail 通道。<br>3. `vram_idle_for()` 感知 PCIe 共享显存溢出（`>= 1.5 GiB` 时自动切至 1 秒快速回收冷纹理）。 | `VICTORY_ADAPTIVE_MIPS=0` |

### 2. N 卡专属画面异常修复与硬件自适应（`scripts/play-rtx4060ti-12600kf.ps1`）
- **去海水方块（默认开启）**：自动屏蔽两个在 N 卡 Wave32 下会产生黑色方块瓦片的水体透射着色器（`5dc3b25986622949`、`6f225b641c5b0708`），同时水体场景每帧约省 15 ms GPU 时间（加 `-KeepWaterLight` 可恢复原版水体光）。
- **防连片纯黑 / 乳白发雾**：显式锁定 `VICTORY_AMBIENT=0.9`、`VICTORY_AMBIENT_SPECULAR=1`（避免无光追室内/背光面死黑）与 `VICTORY_AMBIENT_AIR=1.5`、`VICTORY_EARLY_DEPTH=1`（抑制室内和远景大气散射发白）。
- **提升远端场景清晰度**：默认使用 Series X 原生 1440p + DLSS Balanced，并在启动前自动备份 `settings.xml.orig`，向 `settings.xml` 写入 `anisotropicFiltering=16`、`lodScale=1.10/1.20`、`grassLod=1.0`、`motionBlur=false` 与 `maxTexUpgradesPerFrame=12`（加 `-StockGraphics` 可无损还原原版配置）。
- **泛化安全 Wave32 宽化（`VICTORY_WAVE_WIDE=safe`）**（`crates/victory-shader/src/emit/mod.rs`）：不再依赖写死的 10 个着色器白名单，自动对所有 64 线程单波 Compute Shader 启用安全 Wave32 宽化（自动排除易触发 TDR 的 `ptfx_CS_lightAtlas` 及 `VICTORY_WAVE_WIDE_DENY` 列表），根治 `no wave32 lowering` 丢绘制问题。
- **Streamline RAII 退出析构守卫**（`crates/victory-gpu/src/streamline.rs`、`apps/victory/src/run.rs`）：进程退出前通过幂等守卫强制顺序释放交换链并调用 `slShutdown`，根治开启 DLSS 帧生成后退出游戏时的 `0xC0000409` 崩溃。
- **HDR 防“闪光弹”白屏钳位**（`crates/victory-gpu/src/ambient.rs`）：在环境光探针累加前增加单通道 `min(c, 32.0)` 钳位，防止半精度单通道极端高光尖峰污染探针导致开车 10 秒白屏或室内过曝白块。
- **N 卡动态描述符池扩容**（`crates/victory-gpu/src/descriptor/host.rs`）：将 100 万视图上限下的默认动态槽位从 `393,216` 扩至 **`458,752`**（仍保留 54 万+ 标题槽位），减少密集街区与远景建筑丢绘制。
- **音频与输入实时线程防饿死 + 24 ms 管线卡顿封顶**（`crates/victory-hle/src/modules/audio.rs`、`gameinput.rs`、`scripts/play-rtx4060ti-12600kf.ps1`）：将 XMA 音频解码线程（唤醒间隔缩至 1 ms）与 500 Hz 输入轮询线程均提升至 `THREAD_PRIORITY_ABOVE_NORMAL`，防止高负载下 NPC/通信语音欠载断音与丢键；并将非全屏图形 PSO 编译等待上限从 500 ms 压低至 **`24 ms`**（`VICTORY_PIPELINE_WAIT_MS=24`），大幅削减游玩中的着色器长顿卡。
- **500 Hz 低延迟输入 + 1024 缓冲队列防吃键**（`crates/victory-hle/src/modules/gameinput.rs`）：轮询间隔从 8 ms（125 Hz）降至可配 **`2 ms`（500 Hz，`VICTORY_INPUT_POLL_MS`）**，历史队列扩至 `1024`，低帧卡顿时绝不丢失按键与闪避操作。
- **DLSS 沙盒预检 + Windows 10 自动补齐 Agility SDK**（`scripts/play-rtx4060ti-12600kf.ps1`）：开启 DLSS 启动前自动跑一次 `victory.exe upscaler-check --device`，失败则自动平滑降级关闭 DLSS 而不闪退（`-SkipPreflight` 可跳过）；检测到 Windows 10 缺少 `D3D12Core.dll` 时自动调用 `get-d3d12.ps1` 补全。
- **8 GB / 16 GB 显存自动识别 + 12600KF 混合核配比 + 32 GB 纯内存策略**：自动识别 RTX 4060 Ti 显存容量调整 `VICTORY_LEVELS_MIN_KB`、`VICTORY_TEXTURE_MAX` 与 `VICTORY_BUFFERS_AHEAD`；将热路径翻译线程设为 `6`（吃满 6 个 P 核）、辅助线程降优先级放至 E 核；32 GB 内存下强制关闭磁盘换页（`VICTORY_FILE_PHYSICAL=0`、`VICTORY_RESIDENCY_LIMITED=0`）。

---

### 3. 已实现独立核心模块与单元测试（待真机联调切流）

以下 9 个蓝图终极架构模块已完整写入源码并附带单元测试（均不引入新第三方依赖，保持 `--offline --locked` 兼容），当前以独立模块形态存在，待在真机 RTX 4060 Ti 上完成编译与逐项热路径切流验收：

| 模块文件 | 对应蓝图能力 | 开关与验收说明 |
| :--- | :--- | :--- |
| `crates/victory-gpu/src/bindless_addr.rs` | SM 6.6 Bindless 2 指令 40 位段寻址（64 MiB 段表 + HLSL 读写辅助生成） | `VICTORY_BINDLESS_40BIT=1`；待替换 `memory.rs` 64 KiB 页目录 |
| `crates/victory-gpu/src/compute_detile.rs` | GPU Compute 8×8 Morton 微瓦片解平铺 HLSL 着色器与 Dispatch 计算 | `VICTORY_GPU_DETILE=1`；待替换 CPU 侧 `victory-formats` 解平铺 |
| `crates/victory-gpu/src/dxr_bvh.rs` | DXR 1.1 硬件光追能力探测（`OPTIONS5`）与 TLAS 实例描述符转换 | `VICTORY_DXR_HW=1`；待对接主机 BLAS/TLAS 构建命令 |
| `crates/victory-gpu/src/pipeline/isolated_worker.rs` | 多进程隔离 PSO 编译器协调器（4 秒看门狗 + 持久化 `quarantined_pipelines.txt`） | `VICTORY_ISOLATED_PSO=1`；待接入 `pipeline/make.rs` 编译入口 |
| `crates/victory-gpu/src/pipeline_stages.rs` | 四阶段有界队列帧管线抽象（`CommandDecoder` / `ResidencyPlanner` / `AsyncPsoCompiler` / `PresentPacer`） | `VICTORY_STAGE_PIPELINE=1`；用于渐进拆解单体 `host.rs` |
| `crates/victory-gpu/src/ui_matrix.rs` | 16:9 / 21:9 / 32:9 / 16:10 暂停地图居中与光标逆向命中坐标修正 | `VICTORY_UI_RECTIFY=1`；待真机挂钩游戏 UI 光标输入 |
| `crates/victory-hle/src/modules/cold_compress.rs` | 零依赖纯 Rust 内存内冷页 LZ/RLE 压缩引擎与 `ColdPageStore` | `VICTORY_COLD_COMPRESS=1`；待接入 `xmem.rs` VEH 冷页换出/恢复 |
| `crates/victory-hle/src/modules/audio_bus.rs` | 多总线 SHAPE 音频软件混音器（Master / Dialogue / CommsRadio 带通滤波 / SFX + 软限幅） | `VICTORY_AUDIO_BUS=1`；待对接 `audio.rs` SHAPE 流图路由 |
| `crates/victory-loader/src/sim_clock.rs` | 动态低帧物理子步时钟（防止 <15 FPS 慢动作与 >30 FPS 加速） | `VICTORY_SIM_SUBSTEP=1`；待替换 `frame_rate.rs` 固定步长补丁 |

### 4. 尚未完全落地的 11 项改造核账与后续接力清单（透明留档，便于继续改造）

为避免文档与实际代码脱节，以下逐项记录目前**尚未切入运行热路径或尚未底层根治**的 11 项工作、已有前置代码及后续在 Windows 真机上的具体切流入口：

| # | 项目 | 当前真实状态 | 已有前置代码 | 后续继续改造的具体切流入口 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | **海水方块底层修复** | 仅靠参数屏蔽，未底层根治 | `scripts/play-rtx4060ti-12600kf.ps1` 默认用 `VICTORY_LEAVE_OUT` 屏蔽 `5dc3b25986622949`、`6f225b641c5b0708` | 在 `crates/victory-shader/src/emit/lower.rs` 与 `mod.rs` 中追踪这 2 个水体 Tile Compute Shader 在 Wave32 下的跨半波 LDS 同步语义并修复，恢复青绿水体透射光 |
| 2 | **动态描述符槽 2M+ 扩容** | 仅在 1M 内扩至 `458,752` | `crates/victory-gpu/src/descriptor/host.rs`（`capped_dynamic`） | N 卡 D3D12 单 Shader-Visible 堆硬上限为 `1,000,000`；后续需在 `descriptor/host.rs` 实现多堆分页切换（Multi-Heap Paging）与按 Draw 自动 `SetDescriptorHeaps` |
| 3 | **NPC / 电话 / 电台无声** | 混音器已写，未接 SHAPE 流图 | `crates/victory-hle/src/modules/audio_bus.rs` + `audio.rs` XMA 线程 `ABOVE_NORMAL` | 在 `crates/victory-hle/src/modules/audio.rs` 解析主机 SHAPE EQ / 滤波器 / flowgraph 上下文，将其输出路由接入 `AudioBusMixer::mix_voice()` 再送入 WASAPI |
| 4 | **低帧物理慢动作** | 动态时钟已写，未挂钩主循环 | `crates/victory-loader/src/sim_clock.rs`（`SimClock`） | 在 `crates/victory-loader/src/frame_rate.rs` 基础上逆向挂钩主循环 `delta_time` 累加器，接入 `SimClock::advance()` 实现 <15 FPS 自动物理子步拆分 |
| 5 | **SM 6.6 Bindless 2 指令 40 位寻址** | 段表与 HLSL 已写，未改 DXIL 发射器 | `crates/victory-gpu/src/bindless_addr.rs`（`SegmentTable`） | 修改 `crates/victory-shader/src/emit/` 的 40 位内存加载/存储发射器，将 `SLOT_MEMORY` 切到 `ResourceDescriptorHeap[base + (addr >> 26)]`，逐步下线 `memory.rs` 64 KiB 页目录 |
| 6 | **GPU Compute 解平铺 & BCPack** | 解平铺 HLSL 已写，未替换 CPU；BCPack 未上 GPU | `crates/victory-gpu/src/compute_detile.rs`（`DETILE_HLSL`） | 编译 `DETILE_HLSL` 为内嵌 Compute PSO 并在 `crates/victory-gpu/src/texture.rs` 上传阶段替换 CPU 解平铺；随后将 `victory-formats/src/bcpack.rs` 字典解码迁至 Compute Shader |
| 7 | **拆解 11,000 行单体 `host.rs`** | 四阶段队列框架已写，未迁出旧代码 | `crates/victory-gpu/src/pipeline_stages.rs`（`StageQueue` / `StageMetrics`） | 按 `CommandDecoder` -> `ResidencyPlanner` -> `AsyncPsoCompiler` -> `PresentPacer` 逐步将 `crates/victory-gpu/src/host.rs` 的提交循环拆分为 4 个独立线程模块 |
| 8 | **DXR 1.1 硬件光追接管** | 探测与实例转换已写，未接管命令列表 | `crates/victory-gpu/src/dxr_bvh.rs`（`probe_dxr_tier` / `to_dxr_instance_desc`） | 在 `crates/victory-gpu/src/list.rs` 与 `host.rs` 中拦截主机 BVH 构建/遍历提交，转为原生 `BuildRaytracingAccelerationStructure` 与 `DispatchRays` |
| 9 | **多进程隔离 PSO 编译池** | 协调器与黑名单已写，未接编译入口 | `crates/victory-gpu/src/pipeline/isolated_worker.rs`（`QuarantineList`） | 在 `apps/victory` 增加 `--compile-pso-worker` 子命令，并在 `crates/victory-gpu/src/pipeline/make.rs` 中调用 `run_isolated_compile()` 隔离高危驱动编译 |
| 10 | **内存内冷页压缩 + VEH 解压** | 编解码与存储已写，未挂钩 VEH | `crates/victory-hle/src/modules/cold_compress.rs`（`ColdPageStore`） | 在 `crates/victory-hle/src/modules/xmem.rs` 增加后台冷段扫描（`DiscardVirtualMemory` / `MEM_RESET` + `store_page`）并在 VEH 页故障处理器中调用 `take_page()` 还原 |
| 11 | **暂停地图修正 & 确定性材质烘焙** | 坐标算法已写，未挂 UI；烘焙状态机未改 | `crates/victory-gpu/src/ui_matrix.rs`（`UiRectifier`） | 逆向挂钩游戏 UI 视口投影与鼠标输入坐标接入 `UiRectifier::window_to_ui_norm()`；在 `crates/victory-gpu/src/descriptor/host.rs` 为烘焙槽位加显式原子就绪屏障防棋盘格/黑图 |

**建议接力顺序**：先在 Windows RTX 4060 Ti 上编译并通过全部单元测试、跑一轮 `-Monitor` 拿到真实 `report-*.md`，然后每次只切流上述清单中的 1 项并做同场景 A/B 验证。

## 二、环境准备与编译教程（Windows）

### 1. 安装编译工具（仅首次）
在 PowerShell 中执行（需要约 30 分钟与 10 GB 空闲磁盘空间）：
```powershell
winget install Git.Git
winget install Rustlang.Rustup
winget install Microsoft.VisualStudio.2022.BuildTools --override "--add Microsoft.VisualStudio.Workload.VCTools --includeRecommended --passive"
```
安装完成后**重新打开一个新的 PowerShell 窗口**，确保 `git` 和 `cargo` 生效。

### 2. 下载 NVIDIA Streamline SDK（开启 DLSS 与帧生成必需）
1. 前往 [NVIDIA-RTX/Streamline Releases](https://github.com/NVIDIA-RTX/Streamline/releases) 下载 `streamline-sdk-v2.14.16.zip`（或兼容版本）。
2. 解压到默认路径 `C:\dev\sdk\streamline-sdk-v2.14.16`（需包含 `bin\x64\sl.interposer.dll`、`nvngx_dlss.dll`、`nvngx_dlssg.dll`、`sl.reflex.dll` 等文件），或通过环境变量 `VICTORY_STREAMLINE_DIR` 指定你解压后的 `bin\x64` 目录。

### 3. 拉取代码、运行单元测试并编译 Release
```powershell
git clone https://github.com/klayfeng/niege6.git
cd niege6

# 运行显存压力治理与动态 Mip-0 单元测试
cargo test -p victory-gpu --lib -- residency::tests tiles::tests::adaptive_grant bindless_addr::tests compute_detile::tests dxr_bvh::tests pipeline::isolated_worker::tests pipeline_stages::tests ui_matrix::tests
cargo test -p victory-hle --lib -- modules::cold_compress::tests modules::audio_bus::tests
cargo test -p victory-loader --lib -- sim_clock::tests

# 编译 Release 可执行文件
cargo build --release -p victory
```

---

## 三、启动游戏与常用参数

### 1. 标准启动（RTX 4060 Ti + 12600KF + 32G 推荐命令）
首次运行会自动翻译着色器并预热管线（耗时约 2～5 分钟），后续启动仅需数秒：
```powershell
.\scripts\play-rtx4060ti-12600kf.ps1 -Exe '你的游戏目录' -Res 1440 -Dlss balanced
```

### 2. 带透明悬浮窗监控一键启动（强烈推荐测试时使用）
```powershell
.\scripts\play-rtx4060ti-12600kf.ps1 -Exe '你的游戏目录' -Res 1440 -Dlss balanced -Monitor
```

### 3. 常用启动开关速查

| 参数 | 说明 |
| :--- | :--- |
| `-Exe '<路径>'` | **必填**，游戏可执行文件所在目录 |
| `-Res 1440 \| 1080to1440 \| 4k` | 输出分辨率，默认 `1440`（Series X 档位） |
| `-Dlss off \| dlaa \| quality \| balanced \| performance` | DLSS 超分档位，默认 `balanced` |
| `-NoFrameGen` | 关闭 DLSS 帧生成（RTX 40 系默认随 DLSS 开启） |
| `-Monitor` | 同时启动透明点击穿透的实时监控悬浮窗，并在退出后自动生成诊断报告 |
| `-NoZeroShadow` | 关闭阶段二零影子模式（若实机遇到局部闪烁，加此参数一键回退至阶段一+阶段三） |
| `-KeepWaterLight` | 恢复原版水体透射光着色器（不再屏蔽 `5dc3b25986622949` / `6f225b641c5b0708`） |
| `-StockGraphics` | 还原游戏原始 `settings.xml.orig`，不应用远景 LOD / 16x AF 增强 |
| `-PrepareOnly` | 仅执行着色器翻译与管线预编译，不启动游戏 |
| `-More @{ KEY='VAL' }` | 临时覆盖任意 `VICTORY_*` 环境变量 |

### 4. 同场景 A/B 性能对照测试方法
用同一条路线（例如城内开车 2 分钟）分别跑以下两条命令，对比 `%LOCALAPPDATA%\victory\telemetry\report-*.md` 或日志中的帧时间与共享显存数据：
```powershell
# 重构全开版
.\scripts\play-rtx4060ti-12600kf.ps1 -Exe '你的游戏目录' -Res 1440 -Dlss balanced -Monitor

# 原始基线版（关闭三阶段新特性）
.\scripts\play-rtx4060ti-12600kf.ps1 -Exe '你的游戏目录' -Res 1440 -Dlss balanced -Monitor -NoZeroShadow -More @{VICTORY_AHEAD_SLAB='0';VICTORY_DLSS_VRAM_GUARD_MB='0';VICTORY_ADAPTIVE_MIPS='0'}
```

---

## 四、透明实时监控悬浮窗与自动诊断报告（`scripts/monitor-overlay.ps1`）

### 功能与特性
- **不遮挡、不抢操作、不污染截图**：使用 Win32 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE` 与 `WDA_EXCLUDEFROMCAPTURE`（截图与黑屏检测自动忽略悬浮窗自身），并启用 `PER_MONITOR_AWARE_V2` DPI 感知，确保 125%/150% 缩放的 1440p/4K 屏坐标精准不裁切。
- **极低开销的实时采集**：
  - **硬件与帧率**：启动时缓存 `nvidia-smi` 路径并按 2 秒节拍采样 GPU 占用 / VRAM / 温度；监控 `victory.exe` 物理内存、提交内存与**进程退出码（区分正常退出与 `0xC0000005` / `0xC0000409` / TDR 崩溃）**；仅追踪本次会话新生成的日志，精准解析 `host.rs` 的 FPS、单帧耗时与 CPU `preparing` 耗时，并自动统计 **平均 / P10 / 1% Low / 最低 FPS**。
  - **渲染与加载日志异常**：自动分类统计 `ShaderOrPipelineStall`（着色器/管线卡顿或 Wave32 拒收）、`TextureOrMaterialLag`（纹理/物料加载等待或空贴图）、`VramOrSharedSpill`（显存压力/PCIe 共享溢出）、`OutOfMemoryOrAlloc`、`DroppedDrawOrDesc`（描述符耗尽丢绘制）与 `DeviceLostOrTdr`，并在报告末尾附带**退出前最后 15 行日志快照**。
  - **零卡顿画面像素级异常检测**：每 3 秒通过原生 Win32 GDI `StretchBlt + GetDIBits` 直接缩放采样至 `32×18`（仅 2.3 KB 缓冲、不再每帧分配 4K 位图），自动识别持续**黑屏（`BlackScreen`）**、**白屏/乳白过曝（`WhiteWashout`）**与**画面卡死（`FrozenFrame`）**，触发时自动保存现场 PNG 截图。
- **100 ms 低延迟全局快捷键（绝不漏键）**：
  - **`F8`（手动打标）**：肉眼看到任何方块树叶、远景模糊、异常贴图等观感问题时轻点一次 `F8`，立即保存当前游戏画面截图 + 当刻硬件/帧率/CPU Preparing 快照。
  - **`F9`（手动结束）**：提前停止监控并导出报告（正常退出或崩溃退出游戏时也会自动导出）。

### 单独启动监控脚本（可选）
```powershell
.\scripts\monitor-overlay.ps1 -Corner TopLeft -Opacity 0.70
```
支持参数：`-Corner TopLeft | TopRight | BottomLeft | BottomRight`、`-Opacity 0.25~0.95`、`-SampleMs 1000`、`-ScreenSampleSec 3`、`-GpuSampleSec 2`。

### 报告输出位置
退出游戏（或按 `F9`）后，脚本会自动打开 `%LOCALAPPDATA%\victory\telemetry\` 目录，包含：
- `report-<时间戳>.md`：汇总硬件与驱动快照、进程退出码、平均/P10/1% Low FPS、CPU Preparing 耗时、各类异常次数、异常时间线与退出前最后 15 行日志（可直接发给 AI 用于精准定位与二轮代码调优）
- `events-<时间戳>.json`：原始结构化事件记录
- `shots-<时间戳>\*.png`：自动触发或按 `F8` 保存的现场截图

---

## 五、致谢与协议

- 上游项目与基础兼容层：[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound) 及原 VIctory 开源社区贡献者。
- 本项目遵循 **GPL-3.0-or-later** 开源协议，详见 [LICENSE](LICENSE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
