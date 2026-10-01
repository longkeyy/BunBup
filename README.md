# BunBup

BunBup 是一个用 Rust 编写的本地优先混合文件搜索引擎。它可以为本机磁盘、共享目录或挂载盘建立增量索引，并通过文件名、目录、元信息、正文和语义向量查找文件。索引数据、模型和正文缓存均保存在本地，原始文件始终只读，也不会生成 Markdown Wiki 副本。

默认模式只读取文件系统属性和轻量 MIME 元信息，并为文件名、目录和元信息建立全文索引。这种模式不打开文件正文、不运行 OCR，也不下载向量模型，适合先为大规模文件目录建立快速、低成本的检索入口。正文、OCR 和向量能力可以按项目显式开启。

## 功能概览

| 能力 | 状态 | 说明 |
| --- | --- | --- |
| 元信息索引 | 已实现 | 索引文件名、目录、扩展名、大小、修改时间和 MIME 元信息 |
| 增量扫描 | 已实现 | 自动跳过未变化文件，批量刷新扫描状态 |
| 全文检索 | 已实现 | 支持文件名、目录、元信息和可选正文全文通道 |
| 正文提取 | 已实现 | 可选 Xberg 或 AnyDoc，并支持失败回落 |
| OCR | 已实现 | 可选 Tesseract OCR，默认关闭 |
| 语义检索 | 已实现 | 使用本地 FastEmbed/ONNX 模型，默认关闭 |
| 混合排序 | 已实现 | 文件名精确匹配优先，并通过加权 RRF 融合检索通道 |
| 自动更新 | 已实现 | 支持前台 `watch` 和项目级后台 daemon |
| MCP 服务 | 已实现 | 支持 stdio、Streamable HTTP 和兼容旧客户端的 SSE |

## MCP 使用

### 内存与会话限制

每个项目的 `.bunbup/config.toml` 支持以下设置，旧配置未填写时也会使用这些默认值：

```toml
[storage]
block_cache_mb = 1024

[services]
session_idle_ttl_secs = 1800
max_sessions = 256
```

也可以通过命令修改：

```bash
bunbup -p /data/share config set storage.block_cache_mb 1024
bunbup -p /data/share config set services.session_idle_ttl_secs 1800
bunbup -p /data/share config set services.max_sessions 256
```

`block_cache_mb` 的单位为 MiB，限制每个项目数据库实例的块缓存容量，适用于 RocksDB 和 SurrealKV；它覆盖数据库按整机内存比例计算的默认值。缓存满时由数据库淘汰条目，不为磁盘块缓存额外设置 TTL。这个参数不是进程总内存上限，数据库写缓冲、索引图、模型、文件提取与分块仍会占用额外内存；多个项目的预算相加。

`session_idle_ttl_secs` 根据客户端请求刷新会话活动时间，SSE 心跳不延长会话；到期后客户端需要重新建立会话。旧 SSE 连接断开后会立即清理。`max_sessions` 限制每个项目的 Streamable HTTP 与旧 SSE 会话总数，消息队列也有固定容量，以便在消息积压时施加背压。

这些设置在启动时读取，修改后须重启对应服务。中央 `server run --config /etc/bunbup/server.toml` 的配置文件是项目注册表；上述设置应写在注册项目的 `.bunbup/config.toml` 中。

MCP 暴露 `search_files`、`list_files`、`read_file` 和 `index_status` 四个只读工具。`read_file` 只接受索引中的 `file_id`，不能读取数据源之外的任意路径。

本地客户端通常使用 stdio：

```json
{
  "mcpServers": {
    "documents": {
      "command": "bunbup",
      "args": ["-p", "/data/doc1", "mcp", "stdio"]
    }
  }
}
```

需要远程访问时启动 HTTP 服务。启动后会立即执行一次增量扫描，并按项目的 `watch.interval_secs` 持续更新索引：

```bash
# 自动从 10604 开始选择可用端口，并记住成功端口
bunbup -p /data/doc1 mcp serve -b 0.0.0.0

# 固定端口和 token；固定端口被占用时直接失败
bunbup -p /data/doc1 mcp serve -b 0.0.0.0 -P 10610 -t 'secret'
```

现代客户端连接 `http://主机:端口/mcp?token=secret`（Streamable HTTP），旧客户端连接 `http://主机:端口/sse?token=secret`。token 为空时允许匿名访问。

### 将 `192.168.3.19:/data/share` 作为远程 MCP

一个项目单独开放一个端口时使用独立模式，不需要执行 `server add`。下面的命令不会注册 systemd 服务：

```bash
ssh root@192.168.3.19

# 前台启动，便于先观察日志和验证连接
bunbup -p /data/share mcp serve \
  -b 0.0.0.0 \
  -P 10604 \
  -t 'replace-with-a-long-random-token'
```

服务启动后，Streamable HTTP 地址是：

```text
http://192.168.3.19:10604/mcp?token=replace-with-a-long-random-token
```

Codex 可以直接添加这个地址：

```bash
codex mcp add bunbup-share \
  --url 'http://192.168.3.19:10604/mcp?token=replace-with-a-long-random-token'

codex mcp list
```

其它支持 Streamable HTTP 的 MCP 客户端选择 `Streamable HTTP` 传输并填写同一个 URL。只支持旧 SSE 的客户端填写：

```text
http://192.168.3.19:10604/sse?token=replace-with-a-long-random-token
```

确认前台运行正常后，可以在不注册系统服务的情况下用 `nohup` 保持进程：

```bash
mkdir -p /data/share/.data/logs /data/share/.data/runtime

nohup bunbup -p /data/share mcp serve \
  -b 0.0.0.0 \
  -P 10604 \
  -t 'replace-with-a-long-random-token' \
  > /data/share/.data/logs/mcp.log 2>&1 < /dev/null &

echo $! > /data/share/.data/runtime/mcp.pid
```

检查监听和日志：

```bash
ss -ltnp | grep 10604
tail -f /data/share/.data/logs/mcp.log
```

停止独立 MCP 进程：

```bash
kill "$(cat /data/share/.data/runtime/mcp.pid)"
```

HTTP/SSE 进程运行期间会立即执行一次增量扫描，之后按照项目的 `watch.interval_secs` 周期继续扫描；索引更新时仍可检索。token 会保存在项目的 `.bunbup/config.toml` 中，请限制该文件的读取权限。

多个索引可以由一个集中服务统一提供。配置只保存索引清单和 token，索引仍留在各项目目录：

```bash
sudo bunbup server add /data/doc1 -n doc1 -t token1
sudo bunbup srv add /data/doc2 -n doc2 -t token2
sudo bunbup server ls
sudo bunbup server run -b 0.0.0.0 -P 10604
```

对应地址为 `/doc1/mcp?token=token1`、`/doc1/sse?token=token1`、`/doc2/mcp?token=token2` 和 `/doc2/sse?token=token2`。`server remove`（缩写 `server rm`）只移除清单项，不删除源文件、项目配置或索引。

## 快速开始

解压下载的发布包后，可以直接在当前目录运行，也可以先安装到系统命令目录：

```bash
# macOS / Linux：默认复制到 /usr/local/bin/bunbup
sudo ./bunbup install
bunbup --version

# 没有 sudo 时安装到用户目录；请确保该目录已经在 PATH 中
./bunbup install --dir "$HOME/.local/bin"

# 删除默认安装位置中的程序
sudo bunbup uninstall
```

`install --force` 会替换目标位置的旧版本。若使用了自定义目录，卸载时传入相同目录，例如 `bunbup uninstall --dir "$HOME/.local/bin"`。发布包中的 `lib/` 包含 Microsoft 官方 ONNX Runtime；安装时会在 Unix 上复制到与安装前缀对应的 `lib/bunbup`（默认 `/usr/local/lib/bunbup`），Windows 上复制到 `bunbup.exe` 同目录，卸载时一并清理。也可以用 `ORT_DYLIB_PATH` 显式指定其它兼容的 ONNX Runtime 动态库。安装和卸载不会删除项目的 `.bunbup`、旧项目的 `.data` 或原始文件。

不安装也可以直接使用解压目录中的 `./bunbup`。最简单的方式是让资料目录同时作为项目目录：

```bash
bunbup init /path/to/documents
bunbup -p /path/to/documents index
bunbup -p /path/to/documents search "项目文件名" --explain
bunbup -p /path/to/documents status
```

未指定 `--source` 时，如果项目中存在 `raw/`，BunBup 只索引 `raw/`；否则索引项目当前目录。配置和新建索引统一保存在 `.bunbup/`，不会混入检索结果。

需要把索引放到另一个目录时，`--project`（缩写 `-p`）指定配置和索引所在的项目目录，`--source`（缩写 `-s`）指定实际扫描的资料目录：

```bash
mkdir -p "$HOME/bunbup-test"
bunbup -p "$HOME/bunbup-test" init -s /path/to/documents
```

常用命令速查：

| 命令 | 用途 |
| --- | --- |
| `bunbup init <目录>` | 初始化目录；优先索引其中的 `raw/`，不存在时索引目录本身 |
| `bunbup -p <项目> init -s <资料目录>` | 将索引与资料目录分开放置 |
| `bunbup index` | 首次建立索引，之后自动执行增量更新 |
| `bunbup search "关键词"` | 执行混合检索 |
| `bunbup search "关键词" --mode meta` | 只查询文件名、目录和元信息 |
| `bunbup search "关键词" --body` | 在单次查询中加入已启用的正文通道 |
| `bunbup grep "文本"` | 在已提取的正文缓存中匹配文本 |
| `bunbup status` | 查看索引状态、进度和记录数量 |
| `bunbup watch` | 前台持续扫描并增量更新 |
| `bunbup watch -d` | 启动项目级后台索引 daemon |
| `bunbup daemon status` | 查看 daemon 和当前索引进度 |
| `bunbup config list` | 查看所有配置项、当前值和取值范围 |
| `bunbup lint` | 检查配置、缓存和索引完整性 |
| `bunbup -p <项目> mcp stdio` | 为本地 MCP 客户端启动 stdio 服务 |
| `bunbup -p <项目> mcp serve` | 启动 Streamable HTTP 与 SSE 服务 |

只有启用向量索引后才需要执行 `bunbup model pull`；metadata-only 默认流程不下载模型。

正文索引默认关闭，此时不会调用 Xberg、AnyDoc 或 OCR，不写正文缓存、不分块，也不建立任何向量；仅建立文件名、目录和轻量元信息全文索引。初始化时传入 `--body` 才启用正文链路，`--vector` 显式启用身份向量：

```bash
bunbup --project "$HOME/bunbup-test" init \
  --source /path/to/documents \
  --body \
  --body-engine anydoc

# 启用正文与 OCR；OCR 语言默认是 chi_sim 和 eng
bunbup --project "$HOME/bunbup-test" init \
  --source /path/to/documents \
  --body \
  --ocr \
  --vector
```

## 配置可选能力

配置可以通过 CLI 查看和修改，无需手动编辑 TOML：

```bash
# 查看所有配置项和当前值
bunbup config list
bunbup config show

# 开启正文全文检索
bunbup config enable index.fulltext.body search.fulltext.body

# 开启身份和正文向量检索
bunbup config enable index.vector.identity search.vector.identity
bunbup config enable index.vector.body search.vector.body

# 使用 AnyDoc 提取正文并开启 OCR
bunbup config set index.body.engine anydoc
bunbup config enable ocr
bunbup config set extraction.ocr_languages chi_sim,eng

# 关闭正文能力
bunbup config disable index.body
```

`config set` 同时接受 `KEY VALUE` 和 `KEY=VALUE`。开启正文全文或正文向量会自动开启正文提取；关闭 `index.body` 会同时关闭并清理正文全文、正文向量和正文检索。修改配置后执行 `bunbup index` 应用变更，后台 daemon 则会在下一轮扫描时应用。

## 建立和更新索引

可以索引整个项目，也可以只更新指定子目录：

```bash
bunbup --project /path/to/project init --source /path/to/documents
bunbup --project /path/to/project index /path/to/one/subtree
```

`index` 不要求选择全量或增量：第一次运行会导入全部资料，以后自动跳过未变化文件。指定路径时只更新该路径；不指定路径时扫描所有已配置的数据源，并在完整扫描成功后清理已经不存在的文件记录。

可以在资料目录及其子目录中放置 `.bunignore`，语法与 `.gitignore` 相同，支持注释、目录规则、通配符和 `!` 重新包含：

```gitignore
*.tmp
*.bak
private/
!private/README.txt
```

`.bunbup/`、`.data/`、`.bunignore` 和实际索引目录始终不会被索引。已有项目继续使用其 `config.toml` 中记录的 source 和 `.data`，不会自动移动大型索引。

索引时默认显示当前阶段、完成比例、已更新/未变化/失败数量、耗时和 ETA。可以在另一个终端执行 `bunbup status` 查看进度。

```bash
# 强制动态进度、关闭输出，或输出 JSON Lines
bunbup index --progress always
bunbup index --progress never
bunbup index --progress json --progress-interval 10
```

`--progress` 支持 `auto`、`always`、`never` 和 `json`，`--progress-interval` 控制非交互模式的进度输出间隔。

## 自动更新

`watch` 启动后会立即扫描一次，之后按配置的间隔持续执行增量更新。

```toml
[watch]
interval_secs = 60
```

```bash
# 前台运行，Ctrl-C 会在当前扫描结束后安全退出
bunbup --project "$HOME/bunbup-test" watch

# 临时覆盖扫描间隔
bunbup --project "$HOME/bunbup-test" watch --interval 300

# 项目级后台运行；-d 是 daemon start 的快捷方式
bunbup --project "$HOME/bunbup-test" watch -d
bunbup --project "$HOME/bunbup-test" daemon status
bunbup --project "$HOME/bunbup-test" daemon restart
bunbup --project "$HOME/bunbup-test" daemon stop
```

BunBup 的 daemon 是项目级后台进程，不注册 systemd、launchd 或 Windows 服务，也不增加另一套索引配置。它始终读取项目已有的 `.bunbup/config.toml`，包括 `[watch].interval_secs`；因此 `watch -d` 不接受临时 `--interval`，需要永久调整时修改项目配置。

每个项目只能运行一个 daemon。`daemon stop` 默认会等待当前文件处理完成后安全退出；需要调整等待时间或允许超时后强制停止时，可以使用：

```bash
# 最多等 120 秒完成当前文件
bunbup --project "$HOME/bunbup-test" daemon stop --timeout 120

# 超时后才允许强制终止
bunbup --project "$HOME/bunbup-test" daemon stop --timeout 120 --force
```

daemon 当前支持 macOS 和 Linux。

## 检索

`search` 支持以下模式：

- `hybrid`：默认融合已启用的文件名、目录名和元信息全文通道；启用身份向量后再加入身份语义，传入 `--body` 后加入已配置的正文通道。
- `meta`：只搜索文件名、目录名和元信息。
- `fulltext`：搜索已启用的文件名、目录、元信息和可选正文全文通道；正文需要 `--body`。
- `grep`：在正文缓存中做字面匹配。
- `semantic`：搜索已启用的身份向量；传入 `--body` 后可同时搜索正文分块向量。

混合模式始终优先精确文件名，然后按各个已启用通道的权重做加权 RRF。显式加入正文后，再融合已启用的 grep、正文全文和正文语义。权重可在 `.bunbup/config.toml` 的 `[search]` 中调整。

`[search].body_enabled` 默认是 `false`，即使已经建立正文索引也不会在普通查询中使用。`--body` 为单次查询打开正文门控，`--no-body` 可临时覆盖持久化开启；具体使用哪些正文通道仍由 `search.fulltext.body`、`search.vector.body` 和 `search.grep_body` 决定。独立 `bunbup grep` 要求正文缓存和 grep 检索均已启用。

## 模型与提取

默认配置不建立向量。需要语义检索时，初始化项目时传入 `--vector`，然后下载本地模型并建立索引：

```bash
bunbup --project "$HOME/bunbup-test" model pull
bunbup --project "$HOME/bunbup-test" index
```

向量模型通过 FastEmbed/ONNX 在本机运行，不依赖外部在线推理服务。

模型下载会断点续传，并在连接中断时自动重试。网络环境需要 Hugging Face 镜像时可在运行时指定，无需重新编译：

```bash
HF_ENDPOINT=https://hf-mirror.com bunbup model pull
```

正文关闭时 BunBup 完全不调用 Xberg、AnyDoc 或 OCR，仅根据路径和文件系统属性生成轻量 MIME 元信息。正文开启后可选择 Xberg 或 AnyDoc 作为主引擎；主引擎失败或不支持格式时默认回落到另一个。OCR 仍默认关闭，显式开启后默认语言是简体中文 `chi_sim` 与英文 `eng`：

```bash
bunbup init --source /path/to/documents --body --body-engine anydoc --ocr
```

也可以为已有项目修改配置，再执行普通增量索引：

```bash
bunbup config enable index.body
bunbup config set index.body.engine anydoc
bunbup config set index.body.fallback true
bunbup config enable ocr
bunbup index
```

AnyDoc 不支持或提取失败时默认回落到 Xberg，Xberg 作为主引擎时也会在失败后尝试 AnyDoc。解析正文失败不会丢失文件名和元信息记录。中文 OCR 需要系统安装 Tesseract 的 `chi_sim` 语言包，英文需要 `eng`。
