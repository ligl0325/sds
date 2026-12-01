//! 向量旁车存储：vectors.bin + vectors.idx，与 tantivy 索引并列存放于 data_dir。
//!
//! 文件格式：
//! - vectors.bin: magic "SDSV" | version u32 (=1) LE | dim u32 LE | count u32 LE | count×dim 个 f32 小端
//! - vectors.idx: serde_json {"ids": [u64...]}, ids[k] 对应 bin 第 k 行

use std::path::Path;

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::index::atomic_write;

const MAGIC: &[u8; 4] = b"SDSV";
const VERSION: u32 = 1;
const BIN_FILE: &str = "vectors.bin";
const IDX_FILE: &str = "vectors.idx";

#[derive(Serialize, Deserialize)]
struct IdsFile {
    ids: Vec<u64>,
}

pub struct VectorStore {
    dim: usize,
    ids: Vec<u64>,
    /// 行优先存储，data[k*dim .. (k+1)*dim] 为 ids[k] 对应的向量
    data: Vec<f32>,
}

impl VectorStore {
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            ids: Vec::new(),
            data: Vec::new(),
        }
    }

    /// 打开已有旁车存储；两个文件任一缺失返回 `Ok(None)`，
    /// magic/version 不符或数据不一致则报错。
    pub fn open(data_dir: &Path) -> anyhow::Result<Option<Self>> {
        let bin_path = data_dir.join(BIN_FILE);
        let idx_path = data_dir.join(IDX_FILE);
        if !bin_path.exists() || !idx_path.exists() {
            return Ok(None);
        }

        let bin = std::fs::read(&bin_path)?;
        let header_len = 4 + 4 + 4 + 4;
        if bin.len() < header_len {
            bail!("{} 长度 {} 小于文件头 {}", BIN_FILE, bin.len(), header_len);
        }
        if &bin[0..4] != MAGIC {
            bail!("{} magic 不符，不是有效的向量旁车文件", BIN_FILE);
        }
        let version = u32::from_le_bytes(bin[4..8].try_into()?);
        if version != VERSION {
            bail!("向量旁车版本 {} 高于/异于当前支持版本 {}", version, VERSION);
        }
        let dim = u32::from_le_bytes(bin[8..12].try_into()?) as usize;
        let count = u32::from_le_bytes(bin[12..16].try_into()?) as usize;
        let expected = count.checked_mul(dim).ok_or_else(|| {
            anyhow::anyhow!(
                "{} 头部损坏：count={} × dim={} 溢出，文件不可信",
                BIN_FILE,
                count,
                dim
            )
        })?;
        let expected_bytes = expected.checked_mul(4).ok_or_else(|| {
            anyhow::anyhow!(
                "{} 头部损坏：期望字节数溢出（count={count}, dim={dim}）",
                BIN_FILE
            )
        })?;
        let floats: &[u8] = &bin[header_len..];
        if floats.len() != expected_bytes {
            bail!(
                "{} 数据长度不符：期望 {} 字节（count={} × dim={}），实际 {}",
                BIN_FILE,
                expected_bytes,
                count,
                dim,
                floats.len()
            );
        }
        let mut data = Vec::with_capacity(expected);
        // 上面已校验过长度是 4 的整数倍，余数必然为空。
        let (chunks, tail) = floats.as_chunks::<4>();
        debug_assert!(tail.is_empty());
        for chunk in chunks {
            data.push(f32::from_le_bytes(*chunk));
        }

        let idx: IdsFile = serde_json::from_slice(&std::fs::read(&idx_path)?)?;
        if idx.ids.len() != count {
            bail!(
                "{} 行数 {} 与 bin 中 count {} 不一致",
                IDX_FILE,
                idx.ids.len(),
                count
            );
        }

        Ok(Some(Self {
            dim,
            ids: idx.ids,
            data,
        }))
    }

    /// 插入或覆盖一个向量；`vec.len() != dim` 时报错。
    pub fn upsert(&mut self, id: u64, vec: &[f32]) -> anyhow::Result<()> {
        if vec.len() != self.dim {
            bail!("向量维度 {} 与 store 维度 {} 不符", vec.len(), self.dim);
        }
        if let Some(pos) = self.ids.iter().position(|&x| x == id) {
            self.data[pos * self.dim..(pos + 1) * self.dim].copy_from_slice(vec);
        } else {
            self.ids.push(id);
            self.data.extend_from_slice(vec);
        }
        Ok(())
    }

    /// 原子落盘两个旁车文件。
    ///
    /// 注意：bin 与 idx 双文件写入并非事务——若在两次写之间崩溃，
    /// 需手动删除 vectors.bin / vectors.idx 后重建。
    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        let dim = u32::try_from(self.dim)
            .map_err(|_| anyhow::anyhow!("维度 {} 超出 u32 范围", self.dim))?;
        let count = u32::try_from(self.ids.len())
            .map_err(|_| anyhow::anyhow!("向量数量 {} 超出 u32 范围", self.ids.len()))?;
        let mut bin = Vec::with_capacity(16 + self.data.len() * 4);
        bin.extend_from_slice(MAGIC);
        bin.extend_from_slice(&VERSION.to_le_bytes());
        bin.extend_from_slice(&dim.to_le_bytes());
        bin.extend_from_slice(&count.to_le_bytes());
        for v in &self.data {
            bin.extend_from_slice(&v.to_le_bytes());
        }
        atomic_write(&data_dir.join(BIN_FILE), &bin)?;

        let idx = serde_json::to_vec(&IdsFile {
            ids: self.ids.clone(),
        })?;
        atomic_write(&data_dir.join(IDX_FILE), &idx)?;
        Ok(())
    }

    pub fn has(&self, id: u64) -> bool {
        self.ids.contains(&id)
    }

    /// 暴力余弦检索：q 与行均做归一化，降序取 top_k。
    /// q 为零向量时返回空结果；`q.len() != dim` 时报错。
    pub fn search_cosine(&self, q: &[f32], top_k: usize) -> anyhow::Result<Vec<(u64, f32)>> {
        if q.len() != self.dim {
            bail!("查询向量维度 {} 与 store 维度 {} 不符", q.len(), self.dim);
        }
        let q_norm = sqrt_dot(q);
        if q_norm == 0.0 {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(u64, f32)> = self
            .ids
            .iter()
            .enumerate()
            .map(|(k, &id)| {
                let row = &self.data[k * self.dim..(k + 1) * self.dim];
                let score = dot(q, row) / (q_norm * sqrt_dot(row));
                (id, if score.is_finite() { score } else { 0.0 })
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(top_k);
        Ok(scored)
    }

    /// 清空全部向量（保留 dim），用于 `--force` 重灌。
    pub fn clear(&mut self) {
        self.ids.clear();
        self.data.clear();
    }

    /// 向量维度
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// 移除一个向量（不存在则无操作），保持 ids/data 对齐。
    pub fn remove(&mut self, id: u64) {
        if let Some(pos) = self.ids.iter().position(|&x| x == id) {
            self.ids.swap_remove(pos);
            let start = pos * self.dim;
            self.data.copy_within(start + self.dim.., start);
            self.data.truncate(self.data.len() - self.dim);
        }
    }

    /// (count, dim)
    pub fn stats(&self) -> (usize, usize) {
        (self.ids.len(), self.dim)
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn sqrt_dot(v: &[f32]) -> f32 {
    dot(v, v).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn save_then_open_round_trips_data() {
        let dir = TempDir::new().unwrap();
        let mut store = VectorStore::new(2);
        store.upsert(10, &[1.0, 0.0]).unwrap();
        store.upsert(20, &[0.0, 1.0]).unwrap();
        store.save(dir.path()).unwrap();

        let reopened = VectorStore::open(dir.path())
            .unwrap()
            .expect("should exist");
        assert_eq!(reopened.stats(), (2, 2));
        assert!(reopened.has(10));
        assert!(reopened.has(20));
        assert!(!reopened.has(30));
    }

    #[test]
    fn upsert_existing_id_overwrites_not_appends() {
        let dir = TempDir::new().unwrap();
        let mut store = VectorStore::new(2);
        store.upsert(1, &[1.0, 0.0]).unwrap();
        store.upsert(1, &[0.0, 1.0]).unwrap();
        assert_eq!(store.stats(), (1, 2));
        store.save(dir.path()).unwrap();
        let reopened = VectorStore::open(dir.path())
            .unwrap()
            .expect("should exist");
        assert_eq!(reopened.stats(), (1, 2));
    }

    #[test]
    fn search_cosine_ranks_and_scores_correctly() {
        // 手算：q=[1,1]，A=[1,0]→√2/2≈0.70711，B=[0,1]→√2/2，C=[1,1]→1
        let mut store = VectorStore::new(2);
        store.upsert(100, &[1.0, 0.0]).unwrap(); // A
        store.upsert(200, &[0.0, 1.0]).unwrap(); // B
        store.upsert(300, &[1.0, 1.0]).unwrap(); // C

        let results = store.search_cosine(&[1.0, 1.0], 3).unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, 300);
        assert!((results[0].1 - 1.0).abs() < 1e-6);
        // A 与 B 并列第二（按 id 升序稳定与否不要求，只验证分数）
        let mid_scores: Vec<f32> = results[1..3].iter().map(|r| r.1).collect();
        for s in &mid_scores {
            assert!(
                (s - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6,
                "got {s}"
            );
        }

        // top_k 截断
        assert_eq!(store.search_cosine(&[1.0, 1.0], 1).unwrap().len(), 1);

        // 归一化不影响：q 放大 10 倍分数不变
        let scaled = store.search_cosine(&[10.0, 10.0], 3).unwrap();
        assert!((scaled[0].1 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn zero_query_returns_empty_no_nan() {
        let mut store = VectorStore::new(2);
        store.upsert(1, &[1.0, 0.0]).unwrap();
        let results = store.search_cosine(&[0.0, 0.0], 5).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn open_missing_files_returns_none_not_err() {
        let dir = TempDir::new().unwrap();
        let opened = VectorStore::open(dir.path()).unwrap();
        assert!(opened.is_none());
    }

    #[test]
    fn open_bad_magic_bails() {
        let dir = TempDir::new().unwrap();
        let bin_path = dir.path().join("vectors.bin");
        let idx_path = dir.path().join("vectors.idx");
        std::fs::write(&bin_path, b"XXXX\x01\x00\x00\x00").unwrap();
        std::fs::write(&idx_path, br#"{"ids":[]}"#).unwrap();
        assert!(VectorStore::open(dir.path()).is_err());
    }

    #[test]
    fn open_dim_data_length_mismatch_bails() {
        let dir = TempDir::new().unwrap();
        let bin_path = dir.path().join("vectors.bin");
        let idx_path = dir.path().join("vectors.idx");
        // 头部声明 dim=3、count=1，但只有 2 个 f32 → 不一致
        let mut bin = Vec::new();
        bin.extend_from_slice(b"SDSV");
        bin.extend_from_slice(&1u32.to_le_bytes());
        bin.extend_from_slice(&3u32.to_le_bytes());
        bin.extend_from_slice(&1u32.to_le_bytes());
        bin.extend_from_slice(&1.0f32.to_le_bytes());
        bin.extend_from_slice(&2.0f32.to_le_bytes());
        std::fs::write(&bin_path, &bin).unwrap();
        std::fs::write(&idx_path, br#"{"ids":[9]}"#).unwrap();
        assert!(VectorStore::open(dir.path()).is_err());

        // idx 行数与 count 不一致同样报错
        let mut good_bin = Vec::new();
        good_bin.extend_from_slice(b"SDSV");
        good_bin.extend_from_slice(&1u32.to_le_bytes());
        good_bin.extend_from_slice(&2u32.to_le_bytes());
        good_bin.extend_from_slice(&1u32.to_le_bytes());
        good_bin.extend_from_slice(&1.0f32.to_le_bytes());
        good_bin.extend_from_slice(&2.0f32.to_le_bytes());
        std::fs::write(&bin_path, &good_bin).unwrap();
        std::fs::write(&idx_path, br#"{"ids":[1,2]}"#).unwrap();
        assert!(VectorStore::open(dir.path()).is_err());
    }

    #[test]
    fn upsert_wrong_dim_is_error_not_panic() {
        let mut store = VectorStore::new(2);
        assert!(store.upsert(1, &[1.0]).is_err());
        assert_eq!(store.stats(), (0, 2));
    }

    #[test]
    fn search_wrong_dim_is_error_not_panic() {
        let mut store = VectorStore::new(2);
        store.upsert(1, &[1.0, 0.0]).unwrap();
        let err = store
            .search_cosine(&[1.0], 3)
            .expect_err("维度不符应报错而非 panic");
        assert!(
            err.to_string().contains("不符"),
            "错误应提及维度不符: {err}"
        );
    }

    #[test]
    fn open_overflowing_header_bails_not_panics() {
        // 损坏文件：count=dim=u32::MAX，乘法会溢出 usize（32 位下）或产生天文数字
        let dir = TempDir::new().unwrap();
        let mut bin = Vec::new();
        bin.extend_from_slice(b"SDSV");
        bin.extend_from_slice(&1u32.to_le_bytes());
        bin.extend_from_slice(&u32::MAX.to_le_bytes()); // dim
        bin.extend_from_slice(&u32::MAX.to_le_bytes()); // count
        std::fs::write(dir.path().join("vectors.bin"), &bin).unwrap();
        std::fs::write(dir.path().join("vectors.idx"), br#"{"ids":[]}"#).unwrap();
        assert!(
            VectorStore::open(dir.path()).is_err(),
            "溢出头文件应报错而非 panic"
        );
    }

    #[test]
    fn remove_keeps_ids_and_rows_aligned() {
        let dir = TempDir::new().unwrap();
        let mut store = VectorStore::new(2);
        store.upsert(1, &[1.0, 0.0]).unwrap();
        store.upsert(2, &[0.0, 1.0]).unwrap();
        store.upsert(3, &[1.0, 1.0]).unwrap();
        store.remove(2);
        assert!(!store.has(2));
        assert_eq!(store.stats(), (2, 2));
        // 移除中间行后其余行仍对齐：查 q=[1,1]，id=1 应得 √2/2 而非错行
        let results = store.search_cosine(&[1.0, 1.0], 2).unwrap();
        let score_of = |id: u64| results.iter().find(|r| r.0 == id).map(|r| r.1);
        assert!((score_of(1).unwrap() - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((score_of(3).unwrap() - 1.0).abs() < 1e-6);

        // remove 不存在的 id 是无操作；remove 后落盘重开仍一致
        store.remove(999);
        store.save(dir.path()).unwrap();
        let reopened = VectorStore::open(dir.path()).unwrap().expect("exists");
        assert_eq!(reopened.stats(), (2, 2));
        assert!(!reopened.has(2));
    }
}
