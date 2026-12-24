<img src="crates/netburrow-app/assets/netburrow.png" alt="NetBurrow 图标" width="88" height="88" align="right">

# NetBurrow

给《以撒的结合：忏悔+》用的联机工具，通过 Relay 服务器中转游戏数据。支持原版 Steam 联机接入，以及配合 Isaac LAN 扩展使用的 LAN 模式。

以下下载和更新步骤面向 Windows。[Apple 芯片 Mac 试用说明与构建](docs/macos.md)对应单独的 `macos-arm64.zip`，不使用 Windows 安装包。Mac 真机接入和跨平台实战尚待确认。

[下载客户端](https://github.com/stmluyuer/NetBurrow/releases/latest) · [更新日志](CHANGELOG.md) · [问题反馈](https://github.com/stmluyuer/NetBurrow/issues) · [部署服务器](docs/server-ai-handoff.md) · [项目架构](docs/architecture.md)

## 界面预览

| 首页 | 通用设置 |
| --- | --- |
| <img src="docs/images/home-v0.2.6.png" alt="NetBurrow 首页：启用联机、联机组与成员列表" width="350"> | <img src="docs/images/settings-v0.2.6.png" alt="NetBurrow 通用设置：外观、语言、启动和窗口行为" width="350"> |

截图来自 v0.2.6 的实际界面。首页为首次配置状态，尚未连接服务器。

## 原版联机：开始使用

需要 **64 位 Windows** 和 **32 位 `isaac-ng.exe`**。同一局的朋友都要开启 NetBurrow，使用相同的服务器地址和完整组码。

1. 向管理员取得 Relay 地址和已授权的组码。自建服务器请先看[部署说明](docs/server-ai-handoff.md)；地址格式为 `主机名或IP:端口`，默认端口是 `24872`，TCP 和 UDP 共用该端口。
2. 下载并完整解压 `NetBurrow-<版本>-win-x64.zip` 到可写的新文件夹，保留完整目录结构。`current` 目录中的 `NetBurrow.exe`、`netburrow-injector.exe`、`netburrow_hook.dll` 必须来自同一版本，根目录的更新程序也需要保留。开源许可原文内置在程序中，可在“设置 → 关于 → 开源许可”查看。
3. 打开解压后根目录的 `NetBurrow.exe`，填写服务器地址和组码，确认游戏路径指向实际的 `isaac-ng.exe`。传输方式先用默认的 TCP。
4. 点击“启用联机”，出现“等待游戏”后，从 Steam 启动游戏。“本机已接入”只表示自己的游戏已接入；等成员列表里各位朋友也接入后，再在游戏中邀请。

“生成组码”只在本机创建一串新值，不会自动在服务器开组。新组码须由管理员加入服务器白名单，并在没有对局时重启 Relay 后才能使用。组码相当于入组凭据，请只私下分享给同组朋友；它不验证 Steam 账号，原版联机的 Relay 通信没有 TLS 加密。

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

同一游戏进程本次已被原版联机注入 Hook 时，切换到 LAN 前需完全退出游戏。LAN 内断开不会关闭游戏，也不要求为了卸载 LAN 组件而重启游戏。更新程序仍要求完全退出游戏。

## 使用时要知道

- 游戏已经打开时，可开启“接入已运行的游戏（实验性）”。这个选项默认关闭，只能在尚未联机的主菜单使用；接入失败后要重开游戏。
- 关闭窗口默认会退出并断开。想让工具继续运行，在设置中选择“最小化并保持连接”。
- 原版联机断线时先等工具恢复。支持会话恢复的 Relay 最长会尝试约 120 秒；恢复后游戏仍卡住、恢复失败、主动断开或工具异常退出时，都需要完全退出游戏再重新连接。
- 原版联机中，双方客户端和 Relay 都支持 UDP 时，可以选择“UDP 优先”，可靠消息仍走 TCP。
- 成员列表显示各人到 Relay 的往返延迟。“日志与诊断 → 联机质量”另外展示经 Relay 到好友客户端的 TCP 探测结果，以及本机每秒转发的游戏包数。探测不经过游戏，超时或窗口缺号不等于 UDP 丢包率。

默认启动后自动检查更新，也可在“设置 → 关于”手动检查或关闭自动检查。发现新版后可在程序内下载并查看进度；下载完成后，由你确认安装并重启。安装前需要断开联机并完全退出游戏，工具会再次确认安全状态，避免覆盖仍在使用的接入组件；下载或校验失败时可重试，也可前往发布页手动下载。

已经使用旧版三文件 ZIP 的用户，需要先手动下载一次新版便携包，退出游戏和工具后完整解压到新文件夹，不要直接覆盖旧目录。以后保留整个便携目录即可使用应用内更新。设置继续保存在本机原位置，首次迁移及后续更新都会保留。服务器更新由管理员在当前对局结束后处理，步骤见[部署说明](docs/server-ai-handoff.md)。

## 遇到问题

- **连不上或看不到朋友：** 展开成员区的“少了朋友？”。名单里缺人，先核对服务器、完整组码和授权；已入组但未接入，核对 Steam 账号及实际启动的游戏。仅提示没收到成员状态时，先检查网络，不要把超时当成版本不兼容。
- **都已接入却无法邀请：** 核对游戏版本和游戏内 Crossplay 设置。固定同一批 Steam 好友、版本和服务器，对照开关两种设置下的实际对局、成员来包与游戏取包。工具不会读取或替你更改该开关，不能凭进房或心跳判断转发是否生效。
- **画面卡住但连接还在：** 先在“日志与诊断”点击“记录卡住现场”，让受影响的朋友也记下同一时段。报告开头有时间、近期观察和下一步。例如来包仍增长、游戏没取走且排队增加时，先检查本机游戏是否暂停或卡住。原版曲线只保留最近约一分钟，换局或重连后重新记录；缺样不等于零。
- **需要反馈问题：** 点击“导出诊断”生成简要报告，或用“一键打包日志”整理日志和最近一次完整崩溃记录。文件保存在 `%LOCALAPPDATA%\NetBurrow\diagnostics`，不会自动上传；请附上发生时间、操作步骤和“设置 → 关于 → 复制版本信息”中的版本、平台和构建号，不要发送 `settings.json`、`lan-settings.json` 或 LAN 邀请。
- **偶发闪退：** 可开启默认关闭的“自动记录闪退”，按提示确认微软 ProcDump 许可。完整转储可能占用数 GB 并含个人信息，只分享给可信的排查人员。详见[闪退采集说明](docs/crash-capture.md)。

普通日志位于 `%LOCALAPPDATA%\NetBurrow\logs`，原版设置位于 `%LOCALAPPDATA%\NetBurrow\settings.json`，LAN 设置独立保存在同目录的 `lan-settings.json`。LAN 文件损坏时保留原文件并停用其配置，不覆盖原版设置。身份与恢复凭据不持久化。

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
cargo build --locked --target x86_64-pc-windows-msvc -p netburrow-app
cargo build --locked --target i686-pc-windows-msvc -p netburrow-injector -p netburrow-hook
```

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

产物在 `.local\dist`。默认将版本末位加 1；可用 `-Version` 指定版本，重复打包或失败后重试用 `-KeepVersion`。保留版本会覆盖同版本产物，已经分发的包有变化时应使用新版本。工具链和依赖缓存齐全时，`scripts\package.ps1` 可加 `-Offline`。`-SkipBuild` 只复用版本、文件哈希、Velopack 版本及内置公钥都匹配的构建记录；旧版构建记录需要先用 `-KeepVersion` 重新构建。

打包脚本输出的 `Build` 由 Git 基线短号（无仓库时为 `local`）和一次构建编号组成，便于区分同版本的试用包，并不表示源码已提交。试用包旁的同名 `.build.txt` 记录 ZIP 文件名、构建号、字节数和 SHA-256；请一起保留，应用启动前就退出时也能据此认包。该记录不参与正式更新。直接开发构建默认显示 `dev`。

打包使用固定版本的 Velopack CLI `1.2.161`，脚本优先读取 `.local\tools\velopack\vpk.exe`，也可使用 PATH 中同版本的 `vpk.exe`。缺少时先安装 .NET SDK，然后执行一次 `dotnet tool install vpk --version 1.2.161 --tool-path .local\tools\velopack`。脚本不会安装或下载工具，也不会发布到网络。Velopack 使用 `NetBurrow` 包标识、`win` 通道、`win-x64` 目标，生成完整更新包和支持应用内更新的便携 ZIP；当前不生成增量包或安装程序。

打包需要根目录的 `LICENSE` 和 `THIRD_PARTY_LICENSES.txt`：客户端构建时把两者压缩内置到 `NetBurrow.exe`（“关于”页可查看），客户端 ZIP 包含运行文件和 Velopack 更新组件；Relay 源码包仍附带这两个许可文件。

<details>
<summary>发布客户端更新</summary>

从 0.2.6 起，源码、[客户端下载](https://github.com/stmluyuer/NetBurrow/releases)和问题反馈统一在本仓库，客户端也从本仓库检查更新。正式更新以 Ed25519 签名验证 `releases.win.json` 原始字节，再核对全量包的 SHA-256 和大小。公钥为仓库中的 `crates/netburrow-app/assets/update-public-key.bin`；私钥是 32 字节随机种子，默认只存于 Git 忽略的 `.local/keys/update-signing.key`，也可用 `-SigningKeyPath` 或 `NETBURROW_UPDATE_SIGNING_KEY` 指定外部私钥文件。私钥必须另行安全备份，不要提交、上传到 Release 或放进客户端包。

当前发行公钥已经固定。接手构建时从维护者取得匹配的私钥，不要重新生成；首次建立独立发行项目且尚未发布时，才执行下面的密钥初始化命令。工具用 `create_new` 创建文件，已有公钥或私钥时会拒绝覆盖：

```powershell
cargo run --locked --target x86_64-pc-windows-msvc -p netburrow-app --bin sign-update -- keygen .local\keys\update-signing.key crates\netburrow-app\assets\update-public-key.bin
```

独立发行项目还须更改客户端更新地址和可信公钥。发布过的私钥一旦丢失，不能通过替换清单或公钥让旧客户端信任新密钥，需要另行设计迁移。

准备非空的 UTF-8 更新说明（最多 12000 个字符），执行：

```powershell
.\打包客户端.ps1 -ReleaseNotesPath .\更新说明.txt
```

脚本在变更版本及替换发行文件前检查签名材料，缺私钥或私钥不匹配时停止。未传入更新说明时，仍可生成本地便携包用于验收，但不会签名或生成正式发布所需的 `latest.json`。

在本仓库创建 `v<版本>` 的 Draft Release，标签指向实际构建的源码提交，按脚本提示上传以下五个附件，核对标签、清单和程序版本后再发布并标记 Latest，注明对应的源码提交：

- `NetBurrow-<版本>-win-x64.zip`：保留旧客户端认识的下载名称，内容是新的便携目录。
- `.local\dist\updates\<版本>` 中唯一的 `*-full.nupkg`：应用内更新使用的全量包。
- 同目录的 `releases.win.json` 和 `releases.win.json.sig`：原始清单与 64 字节二进制签名。
- 同目录的 `latest.json`：继续仅包含 `version` / `notes`，供旧版客户端检查更新和读取说明。

不要编辑签名后的 `releases.win.json`，不要把特别版或测试包设为最新正式版。发布后，确认未登录也能下载全部五个附件，再用旧客户端检查和新版便携客户端验证更新。若需要同步更新 Relay，须在更新说明中写明；客户端不会代替管理员更新 Relay，也不自动判断 Relay 协议兼容性。更新清单签名用于客户端校验更新来源，不是 Windows 代码签名证书。

双平台发布使用本仓库 Actions 中的 [release-client.yml](.github/workflows/release-client.yml)。仓库 Secret NETBURROW_UPDATE_SIGNING_KEY_BASE64 应为上述同一份 32 字节私钥的 Base64 编码；不要重新生成密钥。普通 main 版本提交只验证 Windows，不公开 Release。手动运行时，先在 macOS 15、26 上启动同一份 Apple 芯片版，再打包 Windows（vpk 1.2.161），验证两个平台的更新签名、版本和包哈希。勾选 publish 才会把 Windows 五个附件与 Mac ZIP、`releases.macos-arm64.json` 及其 `.sig` 一起发布；缺少签名密钥时不允许发布，已发布附件不会被覆盖。

**旧版升级过渡：** [NetBurrow-Releases](https://github.com/stmluyuer/NetBurrow-Releases) 保留历史版本及 0.2.6 的 ZIP 和更新清单。0.2.5 及更早版本先升级到 0.2.6，再从本仓库手动下载支持应用内更新的新便携包；旧仓库不再承担后续正式版本发布。历史迁移标签只用于保留下载入口，不代表原包的准确构建源码，详见对应发行说明。

</details>

</details>

## 许可与参考

NetBurrow 自有代码采用 [MIT 许可证](LICENSE)。游戏接入策略参考 [TractorBeam](https://github.com/mcthesw/TractorBeam/tree/ea0393f5665dd1e0775d9dc1d0c987304461191c)，来源与许可边界见[架构说明](docs/architecture.md#实现来源与许可)。第三方依赖、字体和资产保留各自许可，见[第三方许可材料](THIRD_PARTY_LICENSES.txt)，再分发时请一并保留。

更新依赖后，可用 Python 3.11+ 运行 `python scripts/generate-third-party-licenses.py` 更新许可清单（需已有 Cargo 源码缓存及网络）。清单覆盖全部锁定依赖。Mac 目标用到的 `dispatch 0.2.0` 和 `hexf-parse 0.2.1` 没有单独的上游许可文件，清单保留了原声明和作者，并附带对应 SPDX 标准条款。`dispatch` 未提供上游版权行，生成器仍会为此报告非零退出码。
