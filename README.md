# yspl-rs

央视频（YSP）直播网关的 **Rust 全量 1:1 重写**，基线为原版 `yspl-v0.1.0.py`（v0.1.0）。
所有协议、状态机、路由、持久化格式（`device-state-rs.json` / `proxy-cache-state-rs.json`）、
CLI 参数与 HTTP 行为均与 Python 版逐字节对齐；`/engine_proxy` 回退按原版保留。

## 内嵌 Web WASM 引擎（无需 Node）

原版 Web WASM 引擎 `ysp-engine.js`（约 1.3MB，内嵌 KEYGEN / TICKET 两个 WASM 模块）已
1:1 重写进 Rust（`src/web_engine.rs`）：

- 两个 WASM 二进制经 `include_bytes!` 内嵌（`wasm/keygen.wasm`、`wasm/ticket.wasm`），
  运行时由 **wasmi**（纯 Rust 解释器，无 JIT）执行，JS 胶水逻辑（heap / malloc / wbindgen 桥接）全部以 Rust 重写；
- 密钥与票据生成（rnd / yspsdksign / yspticket / cKey）输出与 Node 原版逐字节一致
  （ticket 尾部为微秒时间戳，按设计每次不同）；
- 引擎 HTTP 服务（`/health`、`/all.m3u`、`/segment`、`/live/{slug}.m3u8`、
  `/{slug}.m3u8`、`/replay-segment.ts` 网关代理）在同一进程内以 axum 提供，
  端口仍为 `--engine-port`（默认 8787）；
- 不再查找 `ysp-engine.js`，也不再要求系统安装 Node.js。

## 与 Python 版对比

| 维度 | Python + Node | Rust |
|---|---|---|
| 进程 | Python + Node 双进程 | 1（Web WASM 引擎已内嵌，无需 Node） |
| 并发 | ThreadingHTTPServer 每请求一线程 | tokio 异步 |
| 手写密码学 | 纯 Python AES-GCM/RSA-OAEP/TEA | `aes-gcm` / `rsa` / 自写 TEA（对拍对齐） |
| 镜像 | python:3.12-alpine ~100MB | distroless 静态 ~10MB |
| 产物 | — | 单二进制，amd64/arm64 musl |

## 构建与运行

```bash
cargo build --release
./target/release/yspl 8767 --data-dir ./data
# 参数与 Python 版一致：PORT（位置参数）、--bind、--data-dir、--cache-mb、--no-4k、--engine-port 等
# 4K/8K 高码率默认关闭（全频道 1080p）；需要时加 --enable-4k（或 YSP_ENABLE_4K=1）
# --only-4k 表示仅 4K/8K 频道走设备协议（隐含启用）；--no-4k 始终优先
```

Docker：

```bash
docker compose up -d        # 端口 8767，数据卷 /app/data
```

数据目录可直接复用 Python 版的 `/app/data` 卷（JSON 格式与键序完全兼容）。

## 模块对应

| Rust 模块 | Python 对应 |
|---|---|
| `src/main.rs` | `main()` + argparse |
| `src/server.rs` | `Handler(BaseHTTPRequestHandler)` 全部路由 |
| `src/resolver.rs` | `Resolver`（会话轮换/防抖/配额/SWR/400 自愈） |
| `src/protocol.rs` | app/start、cloud、live、VDN、心跳、JCE/bk 取流 |
| `src/jce.rs` | JCE(Tars) TLV + QMF 封包 + cKey(TEA) |
| `src/crypto/` | 手写 AES-GCM / RSA-OAEP / TEA（crate 实现，语义对拍） |
| `src/device.rs` | 设备指纹模板池 + `device-state-rs.json` |
| `src/hls.rs` | playlist 重写 / TS 代理 / LRU / 时移 / 备用流 |
| `src/state.rs` | `ResolverState` + 全局锁 + TS 缓存 + 高码率锁 |
| `src/channels*.rs` | 64 频道表 + ALIAS_MAP + TVG_IDS（脚本从源码机械抽取） |
| `src/engine.rs` | 伴生引擎拉起 + `/engine_proxy` 回退（原版保留） |

## CI

`.github/workflows/ci.yml`：`cargo clippy --locked -D warnings` + `cargo test`，
矩阵 `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`，产物附到 Release。

## 测试

```bash
cargo test    # 36 项：b64/JCE/cKey/指纹/别名/TS 链路/持久化键序等对拍
```

## 声明

本项目仅为原版 yspl 的语言迁移，用途与授权范围同原版；取流稳定性取决于上游协议与风控，与语言无关。
