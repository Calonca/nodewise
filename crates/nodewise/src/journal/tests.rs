#[test]
fn a_second_commit_keeps_the_changes_originals() {
    let _l = super::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("nodewise-journal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("a.txt");
    std::fs::write(&f, "before").unwrap();
    super::begin();
    super::write(&f, "after").unwrap();
    super::commit();
    // The verdict writes a picture with no journal open, then the script's end commits again.
    super::write(dir.join("picture.png"), "x").unwrap();
    super::commit();
    let o = super::originals();
    assert_eq!(o.get(&f), Some(&Some(b"before".to_vec())));
    assert!(!o.contains_key(&dir.join("picture.png")));
    let _ = std::fs::remove_dir_all(&dir);
}
