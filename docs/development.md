# 后端构建与测试

[返回首页](../README.md)

## 源码开发

环境要求：

- Rust 1.94+
- Node.js 24+ 与 pnpm（仅管理前端）
- 已初始化的协议 submodule

初始化并验证：

```bash
git submodule update --init --recursive

cd admin-ui
corepack enable
pnpm install --frozen-lockfile
pnpm test
pnpm build
cd ..

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo run --release
```

管理前端开发服务器：

```bash
cd admin-ui
pnpm dev
```

Vite 会把管理 API、SSE 和管理页请求代理到 `127.0.0.1:8765`。

## 压力测试

`scripts/load_test_live.py` 是独立的黑盒协议压测工具，不导入或启动任何 Python 后端。运行时会根据锁定的协议 submodule 在临时目录生成 Python binding；因此需要安装 [uv](https://docs.astral.sh/uv/) 并先初始化 submodule。

对当前 Rust 版本执行远程压测：

```bash
git submodule update --init --recursive

uv run python scripts/load_test_live.py \
  --url http://192.0.2.10:2052/mc \
  --stages 10,20,40 \
  --stage-duration 300 \
  --report-hz 10 \
  --allow-remote \
  --expected-build team-view-relay-rust-v1.2.0-alpha.3-proto0.8.0
```

`--expected-build` 必须与目标 `/health` 返回的 `buildVersion` 完全一致，而不是 Docker tag。可先检查：

```bash
curl http://192.0.2.10:2052/mc/health
```

默认压测房间为 `load-benchmark-v3`，脚本拒绝使用 `default` 房间。每档用户数会创建等量的 Mod 上报端和 Web 消费端，外加一个全局上报源，所以 `10,20,40` 分别对应 21、41、81 条 WebSocket 连接。

## 项目结构

```text
.
├── src/                         Rust 后端源码与测试
├── migrations/                  SQLite migration
├── config/                      服务端状态配置
├── admin-ui/                    Vue 管理页面及 Vitest 测试
├── deploy/                      反向代理配置示例
├── docs/                        设计与演进文档
├── scripts/                     独立黑盒压测工具
├── third_party/
│   └── TeamViewRelay-Protocol/  commit 锁定的共享协议 submodule
├── Cargo.toml
├── Dockerfile
└── docker-compose.yml
```

## 协议依赖

共享协议源固定来自：

```text
third_party/TeamViewRelay-Protocol/proto/teamviewer/v1/teamviewer.proto
third_party/TeamViewRelay-Protocol/proto/teamviewer/door/v1/door.proto
```

仓库不会复制或手改 `.proto`。Rust binding 由 `build.rs` 在 Cargo 构建时生成到 `OUT_DIR`，不提交生成产物。

协议升级必须显式锁定 tag 或 commit：

```bash
git -C third_party/TeamViewRelay-Protocol fetch --tags
git -C third_party/TeamViewRelay-Protocol checkout proto/vX.Y.Z
git add third_party/TeamViewRelay-Protocol

cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```
