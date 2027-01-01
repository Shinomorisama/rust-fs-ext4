#!/usr/bin/env bash
# Wrap checked filesystems in a GPT disk and cold-read the mapped partitions.
set -euo pipefail
test "${FLTH_GUEST:-}" = 1
reference=$1
layout=$2
source="$reference/fixture.img"
evidence="$reference"
work="$(mktemp -d /var/tmp/casefold-partition.XXXXXX)"
disk="$work/disk.img"
mnt="$work/mnt"
loop=
cleanup() {
    if mountpoint -q "$mnt"; then umount "$mnt" || return; fi
    if [[ -n "$loop" ]]; then losetup -d "$loop" || return; fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir "$mnt"

test "$(stat -c %s "$source")" -eq $((64 * 1024 * 1024))
case "$layout" in
    single)
        truncate -s 68M "$disk"
        sfdisk --quiet "$disk" <<'GPT'
label: gpt
label-id: E4F1C0DE-0000-4000-8000-00000000CF01
start=2048, size=131072, type=L, uuid=E4F1C0DE-0000-4000-8000-00000000CF02
GPT
        ;;
    paired)
        evidence="$reference/paired"
        ordinary="$evidence/ordinary.img"
        test "$(stat -c %s "$ordinary")" -eq $((16 * 1024 * 1024))
        truncate -s 84M "$disk"
        sfdisk --quiet "$disk" <<'GPT'
label: gpt
label-id: E4F1C0DE-0000-4000-8000-00000000CF03
start=2048, size=32768, type=L, uuid=E4F1C0DE-0000-4000-8000-00000000CF04
start=34816, size=131072, type=L, uuid=E4F1C0DE-0000-4000-8000-00000000CF05
GPT
        ;;
    *) exit 2 ;;
esac
sfdisk --verify "$disk" > "$evidence/partition-verify.log"
sfdisk --json "$disk" > "$evidence/partition-table.json"
read -r start sectors sector_size < <(python3 - "$evidence/partition-table.json" "$layout" <<'PY'
import json
from pathlib import Path
import sys

table = json.loads(Path(sys.argv[1]).read_text())["partitiontable"]
assert table["label"] == "gpt" and table["unit"] == "sectors" and table["sectorsize"] == 512
expected = [(2048, 32768), (34816, 131072)] if sys.argv[2] == "paired" else [(2048, 131072)]
assert [(part["start"], part["size"]) for part in table["partitions"]] == expected
for partition in table["partitions"]:
    assert partition["type"].upper() == "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
    assert table["firstlba"] <= partition["start"]
    assert partition["start"] + partition["size"] - 1 <= table["lastlba"]
partition = table["partitions"][-1]
print(partition["start"], partition["size"], table["sectorsize"])
PY
)
dd if="$source" of="$disk" bs=1M seek="$((start * sector_size / 1048576))" conv=notrunc,fsync status=none
if [[ "$layout" = paired ]]; then
    dd if="$ordinary" of="$disk" bs=1M seek=1 conv=notrunc,fsync status=none
fi
before="$(sha256sum "$disk")"
open_partition() {
    local first=$1 count=$2 fixture=$3
    loop="$(losetup --find --show --read-only --offset "$((first * sector_size))" \
        --sizelimit "$((count * sector_size))" "$disk")"
    test "$(blockdev --getsize64 "$loop")" -eq "$((count * sector_size))"
    test "$(blockdev --getro "$loop")" -eq 1
    cmp "$fixture" "$loop"
    mount -t ext4 -o ro "$loop" "$mnt"
}
close_partition() {
    umount "$mnt"
    cmp "$1" "$loop"
    losetup -d "$loop"
    loop=
}

if [[ "$layout" = paired ]]; then
    open_partition 2048 32768 "$ordinary"
    python3 - "$mnt" > "$evidence/ordinary-marker.json" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import sys

root = Path(sys.argv[1])
with (root / "ordinary-marker.txt").open("rb") as stream:
    payload = stream.read()
    entry = os.fstat(stream.fileno())
assert payload == b"Ordinary GPT partition one\n"
assert not (root / "fold_indexed").exists()
print(json.dumps({"inode": entry.st_ino, "size": entry.st_size, "payload_sha256": hashlib.sha256(payload).hexdigest(),
                  "casefold_directory_absent": True}))
PY
    close_partition "$ordinary"
fi
open_partition "$start" "$sectors" "$source"
MNT="$mnt" IMG="$loop" python3 /repo/tests/support/casefold_content_guest.py unicode-alias-indexed \
    > "$evidence/partition-alias.json"
cmp "$reference/unicode-alias-indexed.json" "$evidence/partition-alias.json"
if [[ "$layout" = paired ]]; then test ! -e "$mnt/ordinary-marker.txt"; fi
close_partition "$source"
test "$(sha256sum "$disk")" = "$before"
test ! -e "$evidence/disk.img"
cp --sparse=always "$disk" "$evidence/disk.img"
cmp "$disk" "$evidence/disk.img"
(
    cd "$evidence"
    files=(disk.img partition-table.json partition-alias.json)
    if [[ "$layout" = paired ]]; then files+=(ordinary.img ordinary-marker.json ordinary.e2fsck.txt); fi
    sha256sum "${files[@]}" > partition.sha256
)
