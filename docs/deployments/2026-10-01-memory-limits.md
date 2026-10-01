# 2026-10-01 BunBup 内存限制更新

部署主机：`192.168.3.19`（`llm`）。服务：`bunbup.service`，命令为 `/usr/local/bin/bunbup server run --config /etc/bunbup/server.toml`。

部署代码提交：`678759b`。版本号保持 `0.2.1`，以提交及校验值识别此次更新。

## 生效配置

中央注册项目为 `share`，项目目录 `/data/share`。以下参数已写入 `/data/share/.bunbup/config.toml`：

```toml
[storage]
block_cache_mb = 1024

[services]
session_idle_ttl_secs = 1800
max_sessions = 256
```

线上实际存储引擎为 SurrealKV，活动代保持 `gen-1786084328885`。启动日志确认 `engine=surrealkv block_cache=1024 MiB`。缓存参数是每个项目数据库实例的块缓存预算，不是进程总内存硬上限；扫描、数据库写缓冲等仍会占用额外内存。会话限制覆盖 Streamable HTTP 和旧 SSE；旧 SSE 断开立即清理，现代 HTTP 会话在服务终止、显式关闭或闲置到期后清理，消息队列有界。

## 验证

- 本地 43 个单元测试、5 个集成测试通过，Clippy 检查通过。
- 真实 HTTP 检查通过：现代 MCP 初始化、会话容量、闲置到期、两种传输共享容量及 SSE 断开释放容量。
- Linux 成品在 Debian 12 容器中通过校验、启动及两种存储引擎的索引、状态和查询检查。
- 线上 MCP 初始化、四个工具清单及 `index_status` 调用成功：418,944 个文件，正文块及向量记录均为 0。
- 重启后整机已用内存约 117 GiB；更新后核对时约 121 GiB，可用内存约 381 GiB。
- 更新后进程 RSS 首次快照约 5.1 GiB；随后检查为 6,680,344 KiB（约 6.4 GiB），进程峰值约 6.9 GiB，服务运行中且自动重启次数为 0。整机随后已用约 126 GiB，可用约 376 GiB。此为部署后的短期观察，不代表长期运行峰值或整个进程的硬性内存保证。

## 更新包与回退

更新包：`dist/bunbup-678759b-x86_64-unknown-linux-gnu.tar.gz`。

- 更新包 SHA-256：`fe97008bd1a4e807d659c2a2e9b9c54fba42789a9ffb712eb8ec2049a5666a1b`
- 已安装程序 SHA-256：`9136a706509c8448f98fcc839b11056ac563d2498107337f8dfa37ff1c469712`

服务器备份：`/var/backups/bunbup/20261001T074325Z-pre-678759b`。包含旧程序、注册表、项目配置、服务单元和 ONNX Runtime 库，目录权限为 0700。此次更新替换程序及配套运行库，并设置上述参数；索引目录未重建。

构建使用 Rust 1.95 与 Zig 交叉编译，目标为 `x86_64-unknown-linux-gnu.2.36`。跨平台构建中的 jemalloc 归档由 LLVM ar 重建，并通过 `JEMALLOC_OVERRIDE` 接入最终链接；成品已通过上述 Linux 运行检查。
