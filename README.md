<img src="crates/netburrow-app/assets/netburrow.png" alt="NetBurrow 图标" width="88" height="88" align="right">

# NetBurrow

给《以撒的结合：忏悔+》用的 Windows 联机工具，通过 Relay 服务器中转游戏数据。

[下载客户端](https://github.com/stmluyuer/NetBurrow/releases/latest) · [更新日志](CHANGELOG.md) · [问题反馈](https://github.com/stmluyuer/NetBurrow/issues) · [部署服务器](docs/server-ai-handoff.md) · [项目架构](docs/architecture.md)

## 界面预览

| 首页 | 通用设置 |
| --- | --- |
| <img src="docs/images/home-v0.2.6.png" alt="NetBurrow 首页：启用联机、联机组与成员列表" width="350"> | <img src="docs/images/settings-v0.2.6.png" alt="NetBurrow 通用设置：外观、语言、启动和窗口行为" width="350"> |

截图来自 v0.2.6 的实际界面。首页为首次配置状态，尚未连接服务器。

## 开始使用

需要 **64 位 Windows** 和 **32 位 `isaac-ng.exe`**。同一局的朋友都要开启 NetBurrow，使用相同的服务器地址和完整组码。

1. 向管理员取得 Relay 地址和已授权的组码。自建服务器请先看[部署说明](docs/server-ai-handoff.md)；地址格式为 `主机名或IP:端口`，默认端口是 `24872`，TCP 和 UDP 共用该端口。
2. 下载并完整解压 `NetBurrow-<版本>-win-x64.zip` 到可写的新文件夹，保留完整目录结构。`current` 目录中的 `NetBurrow.exe`、`netburrow-injector.exe`、`netburrow_hook.dll` 必须来自同一版本，根目录的更新程序也需要保留。开源许可原文内置在程序中，可在“设置 → 关于 → 开源许可”查看。
3. 打开解压后根目录的 `NetBurrow.exe`，填写服务器地址和组码，确认游戏路径指向实际的 `isaac-ng.exe`。传输方式先用默认的 TCP。
4. 点击“启用联机”，出现“等待游戏”后，从 Steam 启动游戏，邀请朋友并开局。

“新建组”只会在本机生成组码。新组码须由管理员加入服务器白名单，并在没有对局时重启 Relay 后才能使用。组码相当于入组凭据，请只私下分享给同组朋友；它不验证 Steam 账号，Relay 通信也没有 TLS 加密。

## 使用时要知道

- 游戏已经打开时，可开启“接入已运行的游戏（实验性）”。这个选项默认关闭，只能在尚未联机的主菜单使用；接入失败后要重开游戏。
- 关闭窗口默认会退出并断开。想让工具继续运行，在设置中选择“最小化并保持连接”。
- 断线时先等工具恢复。支持会话恢复的 Relay 最长会尝试约 120 秒；恢复后游戏仍卡住、恢复失败、主动断开或工具异常退出时，都需要完全退出游戏再重新连接。
- 双方客户端和 Relay 都支持 UDP 时，可以选择“UDP 优先”，可靠消息仍走 TCP。
- 成员列表显示各人到 Relay 的往返延迟。

默认启动后自动检查更新，也可在“设置 → 关于”手动检查或关闭自动检查。发现新版后可在程序内下载并查看进度；下载完成后，由你确认安装并重启。安装前需要断开联机并完全退出游戏，工具会再次确认安全状态，避免覆盖仍在使用的接入组件；下载或校验失败时可重试，也可前往发布页手动下载。

已经使用旧版三文件 ZIP 的用户，需要先手动下载一次新版便携包，退出游戏和工具后完整解压到新文件夹，不要直接覆盖旧目录。以后保留整个便携目录即可使用应用内更新。设置继续保存在本机原位置，首次迁移及后续更新都会保留。服务器更新由管理员在当前对局结束后处理，步骤见[部署说明](docs/server-ai-handoff.md)。

## 遇到问题

- **连不上或看不到朋友：** 按界面提示处理，先核对服务器地址、完整组码及管理员授权。接入游戏失败时，检查路径和工具文件，重开游戏后再试。
- **画面卡住但连接还在：** 在“日志与诊断”点击“记录卡住现场”，并记下其他玩家是否也卡住。
- **需要反馈问题：** 点击“导出诊断”生成简要报告，或用“导出日志包”整理日志和最近一次完整崩溃记录。文件保存在 `%LOCALAPPDATA%\NetBurrow\diagnostics`，不会自动上传；请附上发生时间、操作步骤和工具版本，不要发送 `settings.json`。
- **偶发闪退：** 可开启默认关闭的“自动记录闪退”，按提示确认微软 ProcDump 许可。完整转储可能占用数 GB 并含个人信息，只分享给可信的排查人员。详见[闪退采集说明](docs/crash-capture.md)。

普通日志位于 `%LOCALAPPDATA%\NetBurrow\logs`，设置位于 `%LOCALAPPDATA%\NetBurrow\settings.json`。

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

也可使用本仓库 Actions 中的 **Publish Windows client**。先在仓库 Secret NETBURROW_UPDATE_SIGNING_KEY_BASE64 配置上述同一份 32 字节私钥的 Base64 编码；不要重新生成密钥。版本提交触发测试和构建验证；缺少 Secret 时明确跳过签名打包与发布。只有手动运行工作流并勾选 publish 才会发布，普通 push 不公开 Release。工作流固定安装 vpk 1.2.161，验证签名、全量包哈希、版本和五个附件后再发布，已发布版本不会被覆盖。

**旧版升级过渡：** [NetBurrow-Releases](https://github.com/stmluyuer/NetBurrow-Releases) 保留历史版本及 0.2.6 的 ZIP 和更新清单。0.2.5 及更早版本先升级到 0.2.6，再从本仓库手动下载支持应用内更新的新便携包；旧仓库不再承担后续正式版本发布。历史迁移标签只用于保留下载入口，不代表原包的准确构建源码，详见对应发行说明。

</details>

</details>

## 许可与参考

NetBurrow 自有代码采用 [MIT 许可证](LICENSE)。游戏接入策略参考 [TractorBeam](https://github.com/mcthesw/TractorBeam/tree/ea0393f5665dd1e0775d9dc1d0c987304461191c)，来源与许可边界见[架构说明](docs/architecture.md#实现来源与许可)。第三方依赖、字体和资产保留各自许可，见[第三方许可材料](THIRD_PARTY_LICENSES.txt)，再分发时请一并保留。

更新依赖后，可用 Python 3.11+ 运行 `python scripts/generate-third-party-licenses.py` 更新许可清单（需已有 Cargo 源码缓存及网络）。清单覆盖全部锁定依赖；其中 `dispatch 0.2.0` 缺少上游许可全文，会使生成器报告非零退出码。它不在当前 Windows 客户端、x86 接入组件或 Linux Relay 的依赖图中，变更发布目标时需重新核对。
