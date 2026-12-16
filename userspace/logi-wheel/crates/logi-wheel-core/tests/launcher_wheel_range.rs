// SPDX-License-Identifier: GPL-2.0-only
//! A `range=`, `pedals=` or `centering=` line in games.conf sets the wheel
//! for one game,
//! and the launcher has to be able to put back what was there. The
//! function that writes the attribute is run here under bash against
//! plain files standing in for sysfs: what it prints is the only record
//! of the old values, so a wrong line there leaves a wheel at an arcade
//! racer's rotation in the next road game.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

fn set_wheel_attr(value: &str, attrs: &[&Path]) -> String {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../tools/logi-launch.sh");
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(format!(
            "source <(sed -n '/^set_wheel_attr()/,/^}}/p' '{}'); set_wheel_attr \"$@\"",
            script.display()
        ))
        .arg("_")
        .arg(value);
    cmd.args(attrs);
    let out = cmd.output().expect("run bash");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_rotation_is_written_and_the_old_one_reported() {
    let dir = std::env::temp_dir().join(format!("logi-range-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (g923, dd, same, missing) =
        (dir.join("range"), dir.join("wheel_range"), dir.join("same"), dir.join("missing"));
    fs::write(&g923, "900\n").unwrap();
    fs::write(&dd, "1080\n").unwrap();
    fs::write(&same, "270\n").unwrap();

    let printed = set_wheel_attr("270", &[&g923, &missing, &dd, &same]);

    assert_eq!(fs::read_to_string(&g923).unwrap().trim(), "270");
    assert_eq!(fs::read_to_string(&dd).unwrap().trim(), "270");
    // Nothing for the one already there, so the cleanup does not "restore"
    // it to itself, and nothing for the one that does not exist.
    assert_eq!(printed, format!("{} 900\n{} 1080\n", g923.display(), dd.display()));
    assert!(!missing.exists(), "a wheel that is not there is not created");
    fs::remove_dir_all(&dir).unwrap();
}
