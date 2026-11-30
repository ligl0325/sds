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

