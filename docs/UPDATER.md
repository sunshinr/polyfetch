# PolyFetch 更新器（updater）

组件更新器：**yt-dlp 版本检查 + 自更新（sha256 校验）** 与 **应用本体 manifest 更新检查框架**。
实现：`src-tauri/src/updater.rs`（核心逻辑）+ `src-tauri/src/lib.rs`（IPC）+ `src/App.tsx`「更新」设置分区。

## 1. yt-dlp 更新链（Task A）

```text
check_yt_dlp_update（IPC）:
  media::find_yt_dlp_with(cfg)          → current（路径 + --version 首行；遵守 mediaYtDlpPath）
  GET {api_base}/releases/latest        → tag_name（UA 头必须带；15s 超时）
  字符串比较（yt-dlp 是日期版本 YYYY.MM.DD，零填充字典序即正确）
  → { current, path, latest, updateAvailable, error? }
  网络失败/限流 → { latest: null, updateAvailable: false, error: 可读信息 }
  —— 温和失败，不是错误弹窗，不 panic 不崩 UI。

update_yt_dlp（IPC）:
  ① resolve 目标 = 当前生效的 yt-dlp 绝对路径（find_yt_dlp_with：配置路径 → PATH → WinGet）
  ② GET {dl_base}/yt-dlp.exe            → 流式写 tmp 文件（与目标同目录，同卷保证 rename 原子）
     下载全程边写边算 SHA-256，预算 600s
  ③ GET {dl_base}/SHA2-256SUMS          → 解析 "yt-dlp.exe" 行（兼容 <hash>␣␣name 与 <hash>␣*name，
     大写 hash、CRLF、大小写不敏感文件名）；找不到该行 → 中止
  ④ sha256(tmp) == sums 行              → 不符则删 tmp 报错（下载不完整或被篡改）
  ⑤ fs::rename(tmp → 目标)              → Windows 语义为 MOVEFILE_REPLACE_EXISTING；
     目标被占用（yt-dlp 正在跑）时兜底 remove+rename，仍失败 → 删 tmp + 清晰报错
     （目录不可写 / 文件被占用）
  ⑥ 重跑 <目标> --version 断言新版本生效 → 返回 { newVersion }
  ⑦ engine::media::clear_tool_cache()   → 清工具缓存，下次解析立即用新二进制
```

任何一步失败：tmp 文件被删除、原二进制保持原样（先下载到 tmp 再替换，永不写半截文件到目标路径）。

### 范围控制

**ffmpeg 不做更新**：体积大（~100 MB）且版本极稳定，收益低带宽成本高；后续若做，复用同一
`update_yt_dlp_at` 链路换资产名即可（版本比较需换成 ffmpeg 的 `n.n.n` 语义比较）。

### 基址注入（测试/E2E 专用）

`AppConfig.updaterBaseUrl`（内部字段，UI 不显示，serde camelCase）：`Some(base)` 时 API 与下载
两个端点都指向同一 origin（本地 mock：`GET {base}/releases/latest`、`{base}/yt-dlp.exe`、
`{base}/SHA2-256SUMS`）；`None`/空 = 生产 GitHub 常量：

- API：`https://api.github.com/repos/yt-dlp/yt-dlp`（+`/releases/latest`）
- 下载：`https://github.com/yt-dlp/yt-dlp/releases/latest/download`（+`/yt-dlp.exe`、`/SHA2-256SUMS`）

## 2. 应用本体更新检查框架（Task B）

- `AppConfig.updateManifestUrl`（高级设置项，默认空=禁用；保存校验必须 `http(s)://` 前缀）。
- `check_app_update`：URL 空 → `{configured:false}`；否则 GET JSON manifest
  `{version, notes?, url?, sha256?}` → 与 `env!("CARGO_PKG_VERSION")` 比较（数值点分比较，
  `0.1.10 > 0.1.9`；解析失败的 latest 保守视为不更新）→
  `{configured, current, latest, updateAvailable, downloadUrl?, notes?, error?}`。
- 有新版时 UI 显示「新版本 vX 可用」+（若带 `url`）「打开下载页」按钮（Rust 侧
  `open_app_update_url` 经 tauri-plugin-opener 打开，仅允许 http(s)）。
- **v0.1.0 不做自动下载安装**（无发布渠道）。框架就绪，扩展点：
  1. CI 产出 NSIS/MSI 产物 + manifest（version/url/**sha256**）；
  2. `AppManifest.sha256` 字段已预留 —— 后续下载产物后先 sha256 比对（与 yt-dlp 同一校验链），
     再考虑签名校验（Authenticode/ed25519 签名 manifest，公钥编译进二进制）防供应链篡改；
  3. 安装走 NSIS 静默参数或官方 updater 插件（`tauri-plugin-updater`）均可，IPC 形状不变。

## 3. IPC command

| Command | 参数 | 返回（camelCase） | 说明 |
|---|---|---|---|
| `yt_dlp_current_version` | — | `{path, version}` | 本地探测（无网络）：设置面板版本显示 |
| `check_yt_dlp_update` | — | `{current, path, latest, updateAvailable, error}` | GitHub/mock 检查；网络失败是软答案 |
| `update_yt_dlp` | — | `{newVersion}` | 下载→sha256 校验→原子替换→重探测；清工具缓存 |
| `check_app_update` | — | `{configured, current, latest, updateAvailable, downloadUrl, notes, error}` | manifest 框架检查 |
| `open_app_update_url` | `url: String` | `()` | opener 打开下载页（仅 http(s)） |

AppConfig 新增：`updateManifestUrl: string|null`（UI 高级输入框）、`updaterBaseUrl: string|null`
（内部，UI 不显示，前端保存时透明回传以防测试注入丢失）。

## 4. GUI（设置面板「更新」分区）

- yt-dlp 当前版本（`upd-ytdlp-version`，面板打开时本地探测）+「检查更新」（`upd-ytdlp-check`）
  → 结果文案（已是最新 / 发现新版本 2026.xx.xx（`upd-ytdlp-msg`）+「立即更新」（`upd-ytdlp-update`）
  → loading（`upd-ytdlp-status`）→ 完成提示新版本号并刷新显示；网络失败显示温和错误文案。
- 「检查应用更新」（`upd-app-check`）+ manifest URL 高级输入框（`upd-manifest-url`，随「保存设置」持久化）
  + 新版可用时的「打开下载页」（`upd-app-open`）。

## 5. 测试

- **单测**（`updater::tests`，26 项）：版本比较（相等/新/旧/空 latest/空 current）、SHA2-256SUMS
  解析（标准两空格、`*` 二进制标记、CRLF+大写、找不到目标、垃圾行跳过、文件名大小写）、
  manifest 解析（全字段/缺可选/缺 version/坏 JSON）、app 版本比较矩阵、`bases_for` 默认与注入。
- **mock 集成**（本地 axum，不联网，7 项）：check 报新版本 / 同版本不更新 / **全链替换**
  （fake yt-dlp .cmd → mock 下载 → sha256 命中 → 原子替换 → 重探测出新版本 → 复查"已是最新"）/
  sha 不符中止（目标不变 + 无 tmp 残留）/ SUMS 缺条目中止 / 不可达软失败（check 与 update 双路径）/
  app manifest 可用 + 最新 + 不可达 + 坏 scheme。
- **真实网络**（`#[ignore]`，手动跑）：
  `cargo test -p polyfetch --lib updater::tests::real_github_check_yt_dlp_update -- --ignored --nocapture`
  实测（GitHub 直连可达，2.41s）：`current=2026.11.23（winget）latest=2026.12.06 updateAvailable=true`。
  不可达时该测试断言温和失败结构（latest=None + error 有值）。
- **GUI E2E**：`.e2e/e2e_upd.mjs`（CDP + 本地 mock，24 断言全过）——见 ARCHITECTURE.md §6.7。

## 6. 安全考量（为什么必须 sha256 校验）

yt-dlp.exe 下载后**直接以可执行文件落地**，若不校验：CDN 投毒 / 中间人 / 镜像篡改 / 下载截断
都会变成"用户点击更新后执行未知二进制"。GitHub 每个官方 release 附带 `SHA2-256SUMS`
（与 exe 同源同域下载），因此：

1. 校验链在同一次更新会话内闭环：下载 URL 与 SUMS URL 同一 base（mock 模式同源），
   exe 的 sha256 必须与 SUMS 中 `yt-dlp.exe` 行一致，否则绝不替换（tmp 即删）；
2. 先落 tmp（同目录）再原子 rename：目标路径永远要么是旧完整文件、要么是新完整文件；
3. 替换后强制 `--version` 重探测，新二进制不可执行也立刻报错（可人工恢复）；
4. 已知局限：SUMS 本身未经签名校验（yt-dlp 上游未提供 release 签名），若威胁模型包含
   "GitHub 域名级投毒"，需等应用层加 manifest 签名后一并对 SUMS 做校验（同 Task B 扩展点 2）。
