# 闪搜 SDS — Smart Data Search

> 轻量中文记忆 CLI 工具 · Tantivy + jieba 中文分词 · 毫秒级检索

## 核心能力

- **中文全文检索**：Tantivy BM25 + cang-jie 中文分词
- **结构化过滤**：支持 source 与 tags 索引、筛选
- **Agent 友好**：CLI JSON 输出与原生 MCP Server
- **本地优先**：单二进制运行，数据保存在 `~/.sds/`

## 快速开始

```bash
# 存储一条记忆
sds store "Edge AI + Agent AI 交叉领域调研" --source "github/edge-agent" --tags "edge,agent,调研"

# 检索
sds search "Edge AI"

# 按标签过滤
sds search "调研" --tag "github"

# 按来源过滤
sds search "Agent" --source "github"

# 列出最近记忆
sds list --limit 10

# JSON 输出（Agent 友好）
sds search "调研" --json --top 5

# 批量写入：JSONL 每行一条，每 N 行提交一次（比逐条 store 快三个数量级）
printf '%s\n' '{"text":"记忆一","source":"cli","tags":"demo"}' > /tmp/batch.jsonl
sds store-batch --file /tmp/batch.jsonl --commit-every 500
# 也可以从标准输入读
printf '%s\n' '{"text":"记忆二","tags":"demo"}' | sds store-batch --file -

# 回收孤儿临时文件（进程被强杀会留下 .tmp*，索引目录可能被撑大）
sds gc --dry-run
sds gc
```

### 批量写入的 JSONL 字段

`text`（必填）、`source`、`tags`、`memory_type`、`importance`、`dedupe`、`upsert_id`。
行内缺省时回落到命令行参数；`upsert_id` 必须已存在（否则报错，不静默新建）。
出错即停并返回非零码，**已提交的前缀保留**（streaming 语义）。

## 安装

```bash
# 从GitHub最新Release安装Linux x86_64版本
curl --fail --location https://raw.githubusercontent.com/ligl0325/sds/master/scripts/install.sh | bash

# 安装指定版本
SDS_VERSION=v0.3.0 curl --fail --location https://raw.githubusercontent.com/ligl0325/sds/master/scripts/install.sh | bash
```

安装脚本会校验Release压缩包SHA-256，并同时安装 `sds` 与 `sds-mcp` 到 `~/.local/bin/`。手动安装仍可直接复制二进制：

```bash
cp sds ~/.local/bin/sds
chmod +x ~/.local/bin/sds
```

## 命令参考

### store — 存储记忆

```bash
sds store "内容" --source "来源" --tags "标签1,标签2" \
  --type rule --importance 90 --dedupe
```

| 参数 | 说明 | 默认值 |
|------|------|--------|
| `text` | 记忆文本内容（必填） | — |
| `--source` | 来源标签 | `cli` |
| `--tags` | 逗号分隔标签 | `""` |
| `--type` | 记忆类型：fact/rule/preference/summary等 | `fact` |
| `--importance` | 重要性0-100 | `50` |
| `--dedupe` | 按文本哈希去重 | 否 |
| `--upsert-id` | 按ID替换已有记忆并保留ID | 不启用 |

### search — 检索记忆

```bash
sds search "关键词" --top 10 --tag "github" --source "cli" --json
```

| 参数 | 说明 | 默认值 |
|------|------|--------|
| `query` | 查询关键词（必填） | — |
| `--top` | 返回结果数 | `10` |
| `--tag` | 按标签过滤（OR 组合） | 不过滤 |
| `--source` | 按来源过滤（全文匹配） | 不过滤 |
| `--json` | JSON 格式输出 | 否 |

正常的 `AND` / `OR` / 短语查询语法保持可用；若用户输入包含未闭合括号、引号、路径等非法查询语法，SDS会自动退化为安全字面量查询。纯标点查询返回空结果，不会误召回全库。

### list — 列出记忆

```bash
sds list --limit 10 --offset 0 --source "github" --json
```

| 参数 | 说明 | 默认值 |
|------|------|--------|
| `--limit` | 最大条数 | `10` |
| `--offset` | 偏移量 | `0` |
| `--source` | 按来源过滤 | 不过滤 |
| `--json` | JSON 格式输出 | 否 |

### delete — 删除记忆

```bash
sds delete 42
```

### status — 查看状态

```bash
sds status           # 文本格式
sds status --json    # JSON 格式
```

JSON状态包含 `memories`、`segments`、`files`、`fragmentation_rate` 和 `schema_version`。碎片率定义为 `(segments - 1) / memories × 100%`，越接近0越健康。

搜索排序由BM25、时间新鲜度和重要性组成；默认权重为 `BM25 55% + 时间 20% + 重要性 25%`。旧记录没有元数据时按 `legacy / importance 50` 兼容。

### backup / restore — 备份与恢复

```bash
sds backup /path/to/sds-backup
sds restore /path/to/sds-backup --verify
```

`backup`要求目标目录不存在，复制前会先提交待写入内容并校验备份索引。`restore --verify`会先校验备份，再用暂存目录替换当前数据；原数据会保留为 `.sds.pre-restore-*`，恢复后再次校验。

### benchmark — 标准检索基准

```bash
sds benchmark --query "Hermes" --repeat 20 --top 10 --json
```

输出 `min/p50/p95/max/avg` 延迟、结果数和当前进程RSS，默认先做一次预热，不包含CLI进程启动时间。

### export — 导出数据

```bash
sds export --format json    # JSON 导出
sds export --format csv     # 标准 RFC 4180 CSV（含 tags 列）
```

CSV由专用序列化器生成，正确处理逗号、双引号和字段内换行。

### compact — 分批合并与物理回收

```bash
sds compact
```

将全部可搜索 Segment 以每批 64 段的方式分轮归并，直到只剩 1 段，同时回收旧段文件。命令输出合并前后的 Segment 数、文件数、索引大小、文档数、合并批次和耗时。

SDS 自行管理段生命周期：写入提交后若 Segment 数超过 32，会做一次**有界归并**——只合并文档数最少的 8 个段、每次提交最多两轮，**最大的段永不参与**。
这样既控制碎片，又不会让一条普通 `sds store` 变成整库重写（曾经是 23 秒级，现在是百毫秒级）。

### store-batch — 批量写入

```bash
printf '%s\n' '{"text":"甲","source":"cli","tags":"demo"}' | sds store-batch --file - --commit-every 500
sds store-batch --file /tmp/batch.jsonl --commit-every 500 --json
```

| 参数 | 说明 | 默认值 |
|------|------|--------|
| `--file` | JSONL 路径，`-` 表示 stdin | `-` |
| `--source` / `--tags` | 行内缺省时的默认来源/标签 | `cli` / `""` |
| `--commit-every` | 每多少行提交一次（0=只在结束时提交） | `500` |
| `--json` | 逐行输出 `{line,id,outcome}` | 否 |

每行字段：`text`（必填）、`source`、`tags`、`memory_type`、`importance`、`dedupe`、`upsert_id`。
不逐条 `commit`，所以比逐条 `store` 快三个数量级（实库副本实测 1237 ms/行 → 7157 行/秒）。

### gc — 回收孤儿临时文件

```bash
sds gc --dry-run
sds gc --json
```

先让 tantivy 清掉自己登记过的垃圾文件，再兜底扫描 `tantivy_index/.tmp*`（**只删修改时间超过 10 分钟**的，避免误删正在写入的临时文件）。
`sds status` 会报告 `tmp_files` / `tmp_size`；进程被强杀后这俩数字会涨，跑一次 `sds gc` 即可。

### migrate — 从 SQLite 导入

```bash
sds migrate /path/to/memory.db
```

兼容包含 `memories(id, text, source, created_at)` 表的 SQLite 数据库。导入过程保留来源字段，并根据来源生成基础标签。

## 混合语义检索

在词法检索（BM25）之外，SDS 支持可选的向量语义检索：词法 top-50 与向量 top-50 经 RRF 融合后统一重排。向量保存在旁车文件 `~/.sds/vectors.bin`，旧索引无需迁移。

**1. 配置 embedding 服务**（OpenAI 兼容接口），写入 `~/.sds/embed.json`：

```json
{
  "url": "http://localhost:11434/v1/embeddings",
  "model": "bge-m3",
  "dim": 1024,
  "max_tokens": 480
}
```

也可用环境变量 `SDS_EMBED_URL` / `SDS_EMBED_MODEL` / `SDS_EMBED_DIM` 覆盖（设置了任一环境变量即不读取文件配置）。

**2. 回填已有记忆的向量**（支持断点续传）：

```bash
sds embed                # 增量回填未向量化记忆
sds embed --force        # 清空后全部重灌
```

**3. 检索**：

```bash
sds search "睡眠建议" --mode auto      # 默认；有向量+配置时走混合检索
sds search "睡眠建议" --mode lexical   # 强制纯词法
```

降级说明：embedding 服务不可用或未配置时自动退回纯词法检索并提示，不影响正常使用。

## 并发模型

| 模式 | 句柄 | 命令 | 锁策略 |
|---|---|---|---|
| 只读 | `SdsIndex` | `search` / `list` / `status` / `export` | 不创建 `IndexWriter`，不获取独占锁 |
| 写入 | `SdsWriter` | `store` / `delete` / `compact` / `import` / `migrate` | 持有进程级文件锁和 Tantivy 写锁 |
| MCP | 按请求选择句柄 | `search/status/list_tags` 只读，`store` 写入 | 不在 MCP 进程生命周期内长期占用写锁 |

多个只读进程可以并发查询；同一时间只允许一个写入进程。写入句柄不在 `Drop` 中隐式提交，批量操作必须显式 `commit()`。

## 测试与压测

```bash
# 全量测试（含 CLI 黑盒与 MCP 协议契约）
cargo test

# CI 同款静态检查
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings

# 极限压测（20k 文档，约 4 分钟，结果写 docs/stress-report.md）
cargo build --release
python3 scripts/stress.py --bin ./target/release/sds --docs 20000 --out docs/stress-report.md
```

| 测试文件 | 覆盖 |
|---|---|
| `tests/index_modes.rs` | 读写句柄共存、写锁互斥、方向性 schema、计数器原子性、compact |
| `tests/batch_store.rs` / `batch_edge.rs` | 批量写入、批内去重、连续 upsert、1 MB 文档、Unicode/emoji |
| `tests/bounded_merge.rs` | 跨段阈值连写不丢文档、段数受控、显式 compact 仍合到 1 段 |
| `tests/semantic_lookup.rs` / `hybrid_search.rs` | 按 id 取回与全量导出逐字段一致、RRF 融合、语义召回红线 |
| `tests/cli_e2e.rs` / `cli_concurrency.rs` | 命令行端到端、JSON 形状、退出码、并发只读 |
| `tests/mcp_notifications.rs` / `mcp_protocol.rs` | 通知不回包、initialize/tools/list/tools/call、错误码 |
| `tests/gc.rs` | 孤儿临时文件回收、太新的不动、dry-run 只报不删 |
| `tests/query_limits.rs` | 查询词 128 字上限（无空格超长串按短语解析的代价） |

## 依赖与供应链

`.cargo/config.toml` 里固定了两条与本项目相关的策略：

```toml
[registry]
global-min-publish-age = "3 days"   # 依赖冷却期（Rust 1.100+）

[net]
git-fetch-with-cli = true           # 用系统 git 拉 git 依赖（libgit2 的 ssh-agent 认证不可用）
```

**冷却期**让 Cargo 只采用发布满 3 天的版本，降低「刚发布的恶意版本」被打进 `Cargo.lock` 的概率；
已锁定的版本不受影响。急用新版本时单次绕过：

```bash
CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update <crate> --precise <version>
```

`cargo install` 不受该限制。验证方式：把冷却期临时改成 `9999 days` 再跑 `cargo generate-lockfile`，
应报 `version x.y.z is too new (published N days ago, minimum age 9999 days)`。

## Schema版本

当前Schema为v1，版本记录在 `~/.sds/schema_version`。没有版本文件的早期索引按兼容v1读取；未来遇到高于当前程序的版本会拒绝写入并提示升级，避免静默破坏数据。

## 技术栈

- **工具链**：Rust 1.100.1（edition 2024，`rust-toolchain.toml` 钉版本）
- **引擎**：Tantivy 0.26（Rust 全文检索引擎）
- **分词**：cang-jie（jieba 中文分词）
- **排序**：BM25
- **实测（i5-4210U / 7.7GB，release）**：2 万条入库 4.0 s（约 5000 条/秒，峰值 RSS 125 MB）；词法检索 p50 45 ms / p95 50 ms；2 万条索引 7.4 MB
- **压测脚本**：`python3 scripts/stress.py --docs 20000`，结果见 `docs/stress-report.md`

## 数据存储

```
~/.sds/
├── counter          # ID 计数器
├── metadata.json    # memory_type/importance/text_hash元数据
├── schema_version   # Schema版本
├── sds.lock         # 文件锁
├── vectors.bin      # 向量旁车（混合语义检索，可选）
├── vectors.idx      # 向量 ID 映射（与 vectors.bin 配对）
└── tantivy_index/   # 全文索引
```

## 许可证

MIT