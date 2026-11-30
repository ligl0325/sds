//! 定位 `sds store` 在实库上的耗时分布（不提交、不打补丁，只在副本上跑）。
//!
//! 用法：
//! ```bash
//! cargo test --release --test prof_store -- --ignored --nocapture
//! ```
//! 需设置 `SDS_PROF_DIR` 指向一个**可写副本**的数据目录（如 /tmp/sds_copy/.sds）。

use sds::index::{SdsIndex, SdsWriter};
use std::time::Instant;

fn dir() -> std::path::PathBuf {
    std::env::var("SDS_PROF_DIR")
        .map(std::path::PathBuf::from)
        .expect("请设置 SDS_PROF_DIR 指向副本数据目录")
}

#[test]
#[ignore]
fn profile_store_phases() {
    let dir = dir();
    let mut open_readonly = Vec::new();
    let mut open_writer = Vec::new();
    let mut write_only = Vec::new();
    let mut commit_only = Vec::new();

    for i in 0..8 {
        let t = Instant::now();
        let _ = SdsIndex::open_readonly(&dir).unwrap();
        open_readonly.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let mut writer = SdsWriter::open(&dir).unwrap();
        open_writer.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        writer
            .batch_store(
                &format!("耗时探针第{i}条 北道私埠候石船 角票断齿三道"),
                "prof",
                "prof",
            )
            .unwrap();
        write_only.push(t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        writer.commit().unwrap();
        commit_only.push(t.elapsed().as_secs_f64() * 1000.0);
        drop(writer);
    }

    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    println!("阶段中位数（ms）");
    println!("  open_readonly : {:8.1}", med(&mut open_readonly));
    println!("  open_writer   : {:8.1}", med(&mut open_writer));
    println!("  write_only    : {:8.1}", med(&mut write_only));
    println!("  commit        : {:8.1}", med(&mut commit_only));
    println!(
        "  合计          : {:8.1}",
        med(&mut open_writer) + med(&mut write_only) + med(&mut commit_only)
    );
}
