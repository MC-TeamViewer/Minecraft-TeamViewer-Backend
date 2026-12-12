# 后端部署与维护

[返回首页](../README.md)

## Docker

构建当前源码：

```bash
docker build -t teamviewrelay-backend:local .
```

也可使用 GitHub Actions 构建的 GHCR 镜像。生产部署建议固定成功构建的 `sha-<短提交号>` 标签，
例如以下版本支持根入口和 WebTransport 路径错误提示：

```bash
export TEAMVIEWER_IMAGE=ghcr.io/mc-teamviewer/minecraft-teamviewer-backend:sha-79d7ed8
docker compose pull backend
docker compose up -d --no-build
```

`docker-compose.yml` 未设置 `TEAMVIEWER_IMAGE` 时仍默认使用旧版镜像，不支持根入口。
SQLite 数据目录挂载到宿主机的 `./data-rust`。

## 环境变量

下表是直接启动二进制时的默认值。使用 [Docker Compose](../docker-compose.yml) 时，管理密码默认为 `change-me`，代理头默认开启，数据库位于容器内的 `/app/data/teamviewer-admin.db`。请在首次启动前覆盖默认密码。

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `TEAMVIEWER_PORT` | `8765` | 服务监听端口 |
| `TEAMVIEWER_DB_PATH` | `./data/teamviewer-admin.db` | SQLite 数据库路径 |
| `TEAMVIEWER_ADMIN_USERNAME` | `admin` | 管理员用户名 |
| `TEAMVIEWER_ADMIN_PASSWORD` | `admin` | 管理员密码，生产环境必须覆盖 |
| `TEAMVIEWER_ADMIN_SESSION_TTL_SEC` | `43200` | 管理会话有效期 |
| `TEAMVIEWER_WT_ENABLED` | `false` | 是否启用 WebTransport/QUIC；启用需显式配置证书 |
| `TEAMVIEWER_WT_BIND` | `0.0.0.0:8766` | QUIC UDP 监听地址 |
| `TEAMVIEWER_WT_CERT_PATH` | 空 | PEM fullchain 路径；生产使用 Let’s Encrypt fullchain.pem |
| `TEAMVIEWER_WT_KEY_PATH` | 空 | PEM private key 路径；生产使用 Let’s Encrypt privkey.pem |
| `TEAMVIEWER_WT_IDENTITIES` | 空 | 多证书 JSON 数组，设置后整体覆盖 CERT_PATH/KEY_PATH 与 TOML 证书配置 |
| `TEAMVIEWER_WT_POLL_INTERVAL_SEC` | `300` | 证书文件检查间隔，范围 30–86400 |
| `TEAMVIEWER_WT_RENEW_WINDOW_SEC` | `604800` | 到期提前拒绝窗口，范围 1–30 天 |
| `TEAMVIEWER_QUIC_ENABLED` | `false` | 是否启用裸 QUIC 门（Java mod 直连）；默认关闭 |
| `TEAMVIEWER_QUIC_BIND` | `0.0.0.0:8767` | 裸 QUIC UDP 监听地址 |
| `TEAMVIEWER_QUIC_CERT_PATH` | 空 | 与 WT 门同款证书配置，可共享同一张证书 |
| `TEAMVIEWER_QUIC_KEY_PATH` | 空 | 与 WT 门同款证书配置 |
| `TEAMVIEWER_QUIC_IDENTITIES` | 空 | 与 WT 门同款多证书 JSON 数组 |
| `TEAMVIEWER_QUIC_POLL_INTERVAL_SEC` | `300` | 证书文件检查间隔 |
| `TEAMVIEWER_QUIC_RENEW_WINDOW_SEC` | `604800` | 到期提前拒绝窗口 |
| `TEAMVIEWER_TRUST_PROXY_HEADERS` | `false` | 是否读取可信反代转发的真实 IP |
| `TEAMVIEWER_TRUSTED_PROXY_CIDRS` | 本机与 Docker 私网段 | 可被信任的直连反代地址段 |
| `TEAMVIEWER_TRUSTED_SOURCE_CIDRS` | 回环和自动识别的 Docker 网段 | 可指定敌对显示的直连外部源 IP/CIDR，逗号分隔 |
| `RUST_LOG` | `info` | Rust 日志过滤规则 |
| `TZ` | 系统时区 | 管理统计使用的时区 |

## 反向代理与真实 IP

位置覆盖只接受 `EXTERNAL_SOURCE` 的 `HOSTILE`，普通位置转发不受授权影响。始终信任 `127.0.0.1`、`::1`。未配置时从 Linux 路由表识别 Docker 直连 IPv4 私网；非空配置（如 `172.19.0.4,192.0.2.20/32`）替代自动网段，重启生效。共享网络应指定精确 IP，避免信任无关容器。WebSocket 带转发头时不授权；反代必须写入转发头，否则后端无法区分反代和直连来源。

启用可信代理头时，后端只会在 TCP 直连来源属于 `TEAMVIEWER_TRUSTED_PROXY_CIDRS` 时读取代理头，并按以下优先级选择第一个合法 IP：

1. `CF-Connecting-IP`
2. `X-Real-IP`
3. `X-Forwarded-For`

示例：

```bash
export TEAMVIEWER_TRUST_PROXY_HEADERS=true
export TEAMVIEWER_TRUSTED_PROXY_CIDRS=127.0.0.1/32,::1/128,172.16.0.0/12
docker compose up -d
```

OpenResty / Nginx 示例位于 `deploy/openresty-teamviewer.conf.example`。

### WebTransport 与 QUIC

WebTransport 默认关闭。启用时必须提供 PEM 证书和私钥，后端只热检测并替换证书，不内嵌
ACME。UDP 端口必须直连或在容器/防火墙上显式映射；Nginx 与 OpenResty 不能按普通 HTTP 反代
WebTransport。

单证书（向后兼容）：

```bash
export TEAMVIEWER_WT_ENABLED=true
export TEAMVIEWER_WT_BIND=0.0.0.0:8766
export TEAMVIEWER_WT_CERT_PATH=/app/certs/fullchain.pem
export TEAMVIEWER_WT_KEY_PATH=/app/certs/privkey.pem
```

多证书（域名证书 + IP 证书等）：通过 `TEAMVIEWER_WT_IDENTITIES`（JSON 数组）或 TOML
`identities` 配置，最多 16 张：

```bash
export TEAMVIEWER_WT_IDENTITIES='[
  {"certPath": "/app/certs/fullchain.pem", "keyPath": "/app/certs/privkey.pem"},
  {"certPath": "/app/certs/ip.crt.pem", "keyPath": "/app/certs/ip.key.pem", "default": true}
]'
```

优先级：`TEAMVIEWER_WT_IDENTITIES` > `TEAMVIEWER_WT_CERT_PATH`/`KEY_PATH` > TOML
`identities` > TOML `certPath`/`keyPath`；环境变量任一形式存在时整体替换 TOML 证书配置。

每个 TLS 握手按以下顺序选证书：

1. SNI 精确命中某张证书的 DNS SAN（大小写不敏感）；
2. SNI 泛域名命中（仅最左单标签 `*.example.com`）；
3. `default = true` 标记的证书；
4. 第一张含 IP SAN 的证书；
5. 第一张证书兜底。

浏览器按 IP 直连时因 RFC 6066 不发送 SNI，因此需要一条 `default` 标记或 IP SAN 证书承接。
SNI 未命中任意证书时回退到默认证书并记录 warn 日志。

热轮换按证书独立进行：单张文件读取或解析失败只影响该张（保留旧证书，其余正常轮换）；新证书
有效期落入 `renewWindowSec` 内则拒绝替换并保持旧证书，下个轮询周期复查。

网页与 Java Mod 均可填写 `https://host:8766`。共用 443 端口时，TCP 443 将根路径的 WS Upgrade
转发给 WS 服务，UDP 443 直通 WT 监听器；普通 HTTP/3 服务不一定支持 WebTransport。
证书更新成功只影响新 QUIC 连接，已有连接保留旧 TLS 配置并按客户端重连收敛。

### 裸 QUIC 门（Java mod 直连）

`[quicTransport]`（默认关闭）在独立端口（默认 `8767/udp`）提供裸 QUIC 门，供 Java mod 客户端
直连——浏览器 WebTransport 需要 HTTP/3 + extended CONNECT 封装，裸 QUIC 没有 H3 层，两者
线路互不兼容，因此是并行监听的两扇门。两门共享同一个 relay 核心与同一套 WireEnvelope
应用层语义；裸 QUIC 无 URL path，会话类型由首个握手消息的通道字段自识别。

- ALPN 三套并列：`teamviewrelay/v1`（plain）、`teamviewrelay/v1+zstd`、
  `teamviewrelay/v1+zstd-dict`（压缩套语义见下文"压缩"），rustls 按客户端偏好序选择，
  未知 ALPN 的握手直接拒绝。
- 证书配置与 `[webTransport]` 完全同构（TOML `identities` 数组、`certPath`/`keyPath`、
  环境变量 `TEAMVIEWER_QUIC_IDENTITIES`/`CERT_PATH`/`KEY_PATH`），可与 WT 门共享同一张
  证书；SNI 选择与热轮换逻辑也完全一致。
- 流约定与 WT 门一致：客户端开 1 条双向流上行、服务端开 1 条单向流下行，分帧
  `[varint 长度][payload]`；movement 位置批走 QUIC datagram（RFC 9221）。
- Docker 镜像已 `EXPOSE 8767/udp`，compose 默认映射 `${TEAMVIEWER_QUIC_PORT:-8767}`。

## 房间数据清理

管理页面按“概览 / 流量 / 活跃指标 / 数据管理 / 审计日志”分区。在“数据管理”中可按房间清理压测或废弃数据：房间必须离线，并需要再次输入完整房间名确认。清理范围包括该房间的审计、日/小时活跃行、Tab History、Last Seen 缓存和不再被其他房间引用的身份映射；全局聚合的历史流量无法归属到具体房间，因此始终保留。

## 运行配置

状态超时、广播频率、拥塞降级、Tab History 和同服过滤配置位于：

```text
config/server_state_config.toml
```

该文件通过 `include_str!` 编译进二进制，修改后需要重新构建后端。

战区历史默认保留 7,200 秒，并通过 `battleChunkCacheMaxEntries = 65536` 限制每个房间的最大
区块数。缓存使用无损值共享；达到时间或数量任一上限时淘汰最老区块。

## 性能诊断

### 内存与 CPU Debug 镜像

Debug 监控只在 `memory-debug` Cargo feature 中存在，普通 release 不包含 profiler、采样任务或 Debug API。使用独立 compose overlay 构建并部署：

```bash
docker compose -f docker-compose.yml -f docker-compose.memory-debug.yml up -d --build
docker compose logs -f backend
```

Debug 镜像可通过 `TEAMVIEWER_DEBUG_IMAGE` 指定。服务每 10 秒把资源快照写入
`./data-rust/memory-debug/samples-YYYY-MM-DD.jsonl`，heap 原始 dump、pprof、手动 CPU pprof 和 SVG
火焰图写入 `./data-rust/memory-debug/profiles/`。首次 heap profile 默认在启动 2 分钟后生成；内存相对
上次 profile 增长 8 MiB 时会自动追加抓取。heap 的符号解析由一次性子进程完成，解析缓存不会进入
服务进程 RSS。采样文件持续记录进程、线程和 cgroup CPU，默认不会自动启动进程内 CPU profiler。

登录管理页后可使用以下鉴权接口：

- `GET /admin/api/debug/resources/current`：最近一次资源快照与 profiler 状态。
- `GET /admin/api/debug/resources/profiles`：可下载的 profile 列表。
- `POST /admin/api/debug/resources/profiles/cpu`：手动抓取 30 秒 CPU profile。
- `POST /admin/api/debug/resources/profiles/heap`：手动抓取 heap profile。
- `GET /admin/api/debug/resources/profiles/{filename}`：下载 profile。

本机直接构建等价二进制时使用：

```bash
RUSTFLAGS="-C force-frame-pointers=yes" \
  cargo build --profile memory-debug --features memory-debug
```

Debug overlay 还支持 `TEAMVIEWER_DEBUG_SAMPLE_INTERVAL_SEC`、`TEAMVIEWER_DEBUG_AUTO_CPU_PROFILE`、
`TEAMVIEWER_DEBUG_CPU_TRIGGER_PERCENT`、`TEAMVIEWER_DEBUG_CPU_PROFILE_SEC`、`TEAMVIEWER_DEBUG_MEMORY_GROWTH_MIB`、
`TEAMVIEWER_DEBUG_STARTUP_PROFILE_DELAY_SEC`、
`TEAMVIEWER_DEBUG_PERIODIC_PROFILE_SEC`、`TEAMVIEWER_DEBUG_PROFILE_COOLDOWN_SEC`、
`TEAMVIEWER_DEBUG_RETENTION_DAYS`、`TEAMVIEWER_DEBUG_MAX_PROFILES` 和
`TEAMVIEWER_DEBUG_MAX_DISK_MIB`。默认保留 7 天采样、48 组 profile，并限制 profile 总量为 512 MiB。
设置 `TEAMVIEWER_DEBUG_AUTO_CPU_PROFILE=true` 才会恢复启动、高 CPU 和周期 CPU profile。进程内 CPU
profile 会显著增加常驻符号缓存并短暂干扰业务吞吐；诊断长期内存增长时应保持默认关闭，只在内存样本
收集完成后手动触发。
