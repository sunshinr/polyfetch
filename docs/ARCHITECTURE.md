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
