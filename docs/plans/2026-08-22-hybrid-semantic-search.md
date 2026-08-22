# SDS v0.4 混合语义检索 实施计划

> **For Hermes:** 用 subagent-driven-development 按任务逐个派发实现。

**目标：** 在不引入任何外部服务的前提下，为 sds 增加"词法 + 向量"混合检索（RRF 融合），解决换说法漏召回问题。

**架构：** 向量不走 Tantivy 字段，而是**旁车文件**（`~/.sds/tantivy_index/vectors.bin` + 索引映射沿用 metadata.json 模式）。查询时词法 top-k 与向量 top-k 各自召回，RRF 融合后再套用现有 recency/importance 重排。Embedding 后端可插拔（默认 OpenAI 兼容 HTTP 端点），不可用时**静默降级为纯词法**——现有行为零破坏。Tantivy Schema 不变，**老索引无需重建**，只需跑一次 `sds embed` 回填。

**技术栈：** Rust (edition 2024)、reqwest(blocking, rustls)、serde_json、现有 tantivy 0.26 栈。新增依赖仅 reqwest。

---

## 设计决策（已定）

| 决策点 | 选择 | 理由 |
|---|---|---|
| 向量存储 | 旁车二进制文件，非 tantivy 字段 | Schema 不变→老索引零迁移；tantivy 存 f32 数组很别扭 |
| 维度 | 不写死，文件头记录 dim | bge-small-zh=512 / MiniCPM=1536 都能接 |
| 融合算法 | RRF: `score = Σ 1/(60 + rank_i)` | 无需调参，词法分和余弦分量纲不同没法直接加权 |
| 候选量 | 词法取 top-50（现有 candidate_limit 逻辑不变），向量取 top-50 | 融合后截断到用户 top_k |
| 降级策略 | 无向量文件 / embedding 调用失败 → 纯词法 + stderr 提示（--quiet 可关） | 记忆检索不能因网络挂掉 |
| 配置来源 | `SDS_EMBED_URL`、`SDS_EMBED_MODEL`、`SDS_EMBED_DIM` 环境变量 > `~/.sds/embed.json` > 无配置(纯词法) | 与 sds 零配置哲学一致 |
| 回填方式 | 新子命令 `sds embed [--force]`，批量调 API，断点续传（跳过已有向量的 id） | 6912 条一次跑完 |

## 文件布局

```
src/
  embedding.rs      [新增] Embedder trait + HttpEmbedder + 全局配置读取
  vector_store.rs   [新增] 向量旁车文件的读写与暴力检索
  index.rs          [修改] search() 内加 hybrid 分支；新增 semantic_search()
  main.rs           [修改] 新增 embed 子命令；search 加 --mode lexical|auto
tests/
  hybrid_search.rs  [新增]
```

---

### Task 1: 添加 reqwest 依赖和 embedding 配置模块

**Files:**
- Modify: `Cargo.toml`（[dependencies] 追加）
- Create: `src/embedding.rs`
- Modify: `src/lib.rs`（加 `pub mod embedding;`）

**Step 1:** Cargo.toml 追加：
```toml
reqwest = { version = "0.12", default-features = false, features = ["blocking", "json", "rustls-tls"] }
```

**Step 2:** 写失败测试（放 `src/embedding.rs` 底部 `#[cfg(test)]`）：
```rust
#[test]
fn test_config_from_env_overrides_file() {
    // EnvConfig::load(): 环境变量优先于 ~/.sds/embed.json
    // SDS_EMBED_URL=http://x/v1/embeddings, SDS_EMBED_MODEL=m1, SDS_EMBED_DIM=512
}
```

**Step 3:** 实现：
```rust
#[derive(Debug, Clone)]
pub struct EmbedConfig { pub url: String, pub model: String, pub dim: usize }
impl EmbedConfig {
    /// None = 未配置，走纯词法
    pub fn load() -> Option<Self> { /* env 优先，其次 ~/.sds/embed.json {"url":...,"model":...,"dim":512} */ }
}

pub trait Embedder { fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>>; }

pub struct HttpEmbedder { cfg: EmbedConfig, client: reqwest::blocking::Client }
// POST {url}  body: {"model": cfg.model, "input": texts}
// 解析 OpenAI 格式 data[i].embedding；校验 len == cfg.dim 否则 bail!
// client 超时：connect 3s / total 30s
```

**Step 4:** `cargo test embedding && cargo build`，预期全绿。
**Step 5:** `git commit -m "feat(embedding): pluggable OpenAI-compatible embedder"`

---

### Task 2: 向量旁车存储 VectorStore

**Files:**
- Create: `src/vector_store.rs`（含单元测试）

**格式设计（关键，评审重点）：**
```
vectors.bin:  magic "SDSV"(4B) | version u32 | dim u32 | count u32
              之后 count × dim 个 f32 LE，按 ids[] 顺序排列
vectors.idx:  serde_json { "ids": [u64; count] }   // ids[k] 对应 bin 第 k 行
```
写入用 atomic_write（复用 index.rs 已有函数，提为 `pub(crate)`）。

**核心 API：**
```rust
pub struct VectorStore { dim: usize, ids: Vec<u64>, data: Vec<f32> } // data.len == ids.len*dim
impl VectorStore {
    pub fn open(data_dir: &Path) -> anyhow::Result<Option<Self>>; // 缺文件返回 Ok(None)
    pub fn upsert(&mut self, id: u64, vec: &[f32]);               // 已存在则覆盖该行
    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()>;
    pub fn has(&self, id: u64) -> bool;
    pub fn search_cosine(&self, q: &[f32], top_k: usize) -> Vec<(u64, f32)>;
    pub fn remove(&mut self, id: u64);
    pub fn stats(&self) -> (usize, usize); // (count, dim)
}
```

**TDD 要点（每条先写测试）：**
1. round-trip：save → open → 数据一致
2. upsert 已存在 id 是覆盖不是追加
3. search_cosine 正确性：构造 3 条手算向量，验证排序；含归一化（向量未归一时用 cos 而非内积）
4. 空 store / dim 不匹配文件 → 返回 Err 或空结果，不 panic
5. remove 后 ids 与 data 对齐

**验证：** `cargo test vector_store`。
**Commit:** `feat(vector): sidecar vector store with brute-force cosine search`

---

### Task 3: `sds embed` 回填命令

**Files:**
- Modify: `src/main.rs`（clap 枚举加 `Embed`）、`src/index.rs`

**逻辑：**
```rust
// sds embed [--batch-size 64] [--force]
// 1. EmbedConfig::load() 为 None => bail!("未配置 embedding，参考 ~/.sds/embed.json")
// 2. SdsWriter::open(data_dir)?; let all = index.all()?;
// 3. vs = VectorStore::open(data_dir)?.unwrap_or_default(); dim 必须与 cfg.dim 一致
// 4. todo_ids = all 中 (!vs.has(id) || force) 的 (id, text)
// 5. 按 batch_size 分批调 embedder，逐条 vs.upsert，每批打印进度 "embedded 512/6912"
//    单批失败重试 2 次，仍失败则记录跳过清单，最后汇总输出
// 6. vs.save(); 打印 "完成: X 条向量, 跳过 Y"
```

注意：`all()` 返回的 Memory 有 text；回填**不需要**动 tantivy，只写旁车文件，所以不 commit 索引、不加锁冲突。

**测试：** `tests/embed_backfill.rs` —— 用本地 mock：`std::net::TcpListener` 起 3 行的假 /v1/embeddings 服务返回固定向量，验证 upsert 数量和跳过逻辑。（若 TcpListener mock 太啰嗦，退化为把 embed 函数抽成接受 `&dyn Embedder` 参数做纯单测，CLI 只做装配。推荐后者，简单。）

**Commit:** `feat(cli): sds embed backfill command with resume`

---

### Task 4: 混合检索 + RRF 融合（核心）

**Files:**
- Modify: `src/index.rs:187 search()` 及新私有方法

**改动：**
```rust
// SdsIndex 增加字段: vectors: Option<VectorStore>  （open_readonly 时加载，None=无）
// SdsIndex::semantic_search(&self, q_vec, tag, source, top_k) -> Vec<Memory>:
//     vs.search_cosine 取 top-50 → 按 id 批量取 doc（复用 export_all 建 id->doc map，
//     或给 searcher 加 AllQuery 收集；数据量小直接 map 最省事）
//
// search() 改造（保持签名兼容）:
//     let lexical = /* 现有逻辑，先 truncate 前50，不动 */;
//     match (&self.vectors, query_embedding) {
//         (Some(vs), Some(qv)) => rrf_fuse(lexical, vs.search_cosine(qv, 50), top_k),
//         _ => lexical.truncate(top_k)  // 现状路径，一行都不多
//     }
//
// fn rrf_fuse(mut lex: Vec<Memory>, sem: Vec<(u64,f32)>, top_k, meta_lookup) -> Vec<Memory>
//     rank 从 0 计: contribution = 1.0/(60.0+rank)
//     HashMap<u64, (Memory, f64)> 累加两路贡献
//     融合分写入 memory.score 前先叠加现有 recency/importance:
//       final = 0.70 * rrf_norm + 0.10 * recency + 0.20 * importance
//       (rrf_norm = rrf/max_rrf；权重比原 0.55/0.20/0.25 微调，因为 rrf 已是融合质量分)
//     排序截断
```

main.rs 里 search 命令装配：`--mode auto`（默认）时尝试 embed 查询文本成功则走混合，任何失败打印 stderr 一行 `[sds] embedding 不可用，已降级词法检索` 并继续。

**TDD 测试（tests/hybrid_search.rs）：**
1. **换说法召回**（验收红线）：索引 3 条含"几点睡觉 作息"，词法搜"睡眠时间安排"命中 0 → 配 MockEmbedder（固定向量让该条最近）后混合搜索命中第 1
2. 词法强信号不被向量淹没："张佳怡"精确命中仍排第一
3. 无 VectorStore 时行为与旧版完全一致（回归保护）
4. embed 失败降级路径返回词法结果且不 panic
5. tag/source 过滤在混合模式下仍然生效（Must 条件保留）

**验证：** `cargo test` 全绿 + 手测：
```bash
export SDS_EMBED_URL=http://127.0.0.1:8081/v1/embeddings SDS_EMBED_DIM=512 SDS_EMBED_MODEL=bge-small-zh-v1.5
sds embed && sds benchmark --query "睡眠时间" --repeat 20
```
预期：延迟 p50 < 15ms（词法 2ms + embedding RTT 本机几 ms + 余弦 5ms）。

**Commit:** `feat(search): hybrid retrieval with RRF fusion and graceful degradation`

---

### Task 5: MCP 透传 + status 展示

**Files:**
- Modify: `src/bin/sds_mcp.rs`、`status` 输出

- MCP search 工具入参加 `mode?: "auto"|"lexical"`，透传即可，无新工具
- `sds status` 增两行：
  ```
  向量: 6912 条 × 512维 (vectors.bin, 13.6 MB)
  Embedding: http://127.0.0.1:8081/v1/embeddings (bge-small-zh-v1.5)
  ```

**Commit:** `feat(mcp,status): expose hybrid mode and vector stats`

---

### Task 6: 基准与效果对比报告

**Files:**
- Modify: `scripts/evaluate.py`（可选）、手工执行

1. 把 `eval/queries.example.json` 补 10 组"换说法"查询对（如 睡息↔作息、老婆↔杨敏、审批↔领导签字）
2. 分别跑 `--mode lexical` 和 `--mode auto`，统计 hit@10
3. 结果写进 README「检索质量」小节：一张对照表

这是**验收任务**：hit@10 没有提升说明白做了，回头查 embedding 模型质量或融合权重。

**Commit:** `docs(eval): hybrid retrieval quality report`

---

## 风险与预案

| 风险 | 预案 |
|---|---|
| 本地 llama-server 不常开 | 配置缺失即降级，功能不残废；README 给 bge-small-zh ONNX/CPU 或 Ollama `/v1/embeddings` 两种接法 |
| vectors.bin 与索引漂移（删了记忆向量还在） | delete()/delete_by_source() 同步 vs.remove(id)；compact 后无需动作（按 id 关联非行号） |
| replace() 更新文本后向量过期 | replace 时删除旧向量，下次 `sds embed` 补；status 显示覆盖率提醒 |
| reqwest 编译时间变长 | 用 rustls + 关 default-features，避免 openssl 牵连 |
| 6912 条回填 API 费用 | 本地端点为零成本；远端 API 用户自担，文档标注约 6912×平均长度 tokens |

## 明确不做（YAGNI）

- ❌ ANN 索引（HNSW 等）——7k 条暴力扫 5ms，十万条以内都不需要
- ❌ 向量持久化进 tantivy / schema 升级——旁车文件够用且免迁移
- ❌ 多 embedding 模型共存——单模型单一维度，换模型 = `sds embed --force` 重灌
- ❌ 重排序交叉编码器（reranker）——等 RRF 效果不够再说
