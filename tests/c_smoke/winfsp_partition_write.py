"""Verify a released GPT image and compare the pinned Linux readback with Windows."""

import argparse
import json
from hashlib import sha256 as hash_bytes
from pathlib import Path

from winfsp_return_copy import (
    COPY_PAYLOAD,
    ORDINARY_PARTITION_MARKER,
    ORDINARY_WRITE_NAME,
    checked_non_strict_inputs,
    checked_partition_inputs,
    require,
    sha256,
)


def report(path):
    return json.loads(path.read_text(encoding="utf-8"))


def verify_disk(fixture, windows, build, evidence, source):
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
    (evidence / "ordinary.img").write_bytes(after[start:end])
    result = {
        "source": source, "input_sha256": input_digest, "released_sha256": released,
        "disk_length": len(after), "ordinary_range": [start, end],
        "ordinary_sha256": sha256(evidence / "ordinary.img"),
        "casefold_range": [casefold_start, casefold_end], "casefold_sha256": filesystem_digest,
        "prefix_sha256": hash_bytes(after[:start]).hexdigest(),
        "suffix_sha256": hash_bytes(after[end:]).hexdigest(),
    }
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


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("fixture", "windows", "build", "evidence"):
        parser.add_argument(name, type=Path)
    parser.add_argument("source")
    parser.add_argument("--readback", action="store_true")
    args = parser.parse_args()
    if args.readback:
        verify_readback(args.fixture, args.windows, args.evidence)
    else:
        verify_disk(args.fixture, args.windows, args.build, args.evidence, args.source)
