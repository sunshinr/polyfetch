# PolyFetch 架构文档

PolyFetch 是一个多线程断点续传下载器，前端 React + 后端 Tauri 2（Rust），核心下载引擎独立成纯 Rust 库 crate（`engine`），与 UI 框架完全解耦。

## 1. Workspace 结构

```
polyfetch/
├── package.json / vite.config.ts / index.html / tsconfig*.json   # 前端工程（Vite + React + TypeScript，pnpm 管理）
├── src/                    # 前端源码
│   └── App.tsx             # UI 入口；启动时 invoke("app_version") 验证整条依赖链
├── Cargo.toml              # Cargo workspace 根：members = ["src-tauri", "engine"]，[profile.release] 只在此处定义
├── src-tauri/              # Tauri 2 应用 crate（bin + lib），IPC 命令层、窗口/系统集成、打包配置
│   ├── Cargo.toml          # path 依赖 engine = { path = "../engine" }
│   ├── tauri.conf.json     # productName=PolyFetch / identifier=com.polyfetch.app / frontendDist=../dist
│   └── src/lib.rs          # #[tauri::command] 注册与 Builder 装配
│   └── src/bridge.rs       # 浏览器扩展本地桥服务（axum，127.0.0.1 + Bearer token，见 §5）
├── engine/                 # 下载引擎纯库 crate（不依赖 tauri / UI，可独立测试）
│   ├── Cargo.toml
│   └── src/                # probe / chunker / scheduler / worker / persist / rate_limit / types / media + lib.rs（EngineHandle 门面）
├── extension/              # MV3 浏览器扩展（不入 Rust workspace，git 入库；见 docs/BROWSER_EXTENSION.md）
├── .e2e/                   # CDP 驱动的 GUI E2E 脚本（e2e_drive / e2e_v2 / e2e_media / e2e_bridge + range-server.mjs）
└── docs/ARCHITECTURE.md    # 本文档
```

### 各 crate 职责

| Crate | 类型 | 职责 |
|---|---|---|
| `src-tauri` | app (bin + lib) | Tauri 2 应用壳：窗口生命周期、IPC command 注册与参数校验、任务状态的对外查询接口、打包（tauri.conf.json / capabilities / icons）。它是 engine 的编排层，自身不实现下载逻辑。 |
| `engine` | lib (纯库) | 下载引擎全部核心逻辑：探测、分块、调度、并发下载、断点持久化。不依赖 tauri，未来可复用到 CLI / 服务端形态。 |

依赖方向：`src-tauri → engine`（单向），engine 对 UI 无感知。前端只与 src-tauri 的 IPC command 交互。

## 2. engine crate 五个子件规划

全部以 engine 内部模块（mod）或子 crate 形式实现，保持 engine 是唯一对外 crate：

| 子件 | 职责 | 与其它子件的关系 |
|---|---|---|
| **probe**（探测器） | 下载前置探测：URL 可达性、最终 URL 解析、Content-Length、是否支持 Range、ETag/Last-Modified、文件名推断、并发连接友好度。探测结果决定分块策略。 | 输出 `ProbeResult` 给 chunker；persist 记录其结论用于续传时校验资源未变。 |
| **chunker**（分块器） | 依据 ProbeResult（长度 + Range 支持）把资源切成 chunk 集合：单流退路（不支持 Range 时整块一个 chunk）、多块均衡切分、不可知长度时滚动分块。 | 消费 probe 的结果，产出 `ChunkPlan`；scheduler 动态改写它的计划。 |
| **scheduler**（动态调度器） | 任务的中枢大脑：管理 chunk 队列（pending/running/done/failed）、按 worker 实时速度动态重分配未完成区间（慢者割让）、失败重试与退避、全局暂停/恢复语义。 | 调度 chunker 的计划给 worker；把进度事件推给 persist 记录。 |
| **worker**（并发下载器） | 实际执行 HTTP Range 下载的执行单元：单连接拉取、本地缓冲、写盘回调、限速、进度上报、错误分类（可重试/不可重试）。默认 tokio 任务池实现。 | 接收 scheduler 分派的 chunk，读取 persist 恢复断点，写文件并回报进度。 |
| **persist**（断点续传状态持久化） | 任务元数据 + chunk 进度账本的落盘（JSON/SQLite）：原子写入（临时文件 + rename）、崩溃恢复、续传校验（对比 ETag/长度/修改时间决定可否续传）。 | 为 scheduler/worker 提供读写；probe 结论作为续传一致性依据。 |

数据流（一次下载）：

```
create_task → probe → chunker(ChunkPlan) → scheduler ⇄ persist(记账)
                                              ↓ 分派
                                            worker(×N, HTTP Range) → 写盘 → 进度事件 → IPC query_progress
```

### 2.1 实现说明（engine 五子件已落地）

模块文件清单（`engine/src/`，除 `types`/`chunker`/`persist`/`probe`/`rate_limit` 公开外，`scheduler`/`worker` 为 crate 内部模块，经 `lib.rs` 的 `EngineHandle` 门面对外暴露）：

| 文件 | 内容 |
|---|---|
| `types.rs` | `ProbeResult`、`Chunk`、`ChunkStatus{Pending,Running,Done,Failed{retry_count}}`、`TaskProgress`、`TaskStatus{Probing,Waiting,Downloading,Paused,Completed,Failed(String),Cancelled}`（serde snake_case，Waiting 序列化为 `"waiting"`）、`TaskOptions`（serde camelCase + default：`max_connections: Option<usize>`（None=8）、`min_chunk_size`、`retry_base_backoff_ms`、`speed_limit_bps: Option<u64>`（None/0=不限）、`proxy: Option<String>`（None=回退引擎默认代理）、`headers: BTreeMap<String,String>`（请求级自定义头，§2.3））、`EngineConfig`（全局限速/并发数/默认代理/**media_yt_dlp_path / media_ffmpeg_path**（§2.3））、`EngineError`（thiserror：Network/Io/Http/ResourceChanged/TaskNotFound/InvalidState/Json/Unrecoverable/**ToolMissing**） |
| `probe.rs` | `probe(client, url, headers) -> ProbeResult`（headers 为 `TaskOptions::headers`，probe 的 HEAD 与 Range-GET 都逐条携带）：先 HEAD（2xx），失败或未声明 `Accept-Ranges: bytes` 时 fallback `GET + Range: bytes=0-0`——206 → 支持 Range 且从 `Content-Range` 解析真实总长；200 → 服务器忽略 Range（立即丢弃响应体不断流）→ `supports_range=false`。文件名优先级：Content-Disposition（RFC 5987 `filename*` → 引号/裸 `filename`）→ URL path 尾段（去 query、percent-decode）→ `"download"`；`sanitize_windows_filename` 清洗 `< > : " / \ | ? *` 与控制字符、去尾点/空格、保留名（CON/PRN/AUX/NUL/COM1-9/LPT1-9，大小写不敏感）加 `_` 前缀 |
| `chunker.rs` | `plan(probe, cfg) -> ChunkPlan{mode: Parallel|SingleStream, chunks}`：不支持 Range / 长度未知 / 零长度 → 单流（`end = OPEN_END` 哨兵 = `u64::MAX-1`）；长度已知 → 段数 `min(max_connections, ceil(size/min_chunk))` 均分（余数分给前段），闭区间无缝覆盖 `[0, size-1]`。`ChunkerConfig::new` 将 max_connections clamp 到 1..=64（默认 8），min_chunk_size 默认 4 MiB |
| `rate_limit.rs` | 两级令牌桶：`TokenBucket`（预约式实现——async Mutex 内懒补充（`rate×elapsed`，封顶 burst 1 MiB）后立即扣减，余额可为负（表示已发放未兑现的预约），返回需 sleep 的时长；不 busy-wait、无需 Notify 风暴；**空桶起步**（无免费突发），因此 n 字节 @ rate B/s 严格耗时 ≈ n/rate）；`GlobalLimiter`（`RwLock<Option<Arc<TokenBucket>>>`，运行时换桶，全任务共享） |
| `scheduler.rs` | 任务中枢 `TaskCore`（chunk 账本 Mutex、status Mutex、当轮 `CancellationToken`、`Notify`、broadcast Sender、options 快照、task_bucket、global、slot）；`claim_next_work()` 原子认领；失败指数退避重试（`base × 2^(n-1)`，上限 30 s，最多 5 次重试，耗尽任务 `Failed`）；`spawn_workers / spawn_persist_loop(2s 或信号触发) / spawn_progress_loop(500ms 聚合广播)` |
| `worker.rs` | `worker_loop`：claim → GET（先逐条携带 `TaskOptions::headers`，请求级覆盖 Client 级默认 UA）`Range: bytes={start+done}-{end}`（单流恢复用 `bytes={done}-`）→ `resp.chunk()` 流式写盘（tokio File seek + write_all，每块写前重读账本 `end` 适配割让收窄）；**写盘路径上每块先过两级令牌桶**（任务桶 × 全局桶，各 acquire 实际字节数，select 可被 run token 打断）；4xx(除 416)=不可重试、416=按账本修正（账本已满→Done，否则 Fatal）、5xx/传输层=可重试、收到 200 但期望 206 → Fatal（续传会损坏文件） |
| `persist.rs` | `TaskMeta`（url/final_url/etag/last_modified/total/filename/save_path/created_at/single_stream/**options 快照**（serde default，旧 sidecar 无此字段可正常加载）/chunks[{start,end,done,status}]）；`save`：`<file>.pfmeta.tmp` 写入 + fsync → rename（与下载文件同目录）；`load`；`check_consistency(meta, probe)` 比对 ETag/Last-Modified/总长，不一致报 `ResourceChanged` |
| `lib.rs` | `EngineHandle`：`new()`（默认配置）/`new_with_config(EngineConfig)`、`set_config()`（热更新：换全局桶、改并发闸门、改默认代理）、`create_task(url, save_dir, options)`（按任务构建代理 Client → probe → chunker → truncate+预分配 → persist → **admit_or_queue**）、`pause/resume/cancel(task_id)`、`query_progress(task_id)`、`subscribe() -> broadcast::Receiver<TaskProgress>`、`resume_from_meta(meta_path)`（含一致性校验 + options 快照重建；全 Done 账本直接落 Completed 终态）、`version()` |

**区间约定**：`Chunk{start, end}` 为**闭区间**（`end` 是最后一个字节的偏移，含），HTTP 层等价 `Range: bytes={start+done_bytes}-{end}`；`done_bytes` 是已写字节数，完成条件 `done_bytes == end - start + 1`。单流计划的 `end = OPEN_END (u64::MAX-1)` 表示读到 EOF。

### 2.2 引擎扩展（任务队列 / 两级限速 / 代理）

**任务队列（全局并发闸门）**：
- `EngineConfig.max_concurrent_tasks`（默认 3）由 `SlotGate`（`AtomicUsize active` + `AtomicUsize max`（可热改））执行；`GateShared` 持有任务表 + FIFO 队列 + 闸门 + 配置，`EngineHandle` 经 `Arc<GateShared>` 共享，dispatcher 任务只持有 `GateShared`（不钉住门面）。
- `create_task` / `resume_from_meta` 完成探测与文件预分配后走 `admit_or_queue`：队列为空且 `try_acquire` 成功 → `Downloading` 并启动 worker 池；否则入队 → `TaskStatus::Waiting`（serde `"waiting"`）。**新任务永不插队**（队列非空时即使有空位也排队，近似 FIFO）。
- 名额释放点：任务终态（`finalize`：Completed/Failed/Cancelled）、`pause`、`cancel`（Downloading → release；Waiting → 仅出队，从未占名额）。释放后向 dispatcher 的 mpsc 发信号，`dispatch_waiting` 循环弹出队首 Waiting 任务置 `Downloading` 并启动。
- `Paused` 与 `Waiting` 语义区分：Paused 是用户主动暂停（不占名额，resume 时若闸门已满会重新排回 Waiting）；Waiting 是系统排队（可取消，无暂停/恢复语义）。
- dispatcher 懒启动（首个 create/resume/set_config 调用时），启动前的事件在 unbounded channel 中缓冲；事件发送无需 runtime。
- `resume_from_meta` 遇到账本全 Done（完成后再恢复）直接落 `Completed` 终态，不 spawn worker、不占名额。

**两级限速（令牌桶）**：
- 一级：任务桶 `TaskCore.task_bucket = options.speed_limit_bps → TokenBucket`，任务的所有 worker 共享；二级：`TaskCore.global = Arc<GlobalLimiter>`，全引擎任务共享，`set_config` 运行时换桶（对**所有**任务立即生效）。
- worker 写盘路径上按每块实际字节数依次 acquire 任务桶与全局桶（都要过 → 实际速率 = min(任务限速, 全局限速)），acquire 包在 `select!` 中可被 run token 打断（暂停/取消响应不受限速阻塞影响）。
- 桶空起步、预约式记账（见 rate_limit.rs），保证限速数学确定性：8 MiB @ 2 MiB/s 实测 ≥ 4 s。

**代理策略**：
- `Cargo.toml` 启用 reqwest `socks` feature；`build_client(proxy)` 按 URL 构建 Client（http/https/socks5/socks5h，reqwest 全协议拦截：纯 http 目标以绝对 URI 形式经代理转发，https 经 CONNECT）。
- 每任务独立 Client：`options.proxy` 优先，否则回退 `EngineConfig.default_proxy`，都无 → 直连（引擎级共享 Client）。probe 与该任务全部 worker 都走任务 Client；无效代理 URL 在 `create_task` 即报错。
- `.pfmeta` 记录 options 快照，`resume_from_meta` 用快照重建任务 Client（续传保持原代理）。

**并发模型**：
- 每任务一个 `TaskCore`（Arc 共享）：账本 `Mutex<Vec<Chunk>>` 只做短临界区（绝不跨 `.await` 持锁）；N 个 tokio worker 从 `claim_next_work()` 认领。
- 暂停/恢复以"运行轮"为单位：每轮一个 `CancellationToken`；pause = 置 Paused + cancel 当前轮 token + join 全部 worker + 把 `Running → Pending`（`done_bytes` 保留）+ 落盘 + 释放并发名额；resume = 重新 probe 一致性校验（失败保持 Paused 并返回 `ResourceChanged`）+ 换新 token + 重新派工（闸门满则排回 Waiting）。Failed 任务也允许 resume（重置重试计数）。
- 落盘集中化：worker 只发 `Notify` 信号，持久化循环在信号或 2 s 定时到达时原子写侧车文件；任务终态（Completed/Failed/Cancelled）在 `finalize` 里再强制落盘一次。
- 进度：独立循环每 500 ms 聚合 `downloaded = Σ done_bytes` 与瞬时速度，经 `broadcast::Sender<TaskProgress>` 推送；`query_progress` 返回即时快照。Waiting 任务无运行循环，仅在状态变化时广播（downloaded=0、speed=0，帧语义不变）。

**割让算法（动态负载均衡）**：`claim_next_work()` 在账本锁内原子完成"扫描 + 割让 + 交接"，保证任意两个 worker 拿到的区间不相交：
1. 优先派发 `Pending` chunk（`Pending → Running`）。
2. 无 Pending 且池中存在空闲 worker（`active_workers < pool_size`）时，找剩余量最大的 `Running` chunk；若其剩余 ≥ `2 × min_chunk_size`（且非单流），从其**尾部**切出 `min_chunk_size` 宽的子块（账本追加新 chunk，原 chunk `end` 收缩），作为新 WorkItem 交给该 worker。
3. `2×` 阈值的意义：给原 worker 保留至少 `min_chunk_size` 的余量——远大于其单个在途网络块（≈64 KiB），配合"worker 每块写盘前重读账本 `end`、到达收缩边界即提前完成"的防御，被割区间保证未被写过、也绝不会被原 worker 越界覆盖。
4. 失败重试由异步定时器在退避到期后把 `Failed{n} → Pending`（保留 `done_bytes`）；worker 空闲时以 150 ms 轮询等待新工作出现。**重试计数由 `TaskCore.retry_counts` 侧表承载**（§9.3）——账本状态在 `Pending → Running` 认领时会抹掉 `Failed{n}` 标记，计数不能从账本状态推断。

**测试矩阵**（`cargo test -p engine` 全绿；本节时期 69 项，媒体管线扩展后见 §2.3——当前共 95 项：64 单测 + 31 集成，另有 1 项 `#[ignore]` 真网络冒烟）：
- 单测 56：chunker 组合（小文件/超大封顶/max_conn=1/不整除余数/不支持Range/长度未知/零长度/config clamp/无缝覆盖）、persist 写读往返 + 原子性（无 tmp 残留/覆盖写/路径约定/开区间往返/一致性 3 分支/**options 快照往返（含 socks5 代理）+ 旧版 sidecar 兼容**）、文件名清洗（非法字符/保留名带扩展名/尾点空格/路径成分/RFC5987 UTF-8/URL 尾段 percent-decode/无段 URL/percent 边界）、scheduler 认领原子性/不重复派发/割让阈值/割让不相交+账本排序无缝/退避曲线/退避重挂（paused time）/耗尽失败/Done-Fatal 终态、worker 416 两分支、**rate_limit 令牌桶速率数学（acquire n ≈ n/limit）/空桶起步/多 worker 共享单桶/空闲间隙补偿/GlobalLimiter 0=不限**、EngineHandle 冒烟 + **SlotGate 计数封顶/默认配置/TaskOptions serde wire 格式/TaskStatus "waiting" 序列化**。
- 集成 13（`tests/integration.rs` 5 + `tests/queue_and_rate.rs` 8，axum 本地服务器 + xorshift 内存数据，零外网）：① 4 连接下载 + SHA-256 比对 + broadcast 终态帧；② 慢速端点下载中 pause（字节冻结校验）→ resume → SHA-256 一致；③ 服务器忽略 Range（200 全量）→ 单流降级成功；④ 服务器对前 2 次 Range 请求强制断连 → 退避重试后完成且 SHA-256 一致；⑤ Range 解析单测；⑥ **8 MiB @ 2 MiB/s 任务限速 → 耗时 ≥4 s 且 <8 s + SHA-256**；⑦ **全局 4 MiB/s × 任务 2 MiB/s → ≈2 MiB/s（≈4 s）；独立引擎仅全局 4 MiB/s → ≈2 s**（两级都过）；⑧ **测试内 ~100 行极简 HTTP 正向代理（绝对 URI 解析/改写 + keep-alive 多请求计数）→ 经代理下载成功；随后直连下载代理请求数增量为 0**；⑨ **socks5 Client 构建 + 死端口探测失败干净（feature 编译证明）+ 非法代理 URL 报错**；⑩ **.pfmeta options 快照往返（中途暂停 → resume_from_meta 快照重建续传完成 + 全 Done sidecar 直接终态）**；⑪ **队列闸门：4 任务/并发 3 → 第 4 个 Waiting，取消一个后 Waiting 自动转 Downloading，全部 SHA-256**；⑫ **暂停释放名额 → Waiting 任务起跑；饱和时 resume 排回 Waiting；再取消 → 起跑完成**；⑬ Range 解析单测（第二套）。

### 2.3 引擎扩展（媒体管线：yt-dlp 解析 / 双轨编排 / ffmpeg 合并）

模块：`engine/src/media.rs`（`pub mod media`），对 crate 外全公开，供 src-tauri 的 IPC 层（下一棒）对接。本节实现零改动 GUI 与 src-tauri——**唯一例外**：`From<&AppConfig> for EngineConfig` 是无 `..Default::default()` 的完整结构体字面量，`EngineConfig` 按规格新增 `media_yt_dlp_path / media_ffmpeg_path` 后必须补 `..Default::default()` 才能编译（一行机械修补，无任何 IPC/行为变更）。

**外部工具发现**（`find_yt_dlp() / find_ffmpeg()`，async）：
- 顺序：显式配置 `EngineConfig.media_yt_dlp_path / media_ffmpeg_path`（路径不存在 → `EngineError::ToolMissing`，**不静默回退**）→ `PATH` → Windows WinGet 标准落点通配（`%LOCALAPPDATA%\Microsoft\WinGet\Packages\yt-dlp.yt-dlp_*\yt-dlp.exe`、`Gyan.FFmpeg_*\ffmpeg-*\bin\ffmpeg.exe`；包目录按名升序、ffmpeg 版本目录按名**降序**取最新）→ 首个存在者。
- 版本探测 `<tool> --version`（yt-dlp）/ `<tool> -version`（ffmpeg）10s 超时；**ffmpeg 只认 `-version`，`--version` 会被拒绝（Unrecognized option, exit 1）**——按工具选 flag。
- 发现结果进程级缓存（`TOOL_CACHE`，key=工具名+路径，只缓存成功解析）；`clear_tool_cache()` 供测试/配置变更后重探。`ffprobe_path(ffmpeg)` 返回同目录 ffprobe（gyan 全量构建自带）。

**解析契约**：`parse_video(yt_dlp_path, url, extra_args) -> Result<VideoInfo, EngineError>`
- 命令：`yt-dlp -J --no-warnings <url> [extra_args...]`（tokio Command，`kill_on_drop(true)`，超时 120s，stdout 全量捕获；drop future 即杀子进程——取消友好）。
- 输出解析（`parse_video_json`）：整段单 JSON（单视频；playlist 对象下钻到第一个带非空 `formats` 的 entry）→ 不行再逐行 JSON Lines 取第一个带 `formats` 键的行。**无 `formats` 键的对象一律不接受**（否则 `serde(default)` 会把 `{"id":...}` 吞成空 `VideoInfo`，污染多行选取）。
- `VideoInfo{extractor, title, webpage_url, duration, formats: Vec<VideoFormat>}`；`VideoFormat{format_id, url, ext, vcodec, acodec, height, width, filesize, filesize_approx, tbr, protocol, http_headers: BTreeMap}` ——字段名与 yt-dlp JSON **原样一致（snake_case）**、全字段 `#[serde(default)]`、`http_headers: null` → 空 map（wire 格式 = yt-dlp JSON 本身，GUI 端 TS 类型照抄即可）。
- 失败分类：二进制不存在 → `ToolMissing`；120s 超时 → `Unrecoverable("yt-dlp timed out …")`；退出码非 0 → `Unrecoverable("yt-dlp failed: <stderr 关键行>")`（优先 `ERROR` 行，如 *Unsupported URL*）；退出 0 但无可用 JSON → `Unrecoverable`（附 stderr 尾部）。
- 选择辅助：`video_formats()/audio_formats()`（vcodec/acodec ≠ `"none"` 且 url 以 http 开头——manifest 排除）、`best_video()`（height↓ → tbr↓ → size↓）、`best_audio()`（tbr↓ → size↓）。

**双轨编排**：`download_video(handle, url, save_dir, options)`（便捷封装：best 对 + 自动发现工具）与 `download_video_with(VideoRequest)`（全参数：yt-dlp/ffmpeg 显式路径、extra_args、video/audio_format_id、keep_temp）。
- 流程：注册视频任务（`Parsing`，此刻起可 `cancel_video`，杀 yt-dlp）→ `parse_video` → 选格式 → **`create_task ×2`**：两轨落 `save_dir\.pfvideo\<video_task_id>\`，`TaskOptions.headers` 按 **用户 headers < format.http_headers < 自动 Referer=webpage_url（仅当缺失）** 合成——视频直链必需的 Referer/UA 由 yt-dlp 的 `http_headers` 自动带入 → 返回 `VideoTask`（此刻起后台编排器接管）。
- 编排器（200ms 轮询 + 状态变化广播）：任一轨 `Failed/Cancelled` → cancel 另一轨、清临时目录、整体 `Failed`；双 `Completed` → 合并。
- 合并：`ffmpeg -y -i <video> -i <audio> -c copy [-movflags +faststart] <out>`——免转码；`+faststart` 仅 `.mp4` 容器（它是 mov/mp4 muxer 私有选项）；容器规则：video 轨 `ext == "mp4"` → `save_dir\<title>.mp4`，否则 `.mkv`；title 经 `sanitize_windows_filename` 清洗（空则 `download`）；超时 600s、取消即杀 ffmpeg（kill_on_drop）。成功后删两轨临时目录（`keep_temp=true` 保留），广播 `Completed{path}`。
- 状态机 `VideoTaskStatus`（serde snake_case）：

  ```
  Parsing ──cancel──▶ Cancelled
     │ parse 失败 → Failed(msg)（Err 返回给调用方）
     ▼
  DownloadingTracks{video: TaskStatus, audio: TaskStatus}   ← 两轨 TaskStatus 快照实时映射
     │ 任一轨 Failed/Cancelled → Failed(msg)（另一轨被 cancel、临时目录清理）
     │ cancel → Cancelled（轨道取消、临时目录清理）
     ▼ 双 Completed
  Merging ──cancel──▶ Cancelled（杀 ffmpeg、清产物+临时目录）
     │ 合并失败 → Failed(msg)
     ▼
  Completed{path}
  ```
  终态一次定型（`set_status` 守卫：终态后任何转换被拒）；`cancel_video` 幂等（终态后 no-op）。
- 注册表：`GateShared.videos: Mutex<HashMap<String, Arc<VideoShared>>>`；`query_video_status(id)` 查询状态、`cancel_video(id)` 取消；`VideoTask{id, title, webpage_url, video_track_id, audio_track_id, temp_dir, output_path, keep_temp, status}` 为返回时快照。

**事件模型（GUI 适配重点）**：
- 任务进度通道**不变**：`subscribe() -> broadcast::Receiver<TaskProgress>`——src-tauri 的 `task-progress` 转发零改动。
- 新增独立视频事件通道：`subscribe_video() -> broadcast::Receiver<VideoProgress>`；`VideoProgress{videoTaskId, title, status: VideoTaskStatus, videoTrackId?, audioTrackId?}`（camelCase；两轨 id 在 Parsing 阶段为 `null`，之后可用于直接读 `query_progress(track_id)` 拿双轨字节进度）。**未采用**“broadcast payload 改 `EngineEvent` 枚举”的方案——那会改变 `subscribe()` 的既有消费者（src-tauri 转发器）签名，与本轮 src-tauri 零改动约束冲突；GUI 下一棒只需新增订阅 `video-progress` 事件。
- `EngineHandle::task_file_path(task_id) -> PathBuf`：任务落盘路径（媒体管线用它定位合并输入；GUI 亦可用于“打开所在文件”）。
- `EngineError` 新增 `ToolMissing(String)`（src-tauri 仅 `e.to_string()`，无 exhaustive match 影响）。

**headers 扩展（请求级自定义头）**：
- `TaskOptions.headers: BTreeMap<String, String>`（serde default，camelCase 键名同为 `headers`；与 `proxy` 叠加互不影响）。应用在**请求层**：probe 的 HEAD / Range-GET 与 worker 的 GET 都逐条 `.header(k, v)`（共享 Client 不动）；request 级值覆盖 Client 级默认（如引擎 UA）。`create_task` / `resume_from_meta` 即校验 header 名/值（非法 → `InvalidState`，杜绝 reqwest 构建请求时 panic）。侧车快照自动携带 headers，续传保持。
- 顺带修复预存竞态：`TaskCore.save_lock` 串行化 sidecar 写——并发 `save_meta_now`（persist 循环 × pause/finalize）曾在同一 `.pfmeta.tmp` 上 `File::create`+write 交错，偶发产出「合法 JSON 前缀 + 残尾」（trailing characters）或 rename NotFound。

**测试矩阵**（`tests/media_pipeline.rs` 18 项：17 过 + 1 `#[ignore]` 真网络冒烟；fake yt-dlp = .cmd batch 桩 `type fixture.json`，媒体轨由真实 ffmpeg lavfi 生成）：
- 解析：单 JSON 结构/最佳对选择、JSON Lines 取首个带 formats 行、playlist 下钻、业务错误（stderr `ERROR` 行透出）、非 JSON 分类、工具缺失 `ToolMissing`、无 formats 键对象拒绝。
- 全链路：fake yt-dlp fixture（本地录制服务器端口内嵌）→ 双轨下载（真实 ≈8 MiB h264 轨 + ≈2 MiB aac 轨，字节数精确断言）→ `-c copy` 真合并 → ffprobe 校验恰 1 video + 1 audio 流 → 输出名 `Fake Video _Test_.mp4`（title 清洗）→ 临时目录删除 → 广播序列 Parsing→DownloadingTracks→Merging→Completed 全出现；逐请求断言 format `http_headers`（UA 覆盖）与自动 Referer 到达源站。
- headers：probe+worker 每请求三头齐全 + SHA-256；headers×proxy 叠加（微型正向代理计数 + 源站头断言）；非法 header 名/值 create_task 即拒；serde wire 往返。
- 发现：WinGet 通配命中真实安装、版本非空、配置路径缺失 → ToolMissing、ffprobe 同目录存在。
- ffmpeg：lavfi testsrc(2s)+sine(2s) → `-c copy` 合并 → ffprobe 双流；ffmpeg 路径缺失 → ToolMissing。
- 取消：下载中 `cancel_video` → Cancelled + 双轨 Cancelled + 临时目录/产物清理 + 幂等重入；显式格式选择（360p 生效、未知 id 干净报错）；音轨 404 → 整体 Failed + 存活轨被取消。
- **B 站真实解析冒烟（`#[ignore]`，`cargo test -p engine --test media_pipeline -- --ignored --nocapture`）**：BV1GJ411x7h7 实测通过——title《【官方 MV】Never Gonna Give You Up - Rick Astley》、duration 212.4s、15 formats（12 video / 3 audio）、best video `30080` 1920×1080 mp4 ≈69.8 MB、best audio `30280` m4a ≈5.4 MB（真实 winget yt-dlp 2026.11.23，网络可达）。

## 3. IPC command 初步清单

前端通过 `invoke` 调用，全部经 src-tauri 转发给 engine：

| Command | 参数 | 返回 | 说明 |
|---|---|---|---|
| `create_task` | `url: String`, `save_dir: String`, `options?: TaskOptions`（camelCase serde，`None`/`{}` = 默认：8 连接、不限速、引擎默认代理） | `task_id: String` | 创建下载任务：engine 内部走 probe → chunker → 建立持久化状态，然后**按全局并发闸门 admit（Downloading）或排队（Waiting）**。 |
| `pause_task` | `task_id: String` | `()` | 暂停任务：scheduler 停止分派并等待在跑 worker 收尾，persist 落盘当前进度，**释放并发名额**（触发出队下一个 Waiting 任务）。 |
| `resume_task` | `task_id: String` | `()` | 恢复任务：persist 读回进度账本，校验资源一致性（probe 复查）后继续调度；闸门已满时任务回到 `Waiting` 排队。 |
| `query_progress` | `task_id: String` | `TaskProgress`（总长、已完成、速度、chunk 明细、状态，状态含 `waiting`） | 进度查询；进度帧同时经 `task-progress` event 推送（本命令兜底）。 |
| `cancel_task` | `task_id: String` | `()` | 取消并清理：停止 worker、删除未完成临时文件与持久化状态；取消 Waiting 任务仅出队。 |
| `parse_video` | `url: String` | `VideoInfo`（snake_case，字段与 yt-dlp JSON 原样一致） | 视频页解析：按配置解析 yt-dlp 路径（`mediaYtDlpPath`，空=`PATH`→WinGet 自动发现）→ `media::parse_video`（`yt-dlp -J`，120 s 超时）。失败透传 `ToolMissing` / `Unrecoverable` 字符串。 |
| `download_video` | `url: String`, `save_dir: String`, `options?: TaskOptions`, `video_format_id?: String`, `audio_format_id?: String`, `keep_temp?: bool` | `VideoTask`（camelCase：`id/title/webpageUrl/videoTrackId/audioTrackId/tempDir/outputPath/keepTemp/status`） | 启动视频下载（内部重新 parse → 按格式 id 选轨，`None`=best → 双轨 `create_task` → 后台编排合并）。返回后实时状态走 `video-progress` 事件与 `query_video_status`。 |
| `cancel_video` | `video_task_id: String` | `()` | 取消视频任务（任意阶段，幂等；终态 no-op）：取消双轨、杀 yt-dlp/ffmpeg 子进程、清临时目录与半成品。 |
| `query_video_status` | `video_task_id: String` | `VideoTaskStatus`（serde snake_case：`"parsing"` \| `{"downloading_tracks":{video,audio}}` \| `"merging"` \| `{"completed":{path}}` \| `{"failed":msg}` \| `"cancelled"`） | 视频任务状态机快照（兜底 / 首帧填充）。 |
| `get_app_config` | — | `AppConfig{maxConcurrentTasks, globalSpeedLimitBps, defaultProxy, mediaYtDlpPath, mediaFfmpegPath, bridgeEnabled, bridgePort, closeToTray, launchOnStartup, registerProtocol, updateManifestUrl, updaterBaseUrl}` | 读取应用设置（工具路径为可选字符串，`null`=自动发现；系统集成三开关见 §6；更新器两字段见 §7）。 |
| `set_app_config` | `config: AppConfig` | `AppConfig`（normalize 后回显） | 保存应用设置：热更新引擎（全局限速桶 / 并发闸门 / 默认代理 / **yt-dlp、ffmpeg 路径**）并写 JSON 配置文件（`%APPDATA%/com.polyfetch.app/config.json`，启动时加载；纯前端偏好「默认线程数」存 localStorage）。**工具路径校验**：填了但路径不存在 → 保存即报错（不静默回退）；空=自动发现（`PATH` → WinGet 标准落点）。**更新器 URL 校验**：`updateManifestUrl` / `updaterBaseUrl` 填了就必须 http(s) 前缀，空=禁用/生产默认。**桥热更新**：`bridgeEnabled`/`bridgePort` 变化时停旧桥（graceful shutdown）并按新配置重绑端口、重写握手文件；关桥时删除 `bridge.json`。**系统集成副作用**：`launchOnStartup` / `registerProtocol` 变化时在提交前写/删 HKCU 注册表（见 §6），失败则整个保存报错回滚（写后读校验一致才提交）。 |
| `take_pending_protocol_url` | — | `null` 或 `{url, suggestedSaveDir}`（camelCase） | 取走（并清空）`pfdownload://` 唤起时命令行解析出的目标 URL；`suggestedSaveDir` 是 Rust 侧兜底目录（下载目录，`POLYFETCH_BRIDGE_SAVE_DIR` env 可覆盖）。前端挂载后拉取一次（拉模式不会像事件那样在 webview 加载完成前丢失）。 |
| `yt_dlp_current_version` | — | `{path, version}` | 本地探测当前 yt-dlp（遵守 `mediaYtDlpPath` → PATH → WinGet；无网络）：设置面板「更新」分区版本显示。 |
| `check_yt_dlp_update` | — | `{current, path, latest, updateAvailable, error}` | yt-dlp 更新检查：`GET {api_base}/releases/latest`（UA 头 + 15s 超时；基址见 §7 `updaterBaseUrl`），日期版本字符串比较。**网络失败/限流 = 软答案**（`latest:null` + 可读 `error`），不是错误弹窗。 |
| `update_yt_dlp` | — | `{newVersion}` | yt-dlp 自更新：下载 → SHA2-256SUMS 校验（不符删 tmp 报错）→ 原子替换当前生效的二进制 → 重探测 `--version` → 清 engine 工具缓存。**ffmpeg 不做更新**（见 §7）。 |
| `check_app_update` | — | `{configured, current, latest, updateAvailable, downloadUrl, notes, error}` | 应用 manifest 更新检查框架（`updateManifestUrl` 未配置 → `configured:false`；v0.1.0 不自动安装）。 |
| `open_app_update_url` | `url: String` | `()` | opener 打开 manifest 提供的下载页（仅 http(s)，其余拒绝）。 |

事件转发：setup 内两个常驻循环 —— `subscribe()` → `task-progress`（既有），`subscribe_video()` → `video-progress`（camelCase `VideoProgress{videoTaskId,title,status,videoTrackId?,audioTrackId?}`）；Lagged 优雅跳过，模式一致。第三个事件源是**桥服务**：`bridge-task`（`{taskId, url, port}`，浏览器扩展经桥创建任务时发出，前端据此补任务行，字节进度仍走 `task-progress`）。

已实现：`app_version` → `"PolyFetch 0.1.0 (engine 0.1.0)"`，用于验证 前端 → src-tauri → engine 的 IPC/依赖链路。

前端（`src/App.tsx`）为顶部页签布局（`tab-download`「普通下载」/ `tab-video`「视频解析」，普通下载为默认页签、行为不变）；状态徽标映射含 `waiting → 排队中`；任务卡对 Waiting 任务只提供「取消」；设置面板（可折叠，`data-testid=settings-*`）提供默认线程数（1-64，localStorage）、全局限速（MB/s，0=不限）、代理地址（空=直连）与**「工具路径（高级）」**（`set-ytdlp` / `set-ffmpeg`，空=自动发现，保存走 `set_app_config` 且校验路径存在性），保存后提示「已保存，对新任务生效（工具路径对下次解析/下载生效）」。

**视频解析页签**（`data-testid=video-*`）：URL + 保存目录 + 「解析」按钮（loading 态 `video-parsing`）→ 结果头部（标题/时长/站点）+ 两组单选格式列表（视频轨按高度降序前 20：清晰度/编码/扩展名/大小；音频轨按 tbr 降序前 20；默认勾选 best，`video-format-video-i` / `video-format-audio-i`）+「开始下载」→ `download_video`。**视频任务面板**（`video-row` / `video-status`）：状态徽标 解析中 / 下载轨道(视频 xx%·音频 xx%) / 合并中 / 已完成 / 失败 / 已取消——双轨字节进度复用既有 `task-progress` 通道（按 `videoTrackId`/`audioTrackId` 挂载，合并中与终态不再消费轨道帧），行内 `data-history` 记录完整 wire 状态时间线；完成态显示输出文件名（`video-output`）；非终态提供取消（`btn-cancel-video`）；`ToolMissing` 错误显示为「未找到 yt-dlp，请在设置中指定路径或安装」。

## 4. 构建命令备忘（Windows / 本机特有约束）**硬约束：所有 cargo 侧命令必须把 target 目录指到短路径 `C:\ct`。**

```powershell
# 每个新的 PowerShell 会话都要先设：
$env:CARGO_TARGET_DIR = 'C:\ct'

cargo check          # 全 workspace 静态检查
cargo build          # 编译
pnpm tauri dev       # 开发模式（tauri CLI 内部会起 cargo，同样受该环境变量影响）
pnpm tauri build     # 产物打包
```

**原因**：本机 `cl.exe`（MSVC 14.51）存在 **D8050** bug——当编译命令行超出上限且工作目录/目标路径过长时，`error D8050: 未能将命令行放入调试记录中`，直接失败。Tauri 依赖树里的 `ring` 等 C 依赖极易触发（默认 target 路径 `E:\demo\hdcs\polyfetch\src-tauri\target\debug\build\...` 过长）。把 `CARGO_TARGET_DIR` 指到 `C:\ct` 大幅缩短命令行/调试记录路径，已实测绕过。

- pnpm / vite 侧命令不受影响，无需设置。
- target 目录在仓库外，`src-tauri/target` 不会出现在 git 里。
- 若换机器/换 MSVC 版本无 D8050 问题，可去掉该变量，但保留它也无害。

### 已验证命令（引擎扩展迭代，本会话）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check --workspace --all-targets` | exit 0 |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test -p engine` | exit 0（69 项全绿：单测 56 + 集成 13） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test --workspace` | exit 0（73 项全绿，含 src-tauri 4 项 AppConfig 归一化/校验/落盘往返） |
| `pnpm build`（tsc && vite build） | exit 0 |
| `node .e2e/e2e_v2.mjs` | exit 0（GUI E2E 28/28：设置面板渲染 + 配置重置、队列 4 任务/并发 3 状态流转 + sha256、全局 1 MB/s 限速速度显示 ±30% + sha256） |
| `node .e2e/e2e_drive.mjs` | exit 0（旧版 GUI E2E 回归 27/27 全绿） |
| `pnpm tauri dev` | 窗口启动，页面显示 `PolyFetch 0.1.0 (engine 0.1.0)` |

### 媒体管线迭代（本会话）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check --workspace --all-targets` | exit 0（无 warning） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test --workspace` | exit 0（**98 项全绿 + 1 项 `#[ignore]`**：engine 单测 64 + integration 5 + media_pipeline 17 + queue_and_rate 8 + src-tauri 4；连续两轮全绿） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test -p engine --test media_pipeline -- --ignored --nocapture` | exit 0（B 站 BV1GJ411x7h7 真实解析：15 formats / 1080p best video / m4a best audio，见 §2.3） |

GUI E2E 与 `pnpm tauri dev` 未在本轮重跑（前端与 IPC 归下一棒；engine 侧改动经 98 项 Rust 测试覆盖）。

### GUI 集成迭代（本会话：视频解析页签 + IPC + E2E）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check --workspace --all-targets` | exit 0 |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test --workspace` | exit 0（**101 项全绿 + 1 项 `#[ignore]`**：engine 98 + src-tauri 7（新增 3 项 AppConfig 媒体路径 wire/校验/映射测试）） |
| `pnpm build`（tsc && vite build） | exit 0 |
| `node .e2e/e2e_media.mjs` | exit 0（**GUI 媒体 E2E 38/38 全绿**，见下） |
| `node .e2e/e2e_drive.mjs` | exit 0（旧版回归 27/27 全绿） |
| `node .e2e/e2e_v2.mjs` | exit 0（回归 28/28 全绿） |

**e2e_media.mjs（CDP，全链真实）**：fake yt-dlp .cmd（fixture：720p/360p 视频 + audio 音频，`http_headers` 带 UA，url 指向本地服务器）+ range-server 扩展（`preloaded` 预载真实 lavfi 生成媒体：h264/mp4 ≈9.3 MiB + aac/m4a ≈1.4 MiB，端点级 100 ms/64 KiB 慢速节流，数据落盘供 sha256）+ **真 ffmpeg 8.1.1 合并**。断言覆盖：设置面板工具路径保存（含提示文案）→ 解析 loading 态 → 标题/时长(1:01)/站点渲染 → 双组格式列表（数量 2/1、高度降序、best 默认勾选、点击单选）→ 下载状态时间线 `parsing>downloading_tracks>merging>completed`（行内 `data-history` 与实时采样双口径，含「下载轨道(视频 xx%·音频 xx%)」双轨百分比）→ 完成输出文件名（清洗后 `E2E Media _Clip_.mp4`）→ **真 ffprobe 校验恰好 1 video(h264) + 1 audio(aac) 流** → 第二任务在 downloading_tracks 中点取消 → `cancelled` + 终态隐藏取消按钮 + 首任务不受影响。清理：杀进程树、删产物/fixture/配置文件/WebView2 profile。

**回归注意**：WebView2 profile 持久化 localStorage（`pf-default-connections`），强杀进程会丢最近写入——e2e_media 收尾已删除 profile；v2 的 CDP onmessage 增加了 teardown 帧防御（断言语义未变）。

### 系统集成迭代（本会话：托盘 + 自启动 + pfdownload:// 协议）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check --all-targets` | exit 0（无 warning） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test` | exit 0（**126 项全绿 + 1 项 `#[ignore]`**：engine 94 + src-tauri 32（新增 registry 8 项 + 系统集成配置 5 项，基线 113 → 126）） |
| `pnpm build`（tsc && vite build） | exit 0 |
| `node .e2e/e2e_sys.mjs` | exit 0（**系统集成 E2E 34/34 全绿**：托盘链（真 WM_CLOSE → 进程存活 + 主窗隐藏）→ 三开关翻转保存 + HKCU reg query 断言 + 重启读回 → **真 pfdownload:// shell 派发**（OS 经注册类拉起 dev exe → 任务创建 → 文件落 Downloads 1048576 字节 sha 匹配）→ 注册表零残留核验） |
| `node .e2e/e2e_drive.mjs` | exit 0（回归 27/27 全绿） |
| `node .e2e/e2e_v2.mjs` | exit 0（回归 28/28 全绿） |
| `node .e2e/e2e_media.mjs` | exit 0（回归 38/38 全绿） |
| `node .e2e/e2e_bridge.mjs` | exit 0（回归 29/29 全绿；首轮 28/29——「GUI booted with version line」为既有启动竞态 flake，复跑通过） |

**本会话修复的实现 bug**（E2E 抓出来的）：① 协议查询/删除误把 HKCU 全路径传给以 `Software\Classes` 为基准的相对操作 → 写/读/删全部落到嵌套伪键 `Classes\Software\Classes\…`（改为裸类名 + 回归测试守护）；② `get_pfdownload_protocol` 同样传了全路径 → 写后校验不一致导致保存失败回滚；③ Windows ShellExecute 协议派发会在 URI 尾部附加字面 `/` → 解析器剥离（`%2F` 不受影响），否则引擎拿到的 URL 尾段为空、文件名回退 `download`。

### 更新器迭代（本会话：yt-dlp 自更新 + 应用 manifest 框架）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check --workspace --all-targets` | exit 0（仅剩基线遗留的 registry.rs `PROTOCOL_KEY_PATH` dead_code warning，非本会话引入） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test --workspace` | exit 0（**157 项全绿 + 1 项 `#[ignore]`**：engine 94 + src-tauri 63（新增 updater 33 项 + 更新器配置 3 项，基线 126 → 157）） |
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo test -p polyfetch --lib updater::tests::real_github_check_yt_dlp_update -- --ignored --nocapture` | exit 0（真实 GitHub 直连：current=2026.11.23（winget）/ latest=2026.12.06 / updateAvailable=true，2.41s） |
| `pnpm build`（tsc && vite build） | exit 0 |
| `node .e2e/e2e_upd.mjs` | exit 0（**更新器 E2E 24/24 全绿**，见 §7；真实 winget yt-dlp.exe mtime+size 前后一致） |
| `node .e2e/e2e_drive.mjs` 等 5 套旧 E2E | 回归全绿（27/28/38/29/34，见下表） |

## 5. 浏览器桥（browser bridge，`src-tauri/src/bridge.rs` + `extension/`）

让浏览器扩展把下载交给 PolyFetch 接管。完整协议、安全模型论证与 Firefox 适配注意事项见 `docs/BROWSER_EXTENSION.md`；此处只记架构要点。

**模式选择**：localhost HTTP 桥（127.0.0.1 + Bearer token），非 Chrome Native Messaging——跨浏览器（Chrome/Edge/Firefox 同一套扩展）、调试容易、开发量小；TDM Fast 官方扩展的"与本机软件无缝协作"即同模式。桥与主程序同进程（Tauri setup 内 `tauri::async_runtime::block_on(restart_bridge(...))` spawn axum）。

**路由表**（axum，`bridge::build_router`）：

| 方法 | 路径 | 鉴权 | 说明 |
|---|---|---|---|
| GET | `/ping` | 免 | `{ok, version, port, token}` 发现端点（loopback + 无 ACAO 使网页读不到 token） |
| POST | `/download` | `Authorization: Bearer <token>` | `{url, filename?, referer?, headers?}` → `engine.create_task`（referer/headers 合并进 `TaskOptions.headers`；保存目录=系统下载目录，`POLYFETCH_BRIDGE_SAVE_DIR` env 可覆盖）；成功 `{taskId}` 并向前端 emit `bridge-task` 事件；401/400/413/500 JSON 错误体 |
| OPTIONS | * | — | CORS 预检：`chrome-extension://` / `moz-extension://` Origin → 204 + allow 头（ACAO 回显 Origin）；其余 → 403 无 ACAO |

**安全模型（纵深）**：① 只绑 loopback；② 写请求 Bearer token（32 字节 OS 熵 hex，随桥启动生成）；③ CORS 只放行扩展 Origin（网页带 `Authorization` 必触发预检被拒）；④ Host 必须是 loopback（杀 DNS rebinding）；⑤ body 64 KiB 上限（413）。

**握手与端口**：`%APPDATA%/com.polyfetch.app/bridge.json` `{port, token}` 原子写；端口取 `AppConfig.bridgePort`（默认 17610），占用时递增重试 ≤10 次，实际端口写回握手文件；`set_app_config` 检测 `bridgeEnabled`/`bridgePort` 变化 → 停旧桥（watch-channel graceful shutdown）+ 重绑；关桥删除握手文件。**优雅退出（托盘「退出」/ 最后一窗关闭）经 `RunEvent::Exit` 钩子同样删除握手文件**（`remove_bridge_handshake_file`，单测守护）——握手文件不再比它描述的桥活得更久，死 token 不再误导扩展诊断；强杀进程不触发（尽力清理语义）。token 每次启动随机生成 → 扩展侧配套自愈：`ensureBridge(force)` 带 **5s TTL 缓存**、`handOffToPolyFetch` 两轮 attempt（401/网络失败 → 强制重 ping → 单次重试），接管失败的 `Failed to fetch` / `unauthorized` 两类报错已被翻译与自愈（详见 BROWSER_EXTENSION.md §7；扩展侧逻辑单测 `.e2e/ext_handoff_unit.mjs` 17 断言）。

**GUI 事件链路**：桥任务不在前端 React state 里诞生 → `bridge-task` 事件（`{taskId, url, port}`）由 `App.tsx` 监听补行（`query_progress` 初始快照），随后字节进度复用 `task-progress` 通道，操作（暂停/恢复/取消）与 GUI 自建任务完全一致。

**扩展结构**（`extension/`，MV3，纯原生 JS）：`background.js`（service worker：端口发现 + token 缓存、`webRequest.onResponseStarted` 嗅探 video/audio/octet-stream/zip/pdf 及 ≥8MiB 大文件、contextMenus 三类右键接管、popup 消息总线、badge）、`content.js`（页面 `a[href]` 后缀扫描增量并入列表 + 接管 toast）、`popup.html/js/css`（嗅探列表 + 全部接管 + 连接徽标 + 桥端口设置，中文）、`icons/`（ffmpeg 由 tauri 图标 scale 生成）。嗅探去重（同 URL 一次）、内存上限 500 条、镜像 `storage.session`。

**测试**：`bridge.rs` `#[cfg(test)]` 10 项（握手往返/目录失败/token 强度/bind 重试/401/CORS 分支/Host 403/413/端到端下载+header 逐请求到达+sha256/错误码映射）+ `lib.rs` bridge 配置 1 项；E2E `.e2e/e2e_bridge.mjs` 29 断言（真实 dev + 真实 4 MiB range-server：ping 一致性 → Bearer 建任务 → GUI 行 completed → 落盘 sha256 → 全套安全断言）。

## 6. 系统集成（托盘 / 自启动 / pfdownload:// 协议，`src-tauri/src/registry.rs` + `lib.rs`）

三项 Windows 系统集成全部只写 **HKCU**（无需管理员），注册表操作集中在 `registry.rs`，配置位在 `AppConfig`（serde camelCase，缺键时按默认值加载）。

### 6.1 AppConfig 字段表（系统集成相关）

| 字段 | 类型 | 默认 | 说明 |
|---|---|---|---|
| `closeToTray` | `bool` | `true` | 关窗行为：开=点 X 隐藏窗口到托盘（进程驻留，托盘「退出」才真正退出）；关=X 真正退出。 |
| `launchOnStartup` | `bool` | `false` | 开机自启动开关，副作用写/删 HKCU Run 值 `PolyFetch`。 |
| `registerProtocol` | `bool` | `false` | `pfdownload://` 协议注册开关，副作用建/删 HKCU 协议类键树。 |

这三个字段是**宿主集成关注点**，刻意不映射进 `EngineConfig`（`From<&AppConfig>` 保持对 EngineConfig 字段的完整字面量；`system_integration_fields_stay_out_of_engine_config` 测试守护）。

### 6.2 系统托盘（`lib.rs::build_tray`）

- `tauri` 开 `tray-icon` feature；`TrayIconBuilder::with_id("polyfetch-tray")`：图标用 `tauri.conf.json` bundle 图标（`default_window_icon`），tooltip `PolyFetch`，右键菜单 = 「显示主窗口（pf-show）/ 退出（pf-quit）」，`show_menu_on_left_click(false)` 让**左键单击=恢复主窗口**（show + unminimize + focus），右键才弹菜单。
- 菜单「退出」走 `app.exit(0)` **真退出**——这是托盘驻留模式下唯一的正式退出入口。
- 托盘构建失败（极罕见，如 explorer 死亡）只打日志不崩（与桥同策略：可选基础设施）。

### 6.3 关窗行为（`on_window_event` CloseRequested）

```
CloseRequested（点 X / WM_CLOSE / 脚本 window.close()）
  ├─ closeToTray = true  → api.prevent_close() + window.hide()（进程驻留托盘，任务继续跑）
  └─ closeToTray = false → 放行 → 窗口关闭 → Tauri 默认行为：全部窗口关闭即退出进程
```

开关值**每次关窗时实时读** `AppState.config`（保存后立即生效，无需重启）。

### 6.4 自启动（`registry.rs`）

- 键：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，值名 `PolyFetch`，REG_SZ：
  `"<exe绝对路径>" --hidden`（带引号防路径空格；`--hidden` → 启动时 `std::env::args` 检测，setup 里隐藏主窗=托盘驻留启动）。dev 模式（`C:\ct\debug\polyfetch.exe`）同样可用（写的是 `current_exe()` 的绝对路径）。
- `set_app_config` 副作用：开关变化时 set（幂等覆写）/ unset（缺值也算成功）；**写后读回校验一致才提交配置**，不一致/失败 → 保存报错。
- 查询：`get_autostart()` 返回当前值（`None`=未注册；类型不符 REG_SZ 时返回空串标记，便于覆写修复）。

### 6.5 pfdownload:// 协议关联（`registry.rs`）

- 键树（`set_pfdownload_protocol`）：`HKCU\Software\Classes\pfdownload`，默认值 `URL:PolyFetch Protocol`、空 REG_SZ 值 `URL Protocol`（shell 派发标记）、`shell\open\command` 默认值 `"<exe>" "%1"`。
  **实现注意**：`create_subkey`/`delete_subkey_all` 的路径相对**已打开的键**——必须在 `Software\Classes` 上用裸类名（`pfdownload`）操作；传 HKCU 全路径会嵌套出 `Classes\Software\Classes\…` 伪键（有回归测试守护）。
- 唤起链路：OS shell 派发 → 新进程 `argv` 含 `pfdownload://<url-encoded-target>`（实测 ShellExecute 会在 URI 尾部追加一个字面 `/`——解析器剥离这个 shell 附加斜杠，生产者编码的 `%2F` 不受影响）→ `parse_pfdownload_arg` 严格解析（scheme 大小写不敏感；**单层**百分号解码，坏转义/非 http(s) 目标/控制字符/双层编码一律拒绝）→ 解码结果暂存 `AppState.pending_protocol_url` → 若非 `--hidden` 启动则顺带显示主窗 → webview 挂载后 `take_pending_protocol_url` 拉取 → 前端按「上次保存目录（localStorage）或 Rust 建议（下载目录）」直接 `create_task`，任务行走普通 GUI 行。
- 解析器配套 `encode_pfdownload_uri`（RFC 3986 unreserved 集合外的字节全部转义），往返/非法输入/嵌套 URL 均有单测。

### 6.6 测试与 E2E

- 单测（`registry.rs` 7 项 + `lib.rs` 5 项）：注册表写→查→删往返（**测试专用名** `PolyFetchTest_Auto` / `pfdownload-test`，测前测后各清一次且互不交叉——并行测试下共享清扫会互删）；URI 编解码往返/拒绝/嵌套；AppConfig 三字段默认值/camelCase wire/legacy 缺键/落盘往返/不进 EngineConfig。
- E2E `.e2e/e2e_sys.mjs`（CDP + 真实 shell 派发）：托盘链（默认值断言 → **真 WM_CLOSE 驱动关窗** → 进程存活 + 主窗句柄归零=托盘驻留）→ 设置往返（三开关翻转保存 → HKCU reg query 断言 → 重启读回 OFF/ON/ON + config.json 断言）→ **真协议唤起**（`Start-Process "pfdownload://…"` → OS 经注册类拉起 dev exe → range-server 命中增量 + 文件落 Downloads）→ 清理 + 注册表零残留核验（reg query 全部 NOT FOUND）。

## 7. 组件更新器（yt-dlp 自更新 + 应用 manifest 框架，`src-tauri/src/updater.rs`）

完整架构 / 校验链 / 安全论证 / 手动网络测试步骤见 **`docs/UPDATER.md`**；此处只记要点。

- **yt-dlp 更新链**：`find_yt_dlp_with` 定位当前生效二进制（遵守 `mediaYtDlpPath`）→ `GET {api_base}/releases/latest`（UA 必带，15s）→ 日期版本字符串比较 → 需要更新时 `GET {dl_base}/yt-dlp.exe` 流式写**同目录 tmp**（边写边 sha256）→ 与 release 自带的 `SHA2-256SUMS` 中 `yt-dlp.exe` 行比对（兼容 `*` 二进制标记/大写/CRLF/大小写不敏感文件名）→ 原子 `rename` 覆盖（Windows=MOVEFILE_REPLACE_EXISTING；目标被占用兜底 remove+rename）→ 重探测 `--version` → 清 `media::clear_tool_cache()`。**任何失败：tmp 删除、原文件不动。**
- **温和失败**：GitHub 不可达/限流 → `{latest:null, updateAvailable:false, error:可读中文}`（check 是软答案；update 是 Err 字符串）——被墙/断网降级为提示，不崩 UI。
- **AppConfig**：`updateManifestUrl`（高级输入框，空=禁用，保存校验 http(s) 前缀）+ `updaterBaseUrl`（内部字段，UI 不显示，仅测试/E2E 注入把两个端点指到本地 mock；前端保存时透明回传）。
- **应用更新框架**：`check_app_update` 拉 JSON manifest `{version, notes?, url?, sha256?}` 与 `CARGO_PKG_VERSION` 数值点分比较；v0.1.0 **只检查不安装**（NSIS 产物 + sha256/签名校验的扩展点见 UPDATER.md §2）。
- **范围**：ffmpeg 不更新（体积大版本稳定）；`sha256`/`reqwest`(rustls) 复用 workspace lock 已有版本，无新 crate。
- **测试**：`updater.rs` 33 项（26 单测 + 7 mock 集成，全本地 axum 不联网）+ 1 项 `#[ignore]` 真实 GitHub 检查 + `lib.rs` 更新器配置 3 项（wire/normalize+校验/落盘往返）。
- **E2E `.e2e/e2e_upd.mjs`（CDP + 本地 mock :18899，24 断言全过）**：set_app_config 注入 mock 基址与 **fake yt-dlp .cmd 路径（绝不指向真实 winget 文件）** → 版本显示 2026.11.23 → 检查 → 发现新版本 2026.12.25 → 立即更新 → 更新完成 + 版本显示刷新 → fake 文件字节 sha256 == mock 载荷 → 无 tmp 残留 → 复查"已是最新" → 应用 manifest 检查 v9.9.9 可用 + 打开按钮存在（不点击）→ config.json 持久化断言 → **真实 winget yt-dlp.exe mtime+size 前后一致（未触碰证明）** → 清理零残留。配套：`tauri.conf.json` 开 `withGlobalTauri`（E2E 经 `window.__TAURI__.core.invoke` 走 `set_app_config` 注入）。

## 8. 发布（NSIS 打包 + 安装/卸载验证，`tauri.conf.json` bundle）

完整打包命令、安装行为清单、签名说明与用户手动验证清单见 **`docs/DISTRIBUTION.md`**；此处只记要点。

- **bundle 配置**：`targets: ["nsis"]`（只产 NSIS，无 msi）；`windows.nsis.installMode: "currentUser"`（per-user、无需管理员、只写 HKCU）、`languages: ["SimpChinese", "English"]`、`displayLanguageSelector: false`（默认简中）。`productName`/`identifier`/`version 0.1.0` 与 Cargo.toml 保持一致（版本两处同步改）。
- **产物**：`pnpm tauri build`（受 §4 的 `CARGO_TARGET_DIR='C:\ct'` 约束，bundle 产物跟随落在 `C:\ct\release\bundle\nsis\PolyFetch_0.1.0_x64-setup.exe`，2.55 MiB；首 build 会从 GitHub 拉 NSIS 3.13 工具链到 `%LOCALAPPDATA%\tauri\NSIS`，hash 校验，失败可手动放置）。
- **安装行为（实测）**：静默 `/S` 装到 `%LOCALAPPDATA%\PolyFetch\`（Tauri currentUser 模板默认目录，**不带 Programs 段**——与 TDM Fast 的目录惯例差异见 DISTRIBUTION.md §3）+ `HKCU\...\Uninstall\PolyFetch` 键（DisplayName/DisplayVersion/Publisher/UninstallString/EstimatedSize 等）+ 开始菜单与桌面快捷方式；**不写** Run 自启动键与 `pfdownload://` 协议键（两者均为应用内 `set_app_config` 开关的副作用，§6）。
- **卸载行为（实测）**：`uninstall.exe /S _?=$INSTDIR` 删除主 exe、快捷方式、Uninstall 键；`_?=` 模式固有残留 `uninstall.exe` 自身（NSIS 原位运行无法自删）；应用数据目录（`%APPDATA%\com.polyfetch.app`）不清理（含用户下载元数据，破坏性）。
- **冒烟**：安装版 `--hidden` 启动存活（托盘驻留）→ 无参启动 EnumWindows 命中 `class=Tauri Window` 主窗口——安装版行为与 dev 一致。
- **签名**：当前未签名（`NotSigned`），SmartScreen/杀软信誉影响与 `certificateThumbprint`/`digestAlgorithm` 扩展点见 DISTRIBUTION.md §6。

### 发布验证矩阵（本会话实测）

| 步骤 | 断言 | 结果 |
|---|---|---|
| 前置核验（目录/Uninstall 键/进程/Run/协议键） | 全零残留 | PASS |
| `pnpm tauri build` | exit 0、bundle 日志无 error、产物含 PolyFetch+0.1.0 | PASS |
| 静默安装 `setup.exe /S` | 安装目录 + Uninstall 键九值 + 快捷方式 ×2 | PASS（≈8s，exit 0） |
| 冒烟 `--hidden` / 无参 | 3s/8s 存活、EnumWindows 主窗口、干净退出 | PASS |
| 静默卸载 `uninstall.exe /S _?=...` | 主 exe/键/快捷方式消失 | PASS（≈3s，残留 uninstall.exe 已记录） |
| 残留总核验 | Run 键 / 协议键 / Uninstall 键 / 进程 / 目录全零 | PASS（清理后回到无安装状态） |
| `cargo test --workspace` | 156 passed / 0 failed / 2 ignored（收集 158，与基线集合一致） | PASS |
| `pnpm build` | exit 0 | PASS |

## 9. 网络错误分类与系统代理检测（engine/src/netclassify.rs + src-tauri/src/sysproxy.rs）

背景：真实用户下载 huggingface.co 模型报 `error sending request`——reqwest 引擎不读 Windows 系统代理（WinINET），直连 HF 被网络环境拦截（用户侧有 127.0.0.1:7897 本地代理且系统代理已启用）。两个产品缺陷一起修：①设置面板一键检测系统代理 ②网络错误分类增强（中文可操作文案 + 受限域代理提示）。

### 9.1 错误分类（`engine/src/netclassify.rs`，私有模块）

**映射表**（`classify_transport_error(&reqwest::Error) -> Option<String>`，未命中类别返回 `None`，调用方保留原有英文格式——现有分类不受影响）：

| reqwest 谓词 | 用户可见文案 |
|---|---|
| `is_connect()` | `连接失败（目标不可达）` |
| `is_timeout()` | `请求超时` |
| `is_decode()` | `响应解析失败` |
| 其它 | 不映射，沿用原格式 |

- 详情拼接：`deepest_source_text()` 沿 `error.source()` 链走到最底层，把最底层 io 错误文本（OS 错误码 / DNS 报错）以 `：` 拼在分类后（如 `连接失败（目标不可达）：由于目标计算机积极拒绝，无法连接。 (os error 10061)`）。
- 接入点：`probe.rs::transport_error`（`HEAD` / `GET+Range` 传输错误 → `EngineError::Network`）、`worker.rs::transport_outcome`（send 失败）与 `worker.rs::body_outcome`（`response.chunk()` 失败）。
- **受限域提示**：`is_restricted_domain(host)` 命中 `huggingface.co` / `hf.co` / 其全部子域（含 `cdn-lfs.huggingface.co`、`cdn-lfs.hf.co`；大小写不敏感、容忍尾点）时，错误 message 末尾追加提示：`该域名可能被当前网络环境拦截：已配置代理时请确认代理可用；未配置请在设置中填入代理地址（如 http://127.0.0.1:7897）`。host 从最终 URL 手写提取（`host_of`：剥 scheme/userinfo/端口，IPv6 保留方括号），避免为提示文案引入 `url` 依赖。`EngineError::Network(String)` 的枚举结构不变——提示只写入 message 层（契约见 types.rs 的文档注释）。
- 消息落点：probe 失败 → `create_task` IPC 错误（GUI error-line）；worker 重试耗尽 → `TaskStatus::Failed` 文案（任务行 badge title）。两处用户可见文案都含中文分类。
- 单测：死端口 127.0.0.1:1 断言含"连接失败"；`nonexistent.invalid` DNS 失败断言含"连接失败"；受限域命中/不命中矩阵；`host_of` 提取矩阵；提示只在受限域 URL 上附加；source 链取底（静态 fixture 链）。

### 9.2 重试计数侧表（既有 bug 修复，`scheduler.rs`）

原实现从账本 chunk 状态推断 retry_count，但 `claim_next_work` 把 `Pending → Running` 时会抹掉 `Failed { retry_count }` 标记——于是 `handle_outcome` 读到 `Running` 把计数归零，**origin 永久死亡时 chunk 无限重试、任务永不 Failed**（既有 157 项测试无人覆盖该场景）。修复：`TaskCore` 新增 `retry_counts: Mutex<HashMap<usize, u32>>` 侧表作为权威计数（Done 时清项；恢复任务回退读侧车 `Failed{n}`）。`tests/retry_exhaustion.rs` 固化回归：杀 origin → 重试按 0.5/1/2/4/8 s 退避耗尽 → `Failed("chunk N exhausted 5 retries: 连接失败（目标不可达）：…")`。

### 9.3 系统代理检测（`src-tauri/src/sysproxy.rs`，只读模块）

**只读约束（硬）**：绝不写 WinINET 键；生产读取只用 `KEY_QUERY_VALUE` 打开 HKCU；读取入口可注入（`read_settings_from(hive, path)`），单测跑在专用一次性键 `HKCU\Software\Classes\pfproxy-test\Internet Settings` 上（测毕整树删除），**从不触碰真实 Internet Settings 键**；真实键覆盖由 `#[ignore]` 冒烟测试（`real_wininet_readonly_smoke`）手动执行。

**读取与判定**：`HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings` 读 `ProxyEnable`（REG_DWORD，≠0 = 启用）与 `ProxyServer`（REG_SZ）。`ProxyEnable` 缺失/为 0 → `{enabled:false, proxy:null}`；启用但无可用 ProxyServer（含仅 `<local>`）→ `{enabled:true, proxy:null}`。

**ProxyServer 三种格式解析（`parse_proxy_server`）**：

| 格式 | 规则 |
|---|---|
| 整体 `host:port` | 直接取；可能带 `;<local>` 排除段（忽略 `<local>` 段，取首个可用候选） |
| 分段 `http=h:p;https=h:p;ftp=h:p;socks=h:p` | 按 key 优先级 https → http → socks → 其它取段；空值/`<local>` 段跳过；无可用段 → None |
| 仅 `<local>`（无任何 host） | 返回 None（enabled 仍为 true） |

- 规范化输出 `http://host:port`：无端口时段默认端口——https 段 443、其余 80（防御，两种形态正常都带端口）；带 scheme 前缀的值剥 scheme 后照常处理；IPv6 字面量保留方括号。
- IPC：`get_system_proxy()` → `{enabled: bool, proxy: Option<String>}`（camelCase wire），注册进 `invoke_handler`。
- GUI：设置面板代理输入框右侧新增「检测系统代理」按钮（`data-testid="btn-detect-proxy"`）：检测命中 → 填入代理输入框 + toast `已检测到系统代理，点保存生效`（复用 `settings-saved` 消息位）→ 用户按「保存设置」生效；未命中 → toast `未检测到系统代理`。检测只读、保存才写配置。
- 单测矩阵：整体/分段/仅 `<local>`/空值/IPv6/无端口默认端口/ProxyEnable 决策层（禁用/启用+有值/启用+`<local>`/启用+无值/值缺失）；注册表往返只在测试专用键上做。

### 9.4 验收与 E2E（`.e2e/e2e_proxy.mjs`，CDP 驱动，19 断言）

1. 一键检测：设置面板点 `btn-detect-proxy` → 代理输入框被填入 `http://127.0.0.1:7897`（本机真实 WinINET 值）+ toast 断言 → 保存生效。
2. 代理生效端到端：内联 ~120 行 Node 极简 HTTP 正向代理（绝对 URI 解析/改写 + 每请求计数，镜像 `queue_and_rate.rs` 的 Rust 版）→ `default_proxy` 指向它 → 4 MiB 下载 Completed + SHA-256 一致 + **代理请求计数 > 0**（流量走代理的证据，实测 requests=2：HEAD 探测 + Range GET）。
3. 失败分类：下载中杀 origin（维护 socket 集合逐个 destroy + 关监听，不依赖 `closeAllConnections`）→ 任务 Failed，badge title 断言含 `连接失败`；死端口 `http://127.0.0.1:1/x.bin` → error-line 断言含 `连接失败（目标不可达）`。受限域提示文案由引擎单测覆盖（E2E 不打真实 HF）。
4. 收尾复位配置 + 删产物 + 杀 dev。

**回归统计（本节实测）**：`cargo test --workspace` 169 passed / 0 failed（70 engine 单测 + 5 integration + 17 media + 8 queue_and_rate + 1 retry_exhaustion + 68 polyfetch，含 netclassify 6 + sysproxy 5 新单测）；七套 E2E 全绿：drive 27、v2 28、media 38、bridge 29、sys 34、upd 24（基线集合一致）+ proxy 19。
