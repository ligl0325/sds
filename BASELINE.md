# SDS 源码与部署基线

## 当前部署版本

| 项目 | 值 |
|---|---|
| 部署二进制 | `/home/lgl/.local/bin/sds` |
| 源码基线 | `master` v0.4.0（ebbcb63）＋ 2026-11-30 本地改动（语义检索取回 / 批量写入 / 临时文件回收） |
| 二进制版本 | `sds 0.4.0` |
| SHA-256 | `de1d7e48f2df2de542682e4d871612c5b864529dfd006a65855cd81b02ca35ee` |
| Rust工具链 | `1.95.0`（rustc 1.95.0 / cargo 1.95.0） |
| 构建日期 | 2026-11-30 |
| 回滚备份 | `~/.local/bin/sds.bak-20261130`（3f3e85e3…）、`sds.bak-20261130-b`（4f53d771…） |

## 2026-11-30 变更与实测（实库 14 094 条）

| 项目 | 修前 | 修后 |
|---|---|---|
| `sds search --mode auto` | 0.755 s | **0.120 s**（稳态） |
| `sds search --mode lexical` | 0.081 s | 0.080 s |
| `tantivy_index` 占用 | 1037.0 MB / 2527 文件 | **235.6 MB / 143 文件** |
| `status.tmp_files` | 2384 | 0 |
| 批量写入（实库副本） | 1237 ms/行 | **7157 行/秒**（`store-batch`） |
| 单条 `sds store`（实库副本，40 连写） | 中位 100 ms，但每跨 32 段就有一次 **23.1 s** 整库重写 | 中位 100 ms / p95 **129 ms** / 最大 **129 ms** |

新增命令：`sds store-batch`、`sds gc`；`sds status` 增加 `tmp_files` / `tmp_size`。

## 可复现验证
