# Apple 芯片 Mac 试用版

`NetBurrow-<版本>-macos-arm64.zip` 内只有一个 `NetBurrow.app`。主程序面向 macOS 12.0 及以上、Apple Silicon；原版联机另需现有的 CrossOver、Windows Steam 和能正常运行的 32 位《忏悔+》。这不是 Intel Mac 或 macOS 原生 Steam 游戏的接入包。

## 使用与排障

1. 在 Finder 解压，将整份 App 放到“应用程序”后打开，不在容器内启动它。试用包是 ad-hoc 签名，不是 Developer ID 签名，未经 Apple 公证。首次打开仅因无法验证开发者或 Apple 无法检查 App 被拦截时，确认来源可信且文件未被改动，再按 [Apple 的单个 App 放行说明](https://support.apple.com/zh-cn/102445) 操作。若系统报告损坏、遭修改或恶意软件，不要绕过警告。
2. 启用「原版联机」前先退出游戏。只有一个有效环境时自动采用；有多个环境时到「游戏与网络」选平时使用的 Steam 安装并应用。检测不到时先接回游戏硬盘，允许必要的磁盘访问，或手选 CrossOver、现有容器目录和游戏文件。选另一容器会清除草稿中旧容器的游戏路径并重新匹配，请核对容器、Windows Steam 安装目录和游戏位置，再点「应用」。工具不会新建或重配容器。
3. 按 [原版组队说明](../README.md#原版联机开始使用) 选择入口。可信在线组导入管理员提供的公开配置和已授权组码，默认仅中继；旧服务必须明确选用，不能直连。仅局域网选择物理网卡或 VPN 的私网地址，创建后复制临时邀请，或导入朋友的 `nbp1:` 邀请，不填服务器或组码。系统询问本地网络权限时，需允许本 App 在所选网络通信。
4. 点「启用联机」，在「等待游戏」核对本次启用的环境，再从同一容器的 Windows Steam 启动。等朋友们也接入后再在游戏内邀请或加入。断开后要重开已接入的游戏；玩时可最小化，或在通用设置选择关闭窗口时保持连接。从 Dock 或菜单栏 NB 恢复，⌘Q 断开并退出。
5. [LAN 扩展房主](../README.md#lan-扩展开始使用)可直接切换模式，导入房主授权，开启转发，把界面上的公网地址和端口给朋友。客机不装工具。转发可用、占用端口、观察到双向数据都不能证明已进房。原版接入过的游戏必须先退出；若异常中断后无法确认已退出，关掉游戏后重开工具。

**迁移旧设置。** 在「设置 → 通用」确认导入。旧文件只读。原版只取服务器、组码、显示名、最近记录和传输方式；LAN 配置单独确认。不会沿用 Windows 游戏路径或推断你已允许直连。配置损坏时保留原文件，明确重建时先备份。

**先看卡在哪一步。** 启动就失败，记录系统提示、芯片型号、macOS 版本和试用包的构建号或 ZIP 校验值；能打开时用「设置 → 关于 → 复制版本信息」。环境识别或等待游戏出错，记录 CrossOver 版本及游戏是否能从原来那份 Steam 正常打开。接入、断线或转发异常，记录时间、首页提示和游戏版本；从「日志与诊断」导出本机排查包。不要公开设置、邀请、账户信息、完整目录或组码。

**CrossOver 和 Crossplay 是两件事。** 前者决定从哪个环境启动 Windows 游戏，后者是游戏内的跨平台选项。若都已接入但邀请失败，先核对实际登录的 Steam 账号与游戏版本。对照两种 Crossplay 设置时，在实际对局中看「日志与诊断 → 联机质量」的来包、游戏取包和画面进度；不要把 Windows 同平台结果当作 Mac 混联结论。

## 数据路径与限制

- 共享 `netburrow-app` 的 egui 页面、主题、插画、偏好和连接流程。Mac 走 winit/AppKit、wgpu/Metal，不走 Windows WGL 或 GDI。菜单、通知、文件面板、启动项和按逻辑点记忆的窗口位置使用系统接口。联机期间通过 [NSProcessInfo 活动令牌](https://developer.apple.com/documentation/foundation/processinfo/activityoptions/userinitiatedallowingidlesystemsleep) 标记后台工作，不禁用系统睡眠。
- `crossover.rs` 只读应用位置、[容器目录设置](https://support.codeweavers.com/en_US/common-actions/change-the-bottle-directory-in-crossover-mac)、现有盘符、Steam 安装路径和库索引。手选和外置库同样校验。只在启用原版时通过所选 CrossOver 的启动器运行包内 x86 观察程序，实际启动参数和盘符可见性仍需在目标版本确认。
- `mac_bridge.rs` 和 `crates/netburrow-bridge/src/main.rs` 只传递本次观察和启动控制，回环连接有版本及一次性票据校验。复用现有 Windows x86 接入组件，游戏 IPC 直接回到 Mac 的 `netburrow-core`。进程身份、IPC 就绪和逐对可收发是不同阶段。断开后如仍有本次接入的游戏，观察器仅待该游戏退出以保护模式切换；不会关闭玩家的 Steam、游戏或整个容器。
- 可信在线组和独立本地房共用 Windows 的逐对编号、确认和质量决策。Mac 由 `direct/net_macos.rs` 读取活动接口、Darwin 路由与内核收包信息，限制实际 UDP 出入口；指定接口失效时不擅自换网卡。其余限制及短授权边界见 [原版联机说明](../README.md#原版联机开始使用)。
- LAN 独立运行在 Mac，不需要查找 CrossOver、启动游戏组件或调用 Steam。macOS 端口观察仅作提示；无法把兼容层的套接字归属到具体游戏时，显示「兼容环境占用」或未确认，不推断进房。
- 配置在 `~/Library/Application Support/NetBurrow/`，原版与 LAN 分别为 `settings.json` 与 `lan-settings.json`；公开信任和直连偏好单独保存在 `steam-routes-v1.json`，导出文件在 `diagnostics/` 下。滚动日志位于 `~/Library/Logs/NetBurrow/`。Mac 可选记录原版游戏非零退出和本机脱敏日志，不运行 ProcDump，不上传，不把所有非零退出都当作闪退。未接入、工具本身提前结束或观察中断时可能没有退出记录。

## 重建试用包

v0.5.0 使用当前制作源码，而非旧 Mac 分支的制品。Windows 与 Mac 同批制包时，将 `package.ps1 -BuildTag` 所用的八位小写十六进制数传给 `build-macos.py --build-tag`，两者进入同一独立构建号目录。旧版 CI 的启动和截图不代表本版曾在 Mac 上运行。

没有 Mac 构建机时，在 Windows x64 工作区根目录可交叉构建：

```powershell
python -B scripts/build-macos.py --offline
```

脚本在当前工作区的 `.local/target` 编译，在 `.local/dist` 生成 ZIP，输出本次 `Build` 编号和 SHA-256。试用分发时请连同 ZIP 保留旁边的 `.build.txt`，即使首次打开失败也能确认所用构建。开发机已有工具和依赖时只需上述命令；第一次构建没有 Cargo 缓存时去掉 `--offline`。不要给玩家分发构建工具。

新 Windows 构建机：Python 3.11+、Rust MSVC x64（本次 1.97.0）、Visual Studio C++ x64/x86 工具和 Windows SDK。使用同一套可用的 Rust 环境，首次准备：

```powershell
rustup target add i686-pc-windows-msvc aarch64-apple-darwin
python -m pip install --target .local/tools ziglang==0.14.1
cargo install --locked --debug --root .local/tools/rcodesign apple-codesign --version 0.29.0
python -B scripts/build-macos.py
```

Windows 路径先编译同源的三个 i686 PE32 组件，再用 [Rust Darwin 目标](https://doc.rust-lang.org/rustc/platform-support/apple-darwin.html)、Zig 自带的 Clang、Darwin 头和 libSystem 声明、Rust 自带的 Mach-O LLD 交叉链接。没有打包 Apple SDK 或框架。`scripts/mac-cross/imports.py` 仅为当前锁定依赖列出系统导入声明，不含运行时代码；新符号会引起链接失败，升级时须核对声明与实际框架，不能用空实现消除错误。**这种链接检查不能证明具体 macOS 版本的 dyld 能解析每个符号。**

已有 Mac 构建环境时优先用真实 Apple SDK：安装 Xcode Command Line Tools、Python 3.11+ 和支持 `aarch64-apple-darwin` 的 Rust。用同一源码在 Windows 运行 `python -B scripts/build-macos.py --components-only`，将 `.local/target/i686-pc-windows-msvc/release` 中的 `netburrow-bridge.exe`、`netburrow-injector.exe` 和 `netburrow_hook.dll` 放进 Mac 本地同一目录后运行：

```sh
python3 -B scripts/build-macos.py --windows-dir /path/to/same-build-windows-components
```

两条路径均把组件版本和整组 SHA-256 绑定到主程序，使用 `scripts/package-macos.py` 创建应用、图标、许可证及中英文权限说明。Windows 用 rcodesign，Mac 用 codesign 做临时签名。打包检查 Mach-O 入口、架构、最低系统、动态库路径、PE32、签名页、资源封印、主程序执行权限和 ZIP CRC。Mac 路径另用系统 codesign 验证。

## 更新与后续验证

- 本次没有发布 Mac 更新。手动更新请保留可用旧版，退出游戏和工具，解压可信的新 Mac ZIP，整体替换 App，勿混用不同版本的组件。配置在包外。
- Mac 只读取现有仓库最新 Release 的 `releases.macos-arm64.json` 与同名 `.sig`，按已有公钥验证 Ed25519 签名，核对平台、版本、文件名、长度与 SHA-256。完整包缓存在 `~/Library/Caches/NetBurrow/`，验证后由 Finder 展示，不自动覆盖运行中的应用。不读取 Windows 清单或运行 Velopack。
- 日后获授权发行时，给构建脚本加 `--release-notes <UTF-8说明文件>` 仅生成**未签名**的 Mac 清单。由有权的维护者用现有 `sign-update sign` 为最终清单原始字节签名并验证，随对应 `v<版本>` 的 ZIP 一起提供。若重新签名、公证或变动 ZIP，必须按最终字节重新计算清单、签名。Windows 和 Mac 发布附件互不替代；最新 Release 缺少 Mac 清单时，Mac 端会明确提示暂缺。
- 下一步最可能改变实现的是目标机的首次打开和启动器调用。先确认动态链接、Metal、中文输入与菜单，再确认同一容器观察、游戏 IPC 和 Relay 双就绪；最后用授权测试环境做 Mac/Windows 邀请加入、最小化或短时断网后的游戏推进、退出重开和 LAN 房主实测。Windows 本地模拟和 ZIP 校验均不能替代这些结果。
