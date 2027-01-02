//! Measure strict casefold creation and content writes in the Linux harness.

#[cfg(unix)]
#[path = "../tests/support/casefold_fixture_format.rs"]
mod casefold_fixture_format;
#[cfg(unix)]
use fs_ext4::{block_io::FileDevice, jbd2, superblock::Superblock, Filesystem};
#[cfg(unix)]
use fs_ext4_test_support::{guest_kernel_read, guest_kernel_write, oracle, sha256_hex};
#[cfg(unix)]
use std::{fs, path::Path, process::Output, sync::Arc};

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
fn check_reference_image(image: &str, dir: &Path, phase: &str) -> (u64, u32, u32, u32) {
    check_reference_profile(image, dir, phase, fs_ext4::superblock::EXT4_VALID_FS, 1)
}

#[cfg(unix)]
fn check_reference_profile(
    image: &str,
    dir: &Path,
    phase: &str,
    expected_state: u16,
    encoding_flags: u16,
) -> (u64, u32, u32, u32) {
    let report = oracle("e2fsck").args(["-fn", image]).judged();
    fs::write(dir.join(format!("{phase}.e2fsck.txt")), report.report()).unwrap();
    report.clean(phase);

    let fs = Filesystem::mount_lazy(Arc::new(FileDevice::open(image).unwrap())).unwrap();
    let sb = &fs.sb;
    assert_eq!(
        (sb.block_size(), sb.inode_size, sb.desc_size),
        (4096, 256, 64)
    );
    assert_eq!(
        (sb.feature_compat, sb.feature_incompat, sb.feature_ro_compat),
        (0x24, 0x200c2, 0x40b)
    );
    assert_eq!(
        (sb.encoding_id().unwrap(), sb.encoding_flags().unwrap()),
        (1, encoding_flags)
    );
    assert_eq!(sb.state, expected_state);
    assert!(fs.csum.verify_superblock(&sb.raw));
    let journal = jbd2::read_superblock(&fs).unwrap().unwrap();
    assert!(journal.is_clean() && journal.uses_64bit() && journal.uses_csum_v3());
    let [group] = fs.groups.as_slice() else {
        panic!("expected one group");
    };
    (
        sb.free_blocks_count,
        sb.free_inodes_count,
        group.free_blocks_count,
        group.free_inodes_count,
    )
}

#[cfg(unix)]
fn content_guest(phase: &str) -> String {
    format!(
        "python3 - {phase} <<'CASEFOLD_PY'\n{}\nCASEFOLD_PY\n",
        include_str!("../tests/support/casefold_content_guest.py")
    )
}

#[cfg(unix)]
fn populate_reference(dir: &Path, image: &str, strict: bool) {
    casefold_fixture_format::format_casefold_fixture(image, 4096, strict);
    let populate = format!(
        "python3 - populate <<'CASEFOLD_PY'\n{}\nCASEFOLD_PY\n",
        include_str!("../tests/casefold_fixture_guest.py")
    );
    save(dir, "populate", guest_kernel_write(image, &populate));
}

#[cfg(unix)]
fn non_strict_reference(dir: &Path) {
    use std::fmt::Write as _;

    let path = dir.join("fixture.img");
    let image = path.to_str().unwrap();
    populate_reference(dir, image, false);
    let released = fs::read(&path).unwrap();
    let alias = "unicode-alias-indexed";
    save(dir, alias, guest_kernel_read(image, &content_guest(alias)));
    check_reference_profile(
        image,
        dir,
        "non-strict",
        fs_ext4::superblock::EXT4_VALID_FS,
        0,
    );
    assert!(fs::read(&path).unwrap() == released);

    let mut manifest = format!("{}  fixture.img\n", sha256_hex(&released));
    for name in ["unicode-alias-indexed.json", "non-strict.e2fsck.txt"] {
        let digest = sha256_hex(&fs::read(dir.join(name)).unwrap());
        writeln!(&mut manifest, "{digest}  {name}").unwrap();
    }
    fs::write(dir.join("unicode-alias-indexed.sha256"), manifest).unwrap();
    prepare_ordinary_partition(&dir.join("paired"));
    for layout in ["single", "paired"] {
        let partition = oracle("bash")
            .args(["-s", "--"])
            .arg(dir)
            .arg(layout)
            .stdin(include_str!("../tests/support/casefold_partition_guest.sh").as_bytes())
            .output();
        assert!(
            partition.status.success(),
            "{layout} partition reference: {}{}",
            String::from_utf8_lossy(&partition.stdout),
            String::from_utf8_lossy(&partition.stderr)
        );
    }
    println!(
        "Linux verified the non-strict profile, GPT partition bytes, cold indexed alias, and unchanged disk"
    );
}

#[cfg(unix)]
fn prepare_ordinary_partition(dir: &Path) {
    fs::create_dir(dir).unwrap();
    let path = dir.join("ordinary.img");
    let image = path.to_str().unwrap();
    fs::File::create_new(&path)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    let created = oracle("mke2fs")
        .args([
            "-q", "-F", "-t", "ext4", "-b", "4096", "-I", "256", "-m", "0",
            "-O", "none,has_journal,extent,64bit,dir_index,filetype,sparse_super,large_file,huge_file,metadata_csum",
            "-E", "lazy_itable_init=0,lazy_journal_init=0", image,
        ])
        .output();
    assert!(
        created.status.success(),
        "ordinary fixture: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    save(
        dir,
        "ordinary-populate",
        guest_kernel_write(
            image,
            r#"printf 'Ordinary GPT partition one\n' > "$MNT/ordinary-marker.txt""#,
        ),
    );
    let report = oracle("e2fsck").args(["-fn", image]).judged();
    fs::write(dir.join("ordinary.e2fsck.txt"), report.report()).unwrap();
    report.clean("ordinary GPT partition");
}

#[cfg(unix)]
fn content_reference(dir: &Path) {
    let base = dir.join("fixture.img");
    let empty = dir.join("empty.img");
    let content = dir.join("content.img");
    let base = base.to_str().unwrap();
    let empty = empty.to_str().unwrap();
    let content = content.to_str().unwrap();
    populate_reference(dir, base, true);
    fs::copy(base, empty).unwrap();
    save(
        dir,
        "create-empty",
        guest_kernel_write(empty, &content_guest("create")),
    );

    let initial = fs::read(empty).unwrap();
    save(
        dir,
        "empty",
        guest_kernel_read(empty, &content_guest("empty")),
    );
    let (blocks, inodes, group_blocks, group_inodes) = check_reference_image(empty, dir, "empty");
    fs::copy(empty, content).unwrap();
    save(
        dir,
        "write-content",
        guest_kernel_write(content, &content_guest("write")),
    );

    let written = fs::read(content).unwrap();
    save(
        dir,
        "content",
        guest_kernel_read(content, &content_guest("content")),
    );
    assert_eq!(
        check_reference_image(content, dir, "content"),
        (blocks - 1, inodes, group_blocks - 1, group_inodes)
    );
    assert!(fs::read(empty).unwrap() == initial);
    assert!(fs::read(content).unwrap() == written);
    fs::write(
        dir.join("images.sha256"),
        format!(
            "{}  empty.img\n{}  content.img\n",
            sha256_hex(&initial),
            sha256_hex(&written)
        ),
    )
    .unwrap();
    println!("Linux content reference passed: alias-first readback, one allocated block and two clean images");
}

#[cfg(unix)]
fn compare_driver_content(dir: &Path) {
    let image = dir.join("driver-content.img");
    let image = image.to_str().unwrap();
    let finished = fs::read(image).unwrap();
    save(
        dir,
        "driver-content",
        guest_kernel_read(image, &content_guest("content")),
    );
    let reference = fs::read(dir.join("content.img")).unwrap();
    let sb = Superblock::parse(reference[1024..2048].to_vec()).unwrap();
    let (blocks, inodes, group_blocks, group_inodes) =
        check_reference_image(image, dir, "driver-content");
    assert_eq!(
        (blocks, inodes),
        (sb.free_blocks_count, sb.free_inodes_count)
    );
    assert_eq!((u64::from(group_blocks), group_inodes), (blocks, inodes));
    assert_eq!(
        fs::read(dir.join("driver-content.json")).unwrap(),
        fs::read(dir.join("content.json")).unwrap()
    );
    assert!(fs::read(image).unwrap() == finished);
    let staged = fs::read(dir.join("driver-staged.img")).unwrap();
    fs::write(
        dir.join("driver-content.sha256"),
        format!(
            "{}  driver-staged.img\n{}  driver-content.img\n",
            sha256_hex(&staged),
            sha256_hex(&finished)
        ),
    )
    .unwrap();
    println!("Driver content matches the cold Linux reference");
}

#[cfg(unix)]
fn prepare_ownership_occupancy(dir: &Path) {
    let high = dir.join("occupancy-high");
    fs::create_dir(&high).unwrap();
    let base = dir.join("fixture.img");
    let populated = high.join("fixture.img");
    fs::write(&populated, fs::read(&base).unwrap()).unwrap();
    let populated = populated.to_str().unwrap();
    save(
        &high,
        "occupancy",
        guest_kernel_write(populated, &content_guest("add-empty-inodes")),
    );
    let low = check_reference_image(base.to_str().unwrap(), dir, "occupancy-low");
    let high_counts = check_reference_image(populated, &high, "occupancy-high");
    assert_eq!(high_counts, (low.0, low.1 - 224, low.2, low.3 - 224));

    let empty = high.join("empty.img");
    fs::copy(populated, &empty).unwrap();
    let empty = empty.to_str().unwrap();
    save(
        &high,
        "create-empty",
        guest_kernel_write(empty, &content_guest("create")),
    );
    save(
        &high,
        "empty",
        guest_kernel_read(empty, &content_guest("empty")),
    );
}

#[cfg(unix)]
fn compare_released_file(
    dir: &Path,
    phase: &str,
    readback: &str,
    reference: &str,
    label: &str,
    data_blocks: u64,
) {
    let path = dir.join(format!("{phase}.img"));
    let image = path.to_str().unwrap();
    let released = fs::read(image).unwrap();
    let input = fs::read(dir.join("fixture.img")).unwrap();
    let sb = Superblock::parse(input[1024..2048].to_vec()).unwrap();
    save(
        dir,
        phase,
        guest_kernel_read(image, &content_guest(readback)),
    );
    assert_eq!(
        fs::read(dir.join(format!("{phase}.json"))).unwrap(),
        fs::read(dir.join(format!("{reference}.json"))).unwrap()
    );
    let (blocks, inodes, group_blocks, group_inodes) = check_reference_image(image, dir, phase);
    assert_eq!(
        (blocks, inodes),
        (sb.free_blocks_count - data_blocks, sb.free_inodes_count - 1)
    );
    assert_eq!((u64::from(group_blocks), group_inodes), (blocks, inodes));
    assert!(fs::read(image).unwrap() == released);
    fs::write(
        dir.join(format!("{label}.sha256")),
        format!(
            "{}  fixture.img\n{}  {phase}.img\n",
            sha256_hex(&input),
            sha256_hex(&released)
        ),
    )
    .unwrap();
}

#[cfg(unix)]
fn compare_checked_create(dir: &Path, route: &str) {
    let label = format!("{route}-create");
    compare_released_file(dir, &format!("driver-{label}"), "empty", "empty", &label, 0);
    println!("Linux verifies one empty file after the private {route} create and release");
}

#[cfg(unix)]
enum ContentRecovery {
    Unpublished,
    Published,
    FailedCheckedWrite,
    FailedCheckedCheckpoint,
    FailedCallbackFlush,
    FailedProbeFlush,
}

#[cfg(unix)]
fn recover_driver_content(dir: &Path, recovery: ContentRecovery) {
    let (boundary, phase, reference, verdict) = match recovery {
        ContentRecovery::Unpublished => (
            "unpublished",
            "empty",
            "empty",
            "Linux keeps the file empty after an unpublished content transaction",
        ),
        ContentRecovery::Published => (
            "published",
            "content",
            "content",
            "Linux recovers the full payload after a published content transaction",
        ),
        ContentRecovery::FailedCheckedWrite => (
            "failed-checked-write",
            "grown",
            "linux-create-grown",
            "Linux preserves the sparse file after a failed checked write before publication",
        ),
        ContentRecovery::FailedCheckedCheckpoint => (
            "failed-checked-checkpoint",
            "full-content",
            "linux-copy-content",
            "Linux recovers the full payload after the first checked checkpoint write fails",
        ),
        ContentRecovery::FailedCallbackFlush => (
            "callback-flush-failed",
            "callback-flush",
            "linux-copy-timestamp",
            "Linux recovers all 5123 committed bytes and timestamps after the failed private callback flush",
        ),
        ContentRecovery::FailedProbeFlush => (
            "probe-flush-failed",
            "probe-flush",
            "linux-copy-timestamp",
            "Linux recovers all 5123 committed bytes and timestamps after the failed private probe flush",
        ),
    };
    let interrupted = dir.join(format!("driver-{boundary}.img"));
    let recovered = dir.join(format!("recovered-{phase}.img"));
    let recovered = recovered.to_str().unwrap();
    let before = fs::read(&interrupted).unwrap();
    let dirty = Superblock::parse(before[1024..2048].to_vec()).unwrap();
    assert_ne!(
        dirty.feature_incompat & fs_ext4::features::Incompat::RECOVER.bits(),
        0
    );
    fs::write(recovered, &before).unwrap();

    let timestamp = matches!(
        recovery,
        ContentRecovery::FailedCallbackFlush | ContentRecovery::FailedProbeFlush
    );
    let guest = content_guest(if timestamp { "copy-timestamp" } else { phase });
    let replay_guest = if timestamp {
        assert!(!dirty.is_clean());
        fs::copy(
            dir.join(format!("driver-{boundary}-before.json")),
            dir.join(format!("recovered-{phase}-before.json")),
        )
        .unwrap();
        // Reading during the writable recovery mount must preserve atime.
        format!("mount -o remount,noatime \"$MNT\"\n{guest}")
    } else {
        guest.clone()
    };
    let replay_report = format!("replay-{phase}");
    let cold_report = format!("cold-{phase}");
    save(
        dir,
        &replay_report,
        guest_kernel_write(recovered, &replay_guest),
    );
    let finished = fs::read(recovered).unwrap();
    save(dir, &cold_report, guest_kernel_read(recovered, &guest));
    let expected = fs::read(dir.join(format!("{reference}.json"))).unwrap();
    if matches!(recovery, ContentRecovery::Published) {
        assert_eq!(fs::read(dir.join("driver-content.json")).unwrap(), expected);
    }
    for report in [replay_report, cold_report] {
        assert_eq!(
            fs::read(dir.join(format!("{report}.json"))).unwrap(),
            expected,
            "{report}"
        );
    }
    let reference_image = fs::read(dir.join(format!("{reference}.img"))).unwrap();
    let reference = Superblock::parse(reference_image[1024..2048].to_vec()).unwrap();
    // Linux clears RECOVER on this image and preserves the state left by the failed mount.
    let expected_state = match recovery {
        ContentRecovery::FailedCheckedWrite
        | ContentRecovery::FailedCheckedCheckpoint
        | ContentRecovery::FailedCallbackFlush
        | ContentRecovery::FailedProbeFlush => dirty.state,
        _ => fs_ext4::superblock::EXT4_VALID_FS,
    };
    let (blocks, inodes, group_blocks, group_inodes) = check_reference_profile(
        recovered,
        dir,
        &format!("recovered-{phase}"),
        expected_state,
        1,
    );
    assert_eq!(
        (blocks, inodes),
        (reference.free_blocks_count, reference.free_inodes_count)
    );
    assert_eq!((u64::from(group_blocks), group_inodes), (blocks, inodes));
    assert!(fs::read(recovered).unwrap() == finished);
    assert!(fs::read(&interrupted).unwrap() == before);
    let mut hashes = format!(
        "{}  driver-{boundary}.img\n{}  recovered-{phase}.img\n",
        sha256_hex(&before),
        sha256_hex(&finished)
    );
    if timestamp {
        use std::fmt::Write as _;
        for report in [
            format!("driver-{boundary}-before.json"),
            format!("recovered-{phase}-before.json"),
        ] {
            writeln!(
                hashes,
                "{}  {report}",
                sha256_hex(&fs::read(dir.join(&report)).unwrap())
            )
            .unwrap();
        }
    }
    fs::write(dir.join(format!("{boundary}-content.sha256")), hashes).unwrap();
    println!("{verdict}");
}

#[cfg(unix)]
enum CopyComparison {
    SparseGrow,
    FullWrite,
    ModificationTime,
    CreateGrow,
    CreateGrowWrite,
    CreateGrowWriteMtime,
}

#[cfg(unix)]
fn compare_copy_step(dir: &Path, step: CopyComparison) {
    use std::fmt::Write as _;

    let (input, label, operation, result_image, readback, allocated) = match step {
        CopyComparison::SparseGrow => ("empty", "sparse-grow", "grow", "grown", "grown", (0, 0)),
        CopyComparison::FullWrite => (
            "driver-grown",
            "full-content",
            "write-full",
            "full-content",
            "full-content",
            (2, 0),
        ),
        CopyComparison::ModificationTime => (
            "driver-full-content",
            "timestamp",
            "set-mtime",
            "timestamp",
            "timestamp",
            (0, 0),
        ),
        CopyComparison::CreateGrow => (
            "fixture",
            "create-grow",
            "create-grow",
            "create-grown",
            "grown",
            (0, 1),
        ),
        CopyComparison::CreateGrowWrite => (
            "fixture",
            "copy-content",
            "create-grow-write",
            "copy-content",
            "full-content",
            (2, 1),
        ),
        CopyComparison::CreateGrowWriteMtime => (
            "fixture",
            "copy-timestamp",
            "create-grow-write-mtime",
            "copy-timestamp",
            "copy-timestamp",
            (2, 1),
        ),
    };
    let input = dir.join(format!("{input}.img"));
    let before = fs::read(&input).unwrap();
    let sb = Superblock::parse(before[1024..2048].to_vec()).unwrap();
    if matches!(step, CopyComparison::ModificationTime) {
        save(
            dir,
            "timestamp-input",
            guest_kernel_read(input.to_str().unwrap(), &content_guest("timestamp-input")),
        );
    }
    let reference = dir.join(format!("linux-{result_image}.img"));
    let reference = reference.to_str().unwrap();
    fs::write(reference, &before).unwrap();
    let write_report = if matches!(step, CopyComparison::CreateGrowWriteMtime) {
        "linux-copy-timestamp-before"
    } else {
        operation
    };
    save(
        dir,
        write_report,
        guest_kernel_write(reference, &content_guest(operation)),
    );

    let mut hashes = String::new();
    for phase in [
        format!("linux-{result_image}"),
        format!("driver-{result_image}"),
    ] {
        let name = format!("{phase}.img");
        let path = dir.join(&name);
        let image = path.to_str().unwrap();
        let finished = fs::read(image).unwrap();
        save(
            dir,
            &phase,
            guest_kernel_read(image, &content_guest(readback)),
        );
        let (blocks, inodes, group_blocks, group_inodes) =
            check_reference_image(image, dir, &phase);
        assert_eq!(
            (blocks, inodes),
            (
                sb.free_blocks_count - allocated.0,
                sb.free_inodes_count - allocated.1
            )
        );
        assert_eq!((u64::from(group_blocks), group_inodes), (blocks, inodes));
        assert!(fs::read(image).unwrap() == finished);
        writeln!(&mut hashes, "{}  {name}", sha256_hex(&finished)).unwrap();
    }
    assert_eq!(
        fs::read(dir.join(format!("linux-{result_image}.json"))).unwrap(),
        fs::read(dir.join(format!("driver-{result_image}.json"))).unwrap()
    );
    assert!(fs::read(&input).unwrap() == before);
    let (staged, result) = match step {
        CopyComparison::SparseGrow => (None, "Linux and the staged sparse grow agree on all 5123 bytes and zero allocated sectors"),
        CopyComparison::FullWrite => (Some("driver-full-staged.img"), "Linux and the checkpointed driver agree on all 5123 payload bytes and two allocated blocks"),
        CopyComparison::ModificationTime => (Some("driver-timestamp-staged.img"), "Linux and the checkpointed driver agree on modification time and preserve access time and payload"),
        CopyComparison::CreateGrow => (None, "Linux and the checked driver agree on create followed by sparse resize in one session"),
        CopyComparison::CreateGrowWrite => (None, "Linux and the checked driver agree on the 5123-byte payload after create and resize in one session"),
        CopyComparison::CreateGrowWriteMtime => (None, "Linux and the checked driver agree on the payload and modification time after one copy session"),
    };
    if let Some(name) = staged {
        let image = fs::read(dir.join(name)).unwrap();
        writeln!(&mut hashes, "{}  {name}", sha256_hex(&image)).unwrap();
    }
    if input.ends_with("fixture.img") {
        writeln!(&mut hashes, "{}  fixture.img", sha256_hex(&before)).unwrap();
    }
    if matches!(step, CopyComparison::CreateGrowWriteMtime) {
        for name in [
            "linux-copy-timestamp-before.json",
            "driver-copy-timestamp-before.json",
        ] {
            let report = fs::read(dir.join(name)).unwrap();
            writeln!(&mut hashes, "{}  {name}", sha256_hex(&report)).unwrap();
        }
    }
    fs::write(dir.join(format!("{label}.sha256")), hashes).unwrap();
    println!("{result}");
}

#[cfg(unix)]
enum CopyRelease {
    Flush,
    CallbackGuards,
    CallbackMtime,
    CallbackFlush,
    ProbeMtime,
    ProbeFlush,
    NativeProbeCopy,
    ExternalProbeCopy,
}

#[cfg(unix)]
fn compare_copy_release(dir: &Path, step: CopyRelease) {
    use std::fmt::Write as _;

    let name_cases = [
        "unicode-alias",
        "unicode-alias-indexed",
        "ordinary-siblings",
    ];
    let (phase, label, result) = match step {
        CopyRelease::Flush => (
            "driver-copy-flushed",
            "copy-release",
            "Linux verifies the copied file after explicit checked flush and release",
        ),
        CopyRelease::CallbackGuards => (
            "driver-copy-callbacks",
            "copy-callbacks",
            "Linux verifies the copied file after separate guarded callbacks",
        ),
        CopyRelease::CallbackMtime => (
            "driver-callback-timestamp",
            "callback-mtime",
            "Linux verifies modification time, preserved access time and all 5123 bytes after the private callback update",
        ),
        CopyRelease::CallbackFlush => (
            "driver-callback-flushed",
            "callback-flush",
            "Linux verifies all 5123 bytes and timestamps after explicit private callback flush and finish",
        ),
        CopyRelease::ProbeMtime => (
            "driver-probe-timestamp",
            "probe-mtime",
            "Linux verifies modification time, preserved access time and all 5123 bytes after the private probe update",
        ),
        CopyRelease::ProbeFlush => (
            "driver-probe-flushed",
            "probe-flush",
            "Linux verifies all 5123 bytes and timestamps after explicit private probe flush and finish",
        ),
        CopyRelease::NativeProbeCopy => (
            "native-copy",
            "native-copy",
            "Linux verifies all 5123 bytes and timestamps after the native Windows copy and release",
        ),
        CopyRelease::ExternalProbeCopy => (
            "external-copy",
            "external-copy",
            "Linux verifies the external Windows copy after explicit checked release",
        ),
    };
    let input = fs::read(dir.join("fixture.img")).unwrap();
    let sb = Superblock::parse(input[1024..2048].to_vec()).unwrap();
    let path = dir.join(format!("{phase}.img"));
    let image = path.to_str().unwrap();
    let released = fs::read(&path).unwrap();
    save(
        dir,
        phase,
        guest_kernel_read(image, &content_guest("copy-timestamp")),
    );
    assert_eq!(
        fs::read(dir.join(format!("{phase}.json"))).unwrap(),
        fs::read(dir.join("linux-copy-timestamp.json")).unwrap()
    );
    if matches!(step, CopyRelease::NativeProbeCopy) {
        for case in name_cases {
            save(dir, case, guest_kernel_read(image, &content_guest(case)));
        }
    }
    let (blocks, inodes, group_blocks, group_inodes) = check_reference_image(image, dir, phase);
    assert_eq!(
        (blocks, inodes),
        (sb.free_blocks_count - 2, sb.free_inodes_count - 1)
    );
    assert_eq!((u64::from(group_blocks), group_inodes), (blocks, inodes));
    assert!(fs::read(&path).unwrap() == released);

    let mut hashes = String::new();
    writeln!(&mut hashes, "{}  {phase}.img", sha256_hex(&released)).unwrap();
    let before = format!("{phase}-before.json");
    let bytes = fs::read(dir.join(&before)).unwrap();
    writeln!(&mut hashes, "{}  {before}", sha256_hex(&bytes)).unwrap();
    if matches!(step, CopyRelease::Flush) {
        for name in [
            "driver-copy-flush-failed.img",
            "driver-copy-flush-failed-before.json",
        ] {
            let bytes = fs::read(dir.join(name)).unwrap();
            writeln!(&mut hashes, "{}  {name}", sha256_hex(&bytes)).unwrap();
        }
    }
    fs::write(dir.join(format!("{label}.sha256")), hashes).unwrap();
    if matches!(step, CopyRelease::NativeProbeCopy) {
        let image_digest = sha256_hex(&released);
        for case in name_cases {
            let report = fs::read(dir.join(format!("{case}.json"))).unwrap();
            fs::write(
                dir.join(format!("{case}.sha256")),
                format!(
                    "{image_digest}  native-copy.img\n{}  {case}.json\n",
                    sha256_hex(&report)
                ),
            )
            .unwrap();
        }
    }
    println!("{result}");
}

#[cfg(unix)]
fn compare_linux_edit(dir: &Path) {
    use std::fmt::Write as _;

    let original = dir.join("native-copy.img");
    let original_counts = check_reference_image(original.to_str().unwrap(), dir, "native-copy");
    let phase = "linux-edited-copy";
    let edited = dir.join(format!("{phase}.img"));
    fs::copy(original, &edited).unwrap();
    let image = edited.to_str().unwrap();
    save(
        dir,
        "edit-native-copy",
        guest_kernel_write(image, &content_guest("edit-native-copy")),
    );
    let released = fs::read(&edited).unwrap();
    save(dir, phase, guest_kernel_read(image, &content_guest(phase)));
    assert_eq!(check_reference_image(image, dir, phase), original_counts);
    assert!(fs::read(&edited).unwrap() == released);

    let mut hashes = format!("{}  {phase}.img\n", sha256_hex(&released));
    for extension in ["json", "e2fsck.txt"] {
        let name = format!("{phase}.{extension}");
        let bytes = fs::read(dir.join(&name)).unwrap();
        writeln!(&mut hashes, "{}  {name}", sha256_hex(&bytes)).unwrap();
    }
    fs::write(dir.join(format!("{phase}.sha256")), hashes).unwrap();
    println!("Linux verified the in-place edit by alias on a fresh mount and passed the filesystem checker");
}

#[cfg(unix)]
fn check_ordinary_partition(dir: &Path, image_name: &str, readback: &str) {
    let path = dir.join(format!("{image_name}.img"));
    let image = path.to_str().unwrap();
    let report = oracle("e2fsck").args(["-fn", image]).judged();
    fs::write(
        dir.join(format!("{image_name}.e2fsck.txt")),
        report.report(),
    )
    .unwrap();
    report.clean(image_name);
    save(
        dir,
        readback,
        guest_kernel_read(image, &content_guest(readback)),
    );
}

#[cfg(unix)]
fn edit_ordinary_partition(dir: &Path) {
    let edited = dir.join("ordinary-edited.img");
    fs::copy(dir.join("ordinary.img"), &edited).unwrap();
    let phase = "edit-ordinary-partition";
    save(
        dir,
        phase,
        guest_kernel_write(edited.to_str().unwrap(), &content_guest(phase)),
    );
    let released = fs::read(&edited).unwrap();
    check_ordinary_partition(dir, "ordinary-edited", "ordinary-partition-edited");
    assert!(fs::read(edited).unwrap() == released);
}

#[cfg(unix)]
fn main() {
    let mode = std::env::args().nth(1);
    if mode.as_deref() == Some("--verify-ordinary-partition-write") {
        let dir = fs::canonicalize("tmp/ordinary-partition-write").unwrap();
        check_ordinary_partition(&dir, "ordinary", "ordinary-partition-write");
        return edit_ordinary_partition(&dir);
    }
    if mode.as_deref() == Some("--non-strict-reference") {
        let dir = Path::new("tmp/non-strict-casefold");
        fs::create_dir_all(dir).unwrap();
        return non_strict_reference(&fs::canonicalize(dir).unwrap());
    }
    let dir = fs::canonicalize("tmp/strict-casefold-copy").unwrap();
    let (kind, phase) = match mode.as_deref() {
        Some("--content-reference") => return content_reference(&dir),
        Some("--prepare-ownership-occupancy") => return prepare_ownership_occupancy(&dir),
        Some("--compare-ownership-occupancy") => {
            let high = dir.join("occupancy-high");
            compare_checked_create(&high, "checked");
            return compare_copy_step(&high, CopyComparison::CreateGrowWrite);
        }
        Some("--journaled-content") => return compare_driver_content(&dir),
        Some("--recover-unpublished-content") => {
            return recover_driver_content(&dir, ContentRecovery::Unpublished)
        }
        Some("--recover-published-content") => {
            return recover_driver_content(&dir, ContentRecovery::Published)
        }
        Some("--recover-failed-checked-write") => {
            return recover_driver_content(&dir, ContentRecovery::FailedCheckedWrite)
        }
        Some("--recover-failed-checked-checkpoint") => {
            return recover_driver_content(&dir, ContentRecovery::FailedCheckedCheckpoint)
        }
        Some("--recover-failed-callback-flush") => {
            return recover_driver_content(&dir, ContentRecovery::FailedCallbackFlush)
        }
        Some("--recover-failed-probe-flush") => {
            return recover_driver_content(&dir, ContentRecovery::FailedProbeFlush)
        }
        Some("--sparse-grow") => return compare_copy_step(&dir, CopyComparison::SparseGrow),
        Some("--full-content") => return compare_copy_step(&dir, CopyComparison::FullWrite),
        Some("--timestamp") => return compare_copy_step(&dir, CopyComparison::ModificationTime),
        Some("--checked-create") => return compare_checked_create(&dir, "checked"),
        Some("--callback-create") => return compare_checked_create(&dir, "callback"),
        Some("--probe-create") => return compare_checked_create(&dir, "probe"),
        Some("--probe-reopen") => {
            compare_released_file(
                &dir,
                "driver-probe-reopen",
                "empty",
                "empty",
                "probe-reopen",
                0,
            );
            println!("Linux verifies one empty file after the private probe reopen and release");
            return;
        }
        Some("--callback-grow") => {
            compare_released_file(
                &dir,
                "driver-callback-grown",
                "grown",
                "linux-create-grown",
                "callback-grow",
                0,
            );
            println!("Linux verifies 5123 zero bytes and zero allocated sectors after the private callback resize");
            return;
        }
        Some("--create-grow") => return compare_copy_step(&dir, CopyComparison::CreateGrow),
        Some("--probe-grow") => {
            compare_released_file(
                &dir,
                "driver-probe-grown",
                "grown",
                "linux-create-grown",
                "probe-grow",
                0,
            );
            println!("Linux verifies 5123 zero bytes after the private probe resize and release");
            return;
        }
        Some("--copy-content") => return compare_copy_step(&dir, CopyComparison::CreateGrowWrite),
        Some("--probe-write") => {
            compare_released_file(
                &dir,
                "driver-probe-written",
                "full-content",
                "linux-copy-content",
                "probe-write",
                2,
            );
            println!(
                "Linux verifies all 5123 bytes and two data blocks after the private probe write"
            );
            return;
        }
        Some("--callback-write") => {
            compare_released_file(
                &dir,
                "driver-callback-written",
                "full-content",
                "linux-copy-content",
                "callback-write",
                2,
            );
            println!("Linux verifies all 5123 payload bytes and two data blocks after the private callback write");
            return;
        }
        Some("--copy-timestamp") => {
            return compare_copy_step(&dir, CopyComparison::CreateGrowWriteMtime)
        }
        Some("--copy-release") => return compare_copy_release(&dir, CopyRelease::Flush),
        Some("--copy-callbacks") => return compare_copy_release(&dir, CopyRelease::CallbackGuards),
        Some("--callback-mtime") => return compare_copy_release(&dir, CopyRelease::CallbackMtime),
        Some("--probe-mtime") => return compare_copy_release(&dir, CopyRelease::ProbeMtime),
        Some("--probe-flush") => return compare_copy_release(&dir, CopyRelease::ProbeFlush),
        Some("--native-probe-copy") => {
            return compare_copy_release(&dir, CopyRelease::NativeProbeCopy)
        }
        Some("--linux-edit-native-copy") => return compare_linux_edit(&dir),
        Some("--external-probe-copy") => {
            return compare_copy_release(&dir, CopyRelease::ExternalProbeCopy);
        }
        Some("--callback-flush") => return compare_copy_release(&dir, CopyRelease::CallbackFlush),
        None => ("linux", "cold"),
        Some("--staged") => ("staged", "cold"),
        Some("--journaled") => ("journaled", "cold"),
        Some("--recover") => ("recovered", "cold"),
        Some("--recover-unpublished") => ("recovered", "absent"),
        Some(other) => panic!("unknown casefold copy reference argument: {other}"),
    };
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
