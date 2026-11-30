//! 有界自动归并：连写跨越段数阈值时，文档不丢、段数受控、检索仍可用。

use sds::index::{SdsIndex, SdsWriter};
use tempfile::TempDir;

const WRITES: usize = 70;

#[test]
fn repeated_writes_across_threshold_keep_docs_and_cap_segments() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");

    // 每条一次 open + commit，模拟 CLI 的真实写法（段数会持续增长并越过阈值）
    for i in 0..WRITES {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store(&format!("有界归并第{i}条 共同词"), "merge", "bounded")?;
    }

    let index = SdsIndex::open_readonly(&dir)?;
    let segments = index.segment_ids().len();
    assert!(
        segments <= 32,
        "段数应被压在自动归并阈值内，实际 {segments}"
    );
    assert!(
        segments > 1 || WRITES <= 32,
        "写过 {WRITES} 条后不应只剩 1 段（那意味着整库重写）"
    );

    let all = index.export_all()?;
    assert_eq!(all.len(), WRITES, "归并不许丢文档");
    for i in 0..WRITES {
        assert!(
            all.iter().any(|m| m.text.contains(&format!("第{i}条"))),
            "第{i}条在归并后消失"
        );
    }

    let hits = index.search("共同词", WRITES, None, None)?;
    assert_eq!(hits.len(), WRITES, "归并后检索仍应命中全部");
    Ok(())
}

#[test]
fn explicit_compact_still_collapses_to_one_segment() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    for i in 0..6 {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store(&format!("待合并 {i}"), "merge", "compact")?;
    }
    let mut writer = SdsWriter::open(&dir)?;
    let stats = writer.compact()?;
    assert_eq!(stats.segments_after, 1, "显式 compact 仍应合并到 1 段");
    assert_eq!(stats.memories, 6);
    drop(writer);

    let index = SdsIndex::open_readonly(&dir)?;
    assert_eq!(index.export_all()?.len(), 6);
    Ok(())
}
