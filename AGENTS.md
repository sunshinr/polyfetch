# AGENTS.md — PolyFetch 开发会话约定

任何在本仓库工作的智能体（lead 或子智能体）必须遵守。全局版规则见工作区根 `E:\demo\hdcs\DEV_CLEANUP_RULE.md`。

## 调试产物自动清理（硬规则）

**调试完即清**——每个调试/测试/E2E 会话收尾时执行：

1. 杀测试进程（tauri dev / vite / mock 服务器）：按 PID 或端口精确杀，**严禁按进程名批量杀 node**
2. 删 `.e2e/out*`、`.e2e/media-fixtures` 等产物目录与临时 fixture
3. 删缓存根（`CARGO_TARGET_DIR`）下散落 `*.log` / `*.txt`
4. 当天不再调试时删 `debug\` 构建缓存（曾累积 23.86GB；重建成本 2-5 分钟）
5. 静默安装验证后必须 `/S` 卸载并 reg query 核验零残留（Uninstall 键 / Run / Classes\pfdownload）
6. 测试期改写的 `config.json` / `bridge.json` / 浏览器 profile 复位或删除

**永不清理**：`release\bundle\nsis\*.exe`（交付物）、`release\` 增量编译缓存、`.e2e\*.mjs`（E2E 脚本复用资产）、`.rustc_info.json` / `CACHEDIR.TAG`、docs 与源码。

## 本机构建约束

- 所有 cargo 命令前：`$env:CARGO_TARGET_DIR='C:\ct'`（cl.exe D8050 bug：target 路径长会炸 ring 等 C 依赖）
- 回归基线：改引擎/桥/UI 后跑全部 E2E（六套脚本在 `.e2e\`，共 180+ 断言）与 `cargo test --workspace`
