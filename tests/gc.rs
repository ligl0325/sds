//! 临时文件回收：`gc` 删除孤儿 .tmp*，且不动“太新”的文件。

use sds::index::{SdsIndex, SdsWriter};
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn gc_sweeps_orphan_tmp_files() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let index_dir = dir.join("tantivy_index");
    {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store("留一条真数据", "test", "gc")?;
    }

    // 造两个孤儿临时文件（模拟被强杀的 writer）
    let junk_a = index_dir.join(".tmpAAAAAA");
    let junk_b = index_dir.join(".tmpBBBBBB");
    std::fs::write(&junk_a, vec![0u8; 4096])?;
    std::fs::write(&junk_b, vec![0u8; 2048])?;
    assert!(junk_a.exists() && junk_b.exists());

    let mut writer = SdsWriter::open(&dir)?;
    // min_age = 0：测试需要立刻回收刚造出来的文件
    let stats = writer.gc(false, Duration::from_secs(0))?;
    assert!(stats.swept_files >= 2, "至少扫掉两个孤儿: {stats:?}");
    assert!(!junk_a.exists(), "孤儿文件应被删除");
    assert!(!junk_b.exists(), "孤儿文件应被删除");
    assert_eq!(stats.remaining_tmp_files, 0, "不应有残留");
    drop(writer);

    // 真数据不能被 gc 波及
    let index = SdsIndex::open_readonly(&dir)?;
    assert_eq!(index.export_all()?.len(), 1);
    Ok(())
}

#[test]
fn gc_keeps_fresh_tmp_files() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let index_dir = dir.join("tantivy_index");
    {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store("x", "test", "gc")?;
    }
    let fresh = index_dir.join(".tmpFRESH1");
    std::fs::write(&fresh, vec![0u8; 1024])?;

    let mut writer = SdsWriter::open(&dir)?;
    let stats = writer.gc(false, Duration::from_secs(600))?;
    assert!(fresh.exists(), "太新的临时文件不应被删");
    assert_eq!(stats.swept_files, 0);
    assert!(stats.remaining_tmp_files >= 1);
    Ok(())
}

#[test]
fn gc_dry_run_reports_without_deleting() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let index_dir = dir.join("tantivy_index");
    {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store("y", "test", "gc")?;
    }
    let junk = index_dir.join(".tmpCCCCCC");
    std::fs::write(&junk, vec![0u8; 512])?;

    let mut writer = SdsWriter::open(&dir)?;
    let stats = writer.gc(true, Duration::from_secs(0))?;
    assert!(stats.dry_run);
    assert!(junk.exists(), "预演不应删除文件");
    assert!(stats.remaining_tmp_files >= 1);
    Ok(())
}

#[test]
fn status_reports_tmp_stats() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    let index_dir = dir.join("tantivy_index");
    {
        let mut writer = SdsWriter::open(&dir)?;
        writer.store("z", "test", "gc")?;
    }
    std::fs::write(index_dir.join(".tmpDDDDDD"), vec![0u8; 1024])?;

    let index = SdsIndex::open_readonly(&dir)?;
    let status = index.status();
    assert!(status.tmp_files >= 1, "status 应报告 tmp 文件数");
    assert!(status.tmp_size >= 1024, "status 应报告 tmp 字节数");
    Ok(())
}
