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
├── engine/                 # 下载引擎纯库 crate（不依赖 tauri / UI，可独立测试）
│   ├── Cargo.toml
│   └── src/lib.rs          # 当前占位 pub fn version() -> "0.1.0"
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

模块文件清单（`engine/src/`，除 `types`/`chunker`/`persist`/`probe` 公开外，`scheduler`/`worker` 为 crate 内部模块，经 `lib.rs` 的 `EngineHandle` 门面对外暴露）：

| 文件 | 内容 |
|---|---|
| `types.rs` | `ProbeResult`、`Chunk`、`ChunkStatus{Pending,Running,Done,Failed{retry_count}}`、`TaskProgress`、`TaskStatus{Probing,Downloading,Paused,Completed,Failed(String),Cancelled}`、`TaskOptions`、`EngineError`（thiserror：Network/Io/Http/ResourceChanged/TaskNotFound/InvalidState/Json/Unrecoverable） |
| `probe.rs` | `probe(client, url) -> ProbeResult`：先 HEAD（2xx），失败或未声明 `Accept-Ranges: bytes` 时 fallback `GET + Range: bytes=0-0`——206 → 支持 Range 且从 `Content-Range` 解析真实总长；200 → 服务器忽略 Range（立即丢弃响应体不断流）→ `supports_range=false`。文件名优先级：Content-Disposition（RFC 5987 `filename*` → 引号/裸 `filename`）→ URL path 尾段（去 query、percent-decode）→ `"download"`；`sanitize_windows_filename` 清洗 `< > : " / \ | ? *` 与控制字符、去尾点/空格、保留名（CON/PRN/AUX/NUL/COM1-9/LPT1-9，大小写不敏感）加 `_` 前缀 |
| `chunker.rs` | `plan(probe, cfg) -> ChunkPlan{mode: Parallel|SingleStream, chunks}`：不支持 Range / 长度未知 / 零长度 → 单流（`end = OPEN_END` 哨兵 = `u64::MAX-1`）；长度已知 → 段数 `min(max_connections, ceil(size/min_chunk))` 均分（余数分给前段），闭区间无缝覆盖 `[0, size-1]`。`ChunkerConfig::new` 将 max_connections clamp 到 1..=64（默认 8），min_chunk_size 默认 4 MiB |
| `scheduler.rs` | 任务中枢 `TaskCore`（chunk 账本 Mutex、status Mutex、当轮 `CancellationToken`、`Notify`、broadcast Sender）；`claim_next_work()` 原子认领；失败指数退避重试（`base × 2^(n-1)`，上限 30 s，最多 5 次重试，耗尽任务 `Failed`）；`spawn_workers / spawn_persist_loop(2s 或信号触发) / spawn_progress_loop(500ms 聚合广播)` |
| `worker.rs` | `worker_loop`：claim → `GET Range: bytes={start+done}-{end}`（单流恢复用 `bytes={done}-`）→ `resp.chunk()` 流式写盘（tokio File seek + write_all，每块写前重读账本 `end` 适配割让收窄）；4xx(除 416)=不可重试、416=按账本修正（账本已满→Done，否则 Fatal）、5xx/传输层=可重试、收到 200 但期望 206 → Fatal（续传会损坏文件） |
| `persist.rs` | `TaskMeta`（url/final_url/etag/last_modified/total/filename/save_path/created_at/single_stream/chunks[{start,end,done,status}]）；`save`：`<file>.pfmeta.tmp` 写入 + fsync → rename（与下载文件同目录）；`load`；`check_consistency(meta, probe)` 比对 ETag/Last-Modified/总长，不一致报 `ResourceChanged` |
| `lib.rs` | `EngineHandle`：`create_task(url, save_dir, options)`（probe → chunker → truncate+预分配 → persist → 派工）、`pause/resume/cancel(task_id)`、`subscribe() -> broadcast::Receiver<TaskProgress>`、`query_progress(task_id)`、`resume_from_meta(meta_path)`（含一致性校验）、`version()` |

**区间约定**：`Chunk{start, end}` 为**闭区间**（`end` 是最后一个字节的偏移，含），HTTP 层等价 `Range: bytes={start+done_bytes}-{end}`；`done_bytes` 是已写字节数，完成条件 `done_bytes == end - start + 1`。单流计划的 `end = OPEN_END (u64::MAX-1)` 表示读到 EOF。

**并发模型**：
- 每任务一个 `TaskCore`（Arc 共享）：账本 `Mutex<Vec<Chunk>>` 只做短临界区（绝不跨 `.await` 持锁）；N 个 tokio worker 从 `claim_next_work()` 认领。
- 暂停/恢复以"运行轮"为单位：每轮一个 `CancellationToken`；pause = 置 Paused + cancel 当前轮 token + join 全部 worker + 把 `Running → Pending`（`done_bytes` 保留）+ 落盘；resume = 重新 probe 一致性校验（失败保持 Paused 并返回 `ResourceChanged`）+ 换新 token + 重新派工。Failed 任务也允许 resume（重置重试计数）。
- 落盘集中化：worker 只发 `Notify` 信号，持久化循环在信号或 2 s 定时到达时原子写侧车文件；任务终态（Completed/Failed/Cancelled）在 `finalize` 里再强制落盘一次。
- 进度：独立循环每 500 ms 聚合 `downloaded = Σ done_bytes` 与瞬时速度，经 `broadcast::Sender<TaskProgress>` 推送；`query_progress` 返回即时快照。

**割让算法（动态负载均衡）**：`claim_next_work()` 在账本锁内原子完成"扫描 + 割让 + 交接"，保证任意两个 worker 拿到的区间不相交：
1. 优先派发 `Pending` chunk（`Pending → Running`）。
2. 无 Pending 且池中存在空闲 worker（`active_workers < pool_size`）时，找剩余量最大的 `Running` chunk；若其剩余 ≥ `2 × min_chunk_size`（且非单流），从其**尾部**切出 `min_chunk_size` 宽的子块（账本追加新 chunk，原 chunk `end` 收缩），作为新 WorkItem 交给该 worker。
3. `2×` 阈值的意义：给原 worker 保留至少 `min_chunk_size` 的余量——远大于其单个在途网络块（≈64 KiB），配合"worker 每块写盘前重读账本 `end`、到达收缩边界即提前完成"的防御，被割区间保证未被写过、也绝不会被原 worker 越界覆盖。
4. 失败重试由异步定时器在退避到期后把 `Failed{n} → Pending`（保留 `done_bytes`）；worker 空闲时以 150 ms 轮询等待新工作出现。

**测试矩阵**（`cargo test` 全绿，51 项）：
- 单测 45：chunker 组合（小文件/超大封顶/max_conn=1/不整除余数/不支持Range/长度未知/零长度/config clamp/无缝覆盖）、persist 写读往返 + 原子性（无 tmp 残留/覆盖写/路径约定/开区间往返/一致性 3 分支）、文件名清洗（非法字符/保留名带扩展名/尾点空格/路径成分/RFC5987 UTF-8/URL 尾段 percent-decode/无段 URL/percent 边界）、scheduler 认领原子性/不重复派发/割让阈值/割让不相交+账本排序无缝/退避曲线/退避重挂（paused time）/耗尽失败/Done-Fatal 终态、worker 416 两分支、EngineHandle 冒烟。
- 集成 5（`tests/integration.rs`，axum 本地服务器 + 16 MiB xorshift 内存数据，零外网）：① 4 连接下载 + SHA-256 比对 + broadcast 终态帧；② 慢速端点下载中 pause（字节冻结校验）→ resume → SHA-256 一致；③ 服务器忽略 Range（200 全量）→ 单流降级成功；④ 服务器对前 2 次 Range 请求强制断连 → 退避重试后完成且 SHA-256 一致；⑤ 服务器 Range 解析单测。

## 3. IPC command 初步清单

前端通过 `invoke` 调用，全部经 src-tauri 转发给 engine：

| Command | 参数 | 返回 | 说明 |
|---|---|---|---|
| `create_task` | `url: String`, `save_path: String`, `options?` | `task_id: String` | 创建下载任务：engine 内部走 probe → chunker → 建立持久化状态，然后开始调度。 |
| `pause` | `task_id: String` | `()` | 暂停任务：scheduler 停止分派并等待在跑 worker 收尾，persist 落盘当前进度。 |
| `resume` | `task_id: String` | `()` | 恢复任务：persist 读回进度账本，校验资源一致性（probe 复查）后继续调度。 |
| `query_progress` | `task_id: String` | `TaskProgress`（总长、已完成、速度、chunk 明细、状态） | 进度查询；后续可改为 event 推送（tauri event system）+ 该命令兜底。 |
| `cancel` | `task_id: String` | `()` | 取消并清理：停止 worker、删除未完成临时文件与持久化状态（或按参数保留）。 |

已实现（骨架期）：`app_version` → `"PolyFetch 0.1.0 (engine 0.1.0)"`，用于验证 前端 → src-tauri → engine 的 IPC/依赖链路。

## 4. 构建命令备忘（Windows / 本机特有约束）

**硬约束：所有 cargo 侧命令必须把 target 目录指到短路径 `C:\ct`。**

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

### 已验证命令（2026-xx，本会话）

| 命令 | 结果 |
|---|---|
| `$env:CARGO_TARGET_DIR='C:\ct'; cargo check` | exit 0 |
| `pnpm build`（tsc && vite build） | exit 0 |
| `pnpm tauri dev` | 窗口启动，页面显示 `PolyFetch 0.1.0 (engine 0.1.0)` |
