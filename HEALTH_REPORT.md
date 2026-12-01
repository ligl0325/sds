# SDS 闪搜健康检查报告

**日期**: 2026-09-11  
**版本**: sds 0.4.0 (Cargo.toml)  
**路径**: ~/projects/sds (已从 ~/projects/hs 改名)  
**总评**: ✅ 健康，3 项已修复，2 项低优先级建议

---

## A. 代码体检

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| A1 | 构建链 | ✅ | `cargo test --lib` 41 passed / 0 failed；`cargo build --release` 通过 |
| A2 | 依赖安全 | ⚠️ | `cargo-audit` 未安装（系统无预装），建议后续 `cargo install cargo-audit` 后跑一次 CVE 扫描 |
| A3 | 本轮 diff | ✅ | 3 文件改动 195 行（embedding 代理修复 + dedupe/upsert + delete_ids），新增 `tests/dedupe_upsert.rs` |
| A4 | clippy + 死代码 | ✅ 已修 | 原有 1 条 `if` collapse 警告（index.rs:831）已修复——合并为 let-chain，clippy 现零警告 |
| A5 | 配置项 | ✅ | `~/.sds/embed.json` 存在（url+model+dim=512）；环境变量 `no_proxy` 已写 `~/.bashrc`；sds 源码内回环检测 `.no_proxy()` 生效 |

## B. 数据体检

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| B1 | 索引完整性 | ✅ | 27918 条 / 1185MB / Segment 11 / 碎片率 0.036% / Schema v1 |
| B2 | Source 分布 | ✅ | 46 个 source，无重复命名空间（世家_* 旧源已清）。最大: hack_world_chapters 17763 条 |
| B3 | 向量同步 | ⚠️ | 向量 27898 vs 记忆 27918，**差 20 条**（近期新导入未回填向量）。跑一次 `sds embed` 即可补齐 |
| B4 | 检索质量 | ✅ | 6/6 查询 top1 命中正确，得分均 0.90；语义检索工作正常（无降级告警） |
| B5 | 文本质量 | ✅ | 空文本 1 条、超短(<10字) 67 条（均为 `# 环境配置` 类 markdown 标题，正常） |
| B6 | Tag 规范 | ⚠️ | 27 条 `sync-conflict` 残留（Syncthing 冲突文件被导入）。磁盘上已无冲突文件（已解决），但索引里还留着旧导入。建议 `sds dedupe --source shijia_chapters` 或针对性删除 |

## C. 服务体检

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| C1 | embedding 服务 | ✅ | sds-embedding.service active 6 天，http=200，延迟 0.058s |
| C2 | 代理链路 | ✅ | `sds search` 无 502 告警（源码 `.no_proxy()` + bashrc 双保险） |
| C3 | systemd units | ✅ | 仅 `sds-embedding.service`，enabled+running |

## D. 附加项

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| D1 | 备份完整性 | ✅ | `sds backup` 成功（2395 文件 / 27910 记忆 / schema v1），包含 vectors.bin+vectors.idx+tantivy_index+embed.json+metadata.json。备份目录: `~/backups/sds/sds_pre_del_old_sources_20260911` |
| D2 | 性能基准 | ✅ | 词法检索: min 0.511ms / p50 0.521ms / p95 0.542ms / RSS 74MB。十万条以内无需 ANN |

---

## 本轮已修复（3 项）

1. **embedding 502 代理 bug** — reqwest 不读 `no_proxy`，本地请求被 Clash 拦截 → 回环检测 + `.no_proxy()` 直连
2. **clippy `if` collapse 警告** — dedupe 函数里嵌套 if 合并为 let-chain
3. **目录改名 `~/projects/hs` → `~/projects/sds`** — 4 个 skills 文件共 11 处引用已更新

## 待办（已全部清零）

1. ~~**向量回填**~~ — ✅ 已补齐：27898 → 27918 全覆盖（20 条新向量，0 批失败）
2. ~~**sync-conflict 清理**~~ — ✅ 已删除 28 条残留（世家 27 + 竞品 1），索引已清零

## 建议（P3）

1. 安装 `cargo-audit` 后跑一次依赖 CVE 扫描
2. 考虑在 `.gitignore` 加 `*.sync-conflict*` 防止再导入
3. `sds restore` 目前只能覆盖式恢复（无 `--target`），考虑加 dry-run 模式

---

## 2026-11-30 第二轮（检索取回 / 批量写入 / 临时文件）

**总评**：✅ 三项已修；混合检索 0.755 s → **0.120 s**；索引目录 1037 MB → **235.6 MB**

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| A1 | 构建链 | ✅ | `cargo test`：lib 41 + 集成 37 全通过；`cargo clippy --all-targets` 零警告 |
| A2 | 混合检索耗时 | ✅ 已修 | 先实测：**无命中查询也要 0.756 s**，连打 5 次完全一致 → 与命中数/冷启动/embedding 无关（embedding 往返仅 11–27 ms）。根因：`semantic_search()` 用 `export_all()` 全量反序列化 14 094 条，只为取回 100 个候选 |
| A3 | 索引体积异常 | ✅ 已修 | `tantivy_index` 1037 MB 里 **801.4 MB 是 2 384 个 `.tmp*` 孤儿文件**（被强杀的 writer 残留），真实索引 235.6 MB；segment 仅 23 个、碎片率 0.04%，不是碎片问题 |
| A4 | 批量写入 | ✅ 新增 | `sds store-batch`（JSONL）：实库副本上逐条 `store` 1237 ms/行，批量 0.14 ms/行 |
| A5 | 静态检查 | ✅ | 新增 `tmp_stats` 等无死代码，clippy 零警告 |

### 本轮改动

1. `SdsIndex::fetch_by_ids()`：用 `id` 的 fast field 列定位 `DocAddress`，只反序列化命中的文档；`semantic_search()` 改用它
2. `SdsWriter::batch_store_with_options()` + `sds store-batch`：批量写入**不逐条 commit**，`dedupe` 只查 metadata 哈希索引（不再 `export_all`）
3. `SdsWriter::gc()` + `sds gc`：启动时自动 `garbage_collect_files()`（失败不阻断），另有兜底扫描（只删 mtime ≥ 10 分钟的 `.tmp*`）；`sds status` 增加 `tmp_files` / `tmp_size`
4. 新增测试：`tests/batch_store.rs`、`tests/gc.rs`、`tests/semantic_lookup.rs`（`fetch_by_ids` 与「export_all 后过滤」逐字段对齐）

### 遗留与建议

1. **既有未提交改动**：`src/bin/sds_mcp.rs` 有一处 JSON-RPC notification 不回包的修复，本次构建带上了它，但未纳入本次提交
2. 单条 `sds store` 在实库上仍约 1.2 s/行（每次命令都要 open：读 metadata 1.4 MB + vectors 27 MB + commit）；要再快只能常驻守护进程，或改用 `store-batch`
3. `text` 字段以 raw tokenizer 整段入索引，`.term` 约 101 MB；若要压体积需改分词策略，会牵动既有索引（须重建），暂不动
4. 建议把 `sds gc` 挂到 crontab 每周一次，或依赖启动时 GC + 定期 `compact`

---

## 2026-11-30 第三轮（单条 store 的尾延迟）

**总评**：✅ 揪出并修掉「一次普通 `store` 卡 23 秒」的根因

| # | 检查项 | 状态 | 发现 |
|---|---|---|---|
| A1 | 单条 store 实测 | ✅ | 常规约 100 ms；每跨过 32 个 segment 的那一次 **23.1 s**（整库 236 MB 重写） |
| A2 | 阶段剖析 | ✅ | 同样的 open/write/commit 在**进程内**只要 52 ms（open 33 + write 0.1 + commit 19）→ 慢的不是 IO |
| A3 | 根因 | ✅ | `commit()` 在段数 > 32 时调 `merge_all_segments()`，循环把全部段（含 217 MB 大段）合成 1 个 |
| A4 | 修复 | ✅ | 改为有界归并：只合「文档数最少的 8 个段」，每次提交最多 2 轮，**最大段永不参与** |

### 实测（236 MB / 14 094 条的实库副本，连写 40 条）

| 指标 | 修前 | 修后 |
|---|---|---|
| 中位 | 100 ms | 100 ms |
| p95 | 23 秒（踩中归并） | **129 ms** |
| 最大 | **23 123 ms** | **129 ms** |
| 段数 | 归并后塌到 1，再涨回 32 | 稳定在 26–32 |

### 说明

1. `sds compact` 仍是**显式整库归并**（会重写全部段，23 秒级），保留原语义。
2. 单条 store 的约 100 ms 下限来自「每次命令都要 open + commit」：open 33 ms（metadata 1.4 MB + vectors 27 MB）、commit 19 ms、进程启动。要再降需要常驻守护进程，不在本轮。
3. `tests/prof_store.rs` 是 `#[ignore]` 的阶段剖析探针（`SDS_PROF_DIR` 指向副本 + `cargo test --release --test prof_store -- --ignored --nocapture`），排障时可复用。

### MCP 部署现状（已完成）

19:10 执行 `systemctl --user restart hermes-gateway.service` 完成切换：

- 网关旧进程 pid 1561（已跑 2 天 3 小时、3.5 GB 峰值内存）退出，新进程 137923 起来；
- 网关重拉了 2 个 `sds-mcp` 子进程（138058 / 138106），`/proc/<pid>/exe` 的 SHA-256 与 `~/.local/bin/sds-mcp` 一致（`5b9fe222…`），
  **不再是 `(deleted)` 的旧 inode**，即通知修复与按 id 取回都已生效；
- 代价：该网关下的会话会被中断一次（本次已知并接受）。

---

## 2026-11-30 第四轮（测试套件补齐 + 极限压测）

**总评**：✅ 测试从 41 个单元 + 24 个集成扩到 **41 单元 + 61 集成**；压测跑出并修掉一个真实的查询上限问题

### 新增测试（22 个用例）

| 文件 | 覆盖 |
|---|---|
| `tests/cli_e2e.rs`（8） | 命令行端到端：store/status/search/list/export/delete、store-batch 走 stdin、坏 JSON 与缺 text 的行号报错、commit-every 0/1、gc、无 embedding 时的词法降级 |
| `tests/mcp_protocol.rs`（6） | initialize、tools/list、tools/call（空库 / store+search）、未知方法 -32601、未知工具、坏 JSON -32700 |
| `tests/batch_edge.rs`（4） | 1 MB 文档往返、Unicode/emoji、批内去重、连续 upsert 保持单行 |
| `tests/bounded_merge.rs`（2） | 跨段阈值连写 70 条不丢文档/段数受控、显式 compact 仍合到 1 段 |
| `tests/query_limits.rs`（2） | 查询词按字符截断（不切坏 UTF-8）、超长查询不报错 |

### 极限压测（i5-4210U / 7.7 GB / release，2 万条）

| 场景 | 结果 |
|---|---|
| 批量入库 20000 条 / 3.9 MB JSONL | 4.02 s（**4972 条/秒**，峰值 RSS **125 MB**） |
| 入库后索引 | 29 段 / 7.4 MB |
| 词法检索（30 次不同查询，top=10） | p50 **45 ms** / p95 50 ms |
| 单条 store × 60（跨段阈值） | p50 78 ms / p95 132 ms / **max 157 ms**（无整库重写） |
| 8 并发 × 24 次检索 | 0.48 s 全部成功 |
| 双进程同时写 × 10 轮 | 10 成功 / 10 被写锁拒绝，**无脏写**（memories 精确 +10） |
| 单条 1 MB 文本 | 0.50 s |
| 8000 字查询 | **64 ms**（修前 2966 ms） |
| 退化输入（空/纯标点/emoji/单字/4000 字英文） | 全部不 panic；空查询按设计拒绝 |
| 手造 200 个孤儿 `.tmp*` | 0.04 s 全回收，剩余 0 |

### 压测发现并修掉的问题

**超长查询没有上限**：8000 字查询耗时 2966 ms。根因是无空格中文查询会被 tantivy 解析成**短语查询**，短语长度≈词数，代价随长度线性涨。
修复：`MAX_QUERY_CHARS = 128`（按字符截断，`clamp_query()`），词法路径与 embedding 查询向量共用。
修复后同一查询 **64 ms**（46×），并补 `tests/query_limits.rs` 锁住行为。

### 复现方式

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
python3 scripts/stress.py --bin ./target/release/sds --docs 20000 --out docs/stress-report.md
```

压测数据全部写在 `/tmp/sds_stress_home`（脚本退出即删），不碰 `~/.sds`。

---

## 2026-12-01 第五轮（升级 Rust 1.100.1）

**总评**：✅ 工具链 1.96.0 → **1.100.1**；只触发一条新 clippy lint，已修；fmt/clippy/测试/发布构建全绿

### 1.100 里与本项目相关的部分

| 变化 | 对本项目的影响 |
|---|---|
| `!`（never）类型全面稳定、`Infallible` 变成别名 | 我们是 **edition 2024**，不受“旧 edition 回退到 `()`”那段破坏性变更影响；代码里没有 `Infallible` |
| Allocator API（`Vec`/`Box` 自定义分配器） | 暂不需要；索引与向量都是普通 `Vec` |
| `core::mem::DropGuard` / `core::mem::conjure_zst` | 暂无合适落点（`gc` 的清理是显式流程，不需要 guard） |
| Cargo 报告未使用依赖 | 已核：`cargo build --all-targets` **零** unused dependency 警告 |
| Cargo build-dir 哈希布局调整 | 只影响构建缓存目录，不影响产物 |
| Cargo min-publish-age（依赖冷却期） | **建议但未启用**：见下 |

### 升级动作

1. `rustup toolchain install 1.100.1`（minimal + clippy + rustfmt）；
2. `rust-toolchain.toml` → `channel = "1.100.1"`；
3. `.github/workflows/{ci,release}.yml` → `toolchain: 1.100.1`；
4. 修新 clippy lint：`src/vector_store.rs` 的 `floats.chunks_exact(4)` → `floats.as_chunks::<4>()`（长度已校验，余数必空，加 `debug_assert`）；
5. 校验：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（41 单元 + 61 集成）、`cargo build --release` 全绿；
6. 冒烟：新二进制 `store` / `search` / `status` 正常，产物 8,882,192 字节。

### 可选建议（未执行，需拍板）

在 `.cargo/config.toml` 开依赖冷却期，降低“刚发布的恶意版本”命中概率：

```toml
[registry]
global-min-publish-age = "3 days"
```

注意它会改变依赖解析结果（新版本要满 3 天才进 `Cargo.lock`），紧急升级需用 `CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow` 绕过。

---

## 2026-12-01 第六轮（依赖冷却期 + 本机 git 拉取链路）

**总评**：✅ 开启 Cargo 依赖冷却期；顺带修好本机 `cargo update` 拉不了 git 依赖的问题

### 做了什么

1. 新增 `.cargo/config.toml`：
   - `[registry] global-min-publish-age = "3 days"`（依赖冷却期，Rust 1.100 起稳定）
   - `[net] git-fetch-with-cli = true`（本机 libgit2 的 ssh-agent 认证不可用，只能走系统 git）
2. 修本机 git 链路：GitHub 的 HTTPS 地址原先被全局改写成 `git@github.com:`（SSH 22），而 22 端口不通。
   改成**单跳**改写 `https://github.com/` → `ssh://git@ssh.github.com:443/`，并在 `~/.ssh/known_hosts`
   补了不带端口的 `ssh.github.com` 条目（libgit2 按裸主机名查 key）。
   原配置备份在 `~/.gitconfig.bak-20261201`。

### 验证证据

| 验证 | 结果 |
|---|---|
| 冷却期 9999 天 | `cargo generate-lockfile` 失败，逐版本报 `too new (published N days ago, minimum age 9999 days)` |
| 冷却期 3 天（实际配置） | 正常锁定：`Locking 6 packages to highest Rust 1.100.1 compatible versions as of 3 days ago` |
| `cargo update --dry-run` | 链路通了，能列出可升级版本（未实际改动 `Cargo.lock`） |
| `cargo test` / `clippy -D warnings` | 全绿，`Cargo.lock` 无变化 |

### 注意

- 冷却期只影响**新解析**的版本，已锁定的依赖照常使用；
- 紧急升级用 `CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow` 单次绕过；
- `cargo install` 不受限；
- `git-fetch-with-cli = true` 是项目级配置，CI 上同样有效（runner 自带 git）。

