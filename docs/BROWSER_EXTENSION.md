# PolyFetch 浏览器桥与扩展（Browser Extension + Localhost Bridge）

PolyFetch 通过**本地桥服务（localhost bridge）+ MV3 浏览器扩展**实现"把浏览器里的下载交给 PolyFetch 接管"（对标 TDM Fast 资源嗅探扩展的"与本机软件无缝协作"模式）。

## 1. 架构决策：本地桥 vs Chrome Native Messaging

**选择：本地 HTTP 桥（127.0.0.1 + token），而非 Native Messaging。** 理由：

| 维度 | 本地桥（本实现） | Native Messaging |
|---|---|---|
| 跨浏览器 | Chrome / Edge / Firefox 同一套扩展 + 同一套桥协议 | Firefox 需单独的 native-manifest 与注册表差异 |
| 调试 | curl / node fetch 直接打桥，报错可观察 | 需要扩展侧 stderr 日志回捞 |
| 开发量 | axum 单文件模块（src-tauri/src/bridge.rs） | 每浏览器一份 manifest、host 程序生命周期管理 |
| 安全 | loopback 绑定 + Bearer token + CORS origin 白名单 + Host 校验 | 进程句柄直通（安全性好但生态割裂） |

桥服务与 PolyFetch 主程序同进程（Tauri setup 里 spawn axum），随应用启停。

## 2. 桥协议（Bridge Protocol）

### 2.1 端点

| 方法 | 路径 | 鉴权 | 请求 | 成功响应 |
|---|---|---|---|---|
| GET | `/ping` | 免鉴权 | — | `{ok, version, port, token}` |
| POST | `/download` | `Authorization: Bearer <token>` | `{url, filename?, referer?, headers?}` | `{taskId}` |
| OPTIONS | 任意 | — | CORS 预检 | 扩展 Origin → 204 + allow 头；其余 → 403 |

- `/ping` 免鉴权返回 token：**安全等价**于独立 `/bootstrap` 端点——loopback 绑定保证只有本机程序能调；网页 JS 因 CORS 读不到跨源响应（桥从不给非扩展 Origin 回 `Access-Control-Allow-Origin`），token 不会泄露给页面。扩展拿到 token 后存 `chrome.storage.local`，之后每次写请求 Bearer 携带。
- `POST /download` 请求体：
  - `url`（必填）：下载地址；
  - `referer`（可选）：作为 `Referer` 请求头合并进 `TaskOptions.headers`（probe + 全部 worker 请求逐条携带）；
  - `headers`（可选，对象）：逐键合并进 `TaskOptions.headers`；
  - `filename`（可选，预留字段）：当前引擎由响应 Content-Disposition / URL 尾段自动推断文件名，该字段被协议接受但不影响落盘名（未来引擎支持显式文件名后启用）。
  -referer/headers 最终走引擎 `create_task(url, save_dir, options)`。
- 错误映射：401 鉴权失败（含缺头/错 token）→ JSON `{error}`；400 请求状态非法（空 URL / 引擎 InvalidState）；413 请求体超限；500 引擎失败（探测网络错误等）→ JSON `{error}`。
- 保存目录：用户系统下载目录；环境变量 `POLYFETCH_BRIDGE_SAVE_DIR` 可覆盖（E2E/测试用，落点隔离）。

### 2.2 端口发现与握手文件

- 默认端口 17610（`AppConfig.bridgePort` 可改；被占用时**递增重试至多 10 次**，最终生效端口写盘）。
- 握手文件 `%APPDATA%/com.polyfetch.app/bridge.json`：`{port, token}`，token 为 32 字节 OS 熵随机数的 hex（64 字符），原子写（tmp + rename）。
- 扩展发现顺序：`storage.local` 缓存端口 → 默认 17610 → 向上扫描 9 个端口（17611…17619）；缓存失效时也会先回试默认端口再扫描。同时以 `/ping` 的返回为准（返回 `port` 是实际绑定端口）。
- 关闭桥（设置面板取消勾选）会删除握手文件，扩展随后探测不到服务。

### 2.3 安全模型（纵深四层）

1. **loopback 绑定**：只监听 `127.0.0.1`，远端主机永远到不了桥。
2. **Bearer token**：写请求必须携带握手文件中的 token（错 token → 401）。
3. **CORS 白名单**：预检（OPTIONS）只对 `chrome-extension://*` / `moz-extension://*` Origin 返回 204 + allow 头；网页 JS 要带 `Authorization` 自定义头必然触发预检 → 被拒，恶意页面天然被挡（简单请求虽能发出，但响应不带 ACAO，页面 JS 读不到——token/结果均不可见）。
4. **Host 校验**：非 loopback Host（`127.0.0.1:*` / `localhost:*` / `[::1]:*` 之外）一律 403，击杀 DNS rebinding（rebind 后的请求 Host 仍是攻击者域名）。
5. **体积上限**：请求体 64 KiB（`DefaultBodyLimit`，超限 413）。

### 2.4 GUI 集成

桥创建的任务经 Tauri 事件 `bridge-task`（payload `{taskId, url, port}`）推给前端，前端把任务行补进列表（`bridge-task` 监听器），字节进度继续走既有 `task-progress` 通道——与 GUI 自建任务共用一套渲染与操作（暂停/恢复/取消）。

## 3. 浏览器扩展（`extension/` 目录）

MV3 结构，纯原生 JS，无构建工具：

| 文件 | 职责 |
|---|---|
| `manifest.json` | MV3；permissions: `contextMenus / storage / webRequest`；host_permissions: `<all_urls>`（webRequest 观察用）；action popup + content_scripts |
| `background.js` | 桥客户端（端口发现 + token 缓存）；嗅探（`webRequest.onResponseStarted` + responseHeaders，observe-only）；右键菜单（链接/视频/音频/图片）；popup 消息总线；badge 计数 |
| `content.js` | 页面链接轻量扫描（`a[href]` 后缀 pdf/zip/mp4/mkv/epub/torrent/exe…），增量并入嗅探列表；接管结果 toast |
| `popup.html/js/css` | 嗅探列表（类型/时间/大小/URL，逐项「下载」）+「全部交给 PolyFetch」；连接状态徽标（绿=ping 通）；桥端口设置；中文 UI |
| `icons/` | 16/32/48/128 PNG（由 tauri 图标用 ffmpeg scale 生成） |

### 3.1 嗅探规则（background.js）

- `Content-Type` 命中：`video/*`、`audio/*`、`application/octet-stream|zip|x-zip-compressed|x-7z-compressed|x-rar-compressed|rar|x-tar|gzip|x-gzip|x-msdownload|apk|epub+zip|iso|pdf` → 记录；
- `Content-Length ≥ 8 MiB` 且非 text/image/json/xml → 记为「大文件」（带扩展名标签）；
- URL 白名单只收 `http(s)`，同 URL 去重，内存列表上限 500 条并镜像 `storage.session`（浏览器会话内 SW 重启可恢复）；
- 右键菜单三类：链接 / 媒体（video+audio）/ 图片，点击即 POST /download（Referer 取当前页面 URL）。

## 4. 手动加载与验证（Edge / Chrome）

1. 打开 `edge://extensions`（Chrome: `chrome://extensions`）；
2. 右上开启「开发人员模式 / Developer mode」；
3. 点「加载解压缩的扩展 / Load unpacked」，选择本仓库的 `extension/` 目录；
4. 启动 PolyFetch（`pnpm tauri dev` 或安装版），保持其运行；
5. 点扩展图标打开弹窗：**状态徽标应为绿色「已连接 :17610」**（即 `/ping` 探测通过）；
6. 验证嗅探：访问任意带视频/大文件的页面（如示例站点播放 mp4），徽标出现数字，弹窗列表出现条目；
7. 验证接管：在列表条目点「下载」或页面里右键 →「用 PolyFetch 下载此链接」；PolyFetch 主窗口出现对应任务行并开始下载；
8. （可选）在 PolyFetch 设置面板「浏览器桥」改端口/关桥后，在弹窗「桥设置」里同步改端口并保存，徽标应反映新状态。

## 5. Firefox 适配注意事项

本扩展按 MV3 + Chromium API 编写，Firefox 适配时需注意：

1. **service worker**：Firefox（截至 128）MV3 仍以 event page（后台脚本）运行，`background.service_worker` 不生效——需在 manifest 中改为 `"background": {"scripts": ["background.js"]}` 或双份 manifest；代码本身是事件驱动的，无需改动逻辑。
2. **`chrome.storage.session`**：Firefox 支持 `browser.storage.session` 但内存配额与 API 细节有差异，`mirrorToSession` 已做 try/catch 降级（失败只影响 SW 重启恢复，不影响功能）。
3. **`webRequest.onResponseStarted`**：Firefox 需要 host permissions 且无 `webRequestBlocking` 也能 observe（`responseHeaders` 同样支持）；Chromium 侧相同。
4. **`browser.*` 命名空间**：Firefox 兼容 `chrome.*` 别名，无需改调用。
5. **Native messaging 差异不再适用**：因为走本地桥，Firefox 无需 native-manifest；Host/CORS/token 模型全部一致。
6. **contextMenus API 名称**：Firefox 用 `menus`（`contextMenus` 别名也接受），右键菜单行为一致。

## 6. 测试与验收

- Rust 侧（`src-tauri/src/bridge.rs` `#[cfg(test)]`）：握手文件往返/损坏、token 强度、bind 重试、token 校验 401、CORS 预检分支、非 loopback Host 403、413、下载端到端（含 Referer/X-E2E-Token 逐请求到达 + sha256）、错误码映射。
- 扩展侧（`.e2e/ext_handoff_unit.mjs`，vm 加载真实 background.js + mock chrome/fetch，17 断言）：无桥时友好报错（不裸抛 "Failed to fetch"）、**401 自愈**（缓存 token 过期 → 强制重 ping → 新 token 重试一次）、POST 网络异常翻译、TTL 缓存命中/过期重 ping、双 401 透传真实错误。
- E2E（`.e2e/e2e_bridge.mjs`，29 断言）：起真实 dev + 真实 range-server 4 MiB 文件，模拟扩展完整行为（ping → Bearer POST → GUI 行出现 → completed → 落盘 sha256 一致），含全部安全断言（401 / evil Origin 预检 403 / chrome- & moz-extension 预检 204 / 500 映射）。
- 扩展质量门：`node --check` 全部 js；`manifest.json` JSON 解析断言（node -e）。
- 回归：`e2e_drive.mjs` 27/27、`e2e_v2.mjs` 28/28、`e2e_media.mjs` 38/38 全绿。

## 7. 故障排查：接管失败的两类报错（已自愈 + 手动处理）

桥的 token 是**每次应用启动随机生成**的（32 字节 OS 熵，写进 `bridge.json` 与 `/ping` 响应），扩展缓存的 token 因此会在应用重启后过期。两类经典报错与现状：

| 报错 | 根因 | 现状 |
|---|---|---|
| `Failed to fetch` | 应用没在运行（127.0.0.1:17610 无监听，连接拒绝）；或扩展缓存的发现结果过期（ping 后应用退出） | 已修复：POST 网络异常被翻译为「未检测到 PolyFetch——请先启动 PolyFetch 应用…」，不再裸抛 TypeError |
| `unauthorized: missing or invalid bearer token` | 应用重启后 token 轮换，扩展还在用缓存旧 token | 已修复：缓存带 **5 秒 TTL**（过期自动重 ping）；401 触发**强制重发现 + 单次重试**（ping → 新 token → POST），正常重启后接管自动恢复 |

**用户侧处理顺序**（若仍失败）：
1. 确认 PolyFetch 在运行（任务栏/托盘图标；关窗默认只是收到托盘，托盘「退出」才真正退出）；
2. `edge://extensions` → 扩展卡片「重新加载」——让 service worker 用修复后的代码重建（旧 SW 常驻内存里的旧逻辑不会热更）；
3. 扩展弹窗「桥设置」→ 点保存 → 强制重新发现端口与 token；
4. 若报「桥返回 HTTP 401」持续出现：PolyFetch 的 `bridge.json`（`%APPDATA%\com.polyfetch.app\bridge.json`）里的 token 与 `/ping` 返回应一致；不一致说明桥被重启过，重载扩展即可。应用退出（托盘「退出」）时会删除 `bridge.json`——文件不存在 = 桥不在，属正常。

修复实现：`extension/background.js` 的 `ensureBridge(force)`（TTL 缓存）与 `handOffToPolyFetch`（两轮 attempt：attempt 0 走缓存，网络失败/401 → attempt 1 强制重发现重试一次；两轮后如实透传桥的错误）。
