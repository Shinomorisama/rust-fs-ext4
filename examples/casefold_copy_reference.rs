//! Measure one exclusive create on the saved strict casefold image in Linux.

#[cfg(unix)]
use fs_ext4::superblock::Superblock;
#[cfg(unix)]
use fs_ext4_test_support::{guest_kernel_read, guest_kernel_write, oracle, sha256_hex};
#[cfg(unix)]
use std::{fs, path::Path, process::Output};

#[cfg(unix)]
const GUEST: &str = r#"
import errno
import json
import os
import stat
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, "/repo/tests")
from casefold_behavior_guest import flags, outcome

parent = os.fsencode(os.environ["MNT"]) + b"/fold_small"
stored, alias = parent + b"/Copy-Probe.bin", parent + b"/copy-probe.bin"
original_names = [b"Caf\xc3\xa9", b"ReadMe"]

def observe():
    # Open the alias first on the cold mount.
    through_alias, exact = os.stat(alias), os.stat(stored)
    assert through_alias.st_ino == exact.st_ino
    assert stat.S_ISREG(exact.st_mode)
    assert (exact.st_nlink, exact.st_size, exact.st_blocks) == (1, 0, 0)
    names = sorted(os.listdir(parent))
    assert names == sorted(original_names + [b"Copy-Probe.bin"])
    directory = os.stat(parent)
    assert (directory.st_ino, directory.st_size, directory.st_blocks) == (13, 4096, 8)
    return {"inode": exact.st_ino, "alias_inode": through_alias.st_ino,
            "mode": stat.S_IMODE(exact.st_mode), "links": exact.st_nlink,
            "size": exact.st_size, "sectors": exact.st_blocks,
            "names": [name.decode() for name in names],
            "parent_inode": directory.st_ino, "parent_size": directory.st_size}

def create_empty(path):
    with open(path, "xb"):
        pass

assert os.environ.get("FLTH_GUEST") == "1"
assert "F" in flags(parent) and "I" not in flags(parent)
if sys.argv[1] == "create":
    assert sorted(os.listdir(parent)) == original_names
    before = os.statvfs(parent)
    first = outcome(lambda: create_empty(stored))
    duplicate = outcome(lambda: create_empty(alias))
    after = os.statvfs(parent)
    assert (first, duplicate) == (0, errno.EEXIST)
    delta = (after.f_ffree - before.f_ffree, after.f_bfree - before.f_bfree)
    assert delta == (-1, 0)
    print(json.dumps({"create": first, "duplicate": duplicate, "free_delta": delta,
                      "observation": observe()}, sort_keys=True))
elif sys.argv[1] == "absent":
    alias_errno = outcome(lambda: os.stat(alias))
    exact_errno = outcome(lambda: os.stat(stored))
    assert (alias_errno, exact_errno) == (errno.ENOENT, errno.ENOENT)
    names = sorted(os.listdir(parent))
    assert names == original_names
    directory = os.stat(parent)
    assert (directory.st_ino, directory.st_size, directory.st_blocks) == (13, 4096, 8)
    free = os.statvfs(parent)
    assert (free.f_ffree, free.f_bfree) == (15364, 13304)
    print(json.dumps({"alias_errno": alias_errno, "exact_errno": exact_errno,
                      "names": [name.decode() for name in names],
                      "parent_inode": directory.st_ino, "parent_size": directory.st_size,
                      "free_inodes": free.f_ffree, "free_blocks": free.f_bfree}, sort_keys=True))
else:
    report = os.path.join(os.path.dirname(os.environ["IMG"]), "create.json")
    with open(report) as stream:
        expected = json.load(stream)["observation"]
    actual = observe()
    assert actual == expected
    print(json.dumps(actual, sort_keys=True))
"#;

#[cfg(unix)]
fn save(dir: &Path, name: &str, output: Output) {
    fs::write(dir.join(format!("{name}.json")), &output.stdout).unwrap();
    fs::write(dir.join(format!("{name}.stderr")), &output.stderr).unwrap();
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
fn main() {
    let (kind, phase) = match std::env::args().nth(1).as_deref() {
        None => ("linux", "cold"),
        Some("--staged") => ("staged", "cold"),
        Some("--journaled") => ("journaled", "cold"),
        Some("--recover") => ("recovered", "cold"),
        Some("--recover-unpublished") => ("recovered", "absent"),
        Some(other) => panic!("unknown casefold copy reference argument: {other}"),
    };
    let dir = fs::canonicalize("tmp/strict-casefold-copy").unwrap();
    let original = dir.join("input.img");
    let input = fs::read(&original).unwrap();
    let image = dir.join(format!("{kind}.img"));
    let image = image.to_str().unwrap();
    let guest = |phase| format!("python3 - {phase} <<'CASEFOLD_PY'\n{GUEST}\nCASEFOLD_PY\n");
    if kind == "linux" {
        fs::write(image, &input).unwrap();
        save(&dir, "create", guest_kernel_write(image, &guest("create")));
    } else if kind == "recovered" {
        let interrupted = dir.join("interrupted.img");
        let before_replay = fs::read(&interrupted).unwrap();
        let sb = Superblock::parse(before_replay[1024..2048].to_vec()).unwrap();
        assert_ne!(
            sb.feature_incompat & fs_ext4::features::Incompat::RECOVER.bits(),
            0
        );
        fs::write(image, &before_replay).unwrap();
        save(&dir, "replay", guest_kernel_write(image, &guest(phase)));
        assert!(fs::read(interrupted).unwrap() == before_replay);
    }
    let finished = fs::read(image).unwrap();
    save(&dir, "cold", guest_kernel_read(image, &guest(phase)));

    let checker = oracle("e2fsck").args(["-fn", image]).judged();
    fs::write(dir.join("e2fsck.txt"), checker.report()).unwrap();
    checker.clean("strict casefold Copy-Probe.bin");
    assert!(fs::read(image).unwrap() == finished);
    assert!(fs::read(original).unwrap() == input);
    let before = Superblock::parse(input[1024..2048].to_vec()).unwrap();
    let after = Superblock::parse(finished[1024..2048].to_vec()).unwrap();
    let expected_debit = u32::from(phase != "absent");
    assert_eq!(
        after.free_inodes_count + expected_debit,
        before.free_inodes_count
    );
    assert_eq!(after.free_blocks_count, before.free_blocks_count);
    assert!(after.is_clean());
    assert_eq!(
        after.feature_incompat & fs_ext4::features::Incompat::RECOVER.bits(),
        0
    );
    let counts = format!(
        "Free inodes {} -> {}, free blocks {} -> {}\n{kind} image SHA-256 {}\n",
        before.free_inodes_count,
        after.free_inodes_count,
        before.free_blocks_count,
        after.free_blocks_count,
        sha256_hex(&finished)
    );
    fs::write(dir.join("allocation.txt"), &counts).unwrap();
    print!("{counts}");
}

#[cfg(not(unix))]
fn main() {
    panic!("run the casefold reference with the Linux harness");
}
