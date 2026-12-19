#!/bin/bash
#
# bench-agents-vs-worktrees.sh - Compare ways of giving parallel AI coding agents
# their own checkout of a real, dependency-heavy repository.
#
# Methods (each measured per extra agent):
#   wt-cold    plain `git worktree add` + cold dependency install
#              (JS: npm ci with an empty per-agent npm cache; Rust: fresh target dir)
#   wt-shared  `git worktree add` + shared caches
#              (JS: shared warm npm cache; Rust: shared warm CARGO_TARGET_DIR, shared CARGO_HOME)
#   wt-sparse  worktree with cone-mode sparse-checkout + shared caches (Rust only)
#   avfs       agentvfs: shared-blob base vault -> `vault fork` per agent -> FUSE `mount`
#              (JS: vault holds node_modules; Rust: sources only, CARGO_TARGET_DIR is the
#              shared warm target outside the mount - the same setup as the first run)
#   avfs-full  Rust only: the base vault also holds the warm target/, and cargo builds with
#              target/ inside the agent's mount (copy-on-write per fork)
#   overlay    fuse-overlayfs (rootless) over the warm base checkout
#   cp         `cp -a` of the warm base checkout (upper bound)
#
# Copy-on-write snapshots (reflink / clonefile) are NOT measured: they need btrfs/XFS/APFS.
#
# Usage:
#   ./scripts/bench-agents-vs-worktrees.sh --js <repo> --rs <repo> [options]
#
# Options:
#   --js PATH             JS (npm) repository to clone (omit to skip JS)
#   --rs PATH             Rust (cargo workspace) repository to clone (omit to skip Rust)
#   --rs-crate NAME       crate for `cargo check -p` (default: ts-store)
#   --rs-edit FILE        file to edit for the incremental rebuild (default: crates/ts-core/src/lib.rs)
#   --rs-sparse "DIRS"    cone sparse-checkout dirs (default: "crates/ts-store crates/ts-core migrations")
#   --rs-sibling REL=SRC  clone SRC to REL (relative to the checkout) for out-of-repo path deps; repeatable
#   --js-build CMD        build command (default: "npm run build")
#   --js-edit FILE        file to edit for the incremental rebuild (default: src/pages/index.astro)
#   --reps N              repetitions per method (default: 3)
#   --methods LIST        comma list (default: wt-cold,wt-shared,wt-sparse,avfs,avfs-full,overlay,cp)
#   --avfs BIN            avfs binary with mount support (default: build into the work dir)
#   --work DIR            scratch dir; must not exist (default: mktemp -d)
#   --out DIR             where CSV/logs go (default: ./bench-results)
#   --no-probes           skip the agentvfs correctness probes
#   --min-free-gb N       abort if free space drops below N GiB (default: 15)
#
# Environment: RG=/path/to/rg if ripgrep is not on PATH.
#
# Output (in --out):
#   agents-vs-worktrees.csv    repo,method,rep,metric,value  (seconds, KiB, or text)
#   avfs-probes.csv            probe,result,detail
#   env.txt                    machine and tool versions
#   bench.log                  full command output
#
# Everything is created under --work and removed on exit (FUSE mounts are unmounted first).

set -uo pipefail

JS_REPO=""
RS_REPO=""
RS_CRATE="ts-store"
RS_EDIT="crates/ts-core/src/lib.rs"
RS_SPARSE="crates/ts-store crates/ts-core migrations"
RS_SIBLINGS=()
JS_BUILD="npm run build"
JS_EDIT="src/pages/index.astro"
REPS=3
METHODS="wt-cold,wt-shared,wt-sparse,avfs,avfs-full,overlay,cp"
AVFS=""
WORK=""
OUT="./bench-results"
PROBES=true
MIN_FREE_GB=15
RG="${RG:-$(command -v rg || true)}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --js) JS_REPO="$2"; shift 2 ;;
        --rs) RS_REPO="$2"; shift 2 ;;
        --rs-crate) RS_CRATE="$2"; shift 2 ;;
        --rs-edit) RS_EDIT="$2"; shift 2 ;;
        --rs-sparse) RS_SPARSE="$2"; shift 2 ;;
        --rs-sibling) RS_SIBLINGS+=("$2"); shift 2 ;;
        --js-build) JS_BUILD="$2"; shift 2 ;;
        --js-edit) JS_EDIT="$2"; shift 2 ;;
        --reps) REPS="$2"; shift 2 ;;
        --methods) METHODS="$2"; shift 2 ;;
        --avfs) AVFS="$2"; shift 2 ;;
        --work) WORK="$2"; shift 2 ;;
        --out) OUT="$2"; shift 2 ;;
        --no-probes) PROBES=false; shift ;;
        --min-free-gb) MIN_FREE_GB="$2"; shift 2 ;;
        -h|--help) sed -n '2,54p' "$0"; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

die() { echo "error: $*" >&2; exit 1; }
[[ -n "$JS_REPO" || -n "$RS_REPO" ]] || die "give --js and/or --rs"
[[ -n "$RG" && -x "$RG" ]] || die "ripgrep not found; set RG=/path/to/rg"
command -v fusermount3 >/dev/null || die "fusermount3 not found"
command -v git >/dev/null || die "git not found"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

if [[ -z "$WORK" ]]; then
    WORK="$(mktemp -d "${TMPDIR:-/tmp}/avfs-bench.XXXXXX")"
else
    [[ -e "$WORK" ]] && die "--work $WORK already exists; refusing to reuse it"
    mkdir -p "$WORK"
fi
WORK="$(cd "$WORK" && pwd)"
[[ "$WORK" == /* && "$WORK" != "/" && "$WORK" != "$HOME" ]] || die "bad work dir: $WORK"
touch "$WORK/.agentvfs-bench-workdir"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

CSV="$OUT/agents-vs-worktrees.csv"
PROBE_CSV="$OUT/avfs-probes.csv"
LOG="$OUT/bench.log"
MOUNTS="$WORK/.mounts"
AVFS_PIDS="$WORK/.avfs-pids"
AVFS_HOME="$WORK/avfs-home"
: > "$LOG"; : > "$MOUNTS"
[[ -f "$CSV" ]] || echo "repo,method,rep,metric,value" > "$CSV"
[[ -f "$PROBE_CSV" ]] || echo "probe,result,detail" > "$PROBE_CSV"

# ---------------------------------------------------------------- cleanup

cleanup() {
    local m
    if [[ -f "$MOUNTS" ]]; then
        while read -r m; do
            [[ -n "$m" ]] && mountpoint -q "$m" 2>/dev/null && fusermount3 -u "$m" 2>/dev/null
            [[ -n "$m" ]] && mountpoint -q "$m" 2>/dev/null && fusermount3 -uz "$m" 2>/dev/null
        done < "$MOUNTS"
    fi
    sleep 0.5
    local pid dir
    if [[ -f "$AVFS_PIDS" ]]; then
        while read -r pid dir; do kill "$pid" 2>/dev/null; done < "$AVFS_PIDS"
    fi
    # Only ever delete the work dir this script created and marked.
    if [[ -n "$WORK" && -f "$WORK/.agentvfs-bench-workdir" ]]; then
        if mount | grep -qF " $WORK/"; then
            echo "warning: mounts still active under $WORK; not deleting it" >&2
        else
            rm -rf -- "$WORK"
        fi
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------------------------------------------------------------- helpers

say() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$LOG" >&2; }
now() { date +%s.%N; }
T=0
# timeit CMD... : runs CMD with output to the log, sets T (seconds), returns CMD's status
timeit() {
    local t0 t1 rc
    t0=$(now)
    "$@" >>"$LOG" 2>&1
    rc=$?
    t1=$(now)
    T=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.3f", b-a}')
    return $rc
}
REPO=""; METHOD=""; REP=""
rec() { echo "$REPO,$METHOD,$REP,$1,$2" >> "$CSV"; }
# rect METRIC CMD... : time CMD and record seconds, or FAIL
rect() {
    local metric="$1"; shift
    if timeit "$@"; then rec "$metric" "$T"; return 0; fi
    rec "$metric" "FAIL"; return 1
}
probe() { echo "$1,$2,\"${3//\"/\'}\"" >> "$PROBE_CSV"; say "probe $1: $2 ${3:-}"; }

free_kb() { df -k --output=avail "$WORK" | tail -1 | tr -d ' '; }
check_free() {
    local kb; kb=$(free_kb)
    if (( kb < MIN_FREE_GB * 1024 * 1024 )); then
        say "free space $((kb / 1024 / 1024)) GiB < ${MIN_FREE_GB} GiB; stopping"
        exit 3
    fi
}
du_kb() { du -skx "$@" 2>/dev/null | awk '{s+=$1} END{print s+0}'; }   # one du call: hardlinks counted once
file_kb() { local s=0 f; for f in "$@"; do [[ -e "$f" ]] && s=$((s + $(stat -c %s "$f"))); done; echo $((s / 1024)); }

avfs() { HOME="$AVFS_HOME" "$AVFS" "$@"; }

wait_mounted() {
    local i
    for i in $(seq 1 500); do mountpoint -q "$1" && return 0; sleep 0.01; done
    return 1
}
avfs_mount() { # vault dir [mount options...]
    local v="$1" d="$2" out pid; shift 2
    mkdir -p "$d"
    echo "$d" >> "$MOUNTS"
    # `avfs mount` daemonises and returns once the mount is ready ("... (pid N) ...").
    out=$(HOME="$AVFS_HOME" "$AVFS" mount "$@" "$v" "$d" 2>&1) || { echo "$out" >> "$LOG"; return 1; }
    echo "$out" >> "$LOG"
    pid=$(sed -n 's/.*(pid \([0-9]*\)).*/\1/p' <<<"$out")
    [[ -n "$pid" ]] && echo "$pid $d" >> "$AVFS_PIDS"
    mountpoint -q "$d"
}
unmount() {
    mountpoint -q "$1" || return 0
    if [[ "$(findmnt -no FSTYPE -T "$1")" == fuse.avfs ]]; then
        HOME="$AVFS_HOME" "$AVFS" unmount "$1" >>"$LOG" 2>&1   # waits for the daemon to exit
    else
        fusermount3 -u "$1"
    fi
    local i
    for i in $(seq 1 100); do mountpoint -q "$1" || break; sleep 0.05; done
    return 0
}

has_method() { [[ ",$METHODS," == *",$1,"* ]]; }

# ---------------------------------------------------------------- environment

write_env() {
    {
        echo "date: $(date -u +%FT%TZ)"
        echo "cpu: $(lscpu | sed -n 's/^Model name: *//p') ($(nproc) threads)"
        echo "ram: $(free -g | awk '/Mem:/{print $2}') GiB"
        echo "kernel: $(uname -r)"
        echo "fs: $(findmnt -no FSTYPE,OPTIONS -T "$WORK")"
        echo "git: $(git --version)"
        echo "node: $(node -v 2>/dev/null) npm: $(npm -v 2>/dev/null)"
        echo "rustc: $(rustc -V 2>/dev/null)"
        echo "cargo: $(cargo -V 2>/dev/null)"
        echo "sccache: $(command -v sccache || echo 'not installed')"
        echo "hyperfine: $(command -v hyperfine || echo 'not installed')"
        echo "ripgrep: $("$RG" --version | head -1)"
        echo "fuse-overlayfs: $(fuse-overlayfs --version 2>&1 | grep -i 'fuse-overlayfs' | head -1)"
        echo "fusermount3: $(fusermount3 --version 2>&1)"
        echo "agentvfs: $(git -C "$REPO_ROOT" rev-parse HEAD) ($("$AVFS" --version 2>&1))"
        [[ -n "$JS_REPO" ]] && echo "js repo: $JS_REPO @ $(git -C "$JS_REPO" rev-parse --short HEAD) ($(git -C "$JS_REPO" ls-files | wc -l) tracked files)"
        [[ -n "$RS_REPO" ]] && echo "rs repo: $RS_REPO @ $(git -C "$RS_REPO" rev-parse --short HEAD) ($(git -C "$RS_REPO" ls-files | wc -l) tracked files)"
        echo "reps: $REPS  methods: $METHODS"
    } > "$OUT/env.txt"
    cat "$OUT/env.txt" >> "$LOG"
}

# ---------------------------------------------------------------- per-repo config
#
# Every Rust checkout lives at $WORK/rs/<group>/<name> so relative out-of-repo path deps
# (e.g. ../../other/crate) resolve to the cloned siblings under $WORK/rs.

setup_js() {
    KIND=js
    BASE="$WORK/js/src/base"
    SHARED_CACHE="$WORK/js/npm-cache"
    mkdir -p "$WORK/js/src"
    git clone -q --no-hardlinks "$JS_REPO" "$BASE" || die "clone $JS_REPO"
    REPO=js; METHOD=setup; REP=0
    # Cold-cache install into the base also populates the shared npm cache (network).
    rect base_install_coldcache  bash -c "cd '$BASE' && npm ci --no-audit --no-fund --cache '$SHARED_CACHE'"
    rect base_build bash -c "cd '$BASE' && $JS_BUILD"
    rec base_checkout_kb "$(du_kb "$BASE" --exclude=node_modules --exclude=dist)"
    rec base_deps_kb "$(du_kb "$BASE/node_modules")"
    rec shared_cache_kb "$(du_kb "$SHARED_CACHE")"
}

setup_rs() {
    KIND=rs
    BASE="$WORK/rs/src/base"
    SHARED_TARGET="$WORK/rs/shared-target"
    mkdir -p "$WORK/rs/src"
    git clone -q --no-hardlinks "$RS_REPO" "$BASE" || die "clone $RS_REPO"
    local s rel src dest
    for s in "${RS_SIBLINGS[@]}"; do
        rel="${s%%=*}"; src="${s#*=}"
        dest="$(realpath -m "$BASE/$rel")"
        [[ "$dest" == "$WORK"/* ]] || die "sibling $rel resolves outside the work dir"
        mkdir -p "$(dirname "$dest")"
        git clone -q --depth 1 "file://$src" "$dest" || die "clone sibling $src"
    done
    REPO=rs; METHOD=setup; REP=0
    rect base_check_cold bash -c "cd '$BASE' && cargo check -p '$RS_CRATE'"
    rect base_check_noop bash -c "cd '$BASE' && cargo check -p '$RS_CRATE'"
    rec base_checkout_kb "$(du_kb "$BASE" --exclude=target)"
    rec base_target_kb "$(du_kb "$BASE/target")"
    # A separate warm target dir that the "shared cache" methods share.
    cp -a "$BASE/target" "$SHARED_TARGET"
    rec shared_cache_kb "$(du_kb "$SHARED_TARGET")"
}

# Base vaults for agentvfs: the warm checkout imported once with `import -r` (modes, mtimes,
# symlinks and hard links kept). JS: everything, node_modules included. Rust: `rs-base` holds
# the sources (--exclude target); `rs-warm` also holds the warm target/ (for avfs-full).
avfs_import() { # vault [import options...]
    local v="$1"; shift
    avfs vault create --shared-blob "$v" >>"$LOG" 2>&1 || die "avfs vault create $v"
    avfs --vault "$v" import -r "$@" "$BASE" / >>"$LOG" 2>&1 || die "avfs import into $v"
}
setup_avfs_base() {
    REPO=$KIND; METHOD=avfs; REP=0
    if [[ "$KIND" == rs ]]; then
        rect base_import_s avfs_import rs-base --exclude target
    else
        rect base_import_s avfs_import js-base
    fi
    rec base_vault_kb "$(file_kb "$AVFS_HOME/.avfs/vaults/${KIND}-base.avfs"*)"
    rec blobstore_kb "$(file_kb "$AVFS_HOME/.avfs/blobs.avfs"*)"
    # Re-import with nothing changed: the incremental path (size + mtime match).
    rect base_reimport_s avfs --vault "${KIND}-base" import -r $([[ "$KIND" == rs ]] && echo --exclude target) "$BASE" /
    if [[ "$KIND" == rs ]] && has_method avfs-full; then
        METHOD=avfs-full
        rect base_import_s avfs_import rs-warm
        rec base_vault_kb "$(file_kb "$AVFS_HOME/.avfs/vaults/rs-warm.avfs"*)"
        rec blobstore_kb "$(file_kb "$AVFS_HOME/.avfs/blobs.avfs"*)"
    fi
}

# ---------------------------------------------------------------- methods
#
# create_agent METHOD NAME -> prints the checkout dir; sets AGENT_EXTRA (other dirs owned by it)

agent_dir() { echo "$WORK/$KIND/$1/$2"; }

create_agent() {
    local m="$1" n="$2" d; d="$(agent_dir "$m" "$n")"
    mkdir -p "$(dirname "$d")"
    case "$m" in
        wt-cold|wt-shared)
            git -C "$BASE" worktree add -q --detach "$d" HEAD ;;
        wt-sparse)
            git -C "$BASE" worktree add -q --no-checkout --detach "$d" HEAD &&
            git -C "$d" sparse-checkout set --cone $RS_SPARSE &&
            git -C "$d" checkout -q ;;
        avfs)
            avfs vault fork "${KIND}-base" "$KIND-$n" >>"$LOG" 2>&1 && avfs_mount "$KIND-$n" "$d" ;;
        avfs-full)
            avfs vault fork rs-warm "$KIND-$n" >>"$LOG" 2>&1 && avfs_mount "$KIND-$n" "$d" ;;
        overlay)
            mkdir -p "$WORK/$KIND/ovstate/$n/u" "$WORK/$KIND/ovstate/$n/w" "$d" &&
            echo "$d" >> "$MOUNTS" &&
            fuse-overlayfs -o "lowerdir=$BASE,upperdir=$WORK/$KIND/ovstate/$n/u,workdir=$WORK/$KIND/ovstate/$n/w" "$d" ;;
        cp)
            cp -a "$BASE" "$d" ;;
    esac
}

# Disk owned by one agent (KiB), outside of the shared caches.
agent_disk_kb() {
    local m="$1" n="$2" d; d="$(agent_dir "$m" "$n")"
    case "$m" in
        avfs*) file_kb "$AVFS_HOME/.avfs/vaults/$KIND-$n.avfs"* ;;
        overlay) du_kb "$WORK/$KIND/ovstate/$n" ;;
        *) du_kb "$d" "$WORK/$KIND/agent-cache/$n" ;;
    esac
}

destroy_agent() {
    local m="$1" n="$2" d; d="$(agent_dir "$m" "$n")"
    case "$m" in
        wt-*) git -C "$BASE" worktree remove --force "$d" >>"$LOG" 2>&1; git -C "$BASE" worktree prune ;;
        avfs*) unmount "$d"; avfs vault delete -y "$KIND-$n" >>"$LOG" 2>&1 ;;
        overlay) unmount "$d"; rm -rf -- "$WORK/$KIND/ovstate/$n" ;;
    esac
    [[ -d "$d" ]] && rm -rf -- "$d"
    [[ -d "$WORK/$KIND/agent-cache/$n" ]] && rm -rf -- "$WORK/$KIND/agent-cache/$n"
    return 0
}

# install + first build, per method
first_build() {
    local m="$1" n="$2" d; d="$(agent_dir "$m" "$n")"
    if [[ "$KIND" == js ]]; then
        case "$m" in
            wt-cold)
                mkdir -p "$WORK/js/agent-cache/$n"
                rect install_s bash -c "cd '$d' && npm ci --no-audit --no-fund --cache '$WORK/js/agent-cache/$n'" ;;
            wt-shared)
                rect install_s bash -c "cd '$d' && npm ci --no-audit --no-fund --prefer-offline --cache '$SHARED_CACHE'" ;;
            *) rec install_s 0 ;;
        esac
        rect build_s bash -c "cd '$d' && $JS_BUILD"
    else
        rec install_s 0
        rect build_s bash -c "cd '$d' && CARGO_TARGET_DIR='$(rs_target "$m" "$n")' cargo check -p '$RS_CRATE'"
    fi
}

rs_target() {
    case "$1" in
        wt-cold) echo "$WORK/rs/agent-cache/$2/target" ;;
        wt-shared|wt-sparse|avfs) echo "$SHARED_TARGET" ;;
        *) echo "$(agent_dir "$1" "$2")/target" ;;  # avfs-full / overlay / cp: the inherited warm target
    esac
}

edit_and_rebuild() {
    local m="$1" n="$2" r="$3" d; d="$(agent_dir "$m" "$n")"
    if [[ "$KIND" == js ]]; then
        echo "<!-- bench edit $n $r -->" >> "$d/$JS_EDIT"
        rect incr_build_s bash -c "cd '$d' && $JS_BUILD"
    else
        printf '\n#[allow(dead_code)]\nfn bench_edit_%s() {}\n' "${n//-/_}_$r" >> "$d/$RS_EDIT"
        rect incr_build_s bash -c "cd '$d' && CARGO_TARGET_DIR='$(rs_target "$m" "$n")' cargo check -p '$RS_CRATE'"
    fi
}

search_workload() {
    local d="$1"
    rect rg_s bash -c "cd '$d' && '$RG' -n 'TODO|FIXME|export|fn ' . >/dev/null; [ \$? -le 1 ]"
    rect rg_all_s bash -c "cd '$d' && '$RG' -uu -l 'createRequire|unsafe ' . >/dev/null; [ \$? -le 1 ]"
    rect git_status_s bash -c "cd '$d' && git status --porcelain >/dev/null"
}

isolation() {
    local da="$1" db="$2"
    echo "probe" > "$da/.agent-a-probe"
    if [[ -e "$db/.agent-a-probe" ]]; then rec iso_file "LEAK"; else rec iso_file "isolated"; fi
    git -C "$da" branch -q bench-agent-a-probe 2>>"$LOG"
    if git -C "$db" rev-parse -q --verify refs/heads/bench-agent-a-probe >/dev/null 2>&1; then
        rec iso_git_refs "shared"; else rec iso_git_refs "isolated"; fi
    git -C "$da" branch -q -D bench-agent-a-probe 2>>"$LOG"
    rm -f "$da/.agent-a-probe"
}

run_method() {
    local m="$1" r a b da db df0 df1
    for r in $(seq 1 "$REPS"); do
        check_free
        REPO=$KIND; METHOD=$m; REP=$r
        a="r${r}-a"; b="r${r}-b"
        da="$(agent_dir "$m" "$a")"; db="$(agent_dir "$m" "$b")"
        say "$KIND/$m rep $r"
        sync; df0=$(free_kb)
        rect create_s create_agent "$m" "$a" || { say "create failed for $m"; destroy_agent "$m" "$a"; continue; }
        rect create_b_s create_agent "$m" "$b"
        rec disk_checkout_kb "$(agent_disk_kb "$m" "$a")"
        first_build "$m" "$a"
        rec disk_after_build_kb "$(agent_disk_kb "$m" "$a")"
        sync; df1=$(free_kb)
        rec df_delta_two_agents_kb "$((df0 - df1))"
        [[ "$m" == avfs* ]] && rec blobstore_kb "$(file_kb "$AVFS_HOME/.avfs/blobs.avfs"*)"
        search_workload "$da"
        edit_and_rebuild "$m" "$a" "$r"
        rect git_diff_s bash -c "cd '$da' && git diff >/dev/null"
        isolation "$da" "$db"
        destroy_agent "$m" "$a"
        destroy_agent "$m" "$b"
    done
}

# ---------------------------------------------------------------- agentvfs correctness probes

probes_js() {
    local d; d="$(agent_dir avfs probe)"
    avfs vault fork js-base js-probe >>"$LOG" 2>&1 && avfs_mount js-probe "$d" || { probe mount FAIL ""; return; }
    local nb_base nb_avfs
    nb_base=$(ls -A "$BASE/node_modules/.bin" | wc -l); nb_avfs=$(ls -A "$d/node_modules/.bin" 2>/dev/null | wc -l)
    probe node_modules_bin_links "$([[ $nb_avfs -eq $nb_base ]] && echo ok || echo FAIL)" "$nb_avfs of $nb_base .bin entries after import"
    if (cd "$d" && $JS_BUILD) >>"$LOG" 2>&1; then probe npm_run_build ok ""; else probe npm_run_build FAIL "'$JS_BUILD' failed"; fi
    if ln -s README.md "$d/.probe-link" 2>>"$LOG" && [[ "$(readlink "$d/.probe-link")" == README.md ]]; then probe symlink_create ok ""; else probe symlink_create FAIL ""; fi
    if ln "$d/README.md" "$d/.probe-hard" 2>>"$LOG" && [[ "$(stat -c %h "$d/README.md")" == 2 ]]; then probe hardlink_create ok "nlink 2"; else probe hardlink_create FAIL ""; fi
    printf '#!/bin/sh\necho hi\n' > "$d/.probe.sh"; chmod 755 "$d/.probe.sh"
    local perm; perm=$(stat -c %a "$d/.probe.sh")
    if "$d/.probe.sh" >/dev/null 2>&1; then probe chmod_exec ok "mode $perm"; else probe chmod_exec FAIL "mode $perm"; fi
    local mb ma; mb=$(stat -c %.9Y "$BASE/package.json"); ma=$(stat -c %.9Y "$d/package.json")
    probe mtime_preserved "$([[ $mb == "$ma" ]] && echo ok || echo FAIL)" "base $mb vs mount $ma"
    local ns
    ns=$(python3 -c 'import os,sys; os.utime(sys.argv[1], ns=(981173106123456789, 981173106123456789)); print(os.stat(sys.argv[1]).st_mtime_ns)' "$d/.probe.sh" 2>>"$LOG")
    probe utimens_ns "$([[ "$ns" == 981173106123456789 ]] && echo ok || echo FAIL)" "st_mtime_ns $ns after utimensat(981173106123456789)"
    # What linkers do: ftruncate the output, then write it through a shared mapping.
    local mm
    mm=$(python3 - "$d/.probe-mmap" 2>&1 <<'EOF'
import mmap, os, sys
p = sys.argv[1]
with open(p, "w+b") as f:
    f.truncate(8192)
    print("fstat size after ftruncate(8192):", os.fstat(f.fileno()).st_size, end="; ")
    m = mmap.mmap(f.fileno(), 8192)
    m[0:5] = b"hello"; m.flush(); m.close()
with open(p, "rb") as f:
    assert f.read(5) == b"hello"
print("ok")
EOF
)
    probe mmap_shared_write "$([[ "$mm" == *ok ]] && echo ok || echo FAIL)" "$(echo "$mm" | tail -1)"
    if python3 -c "import mmap,sys; f=open(sys.argv[1],'rb'); m=mmap.mmap(f.fileno(),0,access=mmap.ACCESS_READ); assert m[:1]==b'{'" "$d/package.json" 2>>"$LOG"; then
        probe mmap_read ok ""; else probe mmap_read FAIL ""; fi
    echo one > "$d/.probe-rename.tmp"; echo two > "$d/.probe-rename"; mv -f "$d/.probe-rename.tmp" "$d/.probe-rename"
    probe rename_over "$([[ "$(cat "$d/.probe-rename")" == one ]] && echo ok || echo FAIL)" "atomic save via rename(2)"
    echo a > "$d/.probe-append"; echo b >> "$d/.probe-append"
    probe o_append "$([[ "$(cat "$d/.probe-append")" == $'a\nb' ]] && echo ok || echo FAIL)" ""
    # file watcher: fs.watch (inotify) on a dir inside the mount
    local w
    w=$(cd "$d" && timeout 5 node -e '
        const fs=require("fs"); let seen=false;
        const w=fs.watch("src",{recursive:true},()=>{seen=true});
        setTimeout(()=>fs.appendFileSync("src/.probe-watch","x"),300);
        setTimeout(()=>{w.close();console.log(seen?"ok":"FAIL")},1500);' 2>>"$LOG")
    probe fs_watch "${w:-FAIL}" "node fs.watch sees a write made through the same mount"
    # git inside the mount
    if (cd "$d" && git add -A && git -c user.name=b -c user.email=b@b commit -qm probe && git log -1 --format=%s | grep -q probe) >>"$LOG" 2>&1; then
        probe git_commit ok ""; else probe git_commit FAIL ""; fi
    # large-file read throughput vs the base on ext4
    local big; big=$(cd "$BASE" && find node_modules -type f -size +4M -name '*.js' | head -1)
    if [[ -n "$big" ]]; then
        timeit cat "$BASE/$big"; local tb=$T
        timeit cat "$d/$big"; local ta=$T
        probe big_file_read "ext4 ${tb}s vs avfs ${ta}s" "$big ($(stat -c %s "$BASE/$big") bytes)"
    fi
    # watchers: inotify sees writes made through this mount, not writes made by other processes
    # to the vault (e.g. `avfs write`); those need polling.
    local wx
    wx=$(cd "$d" && HOME="$AVFS_HOME" timeout 5 node -e '
        const fs=require("fs"); const cp=require("child_process"); let seen=false;
        const w=fs.watch(".",()=>{seen=true});
        setTimeout(()=>cp.execFileSync(process.argv[1],["--vault","js-probe","write","/.probe-external","x"],{env:process.env}),300);
        setTimeout(()=>{w.close();console.log(seen?"seen":"not seen")},2000);' "$AVFS" 2>>"$LOG")
    probe fs_watch_external_write "${wx:-FAIL}" "fs.watch on the mount root while another process runs avfs write into the vault"
    probe_concurrency "$d"
    # fresh npm install inside the mount
    # Time only `npm ci` on ext4, as in the mount: the backup copy of node_modules is made
    # outside the timer (runs before this fix timed it too, inflating the ext4 baseline).
    cp -a "$BASE/node_modules" "$WORK/js/nm-backup"
    timeit bash -c "cd '$BASE' && npm ci --no-audit --no-fund --prefer-offline --cache '$SHARED_CACHE'"
    local text=$T
    rm -rf -- "$WORK/js/nm-backup"
    if timeit bash -c "cd '$d' && npm ci --no-audit --no-fund --prefer-offline --cache '$SHARED_CACHE'"; then
        probe npm_ci_in_mount ok "${T}s (ext4 ${text}s)"; else probe npm_ci_in_mount FAIL "${T}s"; fi
    if timeit bash -c "cd '$d' && $JS_BUILD"; then probe build_after_npm_ci_in_mount ok "${T}s"; else probe build_after_npm_ci_in_mount FAIL ""; fi
    unmount "$d"; avfs vault delete -y js-probe >>"$LOG" 2>&1
}

probes_rs() {
    local d; d="$(agent_dir avfs probe)"
    avfs vault fork rs-base rs-probe >>"$LOG" 2>&1 && avfs_mount rs-probe "$d" || { probe rs_mount FAIL ""; return; }
    local n; n=$(cd "$d" && git diff --summary | grep -c 'mode change')
    probe exec_bits_preserved "$([[ $n -eq 0 ]] && echo ok || echo FAIL)" "git sees $n mode changes right after fork+mount"
    probe git_status_clean_after_fork "$([[ -z "$(cd "$d" && git status --porcelain)" ]] && echo ok || echo FAIL)" ""
    # cold cargo check with an empty target/ inside the mount (compiles and links build scripts)
    if timeit bash -c "cd '$d' && CARGO_TARGET_DIR='$d/target' cargo check -p '$RS_CRATE'"; then
        probe cargo_check_cold_target_in_mount ok "${T}s"
    else
        probe cargo_check_cold_target_in_mount FAIL "${T}s; $(grep -oE 'signal 7 \[Bus error\]|Permission denied|error: .{0,80}' "$LOG" | tail -1)"
    fi
    # full cargo build (codegen + archives + linking) inside the mount, vs ext4
    if timeit bash -c "cd '$d' && CARGO_TARGET_DIR='$d/target' cargo build -p '$RS_CRATE'"; then
        local tm=$T
        timeit bash -c "cd '$BASE' && CARGO_TARGET_DIR='$WORK/rs/ext-build' cargo build -p '$RS_CRATE'"
        probe cargo_build_target_in_mount ok "${tm}s (ext4 ${T}s, after the same cargo check)"
        rm -rf -- "$WORK/rs/ext-build"
    else
        probe cargo_build_target_in_mount FAIL "${T}s; $(grep -oE 'error: .{0,100}' "$LOG" | tail -1)"
    fi
    unmount "$d"; avfs vault delete -y rs-probe >>"$LOG" 2>&1
    # target/ in a per-agent scratch dir outside the vault (not versioned, not in checkpoints)
    avfs vault fork rs-base rs-probe >>"$LOG" 2>&1 && avfs_mount rs-probe "$d" --scratch target || { probe rs_scratch_mount FAIL ""; return; }
    if timeit bash -c "cd '$d' && cargo check -p '$RS_CRATE'"; then
        probe cargo_check_cold_scratch_target ok "${T}s; git status: '$(cd "$d" && git status --porcelain | tr '\n' ' ')'"
    else
        probe cargo_check_cold_scratch_target FAIL "${T}s"
    fi
    unmount "$d"; avfs vault delete -y rs-probe >>"$LOG" 2>&1
}

# Several agents writing at once, each in its own fork: untar the same tree into N forks in
# parallel, against N directories on the host filesystem.
probe_concurrency() {
    local d="$1" n i t0 tar="$WORK/js/conc.tar" res=""
    (cd "$BASE" && tar -cf "$tar" node_modules/astro src package.json) 2>>"$LOG" || return
    local count; count=$(tar -tf "$tar" | wc -l)
    for n in 1 4 8; do
        for i in $(seq 1 "$n"); do
            avfs vault fork js-base "js-conc$i" >>"$LOG" 2>&1 && avfs_mount "js-conc$i" "$WORK/js/conc/m$i" || { probe concurrent_writers FAIL "mount"; return; }
            mkdir -p "$WORK/js/conc/e$i"
        done
        local kind dir
        for kind in m e; do
            t0=$(now)
            for i in $(seq 1 "$n"); do
                (mkdir -p "$WORK/js/conc/$kind$i/w" && tar -xf "$tar" -C "$WORK/js/conc/$kind$i/w") &
            done
            wait
            res+="$kind$n=$(awk -v a="$t0" -v b="$(now)" 'BEGIN{printf "%.2f", b-a}')s "
        done
        for i in $(seq 1 "$n"); do
            unmount "$WORK/js/conc/m$i"; avfs vault delete -y "js-conc$i" >>"$LOG" 2>&1
            rm -rf -- "$WORK/js/conc/m$i" "$WORK/js/conc/e$i"
        done
    done
    rm -f -- "$tar"
    probe concurrent_writers ok "$res(m = agents in avfs forks, e = ext4 dirs; $count entries each)"
}

# ---------------------------------------------------------------- main

if [[ -z "$AVFS" ]] && has_method avfs; then
    say "building avfs (--features fuse)"
    CARGO_TARGET_DIR="$WORK/avfs-target" cargo build -q --release --features fuse --manifest-path "$REPO_ROOT/Cargo.toml" >>"$LOG" 2>&1 || die "avfs build failed"
    AVFS="$WORK/avfs-target/release/avfs"
fi
[[ -z "$AVFS" ]] || AVFS="$(realpath "$AVFS")"
mkdir -p "$AVFS_HOME"
write_env
check_free

run_repo() {
    local m
    has_method avfs && setup_avfs_base
    for m in ${METHODS//,/ }; do
        [[ "$KIND" == js && "$m" == wt-sparse ]] && continue   # sparse is meaningless when every tracked file is needed
        [[ "$KIND" == js && "$m" == avfs-full ]] && continue   # the JS avfs vault already holds node_modules
        run_method "$m"
    done
}

if [[ -n "$JS_REPO" ]]; then
    say "== JS: $JS_REPO"
    setup_js
    run_repo
    if $PROBES && has_method avfs; then probes_js; fi
    rm -rf -- "$WORK/js"
fi

if [[ -n "$RS_REPO" ]]; then
    say "== Rust: $RS_REPO"
    setup_rs
    run_repo
    if $PROBES && has_method avfs; then probes_rs; fi
    rm -rf -- "$WORK/rs"
fi

REPO=all; METHOD=end; REP=0
rec free_kb_end "$(free_kb)"
say "done; results in $OUT"
