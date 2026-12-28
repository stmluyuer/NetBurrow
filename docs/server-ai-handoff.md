# NetBurrow Relay 部署与更新

本说明供服务器管理员首次部署或更新 Relay。执行者只操作已获授权的机器；首次部署需要创建运行账户、服务和 TCP/UDP 规则，更新已有服务时保留其账户、端口、路径和配置。部署不需要数据库。记录来源、构建结果、服务状态及更新时的回滚点。

**0.5.0 源码包交接：** 使用收到的 `NetBurrow-0.5.0-relay-source.zip`，不要把未合入本轮源码的 `main` 或构建记录中的 Git 基线当成本轮成果。下文是获准上线时的操作说明，不代表已执行部署。[原版 TLS 与逐对直连](#steam-tls)是可选配置；仅局域网房不使用这些服务。Isaac LAN 扩展仍是另一套配置。

## 取得固定来源

以下两种来源选一种。使用普通部署账户准备源码；不要在正在服务的目录执行 `git pull`。Linux 构建需要 Git（仅 Git 来源）、支持 Rust 2024 edition 及锁定依赖的 Rust 工具链、C 编译器和链接器。使用源码 ZIP 还需 unzip、sha256sum。先用 `rustc --version` 和 `cargo --version` 确认环境；首次构建需要获取依赖，源码 ZIP 本身不含离线依赖缓存。

### 从 Git 取得源码

使用发布者指定的分支或标签对应的固定提交。以下示例取得 `main` 的当前提交并锁定到独立目录；部署前核对打印出的提交确为本次要部署的版本。

```bash
set -euo pipefail
REPO=https://github.com/stmluyuer/NetBurrow.git
BRANCH=main
SOURCE="$HOME/netburrow-source"
if [ ! -d "$SOURCE/.git" ]; then
  git clone --branch "$BRANCH" --single-branch "$REPO" "$SOURCE"
fi
git -C "$SOURCE" fetch --no-tags origin "refs/heads/$BRANCH:refs/remotes/origin/$BRANCH"
COMMIT=$(git -C "$SOURCE" rev-parse "refs/remotes/origin/$BRANCH")
git -C "$SOURCE" cat-file -e "$COMMIT^{commit}"
git -C "$SOURCE" show --no-patch --format='commit=%H%nsubject=%s' "$COMMIT"
SOURCE_ID="$COMMIT"
STAGE="$HOME/netburrow-stage-$SOURCE_ID"
git -C "$SOURCE" worktree add --detach "$STAGE" "$COMMIT"
```

后续只使用该 `$STAGE` 和 `$SOURCE_ID`。重试时可复用同一干净工作树，不要覆盖已有改动。

### 从 Relay 源码 ZIP 取得源码

`NetBurrow-<版本>-relay-source.zip` 只包含 Relay 和协议 workspace，不依赖 Git。把 `ZIP` 改为收到的文件路径；包的 SHA-256 作为此次来源标识，后续备份不再依赖 Git 变量。

```bash
set -euo pipefail
ZIP="$HOME/NetBurrow-<版本>-relay-source.zip"
ZIP_HASH=$(sha256sum "$ZIP" | cut -d ' ' -f 1)
SOURCE_ID="zip-$ZIP_HASH"
STAGE="$HOME/netburrow-stage-$SOURCE_ID"
mkdir "$STAGE"
unzip "$ZIP" -d "$STAGE"
printf 'source=%s\n' "$SOURCE_ID"
```

应通过可信渠道取得 ZIP；自行计算的哈希只标识该文件，并不证明发布者身份。离线构建还需提前在兼容 Linux 环境准备 Cargo 依赖缓存，再给后续 Cargo 命令添加 `--offline`。项目与第三方许可材料位于源码仓库及 ZIP 根目录，再分发时请一并保留。

## 首次部署：账户和组白名单

已有服务请跳到下一节。以下首次部署示例适用于使用 systemd 的 Linux，并以 `netburrow-relay.service`、端口 `24872` 为例。先确认这些路径和名称尚未用于现有服务；不要将示例直接覆盖到已有 unit 上。

```bash
set -euo pipefail
if systemctl cat netburrow-relay.service >/dev/null 2>&1; then
  echo 'Service already exists; use the update procedure.' >&2
  exit 1
fi
if ! id netburrow >/dev/null 2>&1; then
  sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin netburrow
fi
sudo install -d -o root -g netburrow -m 0750 /etc/netburrow
sudo install -d -o root -g root -m 0755 /opt/netburrow/bin
sudoedit /etc/netburrow/allowed-groups.txt
sudo chown root:netburrow /etc/netburrow/allowed-groups.txt
sudo chmod 0640 /etc/netburrow/allowed-groups.txt
```

在 `sudoedit` 中填入实际授权组码，每行一个 `NB1-` 加 64 位十六进制字符，允许空行和 `#` 开头的注释。由客户端“新建组”生成组码，再由管理员登记；不要照抄示例凭据或把真实组码提交到仓库。名单不能为空。将已登记组码私下交给参与者，客户端填写服务器的 `主机名或IP:24872`。

## 核查配置并构建

更新已有服务时，先核对实际服务名、运行账户、工作目录、`ExecStart`、TCP/UDP 端口、白名单与当前二进制路径：

```bash
sudo systemctl cat netburrow-relay.service
sudo systemctl show netburrow-relay.service \
  -p User -p Group -p WorkingDirectory -p ExecStart \
  -p StandardOutput -p StandardError -p SyslogIdentifier --no-pager
sudo systemctl status netburrow-relay.service --no-pager
sudo ss -ltnup | grep ':24872' || true
```

首次部署使用下方示例值；更新时按现有配置填写。源码的构建和测试由普通部署账户完成，不停止服务；配置检查用服务账户，确认实际读取权限。Linux Relay 无需安装 Windows target。

```bash
set -euo pipefail
cd "$STAGE"
TARGET_DIR="$STAGE/.local/target"
SERVICE_USER=netburrow
RELAY_BIND=0.0.0.0:24872
RELAY_MAX_CLIENTS=1024
RELAY_ALLOWED_GROUPS=/etc/netburrow/allowed-groups.txt
cargo test -p netburrow-protocol -p netburrow-relay --locked --target-dir "$TARGET_DIR"
cargo build --release -p netburrow-relay --locked --target-dir "$TARGET_DIR"
# The service account may not traverse the deploy user's home directory.
# Check with a temporary executable accessible to that account.
CHECK_BINARY=$(mktemp /tmp/netburrow-check.XXXXXX)
trap 'rm -f "$CHECK_BINARY"' EXIT
install -m 0755 "$TARGET_DIR/release/netburrow-relay" "$CHECK_BINARY"
sudo -u "$SERVICE_USER" "$CHECK_BINARY" --check-config --bind "$RELAY_BIND" --max-clients "$RELAY_MAX_CLIENTS" --allowed-groups-file "$RELAY_ALLOWED_GROUPS"
rm -f "$CHECK_BINARY"
trap - EXIT
```

`--locked` 要求不修改锁定依赖。显式 `--target-dir` 使完整 Git workspace 和裁剪 ZIP 使用相同产物路径。构建或检查失败时保留旧服务，不切换二进制。

组白名单仅在启动时加载，缺失、不可读、无效或为空时拒绝启动。新增组需修改名单，并在没有对局时重启 Relay；只修改文件不会立即生效。未授权 Join 在分配成员编号和 UDP 凭据前被拒绝。Resume 只能恢复本进程已获准的会话。

原版通道的队列和可靠重放共同计入内存预算。默认总预算为 64 MiB，按白名单中的授权组数均分；同时保留每客户端 4 MiB 上限。不要堆积无用的授权组，否则每组可用预算会下降。组码不是 Steam 账号认证，旧原版入口没有 TLS；此工具不适合作为公开匹配服务。LAN 使用独立加密通道、白名单与预算。

## 首次部署：安装并启动

仅在上述测试、构建和配置检查通过后执行。下面 unit 对应首次部署示例值；修改地址、端口或白名单路径时，同步修改并重新运行配置检查。

```bash
set -euo pipefail
sudo install -o root -g root -m 0755 "$TARGET_DIR/release/netburrow-relay" /opt/netburrow/bin/netburrow-relay
# noclobber prevents replacing an existing unit file.
sudo sh -c 'set -C; cat > /etc/systemd/system/netburrow-relay.service' <<'UNIT'
[Unit]
Description=NetBurrow Relay
After=network.target

[Service]
User=netburrow
Group=netburrow
ExecStart=/opt/netburrow/bin/netburrow-relay --bind 0.0.0.0:24872 --max-clients 1024 --allowed-groups-file /etc/netburrow/allowed-groups.txt
Restart=on-failure
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemctl enable --now netburrow-relay.service
sudo systemctl status netburrow-relay.service --no-pager
sudo ss -ltnup | grep ':24872'
```

按服务器实际防火墙和云安全组放行所选端口的 TCP 与 UDP，范围限于需要接入的网络；不要增加其他管理端口。先检查端口监听，再进行小范围客户端连接测试。失败时查看本服务 journal，不要反复覆盖 unit。

<a id="steam-tls"></a>
## 原版 TLS 与逐对直连（0.5.0，可选）

**先升级服务端，再让玩家导入配置。** 不提供任何 `--steam-*` 参数时，仅保留原来的明文原版 TCP/UDP 与已选的 LAN 服务。若要开放可信入口，在同一个进程、同一个 `--allowed-groups-file` 下另开独立 TCP 端口（例：24875）；不要起第二个进程冒充同一房间。新旧玩家共享原版成员和组限额，旧入口继续接收原有组码。旧客户端只能走旧入口，旧段可能明文；可信入口在混合房中也不会把新版客户端流量降成明文。TLS 只保护客户端与服务器之间的传输，服务器仍能读到中继内容。直连的地址只在双方许可、关系有效时送往指定工具成员；组码不证明 Steam 好友身份。

### 一次性生成公开配置

下面的域名均为示例。把 `--address` 换为客户端能到达的实际地址；`--tls-name` 是证书 DNS 名，客户端将校验它。与 LAN 的监听端口、证书和密钥分开。管理员在具备权限的机器上离线生成一次，服务启动时仅读取已存在的材料：

```bash
sudo install -d -o root -g netburrow -m 0750 /etc/netburrow/steam
sudo /opt/netburrow/bin/netburrow-relay init-steam-identity \
  --directory /etc/netburrow/steam \
  --address relay.example.com:24875 \
  --tls-name steam-relay.example.com
sudo chown root:netburrow /etc/netburrow/steam/steam-key.der /etc/netburrow/steam/steam-cert.der
sudo chmod 0640 /etc/netburrow/steam/steam-key.der /etc/netburrow/steam/steam-cert.der
```

- 只向玩家分发 `steam-server.txt` 的内容（`nbt1:` 开头），通过可信渠道交付。玩家在“原版 → 在线组队”导入，再单独输入已授权的组码。不要把组码写入公开配置。私钥 `steam-key.der` 只给运行账户和管理员读取，单独妥善备份；不进客户端、源码包、日志或聊天。命令不会覆盖已有材料。Windows 上也应由管理员预先限制身份目录访问。
- **没有默认 STUN**。如有已获授权、可达的 UDP STUN 服务，可在初始化命令末尾追加 `--stun IP:端口`，最多 8 个；IPv6 用 `[IPv6]:端口`。这是客户端可选的外部地址发现配置，不是让 Relay 新开 UDP STUN 或 TURN 服务。STUN 会看到请求来源，普通中继无需 STUN。无 STUN 时仍可尝试允许的本机候选，公网穿透能力受限，不能保证穿透率。
- 已有证书或以后仅更换地址、STUN 时，不必重建私钥。客户端也可导入 UTF-8 JSON。字段为 `address`（主机名或 IP 加端口）、`name`（预期服务名）、`certificate`（信任根 DER 的无填充 Base64URL，最多 12 KiB DER）、`stun`（数字地址字符串数组，可为空）。自签名时信任根就是叶子证书。**使用 CA 链时另加** `leaf`，值为服务器叶子证书 DER 的小写 SHA-256 十六进制（64 位，可由 `sha256sum steam-cert.der` 取得）。导入配置的编码形式是 `nbt1:` 加整段 JSON 的无填充 Base64URL。
- 客户端先验证 TLS 1.3、证书链、有效期、名称、ALPN `netburrow-steam/2` 和叶子固定值，再提交组码。内部安全帧版本为 2，需同时更新配套服务端和可信入口客户端；0.4.0 的旧入口仍为 NBP1。预检仅检查组授权，不临时加入。所有恢复、交接和明确获准的新加入仍走同一可信入口。换证时先核对新配置并通过可信渠道重新分发；更换信任、服务地址或 STUN 后需按新范围重新确认直连许可。出错不能自动改走旧入口。

### 启动、关闭直连与回滚

将以下参数**追加到现有原版服务**的 `ExecStart`，保留原来的 `--bind`、白名单、客户端上限和已启用的 LAN 配置：

```text
--steam-bind 0.0.0.0:24875 --steam-cert /etc/netburrow/steam/steam-cert.der --steam-key /etc/netburrow/steam/steam-key.der
```

证书为 DER 叶子，私钥为 PKCS#8 DER。自有 CA 链可重复追加 `--steam-chain 中间证书路径`，每个 DER 文件一张，按从叶子到根的顺序，不需要发送根。缺少必需参数、证书或密钥无法读取、密钥不匹配、端口冲突等都应先解决，不能只保留明文监听冒充启用成功。按上文使用运行账户和全套参数执行 `--check-config`；此操作不监听，也不证明客户端名称、信任、STUN 或公网连通性。只在获准后给该额外端口开放 TCP；不需为可信入口开放同端口 UDP。玩家无需做路由器端口映射。

- 只关闭在线直连协商：保留上述参数并追加 `--steam-relay-only`，安排结束对局后重启。新版逐对投递与 TLS 中继仍可用，独立本地房不受影响。恢复直连协商时移除此开关。
- 停用可信入口：移除所有 `--steam-*` 参数，保留身份材料，按原变更范围撤回相应网络规则。若回滚旧二进制，也要还原 unit 和参数。客户端不会自动降级，要使用旧服务器须玩家明确改选，旧协议没有逐对跨路接续。所有重启都会清空服务器内存会话，不能承诺无损续局。
- 新版对新版从首包使用同一投递记录，是否允许直连不改变编号；兼容端保留逐跳恢复，不能把逐跳 ACK 当成对端游戏已读。只要使用可信入口，旧 UDP 偏好不适用于这条 TLS 通路。工具成员、游戏绑定与个人许可各自独立；任一端未允许时，不为这对交换直连地址。
- 启用可信入口时，用原有总预算和组预算的 1/5 隔离可撤销的逐对临时副本；其余用于旧协议可靠记录、成员屏障与兼容包。按成员和通道轮转；分块的临时副本拒收时由发送端逐对层按预算补送，不触发兼容连接的重试。若均分后的单组额度连一份 1 MiB 兼容可靠封装、控制预留和新帧都容纳不了，可信入口会拒绝启动。此时应核对白名单，按需拆分各组到不同实例，不要把同一组的新旧入口拆到不同进程。
- 新授权只按本次双方请求、当前连接、许可批次和持续授权期号签发，最长 15 秒。撤销、失效或恢复后均要重新协商，清单中的第三人变化不会改变仍在连续授权的两人。控制失联时不允许新协商，原有直连最多延续到既有短授权截止，不能借用 120 秒的旧恢复窗口。
- 旧端可先确认自己的游戏绑定。其他成员只有在该旧端上报本次游戏已就绪（或发来已校验的首包）后才能看见它的游戏身份。原会话恢复保留旧映射；成员再次加入或更换游戏会使旧映射失效。旧逐跳序列中已经占号、尚未确认且关系失效的游戏记录，仅用双端身份与代次全零、载荷为空的保留记录消费原序号；不会把载荷改投新关系，也不代表游戏收到消息。
- 日志 `started` 中的 `steam_tls` 与 `direct_signaling` 表示服务端配置，不是玩家成功直连的证据。摘要 `pair_received`、`pair_written`、`pair_rejected` 是可撤销帧的提交、写出和拒绝计数（含许可、信令与控制），不是逻辑游戏包、游戏取包或直连成功率。日志与诊断不得附上证书、邀请、候选、组码、原始帧或对端地址。

## 启用 LAN 扩展

LAN 是同一 Relay 二进制中的独立 QUIC 服务，建议新增 UDP `24873`；原版 TCP/UDP `24872` 保持原配置。全部 LAN 参数省略时保持原行为；启用需同时提供 `--lan-bind`、`--lan-allowed-groups-file`、`--lan-cert`、`--lan-key`，部分配置或 LAN 初始化失败会使整个启动失败，不能把原版监听存在当作 LAN 启用成功。

这部分是部署操作说明，源码升级本身不会创建证书、改防火墙或启用公网监听。取得相应机器的部署授权后，在没有对局时操作。服务器只中转数据，不运行以撒，也不需要 nps/NPC、数据库或公网管理 API。

### 初始化持久服务器身份

采用自签名证书和显式分发的信任配置。初始化只执行一次，正常服务启动只读取已有身份文件，不生成新证书。网络地址可以是公网 IP，TLS 名称采用证书中的固定逻辑名称；二者由同一份公开配置分发。下面使用保留的示例域名，部署时替换 `relay.example.com:24873` 为玩家能访问的实际地址：

```bash
sudo install -d -o root -g netburrow -m 0750 /etc/netburrow/lan
sudo /opt/netburrow/bin/netburrow-relay init-lan-identity \
  --directory /etc/netburrow/lan \
  --address relay.example.com:24873 \
  --tls-name netburrow-lan
sudo chown root:netburrow /etc/netburrow/lan/lan-key.der /etc/netburrow/lan/lan-cert.der
sudo chmod 0640 /etc/netburrow/lan/lan-key.der /etc/netburrow/lan/lan-cert.der
```

命令生成 `lan-cert.der`、`lan-key.der` 和 `lan-server.json`，拒绝覆盖已有身份材料。若已有文件，先确认其来源和用途，不通过删除或重复初始化解决。私钥保存在受限服务目录并另作受保护的备份，不放进 Git、客户端 ZIP、Relay 源码包、日志或聊天。Windows 管理员执行初始化时也应使用仅管理员和运行账户可读的目录。

`lan-server.json` 是可分发的公开配置，仅有 `schema_version`、`address`、`tls_name`、`certificate_der_base64`。将它通过可信渠道交给房主；房主在 LAN 模式“从文件导入”，填入已授权的新组码，或由管理员提供完整 `nbl1:` 授权邀请。直连朋友只需要公网 IP 和游戏端口。邀请含组码，应视作房主凭据；不要分发私钥或服务器管理权限。

客户端会正常验证 TLS 签名、有效期与名称，导入证书仅用于该服务器信任根。证书轮换需在服务停止后更换身份文件，并重新分发公开配置或邀请；相同地址更换证书会要求玩家确认，旧邀请无法自动信任新证书。更改游戏端口与轮换服务器证书无关。

### 独立 LAN 白名单与服务参数

生成新的 LAN 组码，不复用曾经过原版明文通道传输的组码；两个当前白名单存在相同组码时会拒绝启用 LAN。名单仍为每行 `NB1-` 加 64 位十六进制字符，可带空行和 `#` 注释。名单必须非空，正常启动时加载；修改后在对局结束时重启服务才能生效。

```bash
sudoedit /etc/netburrow/lan/allowed-groups.txt
sudo chown root:netburrow /etc/netburrow/lan/allowed-groups.txt
sudo chmod 0640 /etc/netburrow/lan/allowed-groups.txt
```

将以下四个参数加入原服务的 `ExecStart`，保留原有地址、成员上限和原版白名单。完整示例：

```text
ExecStart=/opt/netburrow/bin/netburrow-relay --bind 0.0.0.0:24872 --max-clients 1024 --allowed-groups-file /etc/netburrow/allowed-groups.txt --lan-bind 0.0.0.0:24873 --lan-allowed-groups-file /etc/netburrow/lan/allowed-groups.txt --lan-cert /etc/netburrow/lan/lan-cert.der --lan-key /etc/netburrow/lan/lan-key.der
```

使用与服务相同的运行账户和全部参数执行 `--check-config`，确认它可读取两份名单和身份文件。配置检查不启动监听，也不证明公网可达。按实际云安全组和防火墙放行所选 **UDP** LAN 端口；LAN 不监听该端口的 TCP，不提供 TCP 回退。两端玩家主动连接 Relay，不要求玩家在路由器做入站端口映射。

修改 unit 后按既有部署流程 reload/restart，并确认原版和 LAN 各自的监听及日志。只看原版 `24872` 在线不能说明 `24873` 已开放；只看 NPC 在线或 nps 映射也不能证明本通道可用。更新回滚时保留证书及白名单；停用 LAN 可移除全部四个参数，不能留下一半参数。

### 朋友直接填写 IP 和端口

新版客户端的 LAN 入口默认由房主一键开启，朋友使用游戏原生 UDP，不运行 NetBurrow。需要在现有 LAN 四个参数之外同时增加以下两个参数，示例公网 IP 应替换为服务器实际地址：

```text
--lan-public-bind 0.0.0.0:29506 --lan-public-address 203.0.113.10:29506
```

在云安全组和主机防火墙放行该普通 UDP 端口；原有房主 QUIC UDP 24873 仍需开放。使用全部参数以服务账户执行 `--check-config` 后再更新重启，保留已有证书和授权邀请。两个参数必须成对提供，并依赖 LAN 配置；省略时旧 LAN 房间仍可使用，但新版直连开房会明确报告入口未启用。

一个普通 UDP 端口同时供一间直连房使用，其他申请会提示端口占用。直连房只有一个持凭据的房主和最多三个匿名客机来源，不与旧式同组工具客机混用。朋友的包不含工具组码，任何能访问该端口的来源都能尝试发送游戏数据，能否入局由游戏决定；只有房主与 Relay 之间使用 TLS。

每个来源独立映射到房主游戏，正常回包只返回其原来源；空闲来源有界回收。短时房主失联保留当前租约和 Flow，暂停转发，恢复后重新确认路由；停止、房间重开或恢复过期会清理旧映射。日志不记录原始数据或来源地址。关闭直连房不会停止同进程中的原版服务。

### 身份、恢复与资源边界

- 每组最多 4 个逻辑成员，含恢复中的保留席位；一名房主、最多三名客机，无额外旁观队列。LAN 组与原版组相互独立。
- 组码只证明持有入组凭据，不验证 Steam 账号。客户端与 Relay 之间使用 TLS，Relay 能读取载荷；这不是玩家之间的端到端加密，同组恶意成员仍可向房主发送数据。
- 恢复凭据至少 256 位随机数，仅在客户端和服务器内存中保留，经 TLS 传递，不写配置或日志。连接失效后保留原成员/房主角色 30 秒；新连接经认证原子替换旧连接，客户端确认快照后恢复，旧清理回调不能移除新连接。
- 房主恢复期间不允许别人接管；房主主动离开或保留期满会关闭工具房间，其他成员留组等待。服务重启会失去全部恢复状态，必须安排在对局结束后，不能宣称重启后无损续局。
- 原始游戏数据报限定 1–1200 字节，根据 QUIC 路径容量最多两片重组。初始每客机容量上限为 64 项和 128 KiB，短缓存寿命 100 ms，另有组及 16 MiB 全局预算；拥塞、非法和旧代数据丢弃，由游戏自身处理重传。原版 64 MiB 预算不用于 LAN。
- 工具的通道就绪、到服务器 RTT 和双向数据观察不能证明游戏开房或加入成功。构建、自动化 TLS/UDP 测试和程序启动检查各自只证明被检查的环节；真实扩展对局、公网连通与特定防火墙环境需分别记录实际结果，不能互相替代。

## 更新已有服务：切换和回滚

仅在构建、测试和配置检查通过后，安排一局结束后的短暂停服。把下列变量改为核查得到的真实值，保持既有布局；`$SOURCE_ID` 对 Git 和 ZIP 路径都已定义。

```bash
set -euo pipefail
SERVICE=netburrow-relay.service
SERVICE_USER=netburrow
SERVICE_GROUP=netburrow
CURRENT_BINARY=/opt/netburrow/bin/netburrow-relay
NEW_BINARY="$STAGE/.local/target/release/netburrow-relay"
BACKUP_DIR=/opt/netburrow/backups
BACKUP_BINARY="$BACKUP_DIR/netburrow-relay.$(date +%Y%m%d-%H%M%S).$SOURCE_ID.previous"
sudo install -d -o "$SERVICE_USER" -g "$SERVICE_GROUP" "$BACKUP_DIR"
sudo cp --preserve=mode,timestamps "$CURRENT_BINARY" "$BACKUP_BINARY"
printf 'backup=%s\n' "$BACKUP_BINARY"
sudo systemctl stop "$SERVICE"
sudo install -o "$SERVICE_USER" -g "$SERVICE_GROUP" -m 0755 "$NEW_BINARY" "$CURRENT_BINARY"
sudo systemctl start "$SERVICE"
sudo systemctl status "$SERVICE" --no-pager
```

如果启动、监听或小范围连接检查失败，停止 service，把记录的 `$BACKUP_BINARY` 复制回 `$CURRENT_BINARY`，再启动；不要删除旧二进制。成功后仍保留旧 binary 和来源标识。普通更新不新增端口或修改全局 systemd/journald 设置；首次启用可信入口或 LAN 时仅按上述已授权配置新增对应端口。回滚到不支持相关参数的旧二进制时还需恢复旧 unit 参数，保留新身份和名单供后续使用。

## 原版成员状态与兼容性

本版本增加同组成员状态同步。客户端约每 3 秒上报可选显示名、游戏阶段、到 Relay 的 RTT、实际传输状态和累计收发数；Relay 按真实连接归属给同组已订阅客户端发送快照，成员断开或重启游戏时清除旧统计。RTT 不是玩家之间的端到端延迟，状态不落盘。

先更新 Relay，再让朋友更新客户端。新版客户端连接旧 Relay 会在接入游戏前提示更新服务器；新版 Relay 仍接受旧客户端，但不向未上报状态的旧客户端发送扩展状态消息。

## Relay 日志和 journal

### 原会话恢复兼容性

客户端通过保留的 `Ping(0x4e425253554d0001)` 协商恢复能力。新版 Relay 对意外断开的已协商会话保留原成员与游戏绑定约 120 秒，恢复握手核对原连接编号、随机恢复凭据和可靠接收水位。可靠消息保留至确认，重发记录仍计入单连接、组和全局队列字节预算；过期、明确退出或协议错误会清理。旧客户端保持原断线行为，旧 Relay 不提供此功能。

新版客户端遇到恢复拒绝仍在 120 秒总预算内重试。Relay 仅在原会话不存在时，以现有 Error 消息返回 `session resume unavailable; rejoin allowed`，明确允许客户端在新连接上重新 Join；Join 仍检查组白名单，Bind 仍检查游戏身份唯一性。仍存在但凭据错误或状态无效的会话不获得该许可；已过期会话先由原清理逻辑移除，随后才允许重新加入。旧客户端收到此错误仍按原逻辑结束恢复，旧 Relay 不返回许可时新版客户端只重试原会话。`session_resume_rejected` 日志记录拒绝类型和原因，不记录恢复凭据。

原版恢复状态仅存内存，服务重启后只能尝试重新加入，不能恢复旧会话的可靠数据。客户端保留存活的 Hook、重新绑定同一游戏实例，丢弃旧 Relay 队列与重放记录，并重新协商恢复能力。不能保证游戏无损续局，因此仍应在对局结束后更新服务器。客户端需成套更新 helper/Hook。恢复后该客户端本次启用固定走 TCP。原版恢复本身无需新增端口、依赖、配置或磁盘状态；这些行为和 120 秒窗口不适用于 LAN。本地回环和 x86 宿主测试不能代替公网四人续局验证。

Relay 把 stderr 交给 systemd journal。在前述停服切换之前核查 `StandardOutput`、`StandardError` 和 `SyslogIdentifier`；只有 stderr 尚未交给 journal 时，才创建本服务的 drop-in，随该次服务重启生效：

```bash
sudo systemctl edit netburrow-relay.service
# 写入：
# [Service]
# StandardOutput=journal
# StandardError=journal
sudo systemctl daemon-reload
```

不改 unit 的其他既有字段，也不改全局 journald 配置。每条日志带 `unix_ms` 时间，字段和语义如下：

- 生命周期事件包括 `started`、`summary`、`joined`、`game_binding`、`read_closed`、`disconnected`、`session_detached`、`session_resumed`、`stopped`，以及对应的收发错误事件。`session_detached` 表示仍在保留窗口，`session_resumed` 表示恢复了原 Relay 会话，不代表游戏同步已恢复。
- `event=summary` 每 10 秒一次。`online`、`game_bound`、`udp_bound`、`queued_bytes` 是当时快照；`accepted`、`joined`、`disconnected`、`handshake_rejected`、`capacity_rejected`、`tcp_data_received`、`tcp_data_written`、`udp_data_received`、`udp_data_sent`、`udp_invalid`、`udp_bind_rejected`、`protocol_rejected`、`queue_failed`、`io_failed` 是进程启动后的累计值。
- `event=stopped` 记录停服时快照。`tcp_data_written` 只表示 `write_all` 成功，不表示对端游戏已收到；`udp_data_sent` 只表示系统 `send_to` 成功，不表示 UDP 已送达。`protocol_rejected` 表示因协议或慢队列等问题尝试向客户端返回错误的次数；错误回复也可能因连接关闭或队列满而未发出。
- 不逐包刷日志；不得写入组码、token、显示名、SteamID、IP 地址或 payload。

查看最近记录、持续跟随和导出一个时间段：

```bash
sudo journalctl -u netburrow-relay.service -n 100 --no-pager
sudo journalctl -u netburrow-relay.service -f
sudo journalctl -u netburrow-relay.service --since '2026-09-14 00:00:00' --until now --output=short-full --no-pager > relay-journal.txt
```

`journalctl -u` 按 unit 过滤，`--since`、`--until` 用于时间范围；语义见 [systemd 官方 journalctl 文档](https://www.freedesktop.org/software/systemd/man/latest/journalctl.html)。只核查现有保留策略和磁盘占用：

```bash
sudo journalctl --disk-usage
sudo systemd-analyze cat-config systemd/journald.conf
```

不要为本服务修改全局 `journald.conf`、清空 journal 或改变系统保留限制。若现有策略不足，先向用户报告观察到的限制和所需空间，由用户决定。

## 验收边界

报告固定 `$SOURCE_ID`、Relay 测试和构建结果、更新时的旧 binary 备份路径、service 状态、TCP/UDP 规则和 journal 核查结果。然后由两台获授权 Windows 机器测试同组连接、正常 Steam 邀请、开局、过房间、退出以及 UDP 优先收发。不要把 Linux 构建、回环测试或 service 运行描述为真实游戏已验证。
