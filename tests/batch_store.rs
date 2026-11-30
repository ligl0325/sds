//! 批量写入：不逐条 commit、哈希去重不走全量导出、upsert 真替换。

use sds::index::{BatchOutcome, BatchStoreOptions, SdsIndex, SdsWriter};
use tempfile::TempDir;

fn open(temp: &TempDir) -> (std::path::PathBuf, SdsWriter) {
    let dir = temp.path().join(".sds");
    let writer = SdsWriter::open(&dir).unwrap();
    (dir, writer)
}

#[test]
fn batch_insert_dedupe_and_commit_once() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let (dir, mut writer) = open(&temp);

    let opts = BatchStoreOptions::default();
    let first = writer.batch_store_with_options("批量第一条", "test", "batch", &opts)?;
    assert!(
        matches!(first, BatchOutcome::Inserted(_)),
        "首次应是 Inserted"
    );

    // 未提交前，另一个句柄看不到（软断言：不阻塞）
    let dup_opts = BatchStoreOptions {
        dedupe: true,
        ..BatchStoreOptions::default()
    };
    let second = writer.batch_store_with_options("批量第一条", "test", "batch", &dup_opts)?;
    assert!(
        matches!(second, BatchOutcome::Skipped(_)),
        "同文本 dedupe 应跳过"
    );
    assert_eq!(first.memory().id, second.memory().id, "跳过时应回指同一条");

    writer.commit()?;
    drop(writer);

    let index = SdsIndex::open_readonly(&dir)?;
    let all = index.export_all()?;
    assert_eq!(all.len(), 1, "去重后只应有一条");
    assert_eq!(all[0].text, "批量第一条");
    Ok(())
}

#[test]
fn batch_upsert_replaces_in_place() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let (dir, mut writer) = open(&temp);

    let created = writer.batch_store_with_options(
        "原始文本",
        "test",
        "batch",
        &BatchStoreOptions::default(),
    )?;
    let id = created.memory().id;
    writer.commit()?;

    let outcome = writer.batch_store_with_options(
        "改过的文本",
        "test",
        "batch",
        &BatchStoreOptions {
            upsert_id: Some(id),
            ..BatchStoreOptions::default()
        },
    )?;
    assert!(matches!(outcome, BatchOutcome::Replaced(_)));
    assert_eq!(outcome.memory().id, id, "upsert 必须保持 id");
    writer.commit()?;
    drop(writer);

    let index = SdsIndex::open_readonly(&dir)?;
    let all = index.export_all()?;
    assert_eq!(all.len(), 1, "覆盖后不应出现两条");
    assert_eq!(all[0].id, id);
    assert_eq!(all[0].text, "改过的文本");
    Ok(())
}

#[test]
fn batch_upsert_missing_id_errors() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let (_dir, mut writer) = open(&temp);
    let err = writer
        .batch_store_with_options(
            "无主文本",
            "test",
            "batch",
            &BatchStoreOptions {
                upsert_id: Some(999_999),
                ..BatchStoreOptions::default()
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("999999"), "错误里应带 id: {err}");
    Ok(())
}

#[test]
fn batch_empty_text_is_rejected() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let (_dir, mut writer) = open(&temp);
    let err = writer
        .batch_store_with_options("   ", "test", "batch", &BatchStoreOptions::default())
        .unwrap_err();
    assert!(err.to_string().contains("text"), "错误应说明 text: {err}");
    Ok(())
}
