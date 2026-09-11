use sds::{SdsIndex, SdsWriter};
use tempfile::TempDir;

/// 同一 (source, tags) 的多版副本：只保留最新一条，且 dry_run 不删。
#[test]
fn test_it_dedupe_001_keeps_newest_per_source_and_tags() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let data_dir = temp.path().join(".sds");
    let mut writer = SdsWriter::open(&data_dir)?;

    writer.store(
        "第一版正文",
        "shijia_chapters",
        "小说,番外,番外97_何三娘_灯",
    )?;
    writer.store(
        "第二版正文",
        "shijia_chapters",
        "小说,番外,番外97_何三娘_灯",
    )?;
    writer.store(
        "第三版正文",
        "shijia_chapters",
        "小说,番外,番外97_何三娘_灯",
    )?;
    // 另一个 key 不得被牵连
    writer.store("别章正文", "shijia_chapters", "小说,番外,番外96_郑丽花_臀")?;

    let dry = writer.dedupe_keep_newest(None, true)?;
    assert_eq!(dry.duplicate_keys, 1);
    assert_eq!(dry.pending_removal, 2);
    assert_eq!(dry.removed, 0);
    assert_eq!(writer.status().memories, 4, "dry_run 不得删除任何条目");

    let stats = writer.dedupe_keep_newest(None, false)?;
    assert_eq!(stats.duplicate_keys, 1);
    assert_eq!(stats.removed, 2);
    assert_eq!(writer.status().memories, 2);

    let remaining = SdsIndex::open_readonly(&data_dir)?.export_all()?;
    let texts: Vec<&str> = remaining.iter().map(|m| m.text.as_str()).collect();
    assert!(
        texts.contains(&"第三版正文"),
        "必须保留最新版，实得 {texts:?}"
    );
    assert!(!texts.contains(&"第一版正文"));
    assert!(!texts.contains(&"第二版正文"));
    assert!(texts.contains(&"别章正文"), "其他 key 不得被删");
    Ok(())
}

/// source 过滤只作用于匹配的 source，别的 source 的同名 key 不动。
#[test]
fn test_it_dedupe_002_source_filter_scopes_removal() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let data_dir = temp.path().join(".sds");
    let mut writer = SdsWriter::open(&data_dir)?;

    writer.store("世家旧版", "shijia_chapters", "小说,番外,番外97_何三娘_灯")?;
    writer.store("世家新版", "shijia_chapters", "小说,番外,番外97_何三娘_灯")?;
    writer.store(
        "别的项目旧版",
        "hack_world_chapters",
        "小说,番外,番外97_何三娘_灯",
    )?;
    writer.store(
        "别的项目新版",
        "hack_world_chapters",
        "小说,番外,番外97_何三娘_灯",
    )?;

    let stats = writer.dedupe_keep_newest(Some("shijia"), false)?;
    assert_eq!(stats.removed, 1, "只应删 shijia 源的一条旧版");
    assert_eq!(writer.status().memories, 3);

    let remaining = SdsIndex::open_readonly(&data_dir)?.export_all()?;
    let texts: Vec<&str> = remaining.iter().map(|m| m.text.as_str()).collect();
    assert!(
        texts.contains(&"别的项目旧版"),
        "非目标 source 的旧版必须留着"
    );
    assert!(texts.contains(&"别的项目新版"));
    assert!(texts.contains(&"世家新版"));
    Ok(())
}

/// delete_ids 批量删除：一次调用删多条（含元数据同步），未提交前由调用方 commit。
#[test]
fn test_it_dedupe_003_delete_ids_batch_removes_all_given() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let data_dir = temp.path().join(".sds");
    let mut writer = SdsWriter::open(&data_dir)?;

    let a = writer.store("批量删除甲", "test", "batch")?;
    let b = writer.store("批量删除乙", "test", "batch")?;
    let _c = writer.store("批量删除丙", "test", "batch")?;

    let deleted = writer.delete_ids(&[a.id, b.id])?;
    writer.commit()?;
    assert_eq!(deleted, 2);
    assert_eq!(writer.status().memories, 1);

    let remaining = SdsIndex::open_readonly(&data_dir)?.export_all()?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].text, "批量删除丙");

    // 空列表是空操作，不是错误
    assert_eq!(writer.delete_ids(&[])?, 0);
    Ok(())
}
