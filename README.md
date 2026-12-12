# TeamViewRelay 共享服务

给队伍搭一个共享服务，让游戏里的玩家和看网页地图的人看到同一组位置、报点和路标。一支队伍只需部署一份，服务可以独立于 Minecraft 服务器运行。

如果队友已经给了你地址和房间号，直接[安装客户端 Mod](https://github.com/MC-TeamViewer/Minecraft_TeamViewer) 或[打开网页地图脚本的安装指南](https://github.com/MC-TeamViewer/Minecraft-TeamViewer-Web-Script)。

## 先在本机跑通

准备 Git、Docker 和 Docker Compose。下面的命令使用 Bash，从当前源码构建，避免误用 [Compose 文件](docker-compose.yml) 中不支持根地址的旧默认镜像。

> **先限制访问。** Compose 默认会在所有网卡发布端口。首次测试请在可信网络中运行，限制外部访问 TCP 8765。`/snapshot` 可读取房间状态，不要求管理员登录。房间号只用于分组，不能替代访问控制。

```bash
git clone --recurse-submodules https://github.com/MC-TeamViewer/Minecraft-TeamViewer-Backend.git
cd Minecraft-TeamViewer-Backend
export TEAMVIEWER_IMAGE=teamviewrelay-backend:local
export TEAMVIEWER_ADMIN_USERNAME=admin
read -rsp '设置管理密码：' TEAMVIEWER_ADMIN_PASSWORD
printf '\n'
export TEAMVIEWER_ADMIN_PASSWORD
if [[ -n "$TEAMVIEWER_ADMIN_PASSWORD" ]]; then
  docker compose up -d --build
else
  printf '密码不能为空，未启动服务。\n'
fi
```

上述变量只在当前终端有效。长期运行时请在部署环境中固定镜像和管理凭据，避免下次重建容器时恢复公开的默认密码。不要把密码提交到仓库。

1. 运行 `curl --fail http://127.0.0.1:8765/health`，确认能看到包含 `buildVersion` 的响应。刚启动时若未就绪，用 `docker compose logs -f backend` 查看日志。
2. 打开 [本机管理页](http://127.0.0.1:8765/admin)，用 `admin` 和刚才设置的密码登录。
3. 在同一台电脑的 Mod 中填 `ws://127.0.0.1:8765/` 和测试房间号，保存并连接。进入游戏，确认管理页出现在线连接。

## 给队友发什么？

给他们一个**从各自设备可达的地址**和同一个**房间号**。不要发 `127.0.0.1`、管理页地址或管理员密码。服务刚启动时只有普通 WebSocket 可用，公网分享前还要配置加密入口。

| 希望谁连接 | 给队友的地址示例 | 需要配置 |
| --- | --- | --- |
| Mod 和网页，推荐先用这个 | `wss://relay.example.com` | 在反向代理上配置域名和 TLS，将根路径的 WebSocket 升级请求转发到 TCP 8765 |
| Mod 和网页，使用 WebTransport | `https://relay.example.com:8766` | 启用 WebTransport，提供证书和私钥，放行 UDP 8766 |
| 只用 Mod，使用裸 QUIC | `quic://relay.example.com:8767` | 单独启用 QUIC，提供证书和私钥，放行 UDP 8767 |

替换示例域名后，让两位队友连接同一房间，其中一人在游戏内报点，另一人确认能看到标记。**健康检查成功只说明服务在运行**，不能证明公网代理或 UDP 已经连通。

[反向代理与真实 IP](docs/operations.md#反向代理与真实-ip) · [证书与 UDP 配置](docs/operations.md#webtransport-与-quic) · [全部环境变量](docs/operations.md#环境变量)

## 谁能看到数据？

- 同房间的客户端可以接收玩家位置、附近实体、路标和战局区块等信息。请限制接入范围，尤其是有外部数据源的房间。只向队友开放需要的连接入口，把 `/admin`、`/admin/` 下的接口和 `/snapshot` 留在受控网络内。
- 管理记录、Tab 历史和离线位置等保存在宿主机的 `./data-rust`。停服用 `docker compose down`，升级或清理前请停服备份该目录。
- 清理旧房间时，先让所有客户端和外部数据源断开，再到「数据管理」输入完整房间名确认。[查看清理范围](docs/operations.md#房间数据清理)。

## 常见问题

- **本机能连，队友连不上**：确认发出去的不是本机地址。使用 `wss://` 时，核对域名、证书和代理的 WebSocket 转发设置。普通 HTTP 反向代理不能替代 WebTransport 的 UDP 入口。
- **根地址或 WebTransport 报 404**：检查实际部署的镜像和代理路径。先升级后端，再切换根地址。旧版 WebSocket 使用 `/mc-client`（Mod）或 `/web-map/ws`（网页），WebTransport 的旧入口是 `/web-map/wt`，不接受 `/mc-client`。
- **连接成功，地图没有人**：管理页里确认有人在同一房间上报。网页只负责显示；也可以接入经授权的 [Squaremap 位置源](https://github.com/MC-TeamViewer/TeamViewRelay-Squaremap-Source-Client)。
- **提示协议版本不兼容**：当前网络协议为 `0.9.2`，最低兼容 `0.6.1`。先核对各端支持的协议范围，应用版本号不必相同。

[更新日志](CHANGELOG.md) · [部署与诊断](docs/operations.md) · [协议兼容表](docs/transport.md) · [构建与测试](docs/development.md) · [战区区块设计](docs/battle-chunk-state-protocol-vnext.md) · [反馈问题](https://github.com/MC-TeamViewer/Minecraft-TeamViewer-Backend/issues)
