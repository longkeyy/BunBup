# BunBup

BunBup 是一个本地优先的混合文件搜索引擎。它读取原始资料，使用 Xberg 提取正文与元信息，将全文索引和向量索引写入嵌入式 SurrealDB，并通过 Rust CLI 返回结果。原始文件始终只读，不生成 Markdown Wiki 副本。

## 三层模型

- Raw：用户指定的原始文件，默认扫描 `raw` 和 `data/raw`。
- Derived：`.data` 中的正文缓存、标签、分块、全文索引和向量。
- Intent：`.bunbup/config.toml`、`.bunbup/schema.yaml` 与 `.bunbup/purpose.md`，描述索引结构、项目目的和检索策略。

对应的操作是 Ingest、Query 和 Lint。HTTP 与 MCP 服务参数已经保留，首版只提供 CLI。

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

`install --force` 会替换目标位置的旧版本。若使用了自定义目录，卸载时传入相同目录，例如 `bunbup uninstall --dir "$HOME/.local/bin"`。安装和卸载只复制或删除程序自身，不会删除项目的 `.bunbup`、`.data` 或原始文件。

不安装也可以直接使用解压目录中的 `./bunbup`。下面用一个独立项目索引并查询指定资料目录：

```bash
mkdir -p "$HOME/bunbup-test"
bunbup --project "$HOME/bunbup-test" init --source /path/to/documents
bunbup --project "$HOME/bunbup-test" model pull
bunbup --project "$HOME/bunbup-test" index
bunbup --project "$HOME/bunbup-test" search "向量数据库" --explain
bunbup --project "$HOME/bunbup-test" grep "SurrealDB" -F -i
bunbup --project "$HOME/bunbup-test" status
bunbup --project "$HOME/bunbup-test" lint
```

全文索引和向量索引默认都启用。若项目只需要文件名、目录、元信息、grep 或正文全文中的一部分能力，在初始化时持久化关闭：

```bash
bunbup --project "$HOME/bunbup-test" init \
  --source /path/to/documents \
  --no-vector

# 同时关闭正文全文和向量索引
bunbup --project "$HOME/bunbup-test" init \
  --source /path/to/documents \
  --no-fulltext \
  --no-vector
```

对应配置如下；修改后下一次 `index` 会通过 pipeline signature 自动更新受影响记录：

```toml
[index]
fulltext = true
vector = true
extraction_workers = 4
queue_capacity = 2

[search]
fulltext_enabled = true
semantic_enabled = true
```

`extraction_workers` 控制同时进行正文提取、分块和全文分词的文件数，默认取可用 CPU 核心数的一半且最多为 4。`queue_capacity` 控制等待下游 Embedding 和数据库写入的预取任务数。Embedding 始终复用一个模型实例，数据库也保持单写入器；调整这两个并发参数不会触发文件重新索引。

指定项目与数据源：

```bash
bunbup --project /path/to/project init --source /path/to/documents
bunbup --project /path/to/project index /path/to/one/subtree
```

`index` 不要求用户选择全量或增量：第一次运行会导入全部资料，以后自动跳过未变化文件，只更新内容或处理配置发生变化的记录。显式路径索引只更新该路径，不会删除其它索引记录；未指定路径时会扫描全部配置根目录，并在完整扫描成功后删除已经不存在的记录。

索引时默认会显示当前阶段、完成比例、已更新/未变化/失败数量、并发任务数、分块数、耗时和 ETA。终端中使用单行动态进度，输出被重定向时每 5 秒写一条心跳日志；进度同时原子保存到 `.data/index-state.json`，因此另一个终端执行 `bunbup status` 不需要等待 SurrealDB 锁即可看到当前扫描状态。

```bash
# 强制动态进度、关闭输出，或输出 JSON Lines
bunbup index --progress always
bunbup index --progress never
bunbup index --progress json --progress-interval 10
```

`--progress` 支持 `auto`、`always`、`never` 和 `json`，`--progress-interval` 控制非交互心跳间隔。无论是否打印，状态文件都会更新。

## 自动更新

`watch` 在前台持续运行：启动后立即扫描一次，之后按间隔重新加载配置并扫描。普通文件先比较 `size + mtime + pipeline signature`；完全相同则只刷新 `last_seen_at_ms`，任一项变化才重新抽取正文、元信息、标签和向量。抽取后的正文 hash 用作缓存标识，不会为检测变化额外读取一遍大文件。只有无遍历和处理错误的完整扫描才会清理未发现记录，避免目录权限错误或临时磁盘断开造成误删。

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

每个项目只有一个 daemon：进程在整个生命周期持有 `.data/runtime/daemon.lock` 的操作系统文件锁，重复启动会直接报出已有 PID。启动命令会等待子进程取得锁并写入 ready 状态后才返回成功。`daemon stop` 发送 SIGTERM，停止派发新文件并等待已经开始的提取、Embedding 和数据库写入完成；默认最多等待 60 秒，只有显式传入 `--force` 才会在超时后发送 SIGKILL。日志追加到 `.data/logs/daemon.log`。

```bash
# 最多等 120 秒完成当前文件
bunbup --project "$HOME/bunbup-test" daemon stop --timeout 120

# 超时后才允许强制终止
bunbup --project "$HOME/bunbup-test" daemon stop --timeout 120 --force
```

daemon 当前支持发布矩阵中的 macOS 和 Linux。崩溃后的锁由操作系统自动释放，残留锁文件不会阻止再次启动；自动拉起仍应交给外部进程管理器，`daemon restart` 是显式的优雅重启。

因此核心链路可归纳为：首次 `index` 完成导入，`search/grep` 完成查询，后续 `index/watch` 完成自动更新；`lint` 是 Raw、Derived、Intent 三层之外的完整性检查入口。

Windows 版本后续可使用同样的 `bunbup.exe install` 命令，默认目标是 `%LOCALAPPDATA%\Programs\BunBup\bin\bunbup.exe`，并将该目录加入用户 PATH；也可以直接把 `bunbup.exe` 放到工作区并用 `.\bunbup.exe` 运行。`uninstall` 会移除程序和对应的用户 PATH 项。

## 检索

`search` 支持以下模式：

- `hybrid`：文件名、目录名、元信息、grep、全文和语义结果加权融合。
- `meta`：只搜索文件名、目录名和元信息。
- `fulltext`：只搜索提取后的正文全文。
- `grep`：在正文缓存中做字面匹配。
- `semantic`：搜索文件身份向量和正文分块向量。

混合模式优先精确文件名，然后按文件名、目录、元信息、grep、全文、语义的默认权重做加权 RRF。权重可在 `.bunbup/config.toml` 的 `[search]` 中调整。

默认 `hybrid` 会自动混合项目中已建立且在 `[search]` 中启用的索引；没有向量数据时不会加载 embedding 模型。将 `fulltext_enabled` 或 `semantic_enabled` 持久化设为 `false` 可以保留索引但停止对应检索通道。显式请求被关闭的 `--mode fulltext` 或 `--mode semantic` 会返回清晰错误。

## 模型与提取

默认 embedding 是 `sentence-transformers/all-MiniLM-L6-v2`，通过 FastEmbed/ONNX 在 Rust 进程内运行，维度为 384，不依赖 Ollama。当前支持 `AllMiniLML6V2` 和量化的 `AllMiniLML6V2Q` 两个 variant，通过 `[embedding]` 配置选择。

模型下载会断点续传，并在连接中断时自动重试。网络环境需要 Hugging Face 镜像时可在运行时指定，无需重新编译：

```bash
HF_ENDPOINT=https://hf-mirror.com bunbup model pull
```

标签默认由文件名、目录、元信息和正文生成候选，再通过 embedding 相关度和 MMR 去重，不调用 LLM。将 `enrichment.mode` 改成 `lexical` 可以跳过标签候选向量以加快索引，同时保留用于语义检索的文件与正文向量。

可选的 Ollama 增强器可以用小型 LLM 扩展标签。默认策略仍是 `never`，所以基础索引和语义检索不依赖 Ollama。启用方式：

```toml
[enrichment]
llm_policy = "always" # never, fallback, always
llm_provider = "ollama"
llm_model = "qwen3.5:0.8b"
llm_endpoint = "http://127.0.0.1:11434"
llm_timeout_secs = 60
llm_max_content_chars = 4000
llm_keep_alive = "5m"
```

```bash
bunbup model pull --llm
bunbup index
```

`fallback` 只在本地标签数量不足时调用 LLM，并在服务不可用时继续索引；`always` 会处理每个变更文件，调用失败时报告错误。Qwen3.5 官方最小模型是 `qwen3.5:0.8b`，不存在 `qwen3.5:0.6b`；如需测试 0.6B，可将模型名改成另一个真实存在的 Ollama 模型，例如 `qwen3:0.6b`。

Xberg 负责文本、PDF、Office、Excel、HTML、XML 和图片 OCR。音频与视频在首版禁用，但配置和 schema 中保留了扩展位。OCR 需要系统可用的 Tesseract 及相应语言包。

## 数据目录

```text
.bunbup/
  config.toml
  schema.yaml
  purpose.md
.data/
  ACTIVE
  cache/extracted/
  generations/<generation>/db/
  index-state.json
  logs/daemon.log
  models/fastembed/
  runtime/daemon.json
  runtime/daemon.lock
```

文件内容或抽取、分块、embedding、标签配置发生变化时，增量索引会根据 pipeline signature 自动重建对应记录。

嵌入式 SurrealKV 同一项目同一时刻由一个进程持有数据库锁。`[storage].lock_timeout_secs` 默认是 `30`：CLI 查询若恰好遇到 `watch` 扫描，会等待锁释放而不是立即失败；`status` 与 `daemon status` 直接读取旁路状态文件，不会为查看进度抢数据库锁。长时间扫描期间需要稳定并发查询时，应使用后续预留的同进程 HTTP/MCP 服务接口。

## 发布构建

本机发布矩阵：

```bash
scripts/build-release.sh all
```

也可以只构建一个 target：

```bash
scripts/build-release.sh aarch64-apple-darwin
scripts/build-release.sh x86_64-unknown-linux-gnu
```

首批发布矩阵只包含 macOS arm64 和 Linux x86_64。Linux 构建使用固定的 Rust 1.95、Ubuntu 24.04 和 GCC 13 容器，默认串行编译以适配 8GB Docker 内存，产物要求 glibc 2.39 或更高版本。脚本仍可显式构建 Linux arm64 和 Windows x86_64 MSVC，Windows 目标机需要 Microsoft Visual C++ 2015-2022 Redistributable。产物和 `SHA256SUMS` 写入 `dist/`。当前 ONNX Runtime 已停止发布 Intel macOS 预编译库，因此 `x86_64-apple-darwin` 不在发布矩阵中。
