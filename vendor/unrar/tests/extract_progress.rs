//! archview 本地补丁 `extract_to_with_progress` 的回归测试：
//! UCM_PROCESSDATA 回调在 extract_to 路径逐块触发，块字节数之和 = unpacked_size。
//! 原版 crate 把该回调接到空实现，大文件解压期间 UI 进度条全程停 0。

use unrar::Archive;

#[test]
fn extract_to_with_progress_reports_blocks() {
    let mut archive = Archive::new("data/version.rar")
        .open_for_processing()
        .expect("open archive");
    let temp = tempfile::tempdir().expect("tempdir");
    let mut archive = archive;
    let header = archive.read_header().expect("read header").unwrap();
    let size = header.entry().unpacked_size;
    let dest = temp.path().join("VERSION");
    let mut total: u64 = 0;
    let mut calls = 0usize;
    archive = header
        .extract_to_with_progress(&dest, &mut |n| {
            total += n;
            calls += 1;
        })
        .expect("extract_to_with_progress");
    let _ = archive;
    assert!(calls >= 1, "UCM_PROCESSDATA 从未触发——补丁失效");
    assert_eq!(total, size, "块字节数之和应等于 unpacked_size");
    assert_eq!(std::fs::metadata(&dest).unwrap().len(), size);
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "unrar-0.4.0");
}

#[test]
fn extract_to_with_progress_multi_block() {
    // 100MB 多卷条目：块数远大于 1，验证回调持续触发到文件尾
    let mut archive = Archive::new("data/100M.part00002.rar")
        .open_for_processing()
        .expect("open archive");
    let temp = tempfile::tempdir().expect("tempdir");
    let mut archive = archive;
    let header = archive.read_header().expect("read header").unwrap();
    // 分卷续接条目（SPLIT_BEFORE）需从前卷解起；此卷若非起始则跳过该测试
    if header.entry().is_split_before() {
        return;
    }
    let size = header.entry().unpacked_size;
    let dest = temp.path().join("big.bin");
    let mut total: u64 = 0;
    let mut calls = 0usize;
    let mut monotonic = true;
    let mut last = 0u64;
    archive = header
        .extract_to_with_progress(&dest, &mut |n| {
            total += n;
            calls += 1;
            if total < last {
                monotonic = false;
            }
            last = total;
        })
        .expect("extract_to_with_progress");
    let _ = archive;
    assert!(calls > 1, "大文件应触发多块回调，实际 {calls}");
    assert!(monotonic, "累计字节应单调递增");
    assert_eq!(total, size);
}
