# NetBurrow 项目规则

## 先定位数据路径

- NetBurrow 为《以撒的结合：忏悔+》转发联机数据。仓库为 Rust 工作区：桌面端 `netburrow-app` 是 Windows x64，`netburrow-core` 负责连接和本地通信；`netburrow-injector`、`netburrow-hook` 是 x86 游戏接入组件；`netburrow-protocol` 和 `netburrow-relay` 分管协议与转发。
- 原版经 Steam 接口、Hook、回环 IPC 和 Relay 转发，不修改游戏载荷，不让游戏线程等公网。LAN 是独立数据通路，不调用 Steam 联机接口、不注入 Hook。修改前查[架构与模式边界](docs/architecture.md)；不要混用两种模式的身份、组白名单或恢复语义。
- [README](README.md)有开发构建和客户端打包入口，[Relay 交接](docs/server-ai-handoff.md)有服务器部署及回滚。诊断不能带组码、凭据或本机隐私；完整转储另见[闪退采集说明](docs/crash-capture.md)。不要拿线上 Relay 或真实对局作默认检查环境。

## 测试保持精简

- 只有用户要求验证时才运行与风险直接相关的最小集合。测试优先复用已有用例，覆盖协议边界、身份与组隔离、可靠收发与断线恢复、队列溢出隔离、配置和诊断安全及核心用户流程。避免为文案、布局、简单映射和可逆低风险改动新增测试；不写复述实现或只断言常量、内部字段的用例。不同层只有能测到不同失效模式才重复布置覆盖。
- `scripts/test-native.ps1` 用模拟进程覆盖 Windows x86 ABI、注入与 IPC，只在明确要求相应验证时用；普通 UI 改动不涉及该路径。区分定向测试、模拟宿主和真实多人联机；不因本地检查通过就宣称公网续局或闪退已验证。
