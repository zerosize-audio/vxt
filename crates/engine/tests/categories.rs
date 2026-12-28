//! The patch category names, checked against the list the V-Synth XT OS holds in RAM.
//!
//! Needs the user's V-Synth XT OS package and the boot snapshot cached for it, which are not in the
//! repository. The test prints a skip note and passes without:
//! - `VSYNTH_XT_ZIP`: the V-Synth XT OS package (its hash names the snapshot);
//! - `VSYNTH_XT_CACHE`: the cache folder holding the boot snapshot of that package.

use std::path::PathBuf;

use vxt_engine::cache;
use vxt_engine::synth_state::CATEGORIES;

/// The words of a name, whatever separates them: the OS breaks its labels over two lines.
fn words(name: &str) -> Vec<&str> {
    name.split(|c: char| c.is_whitespace() || c == '/').filter(|w| !w.is_empty()).collect()
}

#[test]
fn category_names_match_the_os() {
    let (Some(zip), Some(dir)) = (std::env::var_os("VSYNTH_XT_ZIP"), std::env::var_os("VSYNTH_XT_CACHE")) else {
        eprintln!("skipped: set VSYNTH_XT_ZIP and VSYNTH_XT_CACHE to check the category names");
        return;
    };
    let hash = cache::hash_file(&PathBuf::from(zip)).expect("hash package");
    let path = cache::snapshot_path(&PathBuf::from(dir), &hash);
    if !path.is_file() {
        eprintln!("skipped: no boot snapshot for this package in the cache folder");
        return;
    }
    let machine = cache::load_snapshot(&path, &hash).expect("load snapshot");
    let ram: Vec<u8> = (0..machine.board.xt_ram.len()).map(|i| machine.board.xt_ram[i]).collect();

    // The NUL-padded labels of the category buttons: `No Assign` directly followed by `Synth`.
    let first = b"No Assign\0\0\0Synth\0";
    let start = ram.windows(first.len()).position(|w| w == first).expect("the OS's category list");
    let os: Vec<&str> = ram[start..]
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .take(CATEGORIES.len())
        .map(|s| std::str::from_utf8(s).expect("ASCII label"))
        .collect();

    assert_eq!(CATEGORIES.len(), 16, "a patch stores its category as 0..=15");
    for (n, (ours, theirs)) in CATEGORIES.iter().zip(&os).enumerate() {
        assert_eq!(words(ours), words(theirs), "category {n}");
    }
}
