//! 按 id 取回：`fetch_by_ids` 必须与「export_all 后过滤」逐条一致，
//! 且语义检索的候选取回不再退化成全量扫描。

use sds::index::{SdsIndex, SdsWriter};
use sds::vector_store::VectorStore;
use std::collections::HashSet;
use std::path::Path;
use tempfile::TempDir;

const DIM: usize = 4;

fn seed_vectors(data_dir: &Path, pairs: &[(u64, [f32; DIM])]) {
    let mut vs = VectorStore::new(DIM);
    for (id, vec) in pairs {
        vs.upsert(*id, vec).unwrap();
    }
    vs.save(data_dir).unwrap();
}

#[test]
fn fetch_by_ids_matches_full_export() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    {
        let mut writer = SdsWriter::open(&dir)?;
        for i in 0..120 {
            writer.batch_store(&format!("第{i}条 甲乙丙丁 {i}"), "test", "fetch")?;
        }
        writer.commit()?;
    }

    let index = SdsIndex::open_readonly(&dir)?;
    let all = index.export_all()?;
    assert_eq!(all.len(), 120);

    // 取一组不连续的 id（含首尾与中间空隙）
    let wanted: HashSet<u64> = all
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 7 == 0 || *i == 119)
        .map(|(_, m)| m.id)
        .collect();
    let expected_ids: Vec<u64> = all
        .iter()
        .filter(|m| wanted.contains(&m.id))
        .map(|m| m.id)
        .collect();

    let got = index.fetch_by_ids(&wanted)?;
    let got_ids: Vec<u64> = got.iter().map(|m| m.id).collect();
    assert_eq!(got_ids, expected_ids, "取回的 id 与顺序应一致");

    for memory in &got {
        let reference = all
            .iter()
            .find(|m| m.id == memory.id)
            .expect("参考实现里应有同 id");
        assert_eq!(memory.text, reference.text);
        assert_eq!(memory.source, reference.source);
        assert_eq!(memory.tags, reference.tags);
        assert!((memory.created_at - reference.created_at).abs() < 1e-6);
    }

    // 空集与不存在的 id 都应是空结果，不发散
    assert!(index.fetch_by_ids(&HashSet::new())?.is_empty());
    let ghost: HashSet<u64> = std::iter::once(9_999_999).collect();
    assert!(index.fetch_by_ids(&ghost)?.is_empty());
    Ok(())
}

#[test]
fn semantic_search_still_returns_matching_memory() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let (id_a, id_b);
    {
        let mut writer = SdsWriter::open(&dir)?;
        id_a = writer.batch_store("几点睡觉 作息时间", "test", "sem")?.id;
        id_b = writer.batch_store("项目会议纪要归档", "test", "sem")?.id;
        writer.commit()?;
    }
    seed_vectors(
        &dir,
        &[(id_a, [1.0, 0.0, 0.0, 0.0]), (id_b, [0.0, 1.0, 0.0, 0.0])],
    );

    let index = SdsIndex::open_readonly(&dir)?;
    let q = [1.0f32, 0.0, 0.0, 0.0];
    let hits = index.semantic_search(&q, 1, None, None)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id_a, "语义最近邻应命中 A");
    assert_eq!(hits[0].text, "几点睡觉 作息时间");

    // tag 过滤仍生效
    let none = index.semantic_search(&q, 1, Some("不存在的标签"), None)?;
    assert!(none.is_empty(), "标签不匹配时应过滤为空");
    Ok(())
}

#[test]
fn semantic_search_filters_before_truncate() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let mut ids = Vec::new();
    {
        let mut writer = SdsWriter::open(&dir)?;
        for i in 0..5 {
            let tags = if i == 0 { "目标" } else { "其他" };
            ids.push(
                writer
                    .batch_store(&format!("语义候选{i}"), "test", tags)?
                    .id,
            );
        }
        writer.commit()?;
    }
    // 让 i=0 的向量最远，其余都更近：只有放大候选数再过滤才可能捞出它
    let mut pairs: Vec<(u64, [f32; DIM])> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        pairs.push((
            *id,
            if i == 0 {
                [-1.0, 0.0, 0.0, 0.0]
            } else {
                [1.0, 0.0, 0.0, 0.0]
            },
        ));
    }
    seed_vectors(&dir, &pairs);

    let index = SdsIndex::open_readonly(&dir)?;
    let hits = index.semantic_search(&[1.0, 0.0, 0.0, 0.0], 1, Some("目标"), None)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].id, ids[0],
        "候选放大后过滤应能捞出最远但标签匹配的那条"
    );
    Ok(())
}
