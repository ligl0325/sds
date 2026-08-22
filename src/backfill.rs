//! `sds embed` 向量回填：批量调用 embedder，将记忆文本向量写入旁车 VectorStore。
//!
//! 核心函数 [`backfill`] 接受 `&dyn Embedder`，便于用 mock 做无网络单测；
//! CLI 只负责装配（读配置、开索引、构造 HttpEmbedder）。

use crate::embedding::Embedder;
use crate::vector_store::VectorStore;

/// 单批失败后的额外重试次数
const MAX_RETRIES: usize = 2;

/// 回填结果统计。
#[derive(Debug, Clone, PartialEq)]
pub struct BackfillStats {
    /// 本次成功写入的向量条数
    pub embedded: usize,
    /// 已有向量而跳过的条数（断点续传）
    pub skipped: usize,
    /// 重试后仍失败的批次，每项为该批的 id 清单
    pub failed_batches: Vec<Vec<u64>>,
}

impl BackfillStats {
    pub fn new() -> Self {
        Self {
            embedded: 0,
            skipped: 0,
            failed_batches: Vec::new(),
        }
    }
}

impl Default for BackfillStats {
    fn default() -> Self {
        Self::new()
    }
}

/// 向量回填核心。
///
/// - `memories`: 待处理的 (id, text) 列表（通常来自索引 `all()`）
/// - `force`: true 时先清空 store，全部重灌；false 时跳过已有向量的 id
///
/// 按批调用 embedder，每批成功即逐条 upsert 并打印进度到 stderr；
/// 单批失败重试 [`MAX_RETRIES`] 次，仍失败记录该批 id 继续下一批。
pub fn backfill(
    vs: &mut VectorStore,
    memories: &[(u64, String)],
    embedder: &dyn Embedder,
    batch_size: usize,
    force: bool,
) -> anyhow::Result<BackfillStats> {
    let batch_size = batch_size.max(1);
    if force {
        vs.clear();
    }

    let mut stats = BackfillStats::new();
    let todo: Vec<&(u64, String)> = memories.iter().filter(|(id, _)| !vs.has(*id)).collect();
    stats.skipped = memories.len() - todo.len();

    for chunk in todo.chunks(batch_size) {
        let texts: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();

        let mut attempt = 0;
        let vectors = loop {
            match embedder.embed(&texts) {
                Ok(v) => break Ok(v),
                Err(e) => {
                    attempt += 1;
                    if attempt > MAX_RETRIES {
                        break Err(e);
                    }
                    eprintln!("[sds] 批次失败（第 {attempt}/{MAX_RETRIES} 次重试）: {e}");
                }
            }
        };

        match vectors {
            Ok(vecs) => {
                for ((id, _), vec) in chunk.iter().zip(vecs) {
                    vs.upsert(*id, &vec)?;
                    stats.embedded += 1;
                    eprintln!(
                        "embedded {}/{}",
                        stats.skipped + stats.embedded,
                        memories.len()
                    );
                }
            }
            Err(e) => {
                let ids: Vec<u64> = chunk.iter().map(|(id, _)| *id).collect();
                eprintln!(
                    "[sds] 批次重试 {} 次仍失败，跳过 {} 条: {}",
                    MAX_RETRIES,
                    ids.len(),
                    e
                );
                stats.failed_batches.push(ids);
            }
        }
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// 确定性 mock embedder：text 哈希生成 dim 维向量；
    /// `fail_texts` 中的文本所在批次永远失败（模拟服务端对该内容报错）。
    struct MockEmbedder {
        dim: usize,
        fail_texts: HashSet<String>,
        calls: std::cell::Cell<usize>,
    }

    impl MockEmbedder {
        fn new(dim: usize) -> Self {
            Self {
                dim,
                fail_texts: HashSet::new(),
                calls: std::cell::Cell::new(0),
            }
        }

        fn failing_on(texts: &[&str], dim: usize) -> Self {
            let mut emb = Self::new(dim);
            emb.fail_texts = texts.iter().map(|s| s.to_string()).collect();
            emb
        }
    }

    impl Embedder for MockEmbedder {
        fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
            self.calls.set(self.calls.get() + 1);
            if texts.iter().any(|t| self.fail_texts.contains(t)) {
                anyhow::bail!("mock 服务端错误");
            }
            Ok(texts
                .iter()
                .map(|t| {
                    let mut seed = t.bytes().fold(7u64, |a, b| a.wrapping_mul(31) + b as u64);
                    (0..self.dim)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                            ((seed >> 33) % 1000) as f32 / 1000.0
                        })
                        .collect::<Vec<f32>>()
                })
                .collect())
        }
    }

    fn sample_memories(n: u64) -> Vec<(u64, String)> {
        (1..=n).map(|i| (i, format!("记忆文本 {i}"))).collect()
    }

    #[test]
    fn normal_backfill_embeds_all() {
        let mut vs = VectorStore::new(8);
        let memories = sample_memories(10);
        let mock = MockEmbedder::new(8);

        let stats = backfill(&mut vs, &memories, &mock, 4, false).unwrap();
        assert_eq!(stats.embedded, 10);
        assert_eq!(stats.skipped, 0);
        assert!(stats.failed_batches.is_empty());
        assert_eq!(vs.stats(), (10, 8));
        // ceil(10/4)=3 批
        assert_eq!(mock.calls.get(), 3);
    }

    #[test]
    fn resume_skips_existing_ids() {
        let mut vs = VectorStore::new(4);
        let memories = sample_memories(10);
        // 预置 id 1..=5 的向量 → 应全部跳过
        for i in 1..=5 {
            vs.upsert(i, &[0.5; 4]).unwrap();
        }
        let mock = MockEmbedder::new(4);

        let stats = backfill(&mut vs, &memories, &mock, 3, false).unwrap();
        assert_eq!(stats.embedded, 5);
        assert_eq!(stats.skipped, 5);
        assert!(stats.failed_batches.is_empty());
        assert_eq!(vs.stats(), (10, 4));
        // 只对剩余 5 条发起调用（ceil(5/3)=2 批）
        assert_eq!(mock.calls.get(), 2);
        // 已有的向量未被覆盖
        assert!(vs.search_cosine(&[0.5, 0.5, 0.5, 0.5], 10).unwrap().len() >= 5);
    }

    #[test]
    fn force_reembeds_everything() {
        let mut vs = VectorStore::new(4);
        let memories = sample_memories(6);
        let m1 = MockEmbedder::new(4);
        backfill(&mut vs, &memories, &m1, 2, false).unwrap();
        assert_eq!(vs.stats(), (6, 4));

        // force：清空重灌，embedded 计数重新从 0 开始
        let m2 = MockEmbedder::new(4);
        let stats = backfill(&mut vs, &memories, &m2, 2, true).unwrap();
        assert_eq!(stats.embedded, 6);
        assert_eq!(stats.skipped, 0);
        assert_eq!(vs.stats(), (6, 4));
    }

    #[test]
    fn failed_batch_skipped_others_continue_and_stats_correct() {
        let mut vs = VectorStore::new(4);
        let mut memories = sample_memories(12);
        // 让第 2 批（batch_size=3 时 id 4,5,6）失败
        memories[4].1 = "毒丸文本".to_string();
        let mock = MockEmbedder::failing_on(&["毒丸文本"], 4);

        let stats = backfill(&mut vs, &memories, &mock, 3, false).unwrap();
        // 9 条成功，3 条在失败批次中
        assert_eq!(stats.embedded, 9);
        assert_eq!(stats.skipped, 0);
        assert_eq!(stats.failed_batches.len(), 1);
        assert_eq!(stats.failed_batches[0], vec![4, 5, 6]);
        // 失败批次的 id 不在 store 中，其余都在
        for (id, _) in &memories {
            let expected = !stats.failed_batches.iter().any(|b| b.contains(id));
            assert_eq!(vs.has(*id), expected, "id={id} 的存在性应与失败清单一致");
        }
        // 失败批次尝试 1+MAX_RETRIES 次；成功批次数 9/3=3
        assert_eq!(mock.calls.get(), 3 + 1 + MAX_RETRIES);
    }

    #[test]
    fn save_and_reload_after_backfill_round_trips() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut vs = VectorStore::new(4);
        let memories = sample_memories(5);
        backfill(&mut vs, &memories, &MockEmbedder::new(4), 2, false).unwrap();
        vs.save(dir.path()).unwrap();

        let mut reopened = VectorStore::open(dir.path()).unwrap().expect("exists");
        assert_eq!(reopened.stats(), (5, 4));

        // 断点续传：重开后再次回填应全部跳过、零调用
        let mock = MockEmbedder::new(4);
        let stats = backfill(&mut reopened, &memories, &mock, 2, false).unwrap();
        assert_eq!(stats.embedded, 0);
        assert_eq!(stats.skipped, 5);
        assert_eq!(mock.calls.get(), 0);
    }

    #[test]
    fn empty_memories_is_ok_no_calls() {
        let mut vs = VectorStore::new(4);
        let mock = MockEmbedder::new(4);
        let stats = backfill(&mut vs, &[], &mock, 8, false).unwrap();
        assert_eq!(stats.embedded, 0);
        assert_eq!(mock.calls.get(), 0);
    }
}
