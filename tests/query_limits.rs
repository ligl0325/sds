//! 查询词上限：超长查询必须被截断且不报错（压测里 8000 字查询曾要 ~3 s）。

use sds::index::{MAX_QUERY_CHARS, SdsIndex, SdsWriter, clamp_query};
use tempfile::TempDir;

#[test]
fn clamp_query_truncates_by_chars_not_bytes() {
    let long = "北道私埠".repeat(1000); // 4000 字 / 12000 字节
    let clamped = clamp_query(&long);
    assert_eq!(clamped.chars().count(), MAX_QUERY_CHARS);
    assert!(
        clamped.is_char_boundary(clamped.len()),
        "截断后必须是合法 UTF-8 边界"
    );

    let short = "北道私埠";
    assert_eq!(clamp_query(short), short, "短查询原样返回");
}

#[test]
fn very_long_query_still_searches() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let dir = temp.path().join(".sds");
    {
        let mut writer = SdsWriter::open(&dir)?;
        for i in 0..5 {
            writer.store(&format!("第{i}条 北道私埠候石船"), "limits", "query")?;
        }
    }
    let index = SdsIndex::open_readonly(&dir)?;
    // 无空格超长串：会被截断并按短语解析，只要求"不报错"
    let long = "北道私埠".repeat(2000); // 8000 字 → 截到 128 字
    index.search(&long, 10, None, None)?;

    // 带空格的长查询：分词后是独立词项，应正常命中
    let spaced = "北道私埠 ".repeat(500);
    let hits = index.search(&spaced, 10, None, None)?;
    assert_eq!(hits.len(), 5, "带空格的长查询应命中全部相关文档");
    Ok(())
}
