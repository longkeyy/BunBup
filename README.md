# BunBup

BunBup 是一个本地优先的混合文件搜索引擎。默认只读取文件系统属性和轻量 MIME 元信息，并为文件名、目录和元信息建立全文索引；向量、正文和 OCR 默认关闭。正文索引需要显式启用，并可选择 Xberg 或 AnyDoc 作为主引擎。原始文件始终只读，不生成 Markdown Wiki 副本。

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

`install --force` 会替换目标位置的旧版本。若使用了自定义目录，卸载时传入相同目录，例如 `bunbup uninstall --dir "$HOME/.local/bin"`。发布包中的 `lib/` 包含 Microsoft 官方 ONNX Runtime；安装时会在 Unix 上复制到与安装前缀对应的 `lib/bunbup`（默认 `/usr/local/lib/bunbup`），Windows 上复制到 `bunbup.exe` 同目录，卸载时一并清理。也可以用 `ORT_DYLIB_PATH` 显式指定其它兼容的 ONNX Runtime 动态库。安装和卸载不会删除项目的 `.bunbup`、`.data` 或原始文件。

不安装也可以直接使用解压目录中的 `./bunbup`。下面用一个独立项目索引并查询指定资料目录：

```bash
mkdir -p "$HOME/bunbup-test"
bunbup --project "$HOME/bunbup-test" init --source /path/to/documents
bunbup --project "$HOME/bunbup-test" index
bunbup --project "$HOME/bunbup-test" search "项目文件名" --explain
bunbup --project "$HOME/bunbup-test" status
bunbup --project "$HOME/bunbup-test" lint
```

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

对应配置如下；修改后下一次 `index` 会通过 pipeline signature 自动更新受影响记录：

```toml
[storage]
data_dir = ".data"
engine = "rocksdb"
write_batch_size = 1000

[index]
extraction_workers = 4
queue_capacity = 2

[index.fulltext]
name = true
directory = true
metadata = true
body = false

[index.vector]
identity = false
body = false

[index.body]
enabled = false
engine = "xberg"
fallback = true

[search]
body_enabled = false
grep_body = false

[search.fulltext]
name = true
directory = true
metadata = true
body = false

[search.vector]
identity = false
body = false

[extraction]
ocr = false
ocr_languages = ["chi_sim", "eng"]
```

配置通过 CLI 查看和修改，无需手动编辑 TOML：

```bash
# 第一次使用先查看全部可用键、当前值、取值范围和兼容别名
bunbup config list
bunbup config list --json

bunbup config show
bunbup config show --json

bunbup config enable index.fulltext.name index.fulltext.metadata
bunbup config disable search.fulltext.directory
bunbup config enable index.vector.identity search.vector.identity

bunbup config enable index.fulltext.body search.fulltext.body
bunbup config enable index.vector.body search.vector.body
bunbup config enable search.body
bunbup config disable index.body

bunbup config set index.body.engine anydoc
bunbup config set index.body.fallback=true
bunbup config enable ocr
bunbup config set extraction.ocr_languages chi_sim,eng

bunbup config set index.extraction_workers 4
bunbup config set index.queue_capacity=2
bunbup config set storage.write_batch_size 1000
bunbup config set storage.engine rocksdb
```

`config set` 同时接受 `KEY VALUE` 和 `KEY=VALUE`。规范键与 `config show`
中的 TOML 路径一致；旧的短键和常见字段名仍可作为别名，例如
`index.workers`、`extraction_workers`、`index.queue` 和 `queue_capacity`。

开启正文全文或正文向量会自动开启 `index.body`；关闭 `index.body` 会级联关闭并清理正文全文、正文向量和正文检索。配置命令只设置目标状态，随后执行 `bunbup index` 应用；daemon 会在下一轮扫描应用。

`extraction_workers` 控制并行准备文件的数量，默认取可用 CPU 核心数的一半且最多为 4。正文关闭时这里只生成轻量元信息；正文开启时还负责 Xberg/AnyDoc 提取、分块和全文分词。`queue_capacity` 控制等待下游 Embedding 和数据库写入的预取任务数。Embedding 始终复用一个模型实例，数据库也保持单写入器；调整这两个并发参数不会触发文件重新索引。

`storage.write_batch_size` 控制一条数据库语句批量刷新多少个未变化文件的
`last_seen_at_ms`，默认 1000。扫描仍然以 `size + mtime` 和能力签名判断是否跳过，
但不会再为每个未变化文件单独执行一次 `UPDATE`。

指定项目与数据源：

```bash
bunbup --project /path/to/project init --source /path/to/documents
bunbup --project /path/to/project index /path/to/one/subtree
```

`index` 不要求用户选择全量或增量：第一次运行会导入全部资料，以后自动跳过未变化文件。每个文件分别记录 metadata、各字段全文、正文、身份向量、正文向量和标签能力签名；配置变化时只补齐或清理变化的能力。扫描总是先处理新增和源文件变化记录，再处理旧记录的能力回填。显式路径索引只更新该路径，不会删除其它索引记录；未指定路径时会扫描全部配置根目录，并在完整扫描成功后删除已经不存在的记录。

增量扫描从数据库只读取 `file_id/path/size/mtime/capabilities` 窄快照。遍历时已发现路径会直接从快照 map 移除，剩余记录就是删除候选；完整 metadata、tags 和正文缓存信息只对实际变化或能力回填的文件分批读取。目录遍历得到的 metadata 会直接传给检查阶段，不会再次 `stat`，也不会对每个文件重复 `canonicalize`。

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

- `hybrid`：默认融合已启用的文件名、目录名和元信息全文通道；启用身份向量后再加入身份语义，传入 `--body` 后加入已配置的正文通道。
- `meta`：只搜索文件名、目录名和元信息。
- `fulltext`：搜索已启用的文件名、目录、元信息和可选正文全文通道；正文需要 `--body`。
- `grep`：在正文缓存中做字面匹配。
- `semantic`：搜索已启用的身份向量；传入 `--body` 后可同时搜索正文分块向量。

混合模式始终优先精确文件名，然后按各个已启用通道的权重做加权 RRF。显式加入正文后，再融合已启用的 grep、正文全文和正文语义。权重可在 `.bunbup/config.toml` 的 `[search]` 中调整。

`[search].body_enabled` 默认是 `false`，即使已经建立正文索引也不会在普通查询中使用。`--body` 为单次查询打开正文门控，`--no-body` 可临时覆盖持久化开启；具体使用哪些正文通道仍由 `search.fulltext.body`、`search.vector.body` 和 `search.grep_body` 决定。独立 `bunbup grep` 要求正文缓存和 grep 检索均已启用。

## 模型与提取

默认配置不建立向量。启用向量后使用 `sentence-transformers/all-MiniLM-L6-v2`，通过 FastEmbed/ONNX 在 Rust 进程内运行，维度为 384，不依赖 Ollama。当前支持 `AllMiniLML6V2` 和量化的 `AllMiniLML6V2Q` 两个 variant，通过 `[embedding]` 配置选择。

模型下载会断点续传，并在连接中断时自动重试。网络环境需要 Hugging Face 镜像时可在运行时指定，无需重新编译：

```bash
HF_ENDPOINT=https://hf-mirror.com bunbup model pull
```

标签默认由文件名、目录和元信息生成候选；启用正文后才加入正文候选，再通过 embedding 相关度和 MMR 去重，不调用 LLM。将 `enrichment.mode` 改成 `lexical` 可以跳过标签候选向量以加快索引，同时保留已启用的语义检索向量。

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

正文关闭时 BunBup 完全不调用 Xberg、AnyDoc 或 OCR，仅根据路径和文件系统属性生成轻量 MIME 元信息。正文开启后可选择 Xberg 或 AnyDoc 作为主引擎；主引擎失败或不支持格式时默认回落到另一个。OCR 仍默认关闭，显式开启后默认语言是简体中文 `chi_sim` 与英文 `eng`：

```bash
bunbup init --source /path/to/documents --body --body-engine anydoc --ocr
```

也可以为已有项目修改配置，再执行普通增量索引：

```toml
bunbup config enable index.body
bunbup config set index.body.engine anydoc
bunbup config set index.body.fallback true
bunbup config enable ocr
bunbup index
```

AnyDoc 成功时不会再运行 Xberg；AnyDoc 不支持或失败时才回落 Xberg。Xberg 作为主引擎时同理，只有失败后才尝试 AnyDoc。解析失败不会丢失文件名和元信息记录，而会留下正文失败状态供后续扫描重试。修改主引擎、回落或 OCR 配置只让正文及其依赖能力失效，不会重建文件名全文或身份向量。中文 OCR 需要系统安装 Tesseract 的 `chi_sim` 语言包，英文需要 `eng`。

## 数据目录

```text
.bunbup/
  config.toml
  schema.yaml
  purpose.md
.data/
  ACTIVE
  cache/extracted/       # Xberg .txt 或 AnyDoc .md 正文缓存
  generations/<generation>/ENGINE
  generations/<generation>/db/
  index-state.json
  logs/daemon.log
  models/fastembed/
  runtime/daemon.json
  runtime/daemon.lock
```

文件内容或抽取、分块、embedding、标签配置发生变化时，增量索引会根据 pipeline signature 自动重建对应记录。

新 generation 默认使用 SurrealDB 官方面向高写入负载推荐的 RocksDB 嵌入式引擎。
每个 generation 的实际引擎记录在 `ENGINE`，`bunbup status` 会显示实际值。
旧版本创建且没有标记的 generation 会继续按 SurrealKV 打开，不能通过修改
`storage.engine` 就地转换格式；该设置只决定新建 generation 的引擎。

嵌入式数据库同一项目同一时刻由一个进程持有数据库锁。`[storage].lock_timeout_secs` 默认是 `30`：CLI 查询若恰好遇到 `watch` 扫描，会等待锁释放而不是立即失败；`status` 与 `daemon status` 直接读取旁路状态文件，不会为查看进度抢数据库锁。长时间扫描期间需要稳定并发查询时，应使用后续预留的同进程 HTTP/MCP 服务接口。

## 发布构建

发布 profile 启用了 SurrealDB 嵌入式部署建议的 allocator、LTO、单 codegen unit、
`opt-level=3`、`panic=abort` 和 strip。开发构建保留更快的编译反馈，性能测试应使用
`cargo build --release` 产物。

本机发布矩阵：

```bash
scripts/build-release.sh all
```

也可以只构建一个 target：

```bash
scripts/build-release.sh aarch64-apple-darwin
scripts/build-release.sh x86_64-unknown-linux-gnu
```

首批发布矩阵只包含 macOS arm64 和 Linux x86_64。Linux 构建使用固定的 Rust 1.95 和 Debian 12 容器，默认串行编译以适配 8GB Docker 内存，产物最低要求 glibc 2.36。发布脚本从 Microsoft 官方 release 获取 ONNX Runtime 1.28.0 动态库并放入压缩包的 `lib/`，避免第三方静态包抬高 Linux ABI 基线。脚本仍可显式构建 Linux arm64 和 Windows x86_64 MSVC，Windows 目标机需要 Microsoft Visual C++ 2015-2022 Redistributable。产物和 `SHA256SUMS` 写入 `dist/`。当前 ONNX Runtime 已停止发布 Intel macOS 预编译库，因此 `x86_64-apple-darwin` 不在发布矩阵中。
