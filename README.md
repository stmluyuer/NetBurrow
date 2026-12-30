<img src="crates/netburrow-app/assets/netburrow.png" alt="NetBurrow 图标" width="88" height="88" align="right">

# NetBurrow

给《以撒的结合：忏悔+》用的联机工具。Windows 和 Apple 芯片 Mac 的 v0.5.0 原版联机提供在线组队和独立本地房间，仍通过 Steam 大厅互邀。配合 Isaac LAN 的“LAN 扩展”是另一种模式。

**[v0.5.0 Preview 2（Windows x64）](https://github.com/stmluyuer/NetBurrow/releases/tag/v0.5.0-preview.2) 需手动下载。** 下方“下载客户端”指向最新正式版。预发行版尚未实测多人对局、穿透成功率或换线体验，服务器由管理员另行更新。

以下下载和更新步骤面向 Windows，描述的是当前源码生成的免安装包。已发布的试用包请以对应发行说明为准。[Apple 芯片 Mac 试用说明与构建](docs/macos.md)对应单独的 `macos-arm64.zip`。Mac 真机接入和跨平台实战尚待确认。

[下载客户端](https://github.com/stmluyuer/NetBurrow/releases/latest) · [更新日志](CHANGELOG.md) · [问题反馈](https://github.com/stmluyuer/NetBurrow/issues) · [部署服务器](docs/server-ai-handoff.md) · [项目架构](docs/architecture.md)

## 界面预览

| 首页 | 通用设置 |
| --- | --- |
| <img src="docs/images/home-v0.2.6.png" alt="NetBurrow 首页：启用联机、联机组与成员列表" width="350"> | <img src="docs/images/settings-v0.2.6.png" alt="NetBurrow 通用设置：外观、语言、启动和窗口行为" width="350"> |

截图来自 v0.2.6 的实际界面。首页为首次配置状态，尚未连接服务器。

## 原版联机：开始使用

需要 **64 位 Windows** 或 [Apple 芯片 Mac + CrossOver](docs/macos.md)，游戏都使用 **Windows 32 位 `isaac-ng.exe`**。每位玩家都要运行兼容的 NetBurrow，不用安装 Isaac LAN、虚拟网卡或手工映射公网端口。

**Windows** 将 `NetBurrow-<版本>-win-x64.zip` 完整解压到单独的文件夹，双击根目录的 `NetBurrow.exe`。不要从压缩包里单独运行 EXE，也不要混用不同包的组件。解压后应有以下文件：

```text
NetBurrow.exe
runtime/
  netburrow-injector.exe
  netburrow_hook.dll
README.txt
```

确认“设置”中的游戏路径，再在首页选“原版联机”。开源许可见“设置 → 关于 → 开源许可”。

**Mac** 用 Finder 解压 `NetBurrow-0.5.0-macos-arm64.zip`，在 macOS 中打开 `NetBurrow.app`，不要在容器里运行它。先选好运行 Windows Steam 的 CrossOver 容器和游戏，随后按下表选入口。该包仅有本地临时签名，未经公证。

| 入口 | 需要向谁取得什么 | 传输方式 |
| --- | --- | --- |
| 在线组队 → 可信入口 | 管理员提供的 `steam-server.txt`、UTF-8 JSON 或 `nbt1:` 配置，另需已授权的 `NB1-` 组码 | 先使用 TLS 中继；双方允许后逐对尝试直连 |
| 在线组队 → 原有服务器 | 原版中继地址、已授权的 `NB1-` 组码 | 兼容旧版 TCP/UDP，不支持智能直连，旧段未加密 |
| 仅局域网 | 新建房间或取得房内成员的 `nbp1:` 临时邀请 | 物理或虚拟局域网内逐对直连，不使用 NetBurrow 公网服务 |

### 在线组队

1. 管理员先按[服务器交接说明](docs/server-ai-handoff.md)启用新版原版 TLS 入口。玩家点“导入配置”选择管理员生成的 `steam-server.txt` 或 UTF-8 JSON 文件；也可以复制 `nbt1:` 开头的完整一行，点“粘贴配置”。通过可信渠道核对地址、服务名、证书指纹和外部 STUN 列表，确认后再填组码。若使用独立 CA，还要核对固定的服务证书指纹。查看已导入的“信任来源”可重新核对；断开后可再次导入替换。换证后请向管理员索取新配置，不要改走明文绕过错误。
2. 只有旧服务时，明确选“原有服务器”，填写 `主机名或IP:端口`（旧端默认 `24872`，TCP 和 UDP 共用）和组码。旧配置不代表已经允许直连。同一台新版 Relay 可以让新旧入口的玩家同组，但涉及旧端的那一对只用兼容中继，不能获得新版逐对确认。
3. 可信入口默认“仅用中继”。要尝试直连，先看“直连范围”（默认所有合适网卡，可收紧至指定地址），再选“智能直连”并确认。授权按服务身份、组和范围保存，换组不继承。只有双方同意且服务器许可有效才交换必要地址。没有配置 STUN 时公网穿透受限；STUN 不通不必退出，同网路径与中继仍可用。
4. 点“启用联机”。确认入组后从 Steam 启动游戏。先看“本机已接入”，再看朋友的游戏通路是否就绪，最后在原版游戏大厅邀请或加入。工具组不代替游戏大厅。

“生成组码”只创建本机随机值。新组码须先由管理员加入白名单，不能靠发码人替别人同意直连。组码是入组凭据，不验证 Steam 好友身份。旧端可能经明文使用同一组码。仅中继不向队友交换直连地址，但服务器能看到连接来源及转发内容；TLS 保护客户端至服务器，不提供中继端到端保密。智能直连允许同组且获准的工具成员看到你的网络地址，配置的 STUN 服务也能看到请求来源。可随时切回仅中继；已披露的地址无法收回。若中继此时也不可用，该路径会中断，不会擅自恢复直连。

### 仅局域网

1. 全员使用支持 `nbp1:` 邀请的新版。创建者选“仅局域网 → 新建”，在下拉框选物理网卡或已连接的第三方虚拟网卡，点“创建本地房间”并确认将向房内成员提供的地址。
2. 本地入口就绪后，点“复制临时邀请”，私下发给朋友。朋友选“仅局域网 → 加入”，粘贴邀请，选择相同网络且协议族匹配的网卡地址，核对入口后加入。不填服务器地址、公开配置或在线组码。
3. 各人检查自己与朋友的路径。出现“等待游戏”后从 Steam 启动游戏；双方游戏接入就绪后，照常在原版大厅邀请。能看到两位朋友不代表他们彼此能通。缺一条路径时请该对核对网卡及路由，其他成员不会替他们转发。
4. 邀请有效期 30 分钟。过期、换新或邀请人离开后，向任一仍在房内的成员索取新邀请。已相互确认的其他成员可继续直连；这不保证游戏能迁移房主。要用中继需明确退出本地房，另建或加入在线组。

请选择能直接到达对方的私网地址：IPv4 私网、共享地址段（100.64/10）、链路本地地址或 IPv6 ULA。不把能路由公网地址的 VPN 当成本地房通行证。选错接口需要退出再选；短断保留原成员，离开通知未到时席位最多保留 120 秒，不会为了新邀请挤掉暂时断线的成员。

网卡暂时离线或电脑唤醒时，旧邀请失效。工具保留本机游戏接入，等待原接口、地址、端口和路由恢复，不会改用其他网卡。失联超过 120 秒后不再持续拨旧地址；若没有新的路由恢复通知或在房成员重新介绍，请索取新邀请。网络确实换了时，退出后重新选择网卡并加入；已接入的游戏要重开。

仅局域网不调用公网 Relay 或 STUN，但 Steam 仍可能需要联网，虚拟网卡背后的第三方网络也可能使用转发。仅局域网期间会推迟尚未发出的自动更新检查和 Windows 自动闪退监视组件的首次下载，不撤销此前已提交的请求。直连需要系统支持网卡和路由约束，例如 [Windows 的 IP_IFLIST 与 IP_ADD_IFLIST](https://learn.microsoft.com/en-us/windows/win32/winsock/ipproto-ip-socket-options)（Windows 10 1803 起）。无法落实约束时停用相关路径；仅局域网不会静默改连公网。

## LAN 扩展：开始使用

LAN 模式只需要房主运行 NetBurrow；朋友在游戏里填写房主提供的公网 IP 和端口即可加入，无需安装或运行 NetBurrow，也不需要工具组码。兼容设计基于 [Isaac LAN v0.7.0](https://github.com/BMingSY/isaac-lan/tree/1ad729ad5b93efe510c91b26fa3a97ae2eaf0f35) 与 Windows 忏悔＋ `v1.9.7.17.J460`，全员需自行安装相同游戏与扩展版本。NetBurrow 不安装扩展，也不改变游戏的启动或授权要求。

1. 房主首次使用时选择“LAN 扩展”，导入管理员提供的服务器配置或 `nbl1:` 授权邀请。以后沿用保存的设置。
2. 房主点击“开启转发”，在游戏“局域网联机”菜单按工具中的游戏端口创建房间；也可先在游戏里开房再开启转发。
3. 将工具显示的公网 IP 和端口发给朋友。朋友只在游戏中填写这两项并加入房间。IP 和端口分别填写，不拼成 `IP:端口` 粘贴到游戏的 IP 框。

一个服务器的公网游戏端口同时供一间房使用，最多转发三个客机来源。房主的本地游戏端口与对外公布的端口可以不同；房主按游戏的实际端口设置，朋友始终填写工具公布的公网端口。结束时点击“停止转发”。

管理员需按[部署说明](docs/server-ai-handoff.md#启用-lan-扩展)配置房主用的加密通道（建议 UDP `24873`）和朋友直连的普通游戏入口（建议 UDP `29506`）。授权邀请只交给房主；朋友的普通 UDP 流量不携带工具凭据，能否加入由游戏决定。房主至服务器使用 QUIC/TLS，朋友至服务器使用游戏原生 UDP。

“检测到游戏占用端口”只表示发现 UDP 绑定；“转发通道就绪”只表示工具转发资源准备完成；“已观察到双向数据”也可能只是握手或拒绝回复。是否开房、加入和进入对局，以游戏画面为准。

房主可以在“日志与诊断 → 连接检查”逐一查看匿名来源。若来源 1 有双向数据，来源 2 只有转给本机游戏的数据，先核对房间和本地游戏端口，再请没进来的朋友核对地址和端口。这里统计的是最近 3 秒的映射活动，不能用来源序号识别玩家，也不能据此推断客机延迟。

连接失效后最多自动尝试 3 次、总窗口 30 秒，凭仅存内存的恢复凭据保留身份与角色，并尽量保持两端 UDP 端点。恢复只提示“通道已恢复”，不保证游戏无感续局；游戏仍掉线时使用扩展的“重连游戏”，提示原玩家仍在线时稍后重试。主动断开、恢复窗口过期、工具退出或 Relay 重启后不能保证恢复原席位。LAN 没有 TCP 回退，UDP 不可用时会明确失败。

同一游戏进程本次已被原版联机注入 Hook 时，切换到 LAN 前需完全退出游戏。LAN 内断开不会关闭游戏，也不要求为了卸载 LAN 组件而重启游戏。安装客户端更新前仍需完全退出游戏。

## 使用时要知道

- 游戏已经打开时，可开启“接入已运行的游戏（实验性）”。这个选项默认关闭，只能在尚未联机的主菜单使用；接入失败后要重开游戏。
- 关闭窗口默认会退出并断开。想让工具继续运行，在设置中选择“最小化并保持连接”。
- 切线不用重开游戏。已接入游戏时，主动断开或换工具房会结束原接入，需从 Steam 重开；仅在工具房等待游戏时不用重开。
- 控制连接中断后，只有未到期短授权允许的既有直连可短时保留。旧版约 120 秒的会话恢复窗口不是直连授权；恢复成功也不能保证对局继续。重入组或重新绑定游戏时，旧的未确认消息不交给新实例。
- “设置 → 原有服务器”的 TCP / UDP 偏好只影响旧中继，可靠消息仍用 TCP。可信入口的中继使用 TLS。玩家对可各自选择不同路径，甚至发送与接收方向也不同。单机最多看到四人中的三对，不据此推断其余三对。
- “日志与诊断 → 联机质量”区分服务器心跳、逐对同路往返、发送选路及实际接收。低延迟不一定更稳，持续抖动和积压也影响切换。可靠消息的接纳回执表示对端工具交付队列已接纳，不代表游戏已读取或世界同步。旧端 TCP 探测不能代表游戏通路，超时或缺号也不能换算成 UDP 丢包率。

## Windows 更新与换目录

标准包默认在启动后检查更新，也可在“设置 → 关于”手动检查或关闭自动检查。下载不会断开联机。保存编辑、完全退出游戏后，点击“重启并更新”。安装准备就绪后，工具会自动断开联机并重启。程序只更新你确认时正在运行的那一份。

设置、日志和诊断保存在当前用户的 `%LOCALAPPDATA%\NetBurrow`。同一账号重新解压到别处仍用同一份数据，删除程序文件夹不会删除这些数据。已有客户端在托盘运行时，再打开另一份只会唤回正在运行的窗口。要换版本，先退出原来的客户端。移动程序后，如需“登录时启动”，请在新位置重新指定。

如果程序目录只读、组件缺失或更新后无法启动，请退出工具和游戏，从[发行页](https://github.com/stmluyuer/NetBurrow/releases)下载完整 ZIP，解压到新文件夹，再打开根目录的 `NetBurrow.exe`。无需复制设置，也不要运行 `runtime\update` 里的临时文件。服务器更新由管理员在当前对局结束后处理，步骤见[部署说明](docs/server-ai-handoff.md)。

## 遇到问题

- **连不上或看不到朋友：** 展开成员区的“少了朋友？”。在线先核对服务器、完整组码和授权；本地先核对网卡、入口和邀请有效期。已入组但未接入时核对 Steam 账号及实际启动的游戏。没收到成员状态时先检查网络，不要把超时当成版本不兼容。
- **都已接入却无法邀请：** 核对游戏版本和游戏内 Crossplay 设置。固定同一批 Steam 好友、版本和服务器，对照开关两种设置下的实际对局、成员来包与游戏取包。工具不会读取或替你更改该开关，不能凭进房或心跳判断转发是否生效。
- **画面卡住但连接还在：** 先在“日志与诊断”点击“记录卡住现场”，让受影响的朋友也记下同一时段。报告开头有时间、近期观察和下一步。例如来包仍增长、游戏没取走且排队增加时，先检查本机游戏是否暂停或卡住。趋势保留最近约一分钟，切线不清空整个现场，缺样不等于零。
- **需要反馈问题：** 点击“导出诊断”生成简要报告，或用“一键打包日志”整理日志和最近一次完整崩溃记录。文件保存在 `%LOCALAPPDATA%\NetBurrow\diagnostics`，不会自动上传；请附上发生时间、操作步骤和“设置 → 关于 → 复制版本信息”中的版本、平台和构建号，不要发送设置、偏好文件、组码、临时邀请或完整排障转储给不可信对象。
- **偶发闪退：** 可开启默认关闭的“自动记录闪退”，按提示确认微软 ProcDump 许可。完整转储可能占用数 GB 并含个人信息，只分享给可信的排查人员。详见[闪退采集说明](docs/crash-capture.md)。

普通日志位于 `%LOCALAPPDATA%\NetBurrow\logs`。原版设置和在线最近记录使用 `settings.json`，可信记录带 `tls://` 标记，不能当明文地址使用。公开信任与直连偏好另存为 `steam-routes-v1.json`，不另存组码或本地邀请。偏好不可读时默认不公开地址，保存失败时请在下次启动核对选择。LAN 扩展使用独立的 `lan-settings.json`，文件损坏时不覆盖原版设置。临时身份与恢复凭据不持久化。

<details>
<summary>开发者：构建、测试与打包</summary>

## 开发者构建与测试

Windows 构建需要 Rust MSVC 工具链，以及 Visual Studio Build Tools 的“使用 C++ 的桌面开发”（含 x86/x64 工具和 Windows SDK）。Rust 需支持 2024 edition，并满足锁定依赖的要求。首次构建需要联网下载依赖。

在仓库根目录的 PowerShell 中执行：

```powershell
rustup update stable
rustup default stable
rustup target add x86_64-pc-windows-msvc i686-pc-windows-msvc
cargo fetch --locked
cargo build --locked --target i686-pc-windows-msvc -p netburrow-injector -p netburrow-hook
cargo build --locked --target x86_64-pc-windows-msvc -p netburrow-app
$x86 = '.local\target\i686-pc-windows-msvc\debug'
$runtime = '.local\target\x86_64-pc-windows-msvc\debug\runtime'
New-Item -ItemType Directory -Force -Path $runtime | Out-Null
Copy-Item -LiteralPath "$x86\netburrow-injector.exe", "$x86\netburrow_hook.dll" -Destination $runtime
```

开发构建不需要设置下文的打包变量。每次修改 x86 组件后，把重新编译的两件复制到主程序旁的 `runtime`。开发构建不能安装标准版更新。

按改动选择相关检查：

```powershell
cargo test --locked -p netburrow-protocol -p netburrow-relay -p netburrow-core -p netburrow-app
cargo test --locked -p netburrow-hook
# Windows x86 注入、Hook 与 IPC 检查，使用模拟游戏进程
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-native.ps1
```

实现和测试范围见[架构说明](docs/architecture.md)。

## 开发者打包

右键运行根目录的 `打包客户端.ps1`，或执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\打包客户端.ps1
# 同时生成客户端包和 Relay 源码包
powershell -ExecutionPolicy Bypass -File .\scripts\package.ps1
```

产物在 `.local\dist`。默认将版本末位加 1；可用 `-Version` 指定版本。同版本返工时给 `scripts\package.ps1` 传入 `-KeepVersion -BuildTag <新的八位小写十六进制数>`，将包、更新目录和构建记录放在独立构建号目录；Mac 用相同的 `--build-tag`。不指定批次只用 `-KeepVersion` 会覆盖同版本产物。已经分发的包有变化时应使用新版本。工具链和依赖缓存齐全时，`scripts\package.ps1` 可加 `-Offline`。`-SkipBuild` 只复用布局、平台和变体、版本、构建号、三件运行文件的摘要及内置公钥都匹配的构建记录。

打包脚本输出的 `Build` 由 Git 基线短号（无仓库时为 `local`）和一次构建编号组成，便于区分同版本的试用包，并不表示源码已提交。试用包旁的同名 `.build.txt` 记录 ZIP 文件名、构建号、字节数和 SHA-256；请一起保留，应用启动前就退出时也能据此认包。该记录不参与正式更新。直接开发构建默认显示 `dev`。

脚本先构建 x86 注入器和 Hook，再把两者的 SHA-256 和字节数分别通过 `NETBURROW_INJECTOR_SHA256`、`NETBURROW_HOOK_SHA256`、`NETBURROW_INJECTOR_SIZE`、`NETBURROW_HOOK_SIZE` 传入 x64 主程序构建。`NETBURROW_WINDOWS_CHANNEL` 由脚本设为 `win-x64`（标准包）或 `special`（`-PackageLabel` 或 `-CrossOver` 试用包）。特别版不安装标准更新。脚本只生成本地产物，不发布到网络。

打包需要根目录的 `LICENSE` 和 `THIRD_PARTY_LICENSES.txt`：客户端构建时把两者压缩内置到 `NetBurrow.exe`（“关于”页可查看）。客户端 ZIP 只包含前述四个文件，Relay 源码包仍附带这两个许可文件。

<details>
<summary>发布客户端更新</summary>

Windows 正式更新和[手动下载](https://github.com/stmluyuer/NetBurrow/releases)使用同一份 ZIP。客户端先用 Ed25519 验证 `releases.win-x64.json` 原始字节的签名，再核对 ZIP 的 SHA-256 和大小。公钥为仓库中的 `crates/netburrow-app/assets/update-public-key.bin`；私钥是 32 字节随机种子，默认只存于 Git 忽略的 `.local/keys/update-signing.key`，也可用 `-SigningKeyPath` 或 `NETBURROW_UPDATE_SIGNING_KEY` 指定外部私钥文件。私钥必须另行安全备份，不要提交、上传到 Release 或放进客户端包。

当前发行公钥已经固定。接手构建时从维护者取得匹配的私钥，不要重新生成；首次建立独立发行项目且尚未发布时，才执行下面的密钥初始化命令。工具用 `create_new` 创建文件，已有公钥或私钥时会拒绝覆盖：

```powershell
cargo run --locked --target x86_64-pc-windows-msvc -p netburrow-app --bin sign-update -- keygen .local\keys\update-signing.key crates\netburrow-app\assets\update-public-key.bin
```

独立发行项目还须更改客户端更新地址和可信公钥。发布过的私钥一旦丢失，不能通过替换清单或公钥让旧客户端信任新密钥，需要另行设计迁移。

准备非空的 UTF-8 更新说明（最多 12000 个字符），执行：

```powershell
.\打包客户端.ps1 -ReleaseNotesPath .\更新说明.txt
```

脚本在变更版本及替换发行文件前检查签名材料，缺私钥或私钥不匹配时停止。未传入更新说明时，只生成本地客户端 ZIP 和构建收据，不生成正式更新清单和签名。

在本仓库创建 `v<版本>` 的 Draft Release，标签指向实际构建的源码提交。Windows 上传以下三个附件，核对标签、清单和程序版本后再发布并标记 Latest，注明对应的源码提交：

- `NetBurrow-<版本>-win-x64.zip`：完整免安装包。
- 产物目录下 `updates\<版本>\releases.win-x64.json`：记录 `platform`、`version`、`notes`、`filename`、`size` 和 `sha256` 的 UTF-8 清单。
- 同目录的 `releases.win-x64.json.sig`：64 字节二进制签名。

签名后不要修改清单或重新压缩 ZIP。不要把特别版或测试包设为最新正式版。若需要同步更新 Relay，须在更新说明中写明；客户端不会代替管理员更新 Relay，也不自动判断 Relay 协议兼容性。更新清单签名用于客户端校验更新来源，不是 Windows 代码签名证书。

双平台发布使用本仓库 Actions 中的 [release-client.yml](.github/workflows/release-client.yml)。仓库 Secret `NETBURROW_UPDATE_SIGNING_KEY_BASE64` 应为上述同一份 32 字节私钥的 Base64 编码；不要重新生成密钥。普通 main 版本提交只验证 Windows，不公开 Release。手动运行时，先在 macOS 15、26 上启动同一份 Apple 芯片版，再打包 Windows，验证两个平台的更新签名、版本和包哈希。勾选 `publish` 才会把 Windows 三个附件与 Mac ZIP、`releases.macos-arm64.json` 及其 `.sig` 共六个附件一起发布；缺少签名密钥时不允许发布，已发布附件不会被覆盖。

</details>

</details>

## 许可与参考

NetBurrow 自有代码采用 [MIT 许可证](LICENSE)。游戏接入策略参考 [TractorBeam](https://github.com/mcthesw/TractorBeam/tree/ea0393f5665dd1e0775d9dc1d0c987304461191c)，来源与许可边界见[架构说明](docs/architecture.md#实现来源与许可)。第三方依赖、字体和资产保留各自许可，见[第三方许可材料](THIRD_PARTY_LICENSES.txt)，再分发时请一并保留。

更新依赖后，可用 Python 3.11+ 运行 `python scripts/generate-third-party-licenses.py` 更新许可清单（需已有 Cargo 源码缓存及网络）。清单覆盖全部锁定依赖。Mac 目标用到的 `dispatch 0.2.0` 和 `hexf-parse 0.2.1` 没有单独的上游许可文件，清单保留了原声明和作者，并附带对应 SPDX 标准条款。`dispatch` 未提供上游版权行，生成器仍会为此报告非零退出码。
