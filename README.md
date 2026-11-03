# CPU大小核管理器

Windows 10/11 下运行的 Rust + Tauri 进程性能管理工具。按进程名自动设置 CPU 亲和性和进程优先级，支持多个实例、后台监控、系统托盘和 TOML 配置。

Go + Wails 重构版本位于 [`golang/`](golang/README.md)，使用 Node.js 和 pnpm 构建前端，兼容现有配置与最近 100 条日志。

## 界面

### 已配置进程

规则列表与运行状态：每条规则显示 CPU 亲和性、优先级、匹配方式，以及目标进程当前是否在运行。

<img src="docs/screenshots/01-rules.png" width="780">

### 添加进程

按进程名输入或从运行中进程选择，设置匹配方式、CPU 亲和性与进程优先级。

<img src="docs/screenshots/02-add.png" width="780">

### 低功耗模式

选择闲置时长与闲置电源计划，右侧显示当前电源计划、低功耗状态与闲置判定阈值。

<img src="docs/screenshots/03-lowpower.png" width="780">

### 运行日志

实时记录规则应用结果、失败原因与电源计划切换过程。

<img src="docs/screenshots/04-logs.png" width="780">

> 截图中的进程、日志与电源计划为示例数据。

## 功能

- **进程规则**：按进程名匹配并设置 CPU 亲和性与优先级，支持全部实例、第一个实例、指定路径三种匹配方式，规则在目标进程启动后自动应用。
- **低功耗模式**：系统闲置达到设定时长后自动切换到指定电源计划，恢复操作后还原原计划。
- **后台驻留**：最小化到托盘、左键单击托盘唤出窗口、支持开机自启（登录计划任务，免 UAC）。
- **可观测性**：运行日志实时展示应用结果与电源计划切换记录，保留最近 100 条。

## 构建环境

- Windows 10/11 x64
- Rust stable（MSVC 工具链）
- Node.js 22+ 和 npm
- Microsoft WebView2 Runtime

Node.js/npm 只用于构建前端，发布后的 exe 不需要 Node.js。

## 构建

```powershell
npm install
npm run build
cargo test --manifest-path src-tauri/Cargo.toml
npm run tauri:build
```

生成文件：

```text
target/release/process-affinity-manager.exe
target/release/bundle/nsis/进程亲和性管理器_0.2.0_x64-setup.exe
```

> exe 与安装包文件名取自 `Cargo.toml` 与 `tauri.conf.json` 的 `productName`（“进程亲和性管理器”），与界面显示名不一致属正常。

Release exe 会嵌入 Windows `requireAdministrator` manifest，启动时自动显示 UAC，并使用 Windows GUI 子系统，不显示控制台黑框。Debug 和测试构建不嵌入该 manifest，便于运行 `cargo test`。

## 使用

1. 启动程序并确认 UAC 提示。
2. 点击“添加进程”，输入例如 `mihomo.exe`，或从当前运行进程列表选择。
3. 选择匹配方式、CPU 亲和性和进程优先级。
4. 点击“保存规则”。程序会自动监控并在目标进程启动后应用设置。
5. “立即扫描”和“应用全部设置”可手动触发应用。

## 低功耗模式

“低功耗模式”页签可在系统闲置时自动切换到低功耗电源计划，恢复使用后还原原计划。

- **闲置时间**：10 / 20 / 30 分钟，达到该时长后切换电源计划。
- **闲置模式**：下拉列表实时读取本机电源计划（例如平衡、节能、高性能、卓越性能），选择闲置时要切换到的方案。
- **检测方式**：每 5 秒读取一次 `GetLastInputInfo`（最后一次键鼠输入的时间戳），因此判定的是真实闲置时长，而不是按间隔抽查；一旦检测到输入，立即还原为切换前的电源计划。该调用是本机共享内存读取，实测约 8 纳秒/次（一天约 0.3 毫秒 CPU）；电源计划查询仅在状态变化时执行。未启用该功能时监控线程不会按 5 秒唤醒。
- **保护措施**：进入低功耗前会记录当前电源计划；若闲置期间用户手动改过电源计划，退出时不会覆盖手动选择。程序退出（托盘“退出”）时会主动还原。
- 切换、还原、失败原因都会写入运行日志，例如 `低功耗：闲置已达 10 分钟，电源计划「节能」→「平衡」`。

低功耗判定与“监控间隔”相互独立：扫描进程仍按 30 秒 / 1 分钟 / 10 分钟执行，闲置判定固定为 5 秒一次。电源计划切换不需要管理员权限，但程序本身仍以管理员身份运行。

## 配置与日志

配置文件：

```text
%APPDATA%\ProcessAffinityManager\config\config.toml
```

日志文件：

```text
%APPDATA%\ProcessAffinityManager\logs\app.log
```

运行日志和日志文件均只保留最近 100 条记录，超出上限时移除最早的记录。

配置为 TOML，界面上的修改会即时写回该文件，也可以手动编辑后重启生效：

```toml
[general]
enabled = true
interval_ms = 60000            # 30_000 / 60_000 / 600_000
start_with_windows = true
minimize_to_tray = true
window_width = 900
window_height = 650

[low_power]
enabled = true
idle_minutes = 10              # 10 / 20 / 30
idle_plan = "a1841308-3541-4fab-bc81-f71556f20b4a"   # 电源计划 GUID，取自系统

[[processes]]
name = "mihomo.exe"
enabled = true
affinity = "cpu_list"          # all / last_cpu / cpu_list / none
cpus = [22, 23]
priority = "below_normal"      # realtime / high / above_normal / normal / below_normal / idle
match_mode = "all_instances"   # all_instances / first_instance / specific_path
```

卡片的“闲置模式”下拉即为本机可用的电源计划，其 GUID 可用 `powercfg /list` 核对。

## CPU 亲和性

- **全部 CPU**：使用当前 Processor Group 的所有逻辑处理器。
- **最后一个 CPU**：使用编号最大的逻辑处理器，例如 8 个 CPU 时为 CPU 7。
- **指定 CPU**：按 CPU 编号构造 mask，程序会先校验编号范围。
- **不修改**：跳过 Affinity，只设置优先级。

当前版本支持单 Processor Group、最多 64 个逻辑 CPU。检测到多组或超过 64 个逻辑 CPU 时，程序不会构造错误 mask，并提示 Affinity 限制；优先级设置仍可用。

## 权限

Release 程序每次启动都会申请管理员权限，这是为了能够管理以管理员权限运行的目标进程。普通权限启动的目标也可以正常管理。系统服务或受保护进程仍可能拒绝访问，日志会显示 Windows 错误码。

“开机启动”通过任务计划程序注册一个**登录触发、最高权限运行**的计划任务（名称为 `ProcessAffinityManager`），而不是 `HKCU\...\Run` 注册表项。原因：主程序清单声明了 `requireAdministrator`，而 Windows 在登录阶段启动 `Run` 项时不会申请提权，进程会因 `ERROR_ELEVATION_REQUIRED`（740）静默失败，因此注册表方案对提权程序无效。计划任务由任务计划服务启动，无需 UAC 提示即可获得管理员权限。

- 自启实例带 `--autostart` 参数启动，主窗口保持隐藏，只驻留托盘；**左键单击托盘图标即唤出主窗口**（菜单改为右键弹出）。
- 关闭该选项会删除计划任务，并顺带清理旧版本（0.2.0 及更早）残留在 `HKCU\...\Run` 中的自启项。
- 程序启动时会比对计划任务的真实状态：任务被删除时自动把配置同步为关闭；程序被移动或重装后会自动刷新任务中的路径。
- 可在“任务计划程序”中查看该任务，或在命令行执行 `schtasks /Query /TN ProcessAffinityManager` 验证注册结果。

## 优先级警告

“实时”优先级可能导致系统其他任务无法及时获得 CPU，不建议普通程序使用。

## 常见问题

### 显示“无法打开进程”

确认使用的是 `target/release/process-affinity-manager.exe` 或安装包版本，并允许 UAC。若目标是系统服务或受保护进程，即使管理员权限也可能无法修改。

### 进程重启后设置是否仍然有效

是。程序按进程名重新扫描，缓存同时包含 PID、进程名和启动时间，可以处理 PID 复用。

### 是否需要复制整个 release 文件夹

直接运行时只需 exe。使用安装包时运行 NSIS 安装程序即可。
