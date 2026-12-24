#!/usr/bin/env bash
# Stage 1: a cache that is much smaller than the data.
PORT=17410
. "$(dirname "$0")/common.sh"
CACHE=$((48 * MIB))

start_server
password | srv user add ann --admin >/dev/null
srv storage add-local store "$WORK/store" >/dev/null
srv disk create data --owner ann --storage store --size 500G >/dev/null
start_client a
pair a ann
add_mount a data 48M
M="$WORK/mnt-a"

step "the disk shows its virtual size"
wait_for 10 "virtual size is 500 GiB" bash -c "[ \$(df -B1G --output=size '$M' | tail -1) -eq 500 ]"

step "write 200 MiB through a 48 MiB cache"
random_file "$WORK/big" $((160 * MIB + 12345))
mkdir "$M/dir"
cp "$WORK/big" "$M/dir/big"
for i in $(seq 10); do random_file "$WORK/small$i" $((4 * MIB)); cp "$WORK/small$i" "$M/dir/"; done
[ "$(cache_bytes a)" -le $CACHE ] || fail "the cache exceeds its limit: $(cache_bytes a)"
ok "cache stays below its limit ($(cache_bytes a) bytes)"
cli a flush --timeout 60 >/dev/null
ok "everything is uploaded"

step "all files are visible although most data is not cached"
eq "$(find "$M" -type f | wc -l)" 11 "file count"
eq "$(stat -c %s "$M/dir/big")" $((160 * MIB + 12345)) "size of the large file"
[ "$(stat_of a stats.evictions)" -gt 0 ] || fail "nothing was evicted"
ok "chunks were evicted"

step "read the middle of the large file from an empty cache"
cli a drop-cache >/dev/null
echo 3 2>/dev/null >/proc/sys/vm/drop_caches || true
eq "$(cache_bytes a)" 0 "cache is empty"
before="$(stat_of a stats.downloaded)"
want="$(dd if="$WORK/big" bs=1000 skip=80000 count=3 status=none | sha256sum)"
got="$(dd if="$M/dir/big" bs=1000 skip=80000 count=3 status=none | sha256sum)"
eq "$got" "$want" "data in the middle"
used=$(($(stat_of a stats.downloaded) - before))
[ $used -le $((8 * MIB)) ] || fail "downloaded $used bytes for 3000 bytes"
ok "only $used bytes were downloaded"

step "checksums after eviction"
for f in big $(seq -f 'small%g' 10); do
    [ "$(sum "$M/dir/$f")" = "$(sum "$WORK/$f")" ] || fail "checksum of $f"
done
ok "all checksums match"
[ "$(cache_bytes a)" -le $CACHE ] || fail "the cache exceeds its limit"
ok "cache stays below its limit while reading"

step "repeated reads are served from the cache"
cat "$M/dir/small1" >/dev/null
echo 3 2>/dev/null >/proc/sys/vm/drop_caches || true
hits="$(stat_of a stats.hits)"; misses="$(stat_of a stats.misses)"
cat "$M/dir/small1" >/dev/null
eq "$(stat_of a stats.misses)" "$misses" "no miss"
[ "$(stat_of a stats.hits)" -gt "$hits" ] || fail "no hit counted"
ok "hit counted"

step "random access"
python3 - "$M/dir/big" "$WORK/big" <<'PY'
import random, sys
random.seed(1)
a, b = (open(p, "r+b", buffering=0) for p in sys.argv[1:3])
size = b.seek(0, 2)
for i in range(120):
    at, n = random.randrange(size), random.randrange(1, 200000)
    if i % 3 == 0:
        data = random.randbytes(n)
        for f in (a, b):
            f.seek(at); f.write(data)
    else:
        a.seek(at); b.seek(at)
        x = b""
        want = b.read(n)
        while len(x) < len(want):
            part = a.read(len(want) - len(x))
            assert part, "short read"
            x += part
        assert x == want, f"difference at {at}+{n}"
PY
ok "120 random reads and writes agree with a normal file"
cli a flush --timeout 60 >/dev/null
cli a drop-cache >/dev/null
eq "$(sum "$M/dir/big")" "$(sum "$WORK/big")" "checksum after random writes"
srv disk check data --read | tail -1
ok "every chunk on the server is intact"
