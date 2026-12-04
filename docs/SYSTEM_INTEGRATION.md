# PolyFetch 系统集成手动验证步骤

覆盖三个系统集成功能的**生产形态**手动验证（自动化验收见 `.e2e/e2e_sys.mjs` 与 `docs/ARCHITECTURE.md` §6.6）。所有操作都在当前用户（HKCU）范围内，无需管理员。

前提：`pnpm tauri dev` 正在运行（或已安装正式包）。每次新的 PowerShell 会话先设 `$env:CARGO_TARGET_DIR='C:\ct'`。

---

## 1. 系统托盘 + 关窗行为

**验证步骤**

1. 启动应用，确认任务栏通知区域出现 PolyFetch 托盘图标（tooltip 悬停显示 "PolyFetch"）。
2. 右键托盘图标 → 菜单应显示「显示主窗口 / 退出」。
3. 左键单击托盘图标 → 主窗口恢复显示并获得焦点。
4. 保持设置面板「关闭时最小化到托盘」为勾选（默认勾选）：
   - 点窗口右上角 X → 窗口消失，**进程仍在**：
     `Get-Process polyfetch`（或正式包名）应有输出；任务栏无窗口、托盘图标仍在。
   - 左键托盘图标 → 窗口恢复；任务继续下载不受影响。
5. 关闭行为切换：设置面板取消勾选「关闭时最小化到托盘」→ 保存 → 点 X → **应用直接退出**（进程消失）。
6. 托盘菜单「退出」：任意状态下右键托盘 → 退出 → 进程消失（这是托盘驻留模式下唯一正式退出入口）。

**注册表无关**（本功能不写注册表）；进程验证命令：

```powershell
Get-Process polyfetch -ErrorAction SilentlyContinue | Select-Object Id, MainWindowTitle
```

## 2. 自启动（开机启动）

**验证步骤**

1. 设置面板勾选「开机自启动」→ 保存（提示「已保存」）。
2. 注册表核对（应看到引号包裹的 exe 绝对路径 + `--hidden`）：

   ```powershell
   reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v PolyFetch
   # 期望：PolyFetch    REG_SZ    "<exe绝对路径>" --hidden
   ```

3. 语义验证（可选，需重启机器）：重启 Windows → PolyFetch 随登录自启、**无主窗**（托盘驻留，`--hidden` 参数生效）→ 左键托盘图标唤出主窗。
4. 取消勾选「开机自启动」→ 保存 → 注册表值应被删除：

   ```powershell
   reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v PolyFetch
   # 期望：ERROR: The system was unable to find the specified registry key or value.
   ```

说明：dev 模式下写的是 `C:\ct\debug\polyfetch.exe`（`current_exe()` 绝对路径），同样生效；正式包写安装目录路径。

## 3. pfdownload:// 协议关联

**验证步骤**

1. 设置面板勾选「注册 pfdownload:// 协议」→ 保存。注册表核对：

   ```powershell
   reg query "HKCU\Software\Classes\pfdownload" /s
   # 期望键树：
   #   HKCU\Software\Classes\pfdownload
   #     (Default)    REG_SZ    URL:PolyFetch Protocol
   #     URL Protocol REG_SZ    （空值）
   #   HKCU\Software\Classes\pfdownload\shell\open\command
   #     (Default)    REG_SZ    "<exe绝对路径>" "%1"
   ```

2. 唤起验证（应用可直接唤起新实例完成下载）：

   ```powershell
   Start-Process "pfdownload://http%3A%2F%2Fexample.com%2Ffile.zip"
   ```

   期望：OS shell 经注册类拉起 PolyFetch 新实例并弹出主窗，任务列表自动出现 `file.zip` 的下载任务（保存目录 = 上次保存目录；首次使用为系统下载目录）。
3. 取消勾选「注册 pfdownload:// 协议」→ 保存 → 键树整体删除：

   ```powershell
   reg query "HKCU\Software\Classes\pfdownload"
   # 期望：ERROR: The system was unable to find the specified registry key or value.
   ```

**URI 格式约定**：`pfdownload://<url-encoded-target>`，target 是完整 http(s) URL 经 `encodeURIComponent`（或等价的百分号编码）一次编码后的结果。解析器为严格单层解码：坏转义（`%ZZ`）、非 http(s) 目标、控制字符、双层编码一律拒绝（不发起下载）；Windows ShellExecute 派发时会在 URI 尾部附加一个字面 `/`，解析器会剥离（生产者编码的 `%2F` 不受影响）。

**dev 模式注意**：协议唤起会**另起一个 dev exe 实例**（无单实例合并）。两个 dev 实例共享同一个 WebView2 用户数据目录，若两者的 WebView2 启动参数不同（例如一个带 `--remote-debugging-port` 一个不带），后启动的实例 WebView2 创建可能失败（窗口空白、任务不出现）——这是 dev 环境特有现象；正式包（均无调试参数）不受影响。自动化验收 `.e2e/e2e_sys.mjs` 因此先关闭带 CDP 的 dev 会话、删除 WebView2 profile 后再做真实派发验证。

## 4. 测试残留清理（开发者）

单元测试使用专用注册表名并自清理（`PolyFetchTest_Auto` / `pfdownload-test`）；E2E 收尾会清 `PolyFetch` Run 值、`Classes\pfdownload` 与 `Classes\Software\Classes\pfdownload`（历史实现的嵌套伪键路径）。手动核查零残留：

```powershell
reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v PolyFetch            # 期望 NOT FOUND
reg query "HKCU\Software\Classes\pfdownload"                                           # 期望 NOT FOUND
reg query "HKCU\Software\Classes\pfdownload-test"                                      # 期望 NOT FOUND
reg query "HKCU\Software\Classes\Software\Classes\pfdownload"                          # 期望 NOT FOUND
reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v PolyFetchTest_Auto   # 期望 NOT FOUND
```
