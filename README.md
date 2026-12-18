# CPU大小核管理器

Windows 10/11 下运行的 Rust + Tauri 进程性能管理工具。按进程名自动设置 CPU 亲和性和进程优先级，支持多个实例、后台监控、系统托盘和 TOML 配置。

## 界面

左侧为导航栏与监控状态，右侧为当前页面；各页面统一为“标题 + 操作按钮 + 内容”的扁平布局。

### 进程规则

规则列表：每条规则显示 CPU 亲和性、优先级、匹配方式、磁盘限速，以及目标进程当前是否在运行。右上角可立即扫描或重新应用全部规则。

<img src="docs/screenshots/01-rules.png" width="780">

### 添加进程

按进程名输入（不区分大小写，支持正则）或从运行中进程选择，设置匹配方式、磁盘读写限速、CPU 亲和性与进程优先级。输入框下方会实时提示名称的解析方式和当前匹配到的运行中进程。

<img src="docs/screenshots/02-add.png" width="780">

### 低功耗模式

顶部显示低功耗状态、当前电源计划与闲置方案，下方设置是否启用、闲置时长与闲置电源计划。

<img src="docs/screenshots/03-lowpower.png" width="780">

### 运行日志

实时记录规则应用结果、失败原因与电源计划切换过程。

<img src="docs/screenshots/04-logs.png" width="780">

### 常规设置

启用自动监控、监控间隔、开机启动与关闭窗口时最小化到托盘；顶部显示逻辑处理器数量与 Processor Group 支持情况。

<img src="docs/screenshots/05-settings.png" width="780">

> 截图中的进程、日志与电源计划为示例数据。

## 功能

- **进程规则**：按进程名匹配并设置 CPU 亲和性与优先级，支持全部实例、第一个实例、指定路径三种匹配方式，规则在目标进程启动后自动应用。进程名不区分大小写，并支持正则（见下方常见问题）。
- **磁盘限速**：按进程限制磁盘读写速度（读写合计），由 Windows 作业对象在 I/O 层限流，进程不会被暂停，见下方“磁盘限速”。
- **低功耗模式**：系统闲置达到设定时长后自动切换到指定电源计划，恢复操作后还原原计划。
- **后台驻留**：最小化到托盘、左键单击托盘唤出窗口、支持开机自启（登录计划任务，免 UAC）。右键菜单分组显示当前监控状态、显示主界面、立即扫描并应用、可勾选的“暂停监控”与“开机启动”以及退出，状态与主界面实时同步。
- **可观测性**：运行日志实时展示应用结果与电源计划切换记录，保留最近 100 条。
- **可靠性**：配置原子写入，损坏时自动备份且不会被默认配置覆盖；程序异常退出后，下次启动会还原低功耗切换前的电源计划。

## 构建环境

- Windows 10/11 x64
- Rust stable 1.82 及以上（MSVC 工具链，`stable-x86_64-pc-windows-msvc`）
- Node.js 22+ 和 npm
- PowerShell 7（运行 `build.ps1`）
- Microsoft WebView2 Runtime

Node.js/npm 只用于构建前端，发布后的 exe 不需要 Node.js。

## 构建

推荐使用仓库根目录的一键构建脚本：

```powershell
./build.ps1              # 构建 Release exe
./build.ps1 -Bundle      # 同时生成 NSIS 安装包
./build.ps1 -Lint        # 额外运行 clippy（警告视为错误）和 rustfmt 检查
```

| 参数 | 作用 |
| --- | --- |
| `-Bundle` | 额外生成 NSIS 安装包；首次打包时 Tauri 会联网下载 NSIS 工具 |
| `-SkipTests` | 跳过 `cargo test` |
| `-Lint` | 运行 `cargo clippy -- -D warnings`；rustfmt 检查只给出提示，不中断构建 |
| `-CleanInstall` | 强制执行 `npm ci` 重新安装前端依赖 |

脚本依次执行：检查 Node.js、Rust 版本和 MSVC 工具链 → 依赖缺失或 `package-lock.json` 更新时执行 `npm ci` → `npm run build` → `cargo test` → Tauri Release 构建，最后列出产物大小和 SHA256。任一步失败立即停止，退出码为 1。

也可以手动执行同样的步骤：

```powershell
npm ci
npm run build                                   # cargo test 编译时会嵌入 dist/，需先构建前端
cargo test --manifest-path src-tauri/Cargo.toml
npm run tauri:build                             # 只生成 exe（--no-bundle）
npm run tauri -- build --bundles nsis           # 生成 exe 和 NSIS 安装包
```

生成文件（安装包仅在 `-Bundle` 或 `--bundles nsis` 时生成）：

```text
target/release/process-affinity-manager.exe
target/release/bundle/nsis/进程亲和性管理器_0.2.0_x64-setup.exe
```

> exe 与安装包文件名取自 `Cargo.toml` 与 `tauri.conf.json` 的 `productName`（“进程亲和性管理器”），与界面显示名不一致属正常。

Release exe 会嵌入 Windows `requireAdministrator` manifest，启动时自动显示 UAC，并使用 Windows GUI 子系统，不显示控制台黑框。Debug 和测试构建不嵌入该 manifest，便于运行 `cargo test`。

## 使用

1. 启动程序并确认 UAC 提示。
2. 点击“添加进程”，输入例如 `mihomo.exe` 或正则 `chrome.*\.exe`，或从当前运行进程列表选择。
3. 选择匹配方式、CPU 亲和性和进程优先级。
4. 点击“保存规则”。程序会自动监控并在目标进程启动后应用设置。
5. “立即扫描”和“应用全部设置”可手动触发应用。

## 监控机制

- **扫描**：按“监控间隔”（30 秒 / 1 分钟 / 10 分钟）枚举进程，只读取进程名、路径和启动时间。没有启用的规则时不枚举进程。
- **只应用一次**：成功应用的进程按“规则 + PID + 启动时间”记录，进程不重启就不会重复修改；进程退出后记录自动清理，PID 被复用也能识别为新进程。
- **失败重试**：应用失败后 5 秒起重试，每次失败间隔翻倍，最长 10 分钟；同一进程同样的失败原因只记录一次日志，避免刷屏。
- **修改配置**：只重新应用改动过的规则；切换“启用自动监控”时全部重新应用。暂停监控或关闭自动监控时仍会刷新规则的运行状态，但不修改进程。
- “立即扫描”和“应用全部设置”会清空记录，对所有匹配进程重新应用。

## 磁盘限速

“添加进程 / 编辑进程”中可以设置“磁盘读写限速”，单位可选 MB/s 或 KB/s，读取与写入合计计算。留空或填 0 表示不限速，范围 64 KB/s ~ 10240 MB/s。设置了限速的规则会在规则列表中显示 `读写 ≤ 10 MB/s` 这样的标签。

- **实现方式**：每个目标进程放进一个专属的 Windows 作业对象（Job Object），用 `SetIoRateControlInformationJobObject` 设置带宽上限 `MaxBandwidth`。限流由系统在 I/O 层完成，超出速率的读写会排队等待，**进程本身不会被暂停**，界面和网络不受影响。
- **限速口径**：作用于所有磁盘卷，多个卷的读写共用同一份额度。只限制真正访问磁盘的读写：命中系统缓存的读取不受限；普通写入先进入系统缓存，写入调用本身很快，落盘（包括程序主动刷新）时才受限；绕过缓存的直写/直读立即受限。实测 4 MB/s 限速下，16 MB 直写从约 0.06 秒变为约 3.5 秒。
- **子进程**：作业对象允许子进程脱离（`SILENT_BREAKAWAY_OK`），目标进程启动的子进程不会自动加入、分走同一份额度。如需限制子进程，请为子进程单独配置规则。
- **多条规则**：同一进程命中多条规则时，取更严格的限速。
- **生效时机**：保存规则后立即生效；之后新启动的进程在下一次扫描时开始限速，最多等待一个“监控间隔”。暂停监控、关闭自动监控、删除规则或取消限速时会立即解除。
- **受保护进程**：System、Registry、Memory Compression、smss、csrss、wininit、winlogon、services、lsass、dwm 及本程序自身永远不会被限速，即使规则匹配到它们。
- **限制**：已处于其他作业对象中的进程会以嵌套方式加入，实际速率取各层中最严格的限制；系统受保护进程（PPL）无法打开，日志中会记录失败原因，同一进程只记录一次。
- **退出与异常**：正常退出时会解除所有限速，进程仍留在（已不限速的）作业对象中，直到进程结束。作业对象以“PID + 启动时间”命名，并在目标进程中保留一个句柄，使名称在本程序退出后仍然有效：程序重启后会复用同一个作业对象；若程序崩溃或被强制结束，下次启动时会按 `disk_limit_state.toml` 找回这些作业对象并解除限速（PID 已被复用的不会误操作）。

开始限速、限速变化、无法限速等事件都会写入运行日志，例如 `磁盘限速：开始限制 backup.exe PID=1234（读写合计 10 MB/s）`。

## 低功耗模式

“低功耗模式”页签可在系统闲置时自动切换到低功耗电源计划，恢复使用后还原原计划。

- **闲置时间**：10 / 20 / 30 分钟，达到该时长后切换电源计划。
- **闲置模式**：下拉列表实时读取本机电源计划（例如平衡、节能、高性能、卓越性能），选择闲置时要切换到的方案。
- **检测方式**：每 5 秒读取一次 `GetLastInputInfo`（最后一次键鼠输入的时间戳），因此判定的是真实闲置时长，而不是按间隔抽查；一旦检测到输入，立即还原为切换前的电源计划。该调用是本机共享内存读取，实测约 8 纳秒/次（一天约 0.3 毫秒 CPU）；电源计划查询仅在状态变化时执行。未启用该功能时监控线程不会按 5 秒唤醒。
- **保护措施**：进入低功耗前会记录当前电源计划；若闲置期间用户手动改过电源计划，退出时不会覆盖手动选择。当前已经是目标方案时不做任何切换。
- **退出与异常**：托盘“退出”或关闭窗口退出时，程序会等待电源计划还原完成再退出。切换状态同时写入 `low_power_state.toml`，若程序崩溃、被结束或系统关机，下次启动后在检测到活动时还原。还原失败会保留状态并继续重试。
- **方案不存在**：所选电源计划在本机不存在时（部分 Modern Standby 机器没有“节能”方案），只记录一次日志，不会反复尝试切换，请在页面中重新选择。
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

界面和日志读取只显示最近 100 条记录。日志按行追加写入，文件超过 64 KB 时裁剪为最近 100 条。

配置为 TOML，界面上的修改会即时写回该文件，也可以手动编辑后重启生效。写入采用“先写临时文件再替换”，中途断电或崩溃不会留下半个文件。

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

[[processes]]
name = '(msedge|chrome)\.exe'  # 正则建议用单引号字面量字符串，反斜杠无需转义
enabled = true
affinity = "none"
priority = "below_normal"
match_mode = "all_instances"

[[processes]]
name = "app.exe"
enabled = true
affinity = "last_cpu"
priority = "normal"
match_mode = "specific_path"
path = 'C:\Tools\app.exe'      # specific_path 必填，不区分大小写比较完整路径

[[processes]]
name = "backup.exe"
enabled = true
affinity = "none"
priority = "below_normal"
match_mode = "all_instances"
disk_limit = 10240             # 读写合计 KB/s（1 KB = 1024 字节），0 或省略表示不限速，范围 64 ~ 10485760
```

卡片的“闲置模式”下拉即为本机可用的电源计划，其 GUID 可用 `powercfg /list` 核对。

同目录下的其他文件：

- `config.broken-<时间戳>.toml`：配置解析失败时自动备份的原文件。此时程序以默认配置运行，并且在你主动保存设置之前不会写回 `config.toml`。
- `low_power_state.toml`：低功耗模式已切换、尚未还原时的状态，还原后自动删除。
- `disk_limit_state.toml`：当前已设置磁盘限速的进程，用于程序崩溃后解除遗留限速；全部解除后自动删除。

启动时会检查已启用的规则：进程名为空、`specific_path` 未填路径、CPU 列表为空或超出范围、磁盘限速超出范围的规则会被自动停用，并在界面顶部和日志中提示。

## CPU 亲和性

- **全部 CPU**：使用当前 Processor Group 的所有逻辑处理器。
- **最后一个 CPU**：使用编号最大的逻辑处理器，例如 8 个 CPU 时为 CPU 7。
- **指定 CPU**：按 CPU 编号构造 mask，程序会先校验编号范围（0 ~ 63 且不超过逻辑处理器数）。
- **不修改**：跳过 Affinity，只设置优先级。

当前版本支持单 Processor Group、最多 64 个逻辑 CPU。逻辑处理器数按全部 Processor Group 统计；检测到多组或超过 64 个逻辑 CPU 时，“常规设置”页显示“多组限制”，设置了亲和性的规则会报错且不修改进程，亲和性选“不修改”的规则仍可设置优先级。

## 权限

Release 程序每次启动都会申请管理员权限，这是为了能够管理以管理员权限运行的目标进程。普通权限启动的目标也可以正常管理。系统服务或受保护进程仍可能拒绝访问，日志会显示 Windows 错误码。

“开机启动”通过任务计划程序注册一个**登录触发、最高权限运行**的计划任务（名称为 `ProcessAffinityManager`），而不是 `HKCU\...\Run` 注册表项。原因：主程序清单声明了 `requireAdministrator`，而 Windows 在登录阶段启动 `Run` 项时不会申请提权，进程会因 `ERROR_ELEVATION_REQUIRED`（740）静默失败，因此注册表方案对提权程序无效。计划任务由任务计划服务启动，无需 UAC 提示即可获得管理员权限。

- 自启实例带 `--autostart` 参数启动，主窗口保持隐藏，只驻留托盘；**左键单击托盘图标即唤出主窗口**（菜单改为右键弹出）。
- 关闭该选项会删除计划任务，并顺带清理旧版本（0.2.0 及更早）残留在 `HKCU\...\Run` 中的自启项。
- 程序启动后会在后台比对计划任务的真实状态（不阻塞窗口显示）：任务被删除时自动把配置同步为关闭；程序被移动或重装后会自动刷新任务中的路径。
- 可在“任务计划程序”中查看该任务，或在命令行执行 `schtasks /Query /TN ProcessAffinityManager` 验证注册结果。

## 优先级警告

“实时”优先级可能导致系统其他任务无法及时获得 CPU，不建议普通程序使用。

## 常见问题

### 显示“无法打开进程”

确认使用的是 `target/release/process-affinity-manager.exe` 或安装包版本，并允许 UAC。若目标是系统服务或受保护进程，即使管理员权限也可能无法修改。

### 进程重启后设置是否仍然有效

是。程序按进程名重新扫描，缓存同时包含 PID、进程名和启动时间，可以处理 PID 复用。

### 某个进程一直应用失败

失败后会按 5 秒、10 秒、20 秒……最长 10 分钟的间隔重试，同样的失败原因只记录一次。日志中出现“错误码 5”表示拒绝访问，规则页顶部会提示权限不足；受保护进程无法修改时，建议停用或删除对应规则。

### 配置文件损坏或手动改错了

程序会把原文件备份为 `config.broken-<时间戳>.toml`，以默认配置启动，并在规则页顶部提示。在你主动保存设置之前，原 `config.toml` 不会被覆盖；可以修正后重启程序，或从备份中找回规则。

### 进程名如何匹配，怎样使用正则

- 进程名始终不区分大小写，`Chrome.EXE` 与 `chrome.exe` 视为同一进程。
- 名称中出现 `\ ^ $ | ? * + ( ) [ ] { }` 任一字符时，额外按正则**完整匹配**整个进程名，例如 `chrome.*\.exe`、`(msedge|chrome)\.exe`、`game\d+\.exe`。需要部分匹配时请写成 `.*关键字.*`。
- 普通名称里的 `.` 不作为通配符，`chrome.exe` 不会匹配 `chromeXexe`。
- 字面名称始终有效：`app(1).exe` 这类含特殊字符的真实文件名仍能直接匹配；正则写错时按普通名称匹配，编辑界面会实时提示错误和当前匹配到的进程。

### 是否需要复制整个 release 文件夹

直接运行时只需 exe。使用安装包时运行 NSIS 安装程序即可。
