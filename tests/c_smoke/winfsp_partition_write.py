"""Verify a released GPT image and compare the pinned Linux readback with Windows."""

import argparse
import ctypes
import json
import os
import shutil
from hashlib import sha256 as hash_bytes
from pathlib import Path
from tempfile import TemporaryDirectory

from winfsp_return_copy import (
    COPY_PAYLOAD,
    DRIVE,
    ORDINARY_PARTITION_MARKER,
    ORDINARY_PARTITION_PAYLOAD,
    ORDINARY_WRITE_NAME,
    checked_non_strict_inputs,
    checked_partition_inputs,
    mounted,
    require,
    require_absent,
    sha256,
)

EDITED_PAYLOAD = COPY_PAYLOAD[:4096] + bytes(byte ^ 0xFF for byte in COPY_PAYLOAD[4096:])


def report(path):
    return json.loads(path.read_text(encoding="utf-8"))


def checked_release(fixture, windows, build, source):
    executable = build / "ext4.exe"
    filesystem, filesystem_digest, executable_digest, alias = checked_non_strict_inputs(executable, fixture, source)
    disk, input_digest, second = checked_partition_inputs(fixture, filesystem_digest, alias, paired=True)
    table = report(fixture / "paired" / "partition-table.json")["partitiontable"]
    sector_size = table["sectorsize"]
    first = table["partitions"][0]
    start = first["start"] * sector_size
    end = start + first["size"] * sector_size
    casefold_start = second["partition_start_sector"] * sector_size
    casefold_end = casefold_start + second["partition_sectors"] * sector_size
    before = disk.read_bytes()
    after = (windows / disk.name).read_bytes()
    released = hash_bytes(after).hexdigest()
    observed = report(windows / "ordinary-write.json")
    require(observed["source"] == source and observed["executable_sha256"] == executable_digest,
            "Windows write receipt source or executable differs")
    require(observed["partition"] == 1 and observed["flushed"] is True and observed["drive_removed"] is True,
            "Missing Windows partition 1 flush or clean release")
    require(observed["image_sha256"] == input_digest and observed["released_sha256"] == released
            and (windows / "disk.sha256").read_text(encoding="utf-8").split() == [released, disk.name],
            "Windows write receipt disk digests differ")
    require(len(before) == len(after), "Windows changed the whole-disk length")
    require(before[:start] == after[:start], "Windows changed bytes before partition 1")
    require(before[end:] == after[end:], "Windows changed bytes after partition 1")
    require(before[start:end] != after[start:end], "Windows did not change partition 1")
    require(after[casefold_start:casefold_end] == filesystem.read_bytes(), "Casefold partition bytes differ")
    result = {
        "source": source, "input_sha256": input_digest, "released_sha256": released,
        "disk_length": len(after), "ordinary_range": [start, end],
        "ordinary_sha256": hash_bytes(after[start:end]).hexdigest(),
        "casefold_range": [casefold_start, casefold_end], "casefold_sha256": filesystem_digest,
        "prefix_sha256": hash_bytes(after[:start]).hexdigest(),
        "suffix_sha256": hash_bytes(after[end:]).hexdigest(),
    }
    return after, result


def verify_disk(fixture, windows, build, evidence, source):
    after, result = checked_release(fixture, windows, build, source)
    start, end = result["ordinary_range"]
    (evidence / "ordinary.img").write_bytes(after[start:end])
    (evidence / "isolation.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")


def verify_readback(fixture, windows, evidence):
    observed = report(windows / "ordinary-write.json")
    cold = report(evidence / "ordinary-partition-write.json")
    release = report(evidence / "isolation.json")
    require(release["ordinary_sha256"] == sha256(evidence / "ordinary.img"), "Linux readback changed the slice")
    marker = report(fixture / "paired" / "ordinary-marker.json")
    require(observed["marker"] == marker and marker["casefold_directory_absent"] is True,
            "Windows marker receipt differs from the original Linux marker")
    del marker["casefold_directory_absent"]
    require(cold["files"][ORDINARY_PARTITION_MARKER] == marker, "Linux readback changed the marker")
    saved = cold["files"][ORDINARY_WRITE_NAME]
    require(saved["size"] == len(COPY_PAYLOAD) and saved["payload_sha256"] == hash_bytes(COPY_PAYLOAD).hexdigest()
            and dict(saved, name=ORDINARY_WRITE_NAME) == observed["file"] and saved["inode"] != marker["inode"],
            "Linux readback differs from the Windows write")
    print("Linux verified the persisted Windows file and marker. All bytes outside GPT partition 1 match.")


def edited_disk(before, release, evidence):
    start, end = release["ordinary_range"]
    edited = (evidence / "ordinary-edited.img").read_bytes()
    require(hash_bytes(before).hexdigest() == release["released_sha256"], "Linux edit input disk differs")
    require(len(edited) == end - start and edited != before[start:end], "Invalid edited partition slice")
    prior = report(evidence / "ordinary-partition-write.json")
    cold = report(evidence / "ordinary-partition-edited.json")
    edit = report(evidence / "edit-ordinary-partition.json")
    old_file = prior["files"][ORDINARY_WRITE_NAME]
    expected = dict(old_file, payload_sha256=hash_bytes(EDITED_PAYLOAD).hexdigest())
    marker = prior["files"][ORDINARY_PARTITION_MARKER]
    require(edit == {"before": old_file, "after": expected}
            and cold["files"] == {ORDINARY_WRITE_NAME: expected, ORDINARY_PARTITION_MARKER: marker}
            and cold["names"] == prior["names"], "Linux edit changed the file identity, marker or expected bytes")
    disk = before[:start] + edited + before[end:]
    receipt = {
        "source": release["source"], "partition": 1, "ordinary_range": [start, end],
        "windows_disk_sha256": release["released_sha256"], "edited_disk_sha256": hash_bytes(disk).hexdigest(),
        "edited_partition_sha256": hash_bytes(edited).hexdigest(), "file": expected, "marker": marker,
    }
    return disk, receipt


def assemble_edit(windows, evidence):
    release = report(evidence / "isolation.json")
    disk, receipt = edited_disk((windows / "disk.img").read_bytes(), release, evidence)
    (evidence / "edited-disk.img").write_bytes(disk)
    (evidence / "edit-release.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")


def verify_windows_edit(fixture, windows, build, evidence, source, output):
    before, release = checked_release(fixture, windows, build, source)
    require(release == report(evidence / "isolation.json"), "Linux input partition receipt differs")
    expected_disk, edit = edited_disk(before, release, evidence)
    image = evidence / "edited-disk.img"
    require(image.read_bytes() == expected_disk and edit == report(evidence / "edit-release.json"),
            "Linux release differs from the exact edited partition and original outer bytes")
    executable = build / "ext4.exe"
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    with TemporaryDirectory(dir=output) as work:
        disposable = Path(work) / image.name
        shutil.copyfile(image, disposable)
        require(sha256(disposable) == edit["edited_disk_sha256"], "Windows copy differs from the released Linux disk")
        command = [str(executable), "mount", str(disposable), "--drive", DRIVE, "--part", "1", "--ro"]
        with mounted(kernel, command, "RO", output / "mount.log") as root:
            for name, expected, receipt in (
                (ORDINARY_WRITE_NAME, EDITED_PAYLOAD, edit["file"]),
                (ORDINARY_PARTITION_MARKER, ORDINARY_PARTITION_PAYLOAD, edit["marker"]),
            ):
                with (root / name).open("rb") as stream:
                    payload = stream.read()
                    entry = os.fstat(stream.fileno())
                require(payload == expected and (entry.st_ino, entry.st_size) == (receipt["inode"], receipt["size"]),
                        f"Windows readback differs from the cold Linux report for {name}")
            require_absent(root / "fold_indexed")
        released = sha256(disposable)
        require(released == edit["edited_disk_sha256"], "Returning read-only Windows mount changed the disk")
    result = dict(edit, executable_sha256=sha256(executable), released_sha256=released, drive_removed=True)
    (output / "edit-return.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print("Windows read the Linux edit on partition 1. The original inode and whole released disk match.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("fixture", "windows", "build", "evidence"):
        parser.add_argument(name, type=Path)
    parser.add_argument("source")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--readback", action="store_true")
    modes.add_argument("--assemble-edit", action="store_true")
    modes.add_argument("--return-to-windows", type=Path)
    args = parser.parse_args()
    if args.readback:
        verify_readback(args.fixture, args.windows, args.evidence)
    elif args.assemble_edit:
        assemble_edit(args.windows, args.evidence)
    elif args.return_to_windows:
        verify_windows_edit(args.fixture, args.windows, args.build, args.evidence, args.source, args.return_to_windows)
    else:
        verify_disk(args.fixture, args.windows, args.build, args.evidence, args.source)
