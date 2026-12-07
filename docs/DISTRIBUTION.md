# PolyFetch 发布（NSIS 打包 + 静默安装/卸载验证）

PolyFetch 的 Windows 发布物为 **NSIS 安装包**（Tauri 2 bundler，per-user 模式，无 MSI）。本文档记录打包命令、产物位置、实测的安装/卸载行为清单（安装器写了什么、卸载器删了什么、残留什么），以及代码签名缺失的说明与用户手动验证清单。

## 1. 打包命令

```powershell
# 每个新的 PowerShell 会话都要先设（cl.exe D8050 约束，见 ARCHITECTURE.md §4）：
$env:CARGO_TARGET_DIR = 'C:\ct'

pnpm tauri build        # release 编译（lto 全开）+ 前端 dist + NSIS 打包，本机实测约 5 分钟
```

产物（target 目录被重定向到 `C:\ct`，bundle 产物跟随落在 `C:\ct\release\bundle\nsis\`，不在仓库 `src-tauri\target\` 下）：

| 产物 | 路径 | 大小（实测） |
|---|---|---|
| NSIS 安装包 | `C:\ct\release\bundle\nsis\PolyFetch_0.1.0_x64-setup.exe` | 2,675,398 字节（2.55 MiB） |
| 主程序（裸 exe，不打进安装包之外的分发用） | `C:\ct\release\polyfetch.exe` | 7,803,904 字节（7.44 MiB） |

### 1.1 NSIS 工具链首次下载（已知坑）

Tauri 首次 NSIS build 会从 GitHub 拉取两件工具到 `%LOCALAPPDATA%\tauri\`：

- `nsis-3.13.zip`（NSIS 3.13，解压到 `%LOCALAPPDATA%\tauri\NSIS`，**保留 zip 内目录结构**）；
- `nsis_tauri_utils-v0.6.1.zip`（Tauri 定制插件，进 NSIS 同级 Plugins 目录）。

两者均带 hash 校验。若下载失败：重试，或从 `github.com/tauri-apps/binary-releases`（nsis-3.13.zip）与 `github.com/tauri-apps/nsis-tauri-utils/releases` 手动下载后解压到上述目录。本机首次构建已实测自动下载成功（两次 "validating hash" 通过），无需手动处理；此后构建直接复用缓存。

## 2. 打包配置要点（`src-tauri/tauri.conf.json`）

```jsonc
"bundle": {
  "active": true,
  "targets": ["nsis"],          // 只产 NSIS，不出 msi
  "windows": {
    "nsis": {
      "installMode": "currentUser",                    // per-user，无需管理员
      "languages": ["SimpChinese", "English"],         // 内置两语言
      "displayLanguageSelector": false                 // 静默/直接装，不弹语言选择，默认简中
    }
  }
}
```

- `productName: "PolyFetch"` / `identifier: "com.polyfetch.app"` / `version: "0.1.0"`（与 `src-tauri/Cargo.toml` 一致）。
- 构建日志有一条可忽略的警告：identifier 以 `.app` 结尾在 macOS bundle 场景有冲突提示——Windows NSIS 无影响。
- 版本号升版时**两处同步改**：`src-tauri/tauri.conf.json` 的 `version` 与 `src-tauri/Cargo.toml` 的 `version`（安装包文件名、Uninstall 键 `DisplayVersion`、`app_version` 命令回显均取自这里）。

## 3. 安装行为清单（实测，Tauri NSIS 模板默认行为）

静默安装命令：`& "PolyFetch_0.1.0_x64-setup.exe" /S`（实测约 8 秒完成，退出码 0）。

**与 TDM Fast 对标的差异**：TDM Fast 装到 `%LOCALAPPDATA%\Programs\...`；Tauri NSIS `currentUser` 模板的默认目录是 **`%LOCALAPPDATA%\<productName>`（不带 `Programs` 段）**，per-user 语义相同（无需管理员、HKCU 注册表），仅目录惯例不同。Tauri 未提供 installDir 配置项，如需对齐需自定义 NSIS 模板（`bundle.windows.nsis.templates`），当前版本未做。

| 写入点 | 实测内容 |
|---|---|
| 安装目录 | `%LOCALAPPDATA%\PolyFetch\`：`polyfetch.exe`（7,803,904 B）+ `uninstall.exe`（83,123 B） |

> **本机实测注记（安装位置解析）**：本机存在历史遗留的双用户目录（`C:\Users\Administrator` 与 `D:\Users\Administrator`，注册表 ProfileList/User Shell Folders 口径均指 C 盘）。实测首次全新安装按系统口径落 C 盘；若注册表残留旧键（指向 D 盘），升级安装会**沿用旧键的 InstallLocation**（NSIS `.onInit` 升级检测）——因此曾观察到落 `D:\Users\Administrator\AppData\Local\PolyFetch` 的安装。键、文件、卸载器三者路径自洽，「程序和功能」卸载闭环不受影响；桥为 TCP 服务，安装盘符与扩展/接管链路无关。清理旧键后重装即回到默认目录。
| 卸载键 | `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\PolyFetch`（完整键值见下） |
| 开始菜单 | `%APPDATA%\Microsoft\Windows\Start Menu\Programs\PolyFetch.lnk` |
| 桌面 | `Desktop\PolyFetch.lnk`（模板默认创建，未加配置禁用） |
| Run 自启动键 | **不写**（自启动是应用内设置项 `launchOnStartup`，默认关，见 ARCHITECTURE.md §6.4） |
| `pfdownload://` 协议键 | **不写**（协议注册是应用内设置项 `registerProtocol`，默认关，见 ARCHITECTURE.md §6.5） |
| 应用数据目录 | 安装器不创建；首次运行后产生 `%APPDATA%\com.polyfetch.app\`（config.json / bridge.json）与 `%LOCALAPPDATA%\com.polyfetch.app\`（WebView2 数据） |

`HKCU\...\Uninstall\PolyFetch` 实测键值（reg query 原样）：

```
HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Uninstall\PolyFetch
    MainBinaryName    REG_SZ    polyfetch.exe
    DisplayName       REG_SZ    PolyFetch
    DisplayIcon       REG_SZ    "C:\Users\Administrator\AppData\Local\PolyFetch\polyfetch.exe"
    DisplayVersion    REG_SZ    0.1.0
    Publisher         REG_SZ    polyfetch
    InstallLocation   REG_SZ    "C:\Users\Administrator\AppData\Local\PolyFetch"
    UninstallString   REG_SZ    "C:\Users\Administrator\AppData\Local\PolyFetch\uninstall.exe"
    NoModify          REG_DWORD 0x1
    NoRepair          REG_DWORD 0x1
    EstimatedSize     REG_DWORD 0x1e16
```

主 exe 名为小写 `polyfetch.exe`（Tauri 2 以 Cargo bin 名为二进制名，`productName` 只用于显示名/目录名/快捷方式名），Windows 文件系统大小写不敏感，`PolyFetch.exe` 引用等价。

## 4. 静默卸载行为清单（实测）

命令（`_?=` 让卸载器在原位运行，`Start-Process -Wait` 才能真正等待完成）：

```powershell
Start-Process "$env:LOCALAPPDATA\PolyFetch\uninstall.exe" -ArgumentList '/S', "_?=$env:LOCALAPPDATA\PolyFetch" -Wait
```

实测约 3 秒完成，退出码 0：

| 项 | 实测结果 |
|---|---|
| 主 exe `polyfetch.exe` | 删除 ✓ |
| 开始菜单 / 桌面快捷方式 | 均删除 ✓ |
| `HKCU\...\Uninstall\PolyFetch` 键 | 删除 ✓（reg query 报 not found） |
| 安装目录 | **残留 `uninstall.exe`（83,123 B）**——`_?=` 模式卸载器在原位运行、无法自删，这是 NSIS 的固有行为；目录本身留在盘上 |
| Run 键 / `pfdownload` 协议键 | 卸载前后均不存在（安装器本就没写）✓ |

如需让目录也消失：卸载后手动删除 `%LOCALAPPDATA%\PolyFetch`（里面只剩 `uninstall.exe`）；或不带 `_?=` 调用（卸载器复制到 `%TEMP%` 运行后可自删，但进程等待与退出码语义变差）。应用数据目录（`%APPDATA%\com.polyfetch.app` 等）卸载器**不清理**——用户下载任务元数据在数据目录里，删除属破坏性操作，由用户自行决定。

## 5. 已安装版冒烟结果（实测）

1. `polyfetch.exe --hidden` 启动 → 3s 后进程存在 ✓ → 再 5s 仍存活（未闪退）✓ → `Stop-Process` 干净退出 ✓；
2. 不带参数启动 → `EnumWindows` 断言可见窗口 `PolyFetch`（class=`Tauri Window`）出现 ✓ → 结束进程关闭 ✓。

注：冒烟两次启动均未触碰 Run/协议键（系统集成三开关只在 `set_app_config` 保存时写入）；桥端口 17610 无冲突（dev 未运行，冲突时应用自身递增重试 ≤10 次）。

## 6. 代码签名缺失说明

**当前发布物未做 Authenticode 代码签名**（无证书），`Get-AuthenticodeSignature` 状态 `NotSigned`。影响与扩展点：

- **SmartScreen**：未签名 + 低下载信誉的新 exe，Edge/Chrome 下载与首次运行会出「Windows 已保护你的电脑」拦截页，用户需点「仍要运行」；信誉随下载量积累缓慢改善，签名后即走正常流程。
- **杀软误报**：Defender 与第三方杀软对未签名 NSIS 安装包（含 Webview2 加载器 + rustls 网络栈）有概率启发式误报；签名（尤其 EV）能显著降低误报率，但**不能根除**——仍需在 VirusTotal/Microsoft 安全情报提交误报申诉。
- **签名扩展点**（拿到证书后只需改配置，无需改代码）：
  - Tauri NSIS：`bundle.windows.nsis.certificateThumbprint`（证书指纹，从 `certutil -store my` / `Get-ChildItem Cert:\CurrentUser\My` 取）+ `digestAlgorithm`（建议 sha256）；bundler 用 `signtool sign` 签安装包。
  - 主 exe 若需单独签名，构建后对 `C:\ct\release\polyfetch.exe` 调 `signtool sign /fd sha256 /tr <TSA>`。
  - 更新器链（docs/UPDATER.md §2）已预留 `manifest.sha256` 字段，签名后建议 manifest 同步携带安装包 SHA-256 供校验（当前 v0.1.0 只检查不自动安装）。

## 7. 用户手动安装验证清单

拿到 `PolyFetch_0.1.0_x64-setup.exe` 后按序验证（约 5 分钟）：

1. 双击安装包 → 语言默认简中、无需管理员（无 UAC 弹窗）→ 一路默认装完 → 安装目录应在 `%LOCALAPPDATA%\PolyFetch\`；
2. 「设置 > 应用 > 安装的应用」里应出现 **PolyFetch 0.1.0**（或控制面板「程序和功能」），发布者显示 polyfetch，卸载入口可用；
3. 启动 PolyFetch（开始菜单「PolyFetch」或桌面快捷方式）→ 主窗口出现，底部版本行显示 `PolyFetch 0.1.0 (engine 0.1.0)`；
4. 建一个普通下载任务（任意 http 直链）验证多线程下载/暂停/恢复正常；点 X 关窗 → 进程驻留托盘（任务继续跑），托盘右键「退出」才真正退出；
5. 视频解析页签粘贴任意视频页 URL 解析（需本机有 yt-dlp/ffmpeg 或走 WinGet 自动发现）；
6. 设置面板开「开机自启动」→ `reg query HKCU\...\Run /v PolyFetch` 应出现；关掉再查应消失；「注册 pfdownload:// 协议」同理（键 `HKCU\Software\Classes\pfdownload`）；
7. 装好扩展（docs/BROWSER_EXTENSION.md §4）后弹窗徽标应绿色「已连接」，浏览器里接管一个下载任务验证桥链路；
8. 从「安装的应用」卸载 → 安装目录主 exe 消失、快捷方式消失、条目从列表消失（`%LOCALAPPDATA%\PolyFetch` 可能残留 `uninstall.exe` 与空目录，手动删除即可；下载历史与设置在数据目录，卸载不清）。

## 8. 发布验证矩阵（自动化部分，实测记录）

| 步骤 | 命令 | 断言 | 结果 |
|---|---|---|---|
| 前置核验 | reg query / Test-Path / Get-Process | 无安装残留、无进程、dev 未运行 | PASS |
| 打包 | `pnpm tauri build` | exit 0、bundle 日志无 error、安装包含 PolyFetch+0.1.0 | PASS（2.55 MiB） |
| 静默安装 | `setup.exe /S` | 安装目录 + Uninstall 键九值齐全 + 两处快捷方式 | PASS（≈8s） |
| 冒烟（托盘模式） | `polyfetch.exe --hidden` | 3s/8s 存活、Stop-Process 退出 | PASS |
| 冒烟（窗口模式） | `polyfetch.exe` | EnumWindows 命中 class=Tauri Window | PASS |
| 静默卸载 | `uninstall.exe /S _?=$INSTDIR` | 主 exe/键/快捷方式消失 | PASS（≈3s，残留 uninstall.exe 如 §4） |
| 残留总核验 | reg query × 3 + 目录/进程扫描 | Run 键、协议键、Uninstall 键、进程、目录全零 | PASS（清理后回到无安装状态） |
| 回归 | `cargo test --workspace` | 157 项全绿 | PASS |
| 回归 | `pnpm build` | exit 0 | PASS |
