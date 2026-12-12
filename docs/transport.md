# 协议兼容与压缩

[返回首页](../README.md)

标准业务入口为 `/`，使用已有 Protobuf 首帧握手识别身份，无额外探测或重定向。新增能力通过握手协商，不增加角色专属路径。
历史兼容（Legacy）：WS `/mc-client`、`/playeresp` 仅接受 Player 握手，`/web-map/ws`、`/adminws` 仅接受 WebMap 握手；
WT 保留 `/web-map/wt`。请先升级后端，再切换客户端。管理接口保持独立。

WT 使用 `https://host:8766`，不要追加 WS 专用的 `/mc-client`。不支持的 WT 路径在 CONNECT 阶段返回 HTTP 404。
连接建立后，若 Player 或 WebMap 协议版本不兼容，后端通过 `HandshakeAck` 返回 `ready=false` 和 `reject_reason`。

## 协议兼容矩阵

服务端当前协议为 `0.9.2`，最低支持 `0.6.1`。握手要求客户端和服务端声明的
`[minimum_compatible_network_protocol_version, network_protocol_version]` 区间相交；实际功能按双方都支持的最高版本选择。

兼容策略集中在 `src/protocol_compat.rs`，领域状态始终使用当前模型，只有连接边界上的 handshake、snapshot、patch、digest
和入站报告会经过 profile 投影。管理后台会显示每个在线连接的 epoch 和命中的规则。

低于 `0.9.2` 的连接通过 `omit_relation_override` 移除位置关系覆盖。低于 `0.9.1` 的连接还命中 `omit_uuid_source`：保留玩家 UUID，在计算补丁和摘要前移除 UUID 来源。离线推导的 UUID 不作为已核实的身份。

| 客户端 epoch | 活跃兼容规则数 | 主要适配 |
| --- | ---: | --- |
| `0.6.1` | 9 | 移除 battle mode、角色、last seen、位置来源和 Tab History；clear-fields 回退；legacy digest |
| `0.6.2` | 8 | 角色、last seen、位置来源、clear-fields、Tab History、legacy digest |
| `0.6.3` | 7 | last seen、位置来源、clear-fields、Tab History、legacy digest |
| `0.6.4` | 6 | 位置来源、clear-fields、Tab History、legacy digest |
| `0.6.5` | 4 | Tab History、legacy digest |
| `0.7.0` | 3 | legacy battle chunk digest |
| `0.7.1` | 2 | 保留实时状态、Tab 历史，不开放关系查询 |
| `0.8.0` | 2 | 支持外部目录和关系查询 |
| `0.8.1` 至 `0.9.0` | 2 | 省略 UUID 来源 |
| `0.9.1` | 1 | 在线、离线及目录记录支持 UUID 来源 |
| `0.9.2` | 0 | 可信外部源可指定位置显示为敌军 |

以后升级协议时，必须同时：新增或更新 epoch 能力、为真实投影登记稳定规则 ID、补边界与摘要向量测试，并确认管理后台能枚举新规则。
提高最低兼容版本时，应在同一提交中删除已不可触发的 epoch、规则和测试。

### 压缩（zstd 压缩套，1.2.0-alpha.6 起）

压缩以"套"为单位在**门原生协商载体**上商定（0 额外 RTT，服务端确认制），全部搭现有
握手便车，不做应用层协商：

- `plain`：流与 datagram 均不压缩；
- `zstd`：可靠流走连续 zstd 分块流（见下），datagram 逐块单帧独立压缩；
- `zstd-dict`：可靠流同 `zstd`，datagram 走字典模式（见下）。

各门的协商载体与当前落地状态：

- **QUIC 门**（ALPN）：`teamviewrelay/v1`（plain）、`teamviewrelay/v1+zstd`、
  `teamviewrelay/v1+zstd-dict`，rustls 按**服务端列表序**取客户端也提供的第一个
  （服务端序即偏好序：zstd-dict 优先），未知 ALPN 拒绝握手；
- **WS 门**（子协议）：`Sec-WebSocket-Protocol` 三套并列 `teamviewrelay.plain.v1`、
  `teamviewrelay.zstd.v1`、`teamviewrelay.zstd-dict.v1`，服务端按偏好序择一并在 101
  响应原样回显（RFC 6455 要求回显取自客户端提供的列表；zstd-dict 在 WS 门下流行为
  与 zstd 一致——无 datagram，客户端按收到 dict 回显即 zstd 流语义解释）。选定
  zstd 套时不协商 permessage-deflate（外层 deflate 对 zstd 输出零收益）；客户端未提供
  teamviewrelay 子协议则维持原 deflate 协商路径（旧客户端零变化）；
- **WT 门**（extended CONNECT 目标 URL 的 query 参数，`?suite=plain|zstd|zstd-dict`）：
  query 是协商的**唯一权威**——浏览器不把 `WT-Protocol` 响应回执暴露给脚本
  （Chromium issue 435589295），响应头协商通道在浏览器侧断裂，故改走两端共享的
  URL。未携带 `suite`、值为空或无法识别时一律取 `zstd-dict`（压缩率最高）；
  服务端仍以裸 token 回显 `WT-Protocol` 响应头，仅作未来浏览器实现协商语义后
  的前向兼容。

可靠流的 zstd 语义是一条**连续 zstd 流的分块切片**：发送端每连接一个持久 CCtx，逐
envelope `write + flush` 保证即时可解码，压缩块作为一帧 payload 走 varint 分帧（WS 门
的压缩块即整条 binary 消息，消息边界天然对齐）；接收端把逐帧压缩块持续喂进同一条持久
DCtx——压缩块边界与 envelope 一一对应，跨帧共享压缩上下文（等效 permessage-deflate
的 context takeover）。解压窗口上限 8 MiB。压缩为**单向语义**：仅下行（服务端→客户端）
压缩，上行恒为 plain varint 分帧（WS 门为 plain 消息）——上行载荷小（握手、命令、回执），
浏览器端解压库 fzstd 仅解压，双向压缩需在用户脚本内嵌完整压缩器，得不偿失。
datagram 不适用该模型（自包含单元，丢弃互不影响）。

datagram 的压缩语义（QUIC/WT 门，`+zstd`/`+zstd-dict` 套）：每块压缩为**一个自包含
zstd 单帧**（无跨 datagram 上下文，丢一块不影响后续），无应用层长度前缀。
`+zstd-dict` 套叠加**字典模式**：服务端用近期 movement 批训练 4 KiB 字典，经门专用
door-control 下行流（服务端第 2 条单向流，开序紧跟状态流）下发 `dict_offer(ID, 内容)`；
客户端完整安装后经自己的第 1 条单向流回 `dict_ready(ID)`；服务端收到 ready 才把该字典
切为压缩当前字典（**激活**）——激活前按独立 zstd 压缩，因果屏障保证字典字节必然先于
用它压缩的任何 datagram 过线。唯一理论竞态（客户端 door-control 安装任务滞后于
datagram 接收）表现为响亮的 zstd 错误，按普通丢包丢帧自愈——movement 下一 tick 全量
重发兜底。字典生命周期防泄漏：每连接只保留 current + previous 两个字典（≤8 KiB），
新 ID 激活即逐出更旧，连接关闭全部释放；字典按连接独立训练，不跨连接共享；重训设
最小间隔（60 秒）+ 条数/字节样本阈值，防重训风暴。`plain`/`+zstd` 套不开启
door-control 流。
