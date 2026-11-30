//! 批量写入的边界：超长文本、Unicode、批内去重、连续 upsert。

use sds::index::{BatchOutcome, BatchStoreOptions, SdsIndex, SdsWriter};
use tempfile::TempDir;

fn open() -> (TempDir, std::path::PathBuf, SdsWriter) {
    let temp = TempDir::new().unwrap();
    let dir = temp.path().join(".sds");
    let writer = SdsWriter::open(&dir).unwrap();
    (temp, dir, writer)
}

#[test]
fn huge_document_roundtrips() {
    let (_temp, dir, mut writer) = open();
    // 1 MB 纯汉字：远超单条 term 上限，验证的是“存得下、取得回”，不指望被分词检索到
    let big: String = "岭".repeat(1_000_000);
    let outcome = writer
        .batch_store_with_options(&big, "edge", "huge", &BatchStoreOptions::default())
        .unwrap();
    assert!(matches!(outcome, BatchOutcome::Inserted(_)));
    writer.commit().unwrap();
    drop(writer);

    let index = SdsIndex::open_readonly(&dir).unwrap();
    let all = index.export_all().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].text.chars().count(), 1_000_000);
}

#[test]
fn unicode_and_emoji_roundtrip_and_search() {
    let (_temp, dir, mut writer) = open();
    let text = "旧钉坊的扁座刻线：两头不出头、中间最深、收尾直 🧱⚒️";
    writer
        .batch_store_with_options(text, "edge", "unicode", &BatchStoreOptions::default())
        .unwrap();
    writer.commit().unwrap();
    drop(writer);

    let index = SdsIndex::open_readonly(&dir).unwrap();
    let all = index.export_all().unwrap();
    assert_eq!(all[0].text, text, "Unicode 应原样往返");

    let hits = index.search("扁座刻线", 5, None, None).unwrap();
    assert_eq!(hits.len(), 1, "中文部分应可检索");
}

#[test]
fn batch_dedupe_returns_same_id_without_second_row() {
    let (_temp, dir, mut writer) = open();
    let first = writer
        .batch_store_with_options("同文本", "edge", "dedupe", &BatchStoreOptions::default())
        .unwrap();
    let dup = writer
        .batch_store_with_options(
            "同文本",
            "edge",
            "dedupe",
            &BatchStoreOptions {
                dedupe: true,
                ..BatchStoreOptions::default()
            },
        )
        .unwrap();
    assert!(matches!(dup, BatchOutcome::Skipped(_)));
    assert_eq!(first.memory().id, dup.memory().id);
    writer.commit().unwrap();
    drop(writer);

    let index = SdsIndex::open_readonly(&dir).unwrap();
    assert_eq!(index.export_all().unwrap().len(), 1);
}

#[test]
fn consecutive_upserts_keep_single_row_and_latest_text() {
    let (_temp, dir, mut writer) = open();
    let id = writer
        .batch_store_with_options("v1", "edge", "upsert", &BatchStoreOptions::default())
        .unwrap()
        .memory()
        .id;
    writer.commit().unwrap();

    for round in 2..=3 {
        let text = format!("v{round}");
        let outcome = writer
            .batch_store_with_options(
                &text,
                "edge",
                "upsert",
                &BatchStoreOptions {
                    upsert_id: Some(id),
                    ..BatchStoreOptions::default()
                },
            )
            .unwrap();
        assert!(matches!(outcome, BatchOutcome::Replaced(_)));
        assert_eq!(outcome.memory().id, id);
        writer.commit().unwrap();
    }
    drop(writer);

    let index = SdsIndex::open_readonly(&dir).unwrap();
    let all = index.export_all().unwrap();
    assert_eq!(all.len(), 1, "连续 upsert 只应留一行");
    assert_eq!(all[0].text, "v3");
}
