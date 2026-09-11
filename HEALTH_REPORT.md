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
