"""Read Linux-verified files on fresh Windows WinFsp mounts."""

import argparse
import ctypes
import json
import os
import shutil
import subprocess
from hashlib import sha256 as hash_bytes
from pathlib import Path
from struct import unpack_from
from tempfile import TemporaryDirectory

from winfsp_checked import COPY_PAYLOAD, DRIVE, DRIVE_MASK, TRACE_MTIME_NS, mounted, require, sha256

UNICODE_ALIAS = "CAFE\u0301"
UNICODE_STORED = "Caf\u00e9"
UNICODE_PAYLOAD = b"casefold composed Unicode payload\n"
ORDINARY_PAYLOADS = {"ReadMe": b"ordinary mixed case\n", "README": b"ordinary uppercase\n"}
CASEFOLD_REFUSAL = "unsupported INCOMPAT features: 0x00020000"
ORDINARY_PARTITION_MARKER = "ordinary-marker.txt"
ORDINARY_PARTITION_PAYLOAD = b"Ordinary GPT partition one\n"
ORDINARY_WRITE_NAME = "ordinary-write.bin"


def checked_build(executable: Path, comparison: Path, source: str, image_source: str | None = None) -> str:
    build = executable.parent
    require(
        (comparison / "source-commit.txt").read_text(encoding="utf-8").strip() == (image_source or source)
        and f"Casefold ext4 {source}" in (build / "source.txt").read_text(encoding="utf-8").splitlines(),
        "Windows build or Linux comparison source revision mismatch",
    )
    executable_digest = sha256(executable)
    require(
        (build / "exe.sha256").read_text(encoding="utf-8").split() == [executable_digest, "ext4.exe"],
        "Windows executable digest mismatch",
    )
    return executable_digest


def checked_inputs(
    executable: Path, comparison: Path, source: str, linux_edit: bool = False, image_source: str | None = None
):
    executable_digest = checked_build(executable, comparison, source, image_source)
    image = comparison / "native-copy.img"
    require(image.stat().st_size == 64 * 1024 * 1024, "Unexpected native-copy image length")
    image_digest = sha256(image)
    sidecar = comparison / "native-copy-before.json"
    manifest = dict(
        line.split()[::-1] for line in (comparison / "native-copy.sha256").read_text(encoding="utf-8").splitlines()
    )
    require(
        manifest == {"native-copy.img": image_digest, sidecar.name: sha256(sidecar)},
        "Linux-verified image or timestamp sidecar digest mismatch",
    )
    expected = json.loads((comparison / "native-copy.json").read_text(encoding="utf-8"))
    require(
        (expected["size"], expected["payload_sha256"], expected["mtime_ns"])
        == (len(COPY_PAYLOAD), hash_bytes(COPY_PAYLOAD).hexdigest(), TRACE_MTIME_NS),
        "Linux readback differs from the reference copy",
    )
    payload = COPY_PAYLOAD
    if linux_edit:
        original_digest = image_digest
        image = comparison / "linux-edited-copy.img"
        report = comparison / "linux-edited-copy.json"
        checker = comparison / "linux-edited-copy.e2fsck.txt"
        require(image.stat().st_size == 64 * 1024 * 1024, "Unexpected Linux-edited image length")
        image_digest = sha256(image)
        require(image_digest != original_digest, "Linux edit has the original image digest")
        manifest = dict(
            line.split()[::-1]
            for line in (comparison / "linux-edited-copy.sha256").read_text(encoding="utf-8").splitlines()
        )
        require(
            manifest == {image.name: image_digest, report.name: sha256(report), checker.name: sha256(checker)},
            "Linux-edited image or report digest mismatch",
        )
        payload = COPY_PAYLOAD[:4096] + bytes(byte ^ 0xFF for byte in COPY_PAYLOAD[4096:])
        edited = json.loads(report.read_text(encoding="utf-8"))
        require(
            edited == dict(expected, payload_sha256=hash_bytes(payload).hexdigest(),
                           mtime_ns=TRACE_MTIME_NS + 1_000_000_000),
            "Linux edit differs from the expected payload, modification time or unchanged metadata",
        )
        expected = edited
    return image, image_digest, executable_digest, expected, payload


def checked_name_report(comparison: Path, image_digest: str, case: str):
    report = comparison / f"{case}.json"
    manifest = dict(
        line.split()[::-1]
        for line in (comparison / f"{case}.sha256").read_text(encoding="utf-8").splitlines()
    )
    require(
        manifest == {"native-copy.img": image_digest, report.name: sha256(report)},
        f"{case} report or Linux-verified image digest mismatch",
    )
    return json.loads(report.read_text(encoding="utf-8"))


def checked_unicode_inputs(comparison: Path, image_digest: str, names: list[str], case: str = "unicode-alias"):
    expected = checked_name_report(comparison, image_digest, case)
    return check_unicode_report(expected, names, case)


def check_unicode_report(expected, names: list[str] | None, case: str):
    if case == "unicode-alias-indexed":
        names = sorted([UNICODE_STORED, "ReadMe"] + [
            f"File_{number:04d}_casefold_payload.txt" for number in range(1000)
        ])
        require(
            expected["parent"] == "fold_indexed" and expected["directory_indexed"] is True,
            "Linux did not verify the populated index",
        )
    require(
        expected["alias_opened_first"] == UNICODE_ALIAS
        and expected["stored_name"] == UNICODE_STORED
        and expected["names"] == names
        and UNICODE_STORED in names
        and UNICODE_ALIAS not in names
        and expected["size"] == len(UNICODE_PAYLOAD)
        and expected["payload_sha256"] == hash_bytes(UNICODE_PAYLOAD).hexdigest()
        and expected["inode"] == expected["alias_inode"]
        and expected["unaccented_absent"] is True,
        "Linux Unicode alias report does not match the reference entry",
    )
    return expected


def checked_non_strict_inputs(executable: Path, comparison: Path, source: str):
    executable_digest = checked_build(executable, comparison, source)
    image = comparison / "fixture.img"
    require(image.stat().st_size == 64 * 1024 * 1024, "Unexpected non-strict fixture length")
    image_digest = sha256(image)
    report = comparison / "unicode-alias-indexed.json"
    checker = comparison / "non-strict.e2fsck.txt"
    manifest = dict(
        line.split()[::-1]
        for line in (comparison / "unicode-alias-indexed.sha256").read_text(encoding="utf-8").splitlines()
    )
    require(
        manifest == {image.name: image_digest, report.name: sha256(report), checker.name: sha256(checker)},
        "Non-strict Linux fixture or report digest mismatch",
    )
    with image.open("rb") as stream:
        stream.seek(1024)
        superblock = stream.read(1024)
    require(
        unpack_from("<H", superblock, 0x38) == (0xEF53,)
        and unpack_from("<I", superblock, 0x18) == (2,)
        and unpack_from("<III", superblock, 0x5C) == (0x24, 0x200C2, 0x40B)
        and unpack_from("<HH", superblock, 0x27C) == (1, 0),
        "Expected the 4 KiB non-strict Unicode 12.1 casefold profile",
    )
    expected = check_unicode_report(json.loads(report.read_text(encoding="utf-8")), None, "unicode-alias-indexed")
    return image, image_digest, executable_digest, expected


def checked_partition_inputs(comparison: Path, filesystem_digest: str, expected_alias, paired: bool = False):
    if paired:
        comparison = comparison / "paired"
    image = comparison / "disk.img"
    require(image.stat().st_size == (84 if paired else 68) * 1024 * 1024, "Unexpected whole-disk image length")
    disk_digest = sha256(image)
    table_report = comparison / "partition-table.json"
    alias_report = comparison / "partition-alias.json"
    manifest = dict(
        line.split()[::-1]
        for line in (comparison / "partition.sha256").read_text(encoding="utf-8").splitlines()
    )
    expected_digests = {image.name: disk_digest, table_report.name: sha256(table_report), alias_report.name: sha256(alias_report)}
    if paired:
        for name in ("ordinary.img", "ordinary-marker.json", "ordinary.e2fsck.txt"):
            expected_digests[name] = sha256(comparison / name)
    require(manifest == expected_digests, "Partitioned Linux fixture or report digest mismatch")
    table = json.loads(table_report.read_text(encoding="utf-8"))["partitiontable"]
    require(
        table["label"] == "gpt" and table["unit"] == "sectors" and table["sectorsize"] == 512
        and len(table["partitions"]) == (2 if paired else 1),
        "Unexpected GPT partition count or sector size",
    )
    expected_layout = [(2048, 32768), (34816, 131072)] if paired else [(2048, 131072)]
    require(
        [(part["start"], part["size"]) for part in table["partitions"]] == expected_layout
        and table["firstlba"] <= expected_layout[0][0]
        and sum(expected_layout[-1]) - 1 <= table["lastlba"]
        and all(part["type"].upper() == "0FC63DAF-8483-4772-8E79-3D69D8477DE4" for part in table["partitions"]),
        "Unexpected Linux partition boundaries or type",
    )
    start, sectors = expected_layout[-1]
    with image.open("rb") as stream:
        if paired:
            stream.seek(2048 * 512)
            ordinary_digest = hash_bytes(stream.read(32768 * 512)).hexdigest()
            require(ordinary_digest == manifest["ordinary.img"], "Ordinary partition bytes differ from Linux input")
        stream.seek(start * 512)
        observed_digest = hash_bytes(stream.read(sectors * 512)).hexdigest()
    require(observed_digest == filesystem_digest, "Partition bytes differ from the checked ext4 image")
    require(json.loads(alias_report.read_text(encoding="utf-8")) == expected_alias,
            "Partition alias differs from the checked ext4 image")
    return image, disk_digest, {
        "partition": 2 if paired else 1,
        "partition_start_sector": start,
        "partition_sectors": sectors,
        "partition_sha256": filesystem_digest,
    }


def checked_ordinary_inputs(comparison: Path, image_digest: str):
    expected = checked_name_report(comparison, image_digest, "ordinary-siblings")
    require(
        expected["parent"] == "ordinary"
        and expected["opened_before_listing"] == list(ORDINARY_PAYLOADS)
        and expected["names"] == sorted(ORDINARY_PAYLOADS)
        and expected["lowercase_absent"] is True
        and expected["files"]["ReadMe"]["inode"] != expected["files"]["README"]["inode"],
        "Linux did not verify distinct ordinary names and inodes",
    )
    for name, payload in ORDINARY_PAYLOADS.items():
        record = expected["files"][name]
        require(
            record["inode"] > 0
            and record["size"] == len(payload)
            and record["payload_sha256"] == hash_bytes(payload).hexdigest(),
            f"Linux ordinary payload or inode differs for {name}",
        )
    return expected


def return_ordinary(executable: Path, comparison: Path, output: Path, source: str) -> None:
    image, image_digest, executable_digest, _, _ = checked_inputs(executable, comparison, source)
    expected = checked_ordinary_inputs(comparison, image_digest)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    command = [str(executable), "mount", str(image), "--drive", DRIVE, "--ro"]
    actual = {}
    with mounted(kernel, command, "RO", output / "mount.log") as root:
        parent = root / "ordinary"
        for name, expected_payload in ORDINARY_PAYLOADS.items():
            with (parent / name).open("rb") as stream:
                payload = stream.read()
                entry = os.fstat(stream.fileno())
            require(payload == expected_payload, f"Windows ordinary payload differs for {name}")
            record = {"inode": entry.st_ino, "size": entry.st_size, "payload_sha256": hash_bytes(payload).hexdigest()}
            require(record == expected["files"][name], f"Windows ordinary file identity differs for {name}")
            actual[name] = record
            artifact = "mixed-case.bin" if name == "ReadMe" else "uppercase.bin"
            (output / artifact).write_bytes(payload)
        names = sorted(entry.name for entry in parent.iterdir())
        require(names == expected["names"], "Windows ordinary directory names differ")
        try:
            (parent / "readme").stat()
        except FileNotFoundError:
            pass
        else:
            raise RuntimeError("Windows resolved the absent lowercase spelling in the ordinary directory")
    released_digest = sha256(image)
    require(released_digest == image_digest, "Windows read-only release changed the Linux-verified image")
    report = {
        "source": source,
        "executable_sha256": executable_digest,
        "image_sha256": image_digest,
        "released_sha256": released_digest,
        "drive_removed": True,
        "parent": "ordinary",
        "opened_before_listing": list(actual),
        "names": names,
        "files": actual,
        "lowercase_absent": True,
    }
    (output / "return.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Verified Windows ordinary filenames, distinct inodes and byte-identical read-only release")


def check_refusal(returncode: int, transcript: str, drives: int, before: str, after: str) -> None:
    require(returncode != 0, "Public writable casefold mount returned success")
    require("ext4 mounted at" not in transcript, "Public writable casefold mount reported ready")
    require(any(line.rstrip().endswith(CASEFOLD_REFUSAL) for line in transcript.splitlines()),
            "Public writable mount did not report the unsupported casefold feature")
    require(drives != 0 and drives & DRIVE_MASK == 0, "Could not confirm drive absence after write refusal")
    require(after == before, "Public writable mount attempt changed the image")


def require_absent(path: Path) -> None:
    try:
        path.stat()
    except FileNotFoundError:
        return
    raise RuntimeError(f"Unexpected entry from the other partition: {path.name}")


def verify_ordinary_partition(
    executable: Path, comparison: Path, output: Path, source: str, writable: bool = False,
) -> None:
    _, filesystem_digest, executable_digest, alias = checked_non_strict_inputs(executable, comparison, source)
    disk, disk_digest, _ = checked_partition_inputs(comparison, filesystem_digest, alias, paired=True)
    expected = json.loads((comparison / "paired" / "ordinary-marker.json").read_text(encoding="utf-8"))
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    with TemporaryDirectory(dir=output) as work:
        disposable = Path(work) / disk.name
        shutil.copyfile(disk, disposable)
        require(sha256(disposable) == disk_digest, "Windows partition 1 copy differs from Linux input")
        access = "RW" if writable else "RO"
        command = [str(executable), "mount", str(disposable), "--drive", DRIVE, "--part", "1", f"--{access.lower()}"]
        with mounted(kernel, command, access, output / "ordinary-mount.log") as root:
            with (root / ORDINARY_PARTITION_MARKER).open("rb") as stream:
                payload = stream.read()
                entry = os.fstat(stream.fileno())
            require(payload == ORDINARY_PARTITION_PAYLOAD, "Windows partition 1 payload differs")
            require_absent(root / "fold_indexed")
            result = {
                "inode": entry.st_ino, "size": entry.st_size, "payload_sha256": hash_bytes(payload).hexdigest(),
                "casefold_directory_absent": True,
            }
            require(result == expected, "Windows partition 1 marker differs from the Linux report")
            if writable:
                copy = root / ORDINARY_WRITE_NAME
                with copy.open("xb") as stream:
                    require(stream.write(COPY_PAYLOAD) == len(COPY_PAYLOAD), "Short WinFsp write")
                    stream.flush()
                    os.fsync(stream.fileno())
                with copy.open("rb") as stream:
                    written = stream.read()
                    new_entry = os.fstat(stream.fileno())
                require(written == COPY_PAYLOAD, "Windows partition 1 readback differs")
        released = sha256(disposable)
        if writable:
            require(released != disk_digest, "Windows partition 1 write did not change the disk")
            disposable.replace(output / disk.name)
            (output / "disk.sha256").write_text(f"{released}  {disk.name}\n", encoding="utf-8")
            (output / "ordinary-write.json").write_text(json.dumps({
                "source": source, "executable_sha256": executable_digest, "partition": 1,
                "image_sha256": disk_digest, "released_sha256": released,
                "flushed": True, "drive_removed": True, "marker": result,
                "file": {"name": ORDINARY_WRITE_NAME, "inode": new_entry.st_ino, "size": new_entry.st_size,
                         "payload_sha256": hash_bytes(written).hexdigest()},
            }, indent=2) + "\n", encoding="utf-8")
            return
        require(released == disk_digest, "Windows partition 1 read-only release changed the disk")
    (output / "ordinary-marker.bin").write_bytes(payload)
    (output / "ordinary-return.json").write_text(json.dumps(dict(
        result, partition=1, drive_removed=True, image_sha256=disk_digest, released_sha256=released,
        source=source, executable_sha256=executable_digest,
    ), indent=2) + "\n", encoding="utf-8")


def verify_public_mount(
    executable: Path, comparison: Path, output: Path, source: str, non_strict: bool,
    partitioned: bool = False, paired: bool = False,
) -> None:
    if non_strict:
        image, image_digest, executable_digest, expected = checked_non_strict_inputs(executable, comparison, source)
    else:
        image, image_digest, executable_digest, native, _ = checked_inputs(executable, comparison, source)
        expected = checked_unicode_inputs(comparison, image_digest, native["names"], "unicode-alias-indexed")
    profile = "non-strict-4k" if non_strict else "strict-4k"
    partition = {}
    if partitioned or paired:
        image, image_digest, partition = checked_partition_inputs(comparison, image_digest, expected, paired)
        profile = "non-strict-4k-gpt-paired" if paired else "non-strict-4k-gpt"
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    with TemporaryDirectory(dir=output) as work:
        disposable = Path(work) / image.name
        shutil.copyfile(image, disposable)
        require(sha256(disposable) == image_digest, "Disposable image does not match Linux input")
        before_drives = kernel.GetLogicalDrives()
        require(before_drives != 0 and before_drives & DRIVE_MASK == 0, f"Could not confirm {DRIVE} is free")
        command = [str(executable), "mount", str(disposable), "--drive", DRIVE]
        if partition:
            command.extend(["--part", str(partition["partition"])])
        refusal_log = output / "rw-refusal.log"
        with refusal_log.open("wb") as log:
            result = subprocess.run(
                [*command, "--rw"], stdin=subprocess.DEVNULL, stdout=log,
                stderr=subprocess.STDOUT, timeout=15,
            )
        transcript = refusal_log.read_text(encoding="utf-8", errors="replace")
        after_drives = kernel.GetLogicalDrives()
        refused_digest = sha256(disposable)
        check_refusal(result.returncode, transcript, after_drives, image_digest, refused_digest)
        if partition:
            require(f"mount_rw partition {partition['partition']} (" in transcript,
                    "Writable refusal did not reach the requested partition")
        print(transcript, end="", flush=True)
        (output / "refusal.json").write_text(json.dumps({
            "source": source,
            "profile": profile,
            "executable_sha256": executable_digest,
            "image_sha256": image_digest,
            "refused_sha256": refused_digest,
            "exit_code": result.returncode,
            "error": CASEFOLD_REFUSAL,
            "drive": DRIVE,
            "drive_present_before": False,
            "drive_present_after": False,
            "reported_mounted": False,
            **partition,
        }, indent=2) + "\n", encoding="utf-8")

        with mounted(kernel, [*command, "--ro"], "RO", output / "mount.log") as root:
            with (root / "fold_indexed" / UNICODE_ALIAS).open("rb") as alias:
                payload = alias.read()
                entry = os.fstat(alias.fileno())
            require(payload == UNICODE_PAYLOAD, "Windows alias bytes differ after writable refusal")
            require((entry.st_ino, entry.st_size) == (expected["inode"], expected["size"]),
                    "Windows alias identity differs after writable refusal")
            if paired:
                require_absent(root / ORDINARY_PARTITION_MARKER)
        released_digest = sha256(disposable)
        require(released_digest == refused_digest == sha256(image),
                "Windows mount or release changed the Linux-verified bytes")
        released_drives = kernel.GetLogicalDrives()
        require(released_drives != 0 and released_drives & DRIVE_MASK == 0,
                "Could not confirm drive removal after read-only release")
        (output / "alias.bin").write_bytes(payload)
        (output / "return.json").write_text(json.dumps({
            "source": source,
            "profile": profile,
            "executable_sha256": executable_digest,
            "image_sha256": image_digest,
            "released_sha256": released_digest,
            "drive_removed": True,
            "parent": "fold_indexed",
            "alias_opened_first": UNICODE_ALIAS,
            "inode": entry.st_ino,
            "size": entry.st_size,
            "payload_sha256": hash_bytes(payload).hexdigest(),
            **({"ordinary_marker_absent": True} if paired else {}),
            **partition,
        }, indent=2) + "\n", encoding="utf-8")
    print("Verified public writable refusal, indexed alias readback and byte-identical release")


def check_continuation(log: Path, parent: str, visible_names: list[str]):
    prefix = f"casefold-dir parent=/{parent} "
    pages = [
        dict(field.split("=", 1) for field in line.removeprefix(prefix).split())
        for line in log.read_text(encoding="utf-8").splitlines()
        if line.startswith(prefix)
    ]
    require(pages and pages[0]["marker"] == "-", "Missing initial WinFsp directory response")
    emitted = [page["names"].split(",") if page["names"] else [] for page in pages]
    for page, names in zip(pages, emitted, strict=True):
        require(page["count"] == str(len(names)) and page["last"] == (names[-1] if names else ""),
                "WinFsp response trace does not match its entries")
        require(page["deferred"] == "-" or page["eof"] == "false", "A full WinFsp response ended enumeration")
    require(
        any(page["deferred"] != "-" for page in pages) == (parent == "fold_indexed"),
        "Unexpected WinFsp directory response capacity",
    )
    consumed = []
    for names, following, following_names in zip(emitted, pages[1:], emitted[1:]):
        marker = following["marker"]
        require(marker in names, "WinFsp resumed after a name outside the preceding response")
        boundary = names.index(marker) + 1
        consumed.extend(names[:boundary])
        overlap = min(len(names) - boundary, len(following_names))
        require(
            following_names[:overlap] == names[boundary:boundary + overlap],
            "WinFsp did not resume with the entries following its marker",
        )
    require(pages[-1]["eof"] == "true" and pages[-1]["deferred"] == "-", "Missing terminal directory marker")
    consumed.extend(emitted[-1])
    require(sorted(consumed) == sorted([".", "..", *visible_names]), "Consumed WinFsp entries differ from the listing")
    return pages


def return_copy(
    executable: Path, comparison: Path, output: Path, source: str, linux_edit: bool, unicode_case: str | None,
    expect_cutoff: bool = False, image_source: str | None = None,
) -> None:
    image, image_digest, executable_digest, expected, expected_payload = checked_inputs(
        executable, comparison, source, linux_edit, image_source
    )
    alias_name, stored_name = "copy-probe.bin", "Copy-Probe.bin"
    parent_name = "fold_small"
    if unicode_case:
        expected = checked_unicode_inputs(comparison, image_digest, expected["names"], unicode_case)
        expected_payload = UNICODE_PAYLOAD
        alias_name, stored_name = UNICODE_ALIAS, UNICODE_STORED
        if unicode_case == "unicode-alias-indexed":
            parent_name = expected["parent"]
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    command = [str(executable), "mount", str(image), "--drive", DRIVE, "--ro"]
    with mounted(kernel, command, "RO", output / "mount.log") as root:
        parent = root / parent_name
        with (parent / alias_name).open("rb") as alias:
            payload = alias.read()
            observed = os.fstat(alias.fileno())
        require(payload == expected_payload, "Windows alias readback differs from the expected bytes")
        if "mtime_ns" in expected:
            require(observed.st_mtime_ns == expected["mtime_ns"], "Windows modification time differs")
        names = sorted(entry.name for entry in parent.iterdir())
        if expect_cutoff:
            require(
                0 < len(names) < len(expected["names"]) and len(set(names)) == len(names)
                and set(names).issubset(expected["names"]),
                "Pinned adapter did not reproduce the partial indexed listing",
            )
        else:
            require(names == expected["names"],
                    f"Windows returned {len(names)} names, expected {len(expected['names'])}")
        with (parent / stored_name).open("rb") as stored:
            require(os.fstat(stored.fileno()).st_ino == observed.st_ino == expected["inode"],
                    "Windows alias or stored spelling resolved to a different inode")
            require(stored.read() == payload, "Windows stored spelling returned different bytes")
        if unicode_case:
            try:
                (parent / "CAFE").stat()
            except FileNotFoundError:
                pass
            else:
                raise RuntimeError("Windows resolved the unaccented name")
    released_digest = sha256(image)
    require(released_digest == image_digest, "Windows read-only release changed the Linux-verified image")
    (output / "alias.bin").write_bytes(payload)
    report = {
        "source": source,
        "executable_sha256": executable_digest,
        "image_sha256": image_digest,
        "released_sha256": released_digest,
        "drive_removed": True,
        "alias_opened_first": alias_name,
        "names": names,
        "inode": observed.st_ino,
        "size": observed.st_size,
        "mtime_ns": observed.st_mtime_ns,
        "payload_sha256": hash_bytes(payload).hexdigest(),
    }
    if unicode_case:
        report.update(stored_name=stored_name, alias_inode=observed.st_ino, unaccented_absent=True)
        if unicode_case == "unicode-alias-indexed":
            report["parent"] = parent_name
    if expect_cutoff:
        report["observed_cutoff"] = True
    if image_source:
        report["image_source"] = image_source
    try:
        if os.environ.get("CASEFOLD_TEST_DIRECTORY_TRACE") and unicode_case:
            report["directory_responses"] = check_continuation(output / "mount.log", parent_name, names)
    finally:
        (output / "return.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Verified alias-first Windows readback and byte-identical read-only release")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("comparison", type=Path)
    parser.add_argument("output", type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--linux-edit", action="store_true")
    modes.add_argument("--ordinary-siblings", action="store_true")
    modes.add_argument("--verify-paired-ordinary-mount", action="store_true")
    modes.add_argument("--write-ordinary-partition", action="store_true")
    modes.add_argument("--verify-public-mount", action="store_true")
    modes.add_argument("--unicode-alias", dest="unicode_case", action="store_const", const="unicode-alias")
    modes.add_argument("--unicode-alias-indexed", dest="unicode_case", action="store_const", const="unicode-alias-indexed")
    parser.add_argument("--expect-cutoff", action="store_true")
    parser.add_argument("--non-strict", action="store_true", help="Use the generated non-strict public mount fixture")
    partitions = parser.add_mutually_exclusive_group()
    partitions.add_argument("--partitioned", action="store_true", help="Use partition 1 of the single-partition GPT fixture")
    partitions.add_argument("--paired-partitions", action="store_true", help="Verify both partitions of the paired GPT fixture")
    parser.add_argument("--image-source", help="Recorded source revision of a replayed fixture")
    args = parser.parse_args()
    if args.expect_cutoff and args.unicode_case != "unicode-alias-indexed":
        parser.error("--expect-cutoff requires --unicode-alias-indexed")
    if args.non_strict and not args.verify_public_mount:
        parser.error("--non-strict requires --verify-public-mount")
    if (args.partitioned or args.paired_partitions) and not args.non_strict:
        parser.error("Partition checks require --non-strict")
    executable = args.executable.resolve(strict=True)
    comparison = args.comparison.resolve(strict=True)
    output = args.output.resolve(strict=True)
    source = os.environ["GITHUB_SHA"]
    if args.ordinary_siblings:
        return_ordinary(executable, comparison, output, source)
    elif args.verify_paired_ordinary_mount or args.write_ordinary_partition:
        verify_ordinary_partition(executable, comparison, output, source, writable=args.write_ordinary_partition)
    elif args.verify_public_mount:
        verify_public_mount(executable, comparison, output, source, args.non_strict, args.partitioned, args.paired_partitions)
    else:
        return_copy(executable, comparison, output, source, args.linux_edit, args.unicode_case,
                    args.expect_cutoff, args.image_source)
