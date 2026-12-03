//! Binary-level check: a failing native `bin/magento setup:upgrade` makes
//! se-updater exit with Magento's exit code (product PRD: "Native command exit
//! code is preserved on fallback").

use std::fs;
use std::path::Path;
use std::process::Command;

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
    fs::write(path, contents).expect("write");
}

#[test]
fn native_exit_code_propagates() {
    if Command::new("php").arg("-v").output().is_err() {
        eprintln!("skipping: php is not available");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(
        root,
        "bin/magento",
        "<?php fwrite(STDERR, \"native failed\\n\"); exit(3);\n",
    );
    write(
        root,
        "app/etc/config.php",
        "<?php return ['modules' => []];\n",
    );
    write(root, "app/etc/env.php", "<?php return [];\n");
    write(root, "composer.lock", "{}\n");

    let output = Command::new(env!("CARGO_BIN_EXE_se-updater"))
        .arg("--root")
        .arg(root)
        .args([
            "--color",
            "never",
            "upgrade",
            "--keep-generated",
            "--force-native",
        ])
        .output()
        .expect("run se-updater");

    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
