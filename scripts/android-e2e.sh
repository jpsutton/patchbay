#!/usr/bin/env bash
# Patchbay Remote, end to end, in an Android emulator, against a desktop-side node built from this
# same checkout, so the phone and the computer it joins are always the same version.
#
#   scripts/android-e2e.sh doctor            what is installed and what is missing; changes nothing
#   scripts/android-e2e.sh setup [--only S]  install what is missing: jdk, cmdline-tools, sdk, avd, rust
#   scripts/android-e2e.sh up [options]      build, start everything, join the phone, check it shows the data
#   scripts/android-e2e.sh test [options]    up --fresh --headless, run the scripted phone scenarios, stop everything
#   scripts/android-e2e.sh status            what runs, and whether phone and node are the same source
#   scripts/android-e2e.sh down [--emulator] stop the node and the mock model (and the emulator)
#
# `test` options: --only a,b (some scenarios), --no-up (the stack is already up from `up --fresh`), --keep (leave it
# running), --no-build, --list. Scenarios the checkout has no code for are skipped; exit 1 only when one fails.
#
# `up` options: --fresh (new mesh, clean app data), --no-build, --headless (no emulator window),
# --cold (boot the emulator without its snapshot).
#
# One piece at a time: build [apk|node|all], emulator [start|stop] [--headless] [--cold], node [start|stop],
# install, join, verify, shot, logs.
#
# What `up` starts:
#   - scripts/mock-llm.py as the model, so no provider key is involved;
#   - patchbayd from this checkout (src-tauri, feature `web`) with its own data folder, a new mesh
#     that listens on 127.0.0.1 only, one chat and one Code session. The phone reaches it as 10.0.2.2.
#     Only a phone named "e2e-emulator" is approved, and only on that loopback listener;
#   - the debug APK built from this checkout, in its own AVD (API 36, Google APIs, Pixel 6). Installing and
#     --fresh only act on the AVD named above, never on an emulator you made yourself.
# The same node serves the desktop UI at http://127.0.0.1:4431/ (`status` prints the address).
#
# Versions come from remote/docker/Dockerfile (command-line tools, SDK platforms, build tools, NDK), so
# this and the Docker build cannot drift. State lives in $PATCHBAY_E2E_DIR (default ~/.cache/patchbay-android-e2e).
# Environment: PATCHBAY_E2E_AVD (patchbay-e2e), PATCHBAY_E2E_WEB_PORT (4431), PATCHBAY_E2E_MESH_PORT (41895),
# PATCHBAY_E2E_MOCK_PORT (8766; unset and taken by something else = a free port, remembered in $PATCHBAY_E2E_DIR/mock.port),
# PATCHBAY_E2E_LOCK_WAIT (seconds to queue for the run lock; 0 = fail fast, the default, 1800 from a git hook or any run whose output is not a terminal), PATCHBAY_E2E_PYTHON (an interpreter to use instead of pipenv),
# PATCHBAY_E2E_EMULATOR_CORES (emulator -cores; unset = emulator default),
# PATCHBAY_E2E_GRADLE_WORKERS (org.gradle.workers.max via GRADLE_OPTS -D; unset = gradle default),
# PATCHBAY_E2E_GRADLE_JVM_PROCESSORS (-XX:ActiveProcessorCount for gradle/kotlin JVMs via
#   JAVA_TOOL_OPTIONS; unset = JVM default; forces a non-daemon Gradle invocation because a
#   reused daemon started unthrottled ignores JAVA_TOOL_OPTIONS).
# PATCHBAY_E2E_CARGO: the cargo to build the node with (cargo-slot.sh for the shared build slots; default cargo).
# Throttle knobs are opt-in: leaving them unset keeps current behavior.
#
# Isolated mode (PATCHBAY_E2E_ISOLATE=1, pb-20261212-20): so checkouts/worktrees can run at the same time. Everything
# is keyed by the checkout path: state in ~/.cache/patchbay-android-e2e/runs/<id> (unless PATCHBAY_E2E_DIR), an AVD
# patchbay-e2e-<id> created on demand, loopback ports for the web UI, mesh, mock model and emulator console reserved
# once (runs/*/ports; PATCHBAY_E2E_*_PORT still wins), the lock inside that state dir, and the node on the real HOME with a
# private --data-dir (its keychain entries are scoped to that dir). adb is pinned to emulator-<console port>. status and
# down find the same identity from the checkout. `down --emulator` and `test` (unless --keep) release only what this run
# owns: its processes, its AVD, its ports file and its scoped keychain item; the node's data goes with that item.
# Unset, nothing changes: one shared state dir, AVD and port set.
set -euo pipefail
# Run from a git hook (the local CI gate runs this at pre-push), git exports GIT_DIR and friends. Left
# set, the git commands below that make the sample project would act on the hook's repository instead.
from_hook=${GIT_DIR:+1} # the gate runs us from a git hook: queue for the lock instead of failing fast
# The gate scrubs GIT_* before it runs us (so this alone never saw the hook, and pushes failed on the lock
# instead of waiting for it): a run whose output is not a terminal is a hook or CI, and queues too.
[ -t 1 ] || from_hook=1
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_COMMON_DIR GIT_PREFIX GIT_ALTERNATE_OBJECT_DIRECTORIES

cd "$(dirname "${BASH_SOURCE[0]}")/.."
top=$(pwd -P)
helpers=$top/scripts/android-e2e

ISOLATE=${PATCHBAY_E2E_ISOLATE:-}
[ "$ISOLATE" != 0 ] || ISOLATE=
E2E_ROOT=$HOME/.cache/patchbay-android-e2e
RUN_ID=
if [ -n "$ISOLATE" ]; then
    RUN_ID=$(printf '%s' "$top" | shasum -a 256 | cut -c1-8)
    E2E_DIR=${PATCHBAY_E2E_DIR:-$E2E_ROOT/runs/$RUN_ID}
    AVD=${PATCHBAY_E2E_AVD:-patchbay-e2e-$RUN_ID}
else
    E2E_DIR=${PATCHBAY_E2E_DIR:-$E2E_ROOT}
    AVD=${PATCHBAY_E2E_AVD:-patchbay-e2e}
fi
EMU_PORT=
ISOLATE_NONE=
WEB_PORT=${PATCHBAY_E2E_WEB_PORT:-4431}
MESH_PORT=${PATCHBAY_E2E_MESH_PORT:-41895}
MOCK_PORT=${PATCHBAY_E2E_MOCK_PORT:-$(cat "$E2E_DIR/mock.port" 2>/dev/null || echo 8766)}
EMULATOR_CORES=${PATCHBAY_E2E_EMULATOR_CORES:-}
GRADLE_WORKERS=${PATCHBAY_E2E_GRADLE_WORKERS:-}
GRADLE_JVM_PROCESSORS=${PATCHBAY_E2E_GRADLE_JVM_PROCESSORS:-}
APP_ID=dev.patchbay.remote
PHONE_NAME=e2e-emulator
DESKTOP_NAME=e2e-desktop
EMU_API=36
EMU_FLAVOR=google_apis
EMU_DEVICE=pixel_6
avd_home=${ANDROID_AVD_HOME:-$HOME/.android/avd}

say() { printf '==> %s\n' "$*" >&2; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

require_positive_int_if_set() { # var-name value
    local name=$1 value=$2
    [ -z "$value" ] && return 0
    [[ $value =~ ^[1-9][0-9]*$ ]] || die "$name must be a positive integer, got: $value"
    # Bound absurd values (e.g. 99999999999999999999) that pass the regex but are not sane.
    [ "${#value}" -le 4 ] && [ "$value" -le 1024 ] || die "$name must be an integer between 1 and 1024, got: $value"
}

require_positive_int_if_set PATCHBAY_E2E_EMULATOR_CORES "$EMULATOR_CORES"
require_positive_int_if_set PATCHBAY_E2E_GRADLE_WORKERS "$GRADLE_WORKERS"
require_positive_int_if_set PATCHBAY_E2E_GRADLE_JVM_PROCESSORS "$GRADLE_JVM_PROCESSORS"

# ---- the host ----

case "$(uname -s)" in
    Darwin) os=mac ;;
    Linux) os=linux ;;
    *) die "this runs on macOS and Linux" ;;
esac
case "$(uname -m)" in
    arm64 | aarch64) abi=arm64-v8a; tauri_target=aarch64; rust_target=aarch64-linux-android; jdk_arch=aarch64 ;;
    x86_64) abi=x86_64; tauri_target=x86_64; rust_target=x86_64-linux-android; jdk_arch=x64 ;;
    *) die "unsupported CPU $(uname -m)" ;;
esac
image_pkg="system-images;android-$EMU_API;$EMU_FLAVOR;$abi"

if [ -n "${ANDROID_HOME:-}" ]; then sdk=$ANDROID_HOME
elif [ -n "${ANDROID_SDK_ROOT:-}" ]; then sdk=$ANDROID_SDK_ROOT
elif [ "$os" = mac ]; then sdk=$HOME/Library/Android/sdk
else sdk=$HOME/Android/Sdk
fi

# ---- pinned versions, read from the Docker build so there is one place to change them ----

dockerfile=remote/docker/Dockerfile
ndk_version=$(sed -n 's/^[[:space:]]*NDK_VERSION=\([0-9.][0-9.]*\).*/\1/p' "$dockerfile" | head -n1)
tools_build=$(sed -n 's/.*commandlinetools-linux-\([0-9][0-9]*\)_latest\.zip.*/\1/p' "$dockerfile" | head -n1)
[ -n "$ndk_version" ] && [ -n "$tools_build" ] || die "cannot read the pinned versions from $dockerfile"

# The packages Docker installs, one per line, plus the emulator and its image.
sdk_packages() {
    local line pkg
    line=$(grep 'sdkmanager "' "$dockerfile" | head -n1)
    for pkg in $(printf '%s' "$line" | grep -o '"[^"]*"' | tr -d '"'); do
        printf '%s\n' "${pkg//\$NDK_VERSION/$ndk_version}"
    done
    printf '%s\n%s\n' emulator "$image_pkg"
}
pkg_dir() { printf '%s/%s' "$sdk" "${1//;//}"; }

# ---- tools ----

java_major() { "$1/bin/java" -version 2>&1 | sed -n 's/.*version "\([0-9][0-9]*\).*/\1/p' | head -n1; }

# A JDK 21, wherever a package manager, Temurin's tarball or `setup` put it.
find_jdk() {
    local c
    for c in "${JAVA_HOME:-}" "$(/usr/libexec/java_home -v 21 2>/dev/null || true)" \
        "$HOME"/Library/Java/jdk-21*/Contents/Home "$HOME"/.local/share/java/jdk-21* /usr/lib/jvm/*21*; do
        if [ -n "$c" ] && [ -x "$c/bin/java" ] && [ "$(java_major "$c")" = 21 ]; then
            printf '%s\n' "$c"
            return 0
        fi
    done
    return 1
}

# The directory of the rustc rustup manages. A package manager's rustc may come first on PATH, and
# it has no Android targets: the build then fails with "can't find crate for core".
rust_bin() {
    have rustup || return 1
    local rc
    rc=$(rustup which rustc 2>/dev/null) || return 1
    dirname "$rc"
}

use_env() {
    local rb
    JAVA_HOME=$(find_jdk) || die "no JDK 21; run: scripts/android-e2e.sh setup --only jdk"
    # avdmanager and the emulator both read this; left unset, ANDROID_USER_HOME or ANDROID_SDK_HOME (CI images set them) can move the AVD.
    mkdir -p "$avd_home"
    export JAVA_HOME ANDROID_HOME=$sdk ANDROID_SDK_ROOT=$sdk NDK_HOME=$sdk/ndk/$ndk_version ANDROID_AVD_HOME=$avd_home
    rb=$(rust_bin || true)
    PATH="${rb:+$rb:}$JAVA_HOME/bin:$sdk/cmdline-tools/latest/bin:$sdk/platform-tools:$sdk/emulator:$PATH"
    export PATH
}

ensure_state() {
    mkdir -p "$E2E_DIR/logs" "$E2E_DIR/shots" "$E2E_DIR/stamp"
    chmod 700 "$E2E_DIR"
}

# ---- doctor ----

fail=0
ok() { printf '  ok       %s\n' "$*"; }
miss() { printf '  MISSING  %s\n' "$*"; fail=1; }
note() { printf '  note     %s\n' "$*"; }

py_ready() { [ -n "${PATCHBAY_E2E_PYTHON:-}" ] || have pipenv; }

checks() {
    local targets p jdk node_major
    fail=0
    printf 'Host %s/%s, emulator image %s, AVD %s, SDK %s\n' "$os" "$(uname -m)" "$image_pkg" "$AVD" "$sdk"

    node_major=$(have node && node -p 'process.versions.node.split(".")[0]' || echo 0)
    if [ "$node_major" -ge 22 ]; then ok "node $(node -v)"; else miss "Node 22 or newer (the drivers use its WebSocket)"; fi
    for p in git pnpm; do
        if have "$p"; then ok "$p"; else miss "$p"; fi
    done
    if [ -x node_modules/.bin/tauri ]; then ok "node_modules (the Tauri CLI)"; else miss "node_modules: run pnpm install"; fi
    if have rustup && have cargo; then
        targets=$(rustup target list --installed 2>/dev/null || true)
        if grep -qx "$rust_target" <<<"$targets"; then ok "Rust target $rust_target"; else miss "Rust target $rust_target: run setup --only rust"; fi
    else
        miss "rustup and cargo (https://rustup.rs)"
    fi

    if jdk=$(find_jdk); then ok "JDK 21 at $jdk"; else miss "JDK 21: run setup --only jdk"; fi
    if [ -x "$sdk/cmdline-tools/latest/bin/sdkmanager" ]; then ok "Android command-line tools"; else miss "Android command-line tools: run setup --only cmdline-tools"; fi
    for p in $(sdk_packages); do
        if [ -d "$(pkg_dir "$p")" ]; then ok "$p"; else miss "$p: run setup --only sdk"; fi
    done
    if [ -d "$avd_home/$AVD.avd" ]; then
        ok "AVD $AVD"
        if ! grep -q "android-$EMU_API/$EMU_FLAVOR/$abi" "$avd_home/$AVD.avd/config.ini" 2>/dev/null; then
            note "AVD $AVD does not use $image_pkg; it may not match what this script tests"
        fi
    elif [ -n "$ISOLATE" ]; then
        note "AVD $AVD does not exist yet; this run creates it and deletes it at teardown"
    else
        miss "AVD $AVD: run setup --only avd"
    fi
    if py_ready; then ok "Python runner for the mock model ($(if [ -n "${PATCHBAY_E2E_PYTHON:-}" ]; then echo "$PATCHBAY_E2E_PYTHON"; else echo pipenv; fi))"
    else miss "pipenv (or set PATCHBAY_E2E_PYTHON): scripts/mock-llm.py runs under it"; fi

    if [ "$os" = linux ] && [ ! -w /dev/kvm ]; then miss "/dev/kvm is not writable: the emulator needs hardware acceleration"; fi
}

cmd_doctor() {
    checks
    if [ "$fail" = 0 ]; then printf '\nReady.\n'; else printf '\nNot ready: see MISSING above.\n'; exit 1; fi
}

# ---- setup ----

fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }

setup_jdk() {
    local jdk meta link sum dest tgz
    if jdk=$(find_jdk); then say "JDK 21 already at $jdk"; return; fi
    have node || die "Node is needed to read the JDK's download metadata"
    meta=$(curl -fsSL "https://api.adoptium.net/v3/assets/latest/21/hotspot?architecture=$jdk_arch&image_type=jdk&os=$os&vendor=eclipse")
    link=$(printf '%s' "$meta" | node -p 'JSON.parse(require("fs").readFileSync(0,"utf8"))[0].binary.package.link')
    sum=$(printf '%s' "$meta" | node -p 'JSON.parse(require("fs").readFileSync(0,"utf8"))[0].binary.package.checksum')
    if [ "$os" = mac ]; then dest=$HOME/Library/Java; else dest=$HOME/.local/share/java; fi
    mkdir -p "$dest"
    tgz=$(mktemp "${TMPDIR:-/tmp}/temurin.XXXXXX")
    say "downloading Temurin 21 ($link)"
    fetch "$link" "$tgz"
    [ "$(shasum -a 256 "$tgz" | cut -d' ' -f1)" = "$sum" ] || { rm -f "$tgz"; die "the JDK download does not match Adoptium's checksum"; }
    tar -xzf "$tgz" -C "$dest"
    rm -f "$tgz"
    jdk=$(find_jdk) || die "unpacked the JDK into $dest, but cannot find it there"
    say "JDK 21 at $jdk (nothing was added to your shell profile; this script finds it itself)"
}

setup_cmdline_tools() {
    local zip want xml tmp
    if [ -x "$sdk/cmdline-tools/latest/bin/sdkmanager" ]; then say "command-line tools already in $sdk"; return; fi
    zip=commandlinetools-$os-${tools_build}_latest.zip
    xml=$(curl -fsSL https://dl.google.com/android/repository/repository2-3.xml)
    want=$(printf '%s' "$xml" | ZIP=$zip node -e '
        const s = require("fs").readFileSync(0, "utf8");
        const m = s.match(new RegExp("<checksum type=\"sha1\">([0-9a-f]{40})</checksum>\\s*<url>" + process.env.ZIP.replace(/\./g, "\\.") + "</url>"));
        if (!m) process.exit(1);
        console.log(m[1]);') || die "Google does not list $zip"
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/cmdline-tools.XXXXXX")
    say "downloading $zip"
    fetch "https://dl.google.com/android/repository/$zip" "$tmp/tools.zip"
    [ "$(shasum -a 1 "$tmp/tools.zip" | cut -d' ' -f1)" = "$want" ] || { rm -rf "$tmp"; die "$zip does not match Google's checksum"; }
    unzip -q "$tmp/tools.zip" -d "$tmp"
    mkdir -p "$sdk/cmdline-tools"
    mv "$tmp/cmdline-tools" "$sdk/cmdline-tools/latest"
    rm -rf "$tmp"
    say "command-line tools in $sdk/cmdline-tools/latest"
}

setup_sdk() {
    local sdkm p missing=()
    use_env
    sdkm=$sdk/cmdline-tools/latest/bin/sdkmanager
    [ -x "$sdkm" ] || die "no command-line tools; run setup --only cmdline-tools"
    # `yes` ends by SIGPIPE when sdkmanager stops reading; that is not a failure.
    { yes || true; } | "$sdkm" --sdk_root="$sdk" --licenses >/dev/null 2>&1 || true
    for p in $(sdk_packages); do
        [ -d "$(pkg_dir "$p")" ] || missing+=("$p")
    done
    if [ "${#missing[@]}" -eq 0 ]; then say "every SDK package is installed"; return; fi
    say "installing: ${missing[*]}"
    "$sdkm" --sdk_root="$sdk" "${missing[@]}"
}

setup_avd() {
    use_env
    if [ -d "$avd_home/$AVD.avd" ]; then say "AVD $AVD already exists"; return; fi
    [ -d "$(pkg_dir "$image_pkg")" ] || die "no system image yet; run setup --only sdk first"
    say "creating AVD $AVD ($EMU_DEVICE on $image_pkg)"
    printf 'no\n' | avdmanager create avd --name "$AVD" --package "$image_pkg" --device "$EMU_DEVICE"
    [ -d "$avd_home/$AVD.avd" ] || die "avdmanager did not create $avd_home/$AVD.avd"
}

setup_rust() {
    have rustup || die "install rustup first (https://rustup.rs)"
    say "adding the Rust target $rust_target"
    rustup target add "$rust_target"
}

cmd_setup() {
    local only=
    while [ $# -gt 0 ]; do
        case "$1" in
            --only) only=${2:?--only needs a step}; shift ;;
            *) die "setup: unknown option $1" ;;
        esac
        shift
    done
    case "$only" in
        jdk) setup_jdk ;;
        cmdline-tools) setup_cmdline_tools ;;
        sdk) setup_sdk ;;
        avd) setup_avd ;;
        rust) setup_rust ;;
        "") setup_jdk; setup_cmdline_tools; setup_sdk; setup_avd; setup_rust ;;
        *) die "setup: steps are jdk, cmdline-tools, sdk, avd, rust" ;;
    esac
    if [ -z "$only" ]; then
        printf '\n'
        cmd_doctor
    fi
}

# ---- what a build is made from ----

source_id() {
    local head
    head=$(git rev-parse --short=12 HEAD)
    if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
        printf '%s+dirty-%s\n' "$head" "$(git diff HEAD | shasum | cut -c1-8)"
    else
        printf '%s\n' "$head"
    fi
}

stamp_write() { # name version [apk-file]: the APK's path and SHA-256 are the intended bytes (pb-20261212-19)
    ensure_state
    printf 'id=%s\nrepo=%s\nversion=%s\nat=%s\n' "$(source_id)" "$top" "$2" "$(date -u +%FT%TZ)" >"$E2E_DIR/stamp/$1"
    if [ -n "${3:-}" ]; then printf 'apk=%s\nsha256=%s\n' "$3" "$(sha256_of "$3")" >>"$E2E_DIR/stamp/$1"; fi
}
sha256_of() { shasum -a 256 "$1" | cut -d' ' -f1; }

# The APK this checkout's last build made, checked against the stamp: right checkout, file still the
# built bytes. Sets APK_PATH and APK_SHA; dies when the output is stale or from another checkout.
intended_apk() {
    local stamped_repo
    stamped_repo=$(stamp_get apk repo)
    APK_PATH=$(stamp_get apk apk)
    APK_SHA=$(stamp_get apk sha256)
    [ -n "$APK_SHA" ] && [ -n "$APK_PATH" ] || die "no recorded APK digest; run: scripts/android-e2e.sh build apk"
    [ "$stamped_repo" = "$top" ] || die "the APK was built from $stamped_repo, not this checkout ($top); run: scripts/android-e2e.sh build apk"
    [ -f "$APK_PATH" ] || die "the built APK $APK_PATH is gone; run: scripts/android-e2e.sh build apk"
    [ "$(sha256_of "$APK_PATH")" = "$APK_SHA" ] || die "$APK_PATH changed since it was built (stale output); run: scripts/android-e2e.sh build apk"
}
stamp_get() { sed -n "s/^$2=//p" "$E2E_DIR/stamp/$1" 2>/dev/null | head -n1 || true; }

# ---- building ----

target_dir() { (cd src-tauri && cargo metadata --no-deps --format-version 1 | node -p 'JSON.parse(require("fs").readFileSync(0,"utf8")).target_directory'); }
node_bin() { printf '%s/debug/patchbayd\n' "$(target_dir)"; }

find_apk() {
    local apks
    apks=$(find remote/src-tauri/gen/android/app/build/outputs/apk -name '*-debug.apk' -type f 2>/dev/null || true)
    [ -n "$apks" ] || return 1
    # shellcheck disable=SC2086,SC2012
    ls -t $apks | head -n1
}

# `test` runs `up` inside `||`, which turns `set -e` off in all it calls: every step here that can fail
# says so itself. Without that a failed build was stamped as built, and its error was lost (pb-20261224-21).
build_apk() {
    local apk
    use_env
    pnpm build:remote || return 1
    local -a tauri_env=(env)
    local jvm_opts="" gradle_opts=""
    if [ -n "$GRADLE_WORKERS" ]; then
        # Mechanism (empirically verified on Gradle 9.6.1, pb-20261109-06 round 3): only
        # GRADLE_OPTS -Dorg.gradle.workers.max takes effect; ORG_GRADLE_PROJECT_org.gradle.workers.max
        # is not a working mechanism here (env name dots / not consumed as intended) and was removed.
        gradle_opts="${GRADLE_OPTS:+$GRADLE_OPTS }-Dorg.gradle.workers.max=$GRADLE_WORKERS"
        say "requesting Gradle workers (GRADLE_OPTS -Dorg.gradle.workers.max=$GRADLE_WORKERS; script request, not Gradle confirmation)"
    fi
    if [ -n "$GRADLE_JVM_PROCESSORS" ]; then
        # JAVA_TOOL_OPTIONS reaches freshly forked JVMs only. A reused Gradle daemon started
        # unthrottled ignores it (proven: cpus stayed 18 on daemon reuse while workers -D applied).
        # Force a non-daemon invocation so ActiveProcessorCount takes effect for this build.
        gradle_opts="${gradle_opts:+$gradle_opts }-Dorg.gradle.daemon=false"
        warn "PATCHBAY_E2E_GRADLE_JVM_PROCESSORS=$GRADLE_JVM_PROCESSORS: forcing Gradle non-daemon (-Dorg.gradle.daemon=false) because a reused daemon ignores JAVA_TOOL_OPTIONS/ActiveProcessorCount"
        jvm_opts="${JAVA_TOOL_OPTIONS:+$JAVA_TOOL_OPTIONS }-XX:ActiveProcessorCount=$GRADLE_JVM_PROCESSORS"
        tauri_env+=("JAVA_TOOL_OPTIONS=$jvm_opts")
        say "requesting Gradle/Kotlin JVM processors (-XX:ActiveProcessorCount=$GRADLE_JVM_PROCESSORS; JVM pickup 'Picked up JAVA_TOOL_OPTIONS' in build log confirms)"
    fi
    if [ -n "$gradle_opts" ]; then
        tauri_env+=("GRADLE_OPTS=$gradle_opts")
    fi
    if [ "${#tauri_env[@]}" -gt 1 ]; then
        (cd remote && "${tauri_env[@]}" ../node_modules/.bin/tauri android build --apk --debug --target "$tauri_target" --ci \
            --config '{"build":{"beforeBuildCommand":""}}') || return 1
    else
        (cd remote && ../node_modules/.bin/tauri android build --apk --debug --target "$tauri_target" --ci \
            --config '{"build":{"beforeBuildCommand":""}}') || return 1
    fi
    apk=$(find_apk) || { warn "the build ended without an APK"; return 1; }
    stamp_write apk "$(node -p "require('./remote/src-tauri/tauri.conf.json').version")" "$top/$apk"
}

build_node() {
    use_env
    (cd src-tauri && ${PATCHBAY_E2E_CARGO:-cargo} build --bin patchbayd --no-default-features --features web) || return 1
    # The desktop UI the node serves; the same frontend as the desktop app.
    pnpm build || return 1
    stamp_write node "$(node -p "require('./package.json').version")"
}

cmd_build() {
    local what=${1:-all} rc=0 pa pn
    ensure_state
    case "$what" in
        apk) build_apk ;;
        node) build_node ;;
        all)
            say "building the APK and the daemon together (logs in $E2E_DIR/logs/build-*.log)"
            build_apk >"$E2E_DIR/logs/build-apk.log" 2>&1 &
            pa=$!
            build_node >"$E2E_DIR/logs/build-node.log" 2>&1 &
            pn=$!
            wait "$pa" || { rc=1; warn "the APK build failed; the end of its log:"; tail -n 30 "$E2E_DIR/logs/build-apk.log" >&2; }
            wait "$pn" || { rc=1; warn "the daemon build failed; the end of its log:"; tail -n 30 "$E2E_DIR/logs/build-node.log" >&2; }
            [ "$rc" = 0 ] || exit 1
            ;;
        *) die "build: apk, node or all" ;;
    esac
}

# ---- processes ----

listening_pid() { lsof -nP -iTCP:"$1" -sTCP:LISTEN -t 2>/dev/null | head -n1 || true; }
wait_port() { # port seconds
    local i
    for ((i = 0; i < $2; i++)); do
        (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
        sleep 1
    done
    return 1
}
# Stop a process we started, never one that merely reuses its pid.
stop_pid() { # pid pattern
    local pid=$1 i
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 0
    grep -q -- "$2" < <(ps -p "$pid" -o command=) || { warn "pid $pid is not $2; leaving it alone"; return 0; }
    kill "$pid" 2>/dev/null || true
    for ((i = 0; i < 20; i++)); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.5; done
    kill -9 "$pid" 2>/dev/null || true
}

# Run a command in its own session, output to a log, so it outlives whatever launched this script
# (an agent, CI, a closed terminal tab). nohup only ignores hangups; it does not leave the process
# group. macOS has no setsid(1), but has perl. The pid ($!) is the command's: perl execs in place.
detach() { # logfile command [args...]
    perl -MPOSIX -e 'POSIX::setsid(); open(STDIN, "<", "/dev/null"); open(STDOUT, ">", shift @ARGV); open(STDERR, ">&", \*STDOUT); exec @ARGV or die "exec $ARGV[0]: $!\n"' "$@" &
}

# Stop a process we started and everything in its group. `detach` makes the pid its own group leader
# (pb-20261203-18: killing only the port's listener left the rest of the group, and a mock that never
# got as far as listening, running for hours as an orphan). Never a process that merely reuses the pid.
stop_group() { # pid pattern
    local pid=$1 pg target i
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 0
    grep -q -- "$2" < <(ps -p "$pid" -o command=) || { warn "pid $pid is not $2; leaving it alone"; return 0; }
    pg=$(ps -o pgid= -p "$pid" | tr -d ' ')
    target=$pid
    [ "$pg" != "$pid" ] || target=-$pid
    kill -- "$target" 2>/dev/null || true
    for ((i = 0; i < 20; i++)); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.5; done
    kill -9 -- "$target" 2>/dev/null || true
}

is_mock() { grep -q -- mock-llm.py < <(ps -p "$1" -o command= 2>/dev/null); } # pid
mock_start() {
    local pid
    pid=$(listening_pid "$MOCK_PORT")
    if [ -n "$pid" ]; then
        if is_mock "$pid"; then say "the mock model already answers on $MOCK_PORT"; return; fi
        [ -z "${PATCHBAY_E2E_MOCK_PORT:-}" ] || die "port $MOCK_PORT (PATCHBAY_E2E_MOCK_PORT) is held by pid $pid, not the mock model: $(ps -p "$pid" -o command= 2>/dev/null)"
        MOCK_PORT=$(perl -MIO::Socket::INET -e 'print IO::Socket::INET->new(Listen => 1, LocalAddr => "127.0.0.1", LocalPort => 0)->sockport') || die "no free port for the mock model"
        say "the old mock port is held by pid $pid; using $MOCK_PORT instead"
    fi
    py_ready || die "pipenv is needed for scripts/mock-llm.py (or set PATCHBAY_E2E_PYTHON)"
    ensure_state
    printf '%s\n' "$MOCK_PORT" >"$E2E_DIR/mock.port"
    if [ -z "${PATCHBAY_E2E_PYTHON:-}" ]; then
        [ -f "$E2E_DIR/Pipfile" ] || printf '[[source]]\nurl = "https://pypi.org/simple"\nverify_ssl = true\nname = "pypi"\n\n[packages]\n\n[dev-packages]\n' >"$E2E_DIR/Pipfile"
        export PIPENV_PIPFILE=$E2E_DIR/Pipfile PIPENV_VERBOSITY=-1 PIPENV_IGNORE_VIRTUALENVS=1
        detach "$E2E_DIR/logs/mock.log" pipenv run python "$top/scripts/mock-llm.py" --port "$MOCK_PORT"
    else
        detach "$E2E_DIR/logs/mock.log" "$PATCHBAY_E2E_PYTHON" "$top/scripts/mock-llm.py" --port "$MOCK_PORT"
    fi
    echo $! >"$E2E_DIR/mock.pid"
    say "starting the mock model on $MOCK_PORT"
    wait_port "$MOCK_PORT" 120 || { tail -n 20 "$E2E_DIR/logs/mock.log" >&2; mock_stop; die "the mock model did not start"; }
}
# By the recorded pid first (it survives a MOCK_PORT this shell never learned, and a mock not yet listening), then
# by the port for a mock an earlier `up` left running.
mock_stop() {
    stop_group "$(cat "$E2E_DIR/mock.pid" 2>/dev/null || true)" mock-llm.py
    stop_pid "$(listening_pid "$MOCK_PORT")" mock-llm.py
    rm -f "$E2E_DIR/mock.port" "$E2E_DIR/mock.pid"
}

node_running() {
    local pid
    pid=$(cat "$E2E_DIR/node.pid" 2>/dev/null || true)
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && grep -qF -- "--data-dir $E2E_DIR/node " < <(ps -p "$pid" -o command=)
}

node_start() {
    local bin
    ensure_state
    if node_running; then
        [ "$(stamp_get node repo)" = "$top" ] || die "a node from $(stamp_get node repo) is already running; run down first"
        say "the node is already running (built from $(stamp_get node id))"
        return
    fi
    bin=$(node_bin)
    [ -x "$bin" ] || die "no daemon at $bin; run: scripts/android-e2e.sh build node"
    [ -f dist/index.html ] || die "no built desktop UI in dist/; run: scripts/android-e2e.sh build node"
    [ -z "$(listening_pid "$WEB_PORT")" ] || die "port $WEB_PORT is in use; set PATCHBAY_E2E_WEB_PORT"
    [ -z "$(listening_pid "$MESH_PORT")" ] || die "port $MESH_PORT is in use; set PATCHBAY_E2E_MESH_PORT"
    mkdir -p "$E2E_DIR/node"
    chmod 700 "$E2E_DIR/node"
    say "starting the node (built from $(stamp_get node id)) on web port $WEB_PORT, mesh port $MESH_PORT"
    # A HOME with no login keychain: on macOS the node then cannot reach the user's keychain, so it
    # keeps its mesh secrets in its data folder instead of asking for a keychain login on every
    # run (a fresh debug build is a new app to the keychain, so "Always Allow" never sticks).
    # Isolated mode keeps the real HOME instead: the private --data-dir scopes its keychain entries, which teardown deletes.
    local -a home_env=()
    if [ -z "$ISOLATE" ]; then mkdir -p "$E2E_DIR/home"; home_env=(HOME="$E2E_DIR/home"); fi
    # Stand-ins for the coding-agent CLIs come first on its PATH: the node asks every agent it finds for
    # its version, and a real one has side effects (cursor-agent probes the keychain, which raises a macOS
    # dialog under the HOME above). No scenario uses an external agent.
    local n stubs=$E2E_DIR/no-agents
    mkdir -p "$stubs"
    for n in agy agy-acp-server agy_acp_server agy_acp_server.par claude-agent-acp codex-acp cursor-agent gbot grok kilo kilocode opencode; do
        printf '#!/bin/sh\nexit 0\n' >"$stubs/$n"
        chmod 755 "$stubs/$n"
    done
    detach "$E2E_DIR/logs/node.log" env ${home_env[@]+"${home_env[@]}"} PATH="$stubs:$PATH" PATCHBAY_LOG="${PATCHBAY_LOG:-info}" \
        "$bin" --data-dir "$E2E_DIR/node" --listen "127.0.0.1:$WEB_PORT" --ui-dir "$top/dist"
    echo $! >"$E2E_DIR/node.pid"
    wait_port "$WEB_PORT" 60 || { tail -n 20 "$E2E_DIR/logs/node.log" >&2; die "the node did not start"; }
}
node_stop() {
    stop_pid "$(cat "$E2E_DIR/node.pid" 2>/dev/null || true)" "--data-dir $E2E_DIR/node "
    rm -f "$E2E_DIR/node.pid"
}

passphrase() {
    local f=$E2E_DIR/passphrase
    ensure_state
    if [ ! -s "$f" ]; then (umask 077; od -An -N16 -tx1 /dev/urandom | tr -d ' \n' >"$f"); fi
    cat "$f"
}

make_project() {
    local p=$E2E_DIR/project
    if [ ! -d "$p/.git" ]; then
        mkdir -p "$p"
        git -C "$p" init -q
        printf '# E2E project\n' >"$p/README.md"
        git -C "$p" add README.md
        git -C "$p" -c user.name=e2e -c user.email=e2e@localhost commit -q -m "Start the E2E project"
    fi
    printf '%s\n' "$p"
}

daemon_flags() { printf -- '--ws ws://127.0.0.1:%s/ws --token-file %s' "$WEB_PORT" "$E2E_DIR/node/web-token"; }

node_seed() {
    local project
    project=$(make_project)
    say "making the mesh and what the phone will show"
    # shellcheck disable=SC2046
    E2E_PASSPHRASE=$(passphrase) node "$helpers/daemon.mjs" seed $(daemon_flags) \
        --name "$DESKTOP_NAME" --listen "127.0.0.1:$MESH_PORT" \
        --mock-url "http://127.0.0.1:$MOCK_PORT/v1" --project "$project" >"$E2E_DIR/seed.json"
}

cmd_node() {
    case "${1:-start}" in
        start) use_env; mock_start; node_start; node_seed ;;
        stop) node_stop; mock_stop ;;
        *) die "node: start or stop" ;;
    esac
}

# ---- the emulator ----

# adb has no timeout of its own: against a serial whose emulator died, a command can block forever
# (pb-20261207-07: a pre-push run sat for 27 min at ~0 CPU holding the e2e lock). Bound every adb
# call made while waiting; the alarm kills adb, not this script.
adb_bounded() { # seconds args...
    local secs=$1
    shift
    perl -e 'alarm shift; exec @ARGV' "$secs" adb "$@"
}

emulator_serials() { adb_bounded 30 devices | awk '/^emulator-[0-9]+[[:space:]]+device/{print $1}'; }
emulator_serial() {
    local s
    for s in $(emulator_serials); do
        [ -z "$EMU_PORT" ] || [ "$s" = "emulator-$EMU_PORT" ] || continue
        if [ "$(adb_bounded 30 -s "$s" emu avd name 2>/dev/null | head -n1 | tr -d '\r')" = "$AVD" ]; then printf '%s\n' "$s"; return 0; fi
    done
    return 1
}

emulator_start() { # headless cold
    local serial args pid deadline booted=0
    if serial=$(emulator_serial); then
        say "the emulator $AVD is already running as $serial"
    else
        [ -x "$sdk/emulator/emulator" ] || die "no emulator; run setup --only sdk"
        [ -d "$avd_home/$AVD.avd" ] || die "no AVD $AVD; run setup --only avd"
        ensure_state
        args=(-avd "$AVD" ${EMU_PORT:+-port "$EMU_PORT"} -netdelay none -netspeed full -no-boot-anim)
        if [ -n "$EMULATOR_CORES" ]; then args+=(-cores "$EMULATOR_CORES"); fi
        # Headless runs are throwaway: saving a snapshot at exit costs ~12 s of qemu, which overlapped the next run's start.
        if [ "$1" = 1 ]; then args+=(-no-window -no-audio -gpu swiftshader_indirect -no-snapshot-save); fi
        if [ "$2" = 1 ]; then args+=(-no-snapshot-load); fi
        if [ -n "$EMULATOR_CORES" ]; then say "starting the emulator $AVD (cores=$EMULATOR_CORES)"; else say "starting the emulator $AVD"; fi
        detach "$E2E_DIR/logs/emulator.log" "$sdk/emulator/emulator" "${args[@]}"
        pid=$!
        echo "$pid" >"$E2E_DIR/emulator.pid"
        # A deadline, not an iteration count: a dead emulator is named at once instead of being
        # waited on until the boot time runs out.
        deadline=$((SECONDS + 300))
        while [ "$SECONDS" -lt "$deadline" ]; do
            emulator_alive "$pid" || { tail -n 20 "$E2E_DIR/logs/emulator.log" >&2; die "the emulator exited before it appeared in adb"; }
            if serial=$(emulator_serial); then break; fi
            sleep 2
        done
        [ -n "${serial:-}" ] || { tail -n 20 "$E2E_DIR/logs/emulator.log" >&2; die "the emulator did not appear in adb within 300s"; }
        deadline=$((SECONDS + 240))
        while [ "$SECONDS" -lt "$deadline" ]; do
            if [ "$(adb_bounded 30 -s "$serial" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; then booted=1; break; fi
            emulator_alive "$pid" || { tail -n 20 "$E2E_DIR/logs/emulator.log" >&2; die "the emulator exited before Android finished booting"; }
            sleep 2
        done
        [ "$booted" = 1 ] || die "Android did not finish booting within 240s"
    fi
    export ANDROID_SERIAL=$serial
    # The emulator's touch screen reports a stylus, which turns Gboard into a handwriting toolbar and
    # keeps a typing field from taking the Mac's keys. Animations off make the app steadier to drive.
    adb_bounded 30 shell settings put secure stylus_handwriting_enabled 0
    adb_bounded 30 shell settings put global window_animation_scale 0
    adb_bounded 30 shell settings put global transition_animation_scale 0
    adb_bounded 30 shell settings put global animator_duration_scale 0
}
# Is `pid` still the emulator we started (never a process that merely reuses the pid)?
emulator_alive() { # pid
    [ -n "$1" ] && kill -0 "$1" 2>/dev/null && grep -qE 'emulator|qemu' < <(ps -p "$1" -o command= 2>/dev/null) &&
        { [ -z "$ISOLATE" ] || grep -qE -- " -avd $AVD( |\$)" < <(ps -p "$1" -o command= 2>/dev/null); }
}
# pb-20261204-08: adb drops the serial well before qemu has exited (and written its snapshot), and a start right
# after then raced the dying one under load. So also wait for the process itself, up to PATCHBAY_E2E_EMULATOR_EXIT_WAIT
# seconds (default 60); past that it is said, not silently ignored.
emulator_stop() {
    local serial i pid wait=${PATCHBAY_E2E_EMULATOR_EXIT_WAIT:-60}
    pid=$(cat "$E2E_DIR/emulator.pid" 2>/dev/null || true)
    if serial=$(emulator_serial); then
        adb -s "$serial" emu kill >/dev/null 2>&1 || true
        # It leaves adb a few seconds later; a start right after must not mistake it for a live one.
        for ((i = 0; i < 30; i++)); do
            emulator_serial >/dev/null || break
            sleep 1
        done
    fi
    for ((i = 0; i < wait; i++)); do
        emulator_alive "$pid" || break
        sleep 1
    done
    if emulator_alive "$pid"; then warn "the emulator process $pid is still running after ${wait}s; the next start may race it"; fi
    rm -f "$E2E_DIR/emulator.pid"
}

use_serial() {
    local serial
    serial=$(emulator_serial) || die "the emulator $AVD is not running; run: scripts/android-e2e.sh emulator start"
    export ANDROID_SERIAL=$serial
}

cmd_emulator() {
    local act=${1:-start} headless=0 cold=0
    [ $# -gt 0 ] && shift
    while [ $# -gt 0 ]; do
        case "$1" in
            --headless) headless=1 ;;
            --cold) cold=1 ;;
            *) die "emulator: unknown option $1" ;;
        esac
        shift
    done
    use_env
    case "$act" in
        start) isolate_avd; emulator_start "$headless" "$cold" ;;
        stop) emulator_stop ;;
        *) die "emulator: start or stop" ;;
    esac
}

# ---- the phone ----

# Do the installed bytes equal the intended APK ($APK_SHA)? Reads the selected serial only. Prints one of
# match | differs | missing | unreadable; an adb or pull failure is unreadable, never a match.
apk_state() {
    local out path tmp rc=0
    out=$(adb_bounded 30 shell pm path "$APP_ID" 2>/dev/null) || rc=$?
    [ "$rc" = 0 ] || { echo unreadable; return; }
    path=$(printf '%s\n' "$out" | tr -d '\r' | sed -n 's/^package://p' | head -n1)
    [ -n "$path" ] || { echo missing; return; }
    tmp=$(mktemp "${TMPDIR:-/tmp}/pb-e2e-installed.XXXXXX")
    if adb_bounded 120 pull "$path" "$tmp" >/dev/null 2>&1 && [ -s "$tmp" ]; then
        if [ "$(sha256_of "$tmp")" = "$APK_SHA" ]; then echo match; else echo differs; fi
    else
        echo unreadable
    fi
    rm -f "$tmp"
}

cmd_install() {
    local fresh=${1:-}
    local apk state
    use_env
    use_serial
    intended_apk
    apk=$APK_PATH
    say "installing $apk (built from $(stamp_get apk id), sha256 $APK_SHA)"
    adb install -r -d -g "$apk" >/dev/null || die "install failed; if the signature differs from a build made elsewhere, run: adb uninstall $APP_ID"
    state=$(apk_state)
    [ "$state" = match ] || die "installed APK is $state after install (expected sha256 $APK_SHA)"
    adb shell am force-stop "$APP_ID"
    if [ "$fresh" = --fresh ]; then adb shell pm clear "$APP_ID" >/dev/null; fi
}

cmd_join() {
    use_env
    use_serial
    [ -s "$E2E_DIR/seed.json" ] || die "no mesh yet; run: scripts/android-e2e.sh node start"
    # Otherwise Android 13+ asks "Allow notifications?" over the app and eats taps (and screenshots).
    adb shell pm grant "$APP_ID" android.permission.POST_NOTIFICATIONS >/dev/null 2>&1 || true
    adb shell am start -n "$APP_ID/.MainActivity" >/dev/null
    say "joining as $PHONE_NAME through 10.0.2.2:$MESH_PORT (the emulator's name for this computer)"
    # The app's own join sometimes ends in its red "timed out" box on a cold emulator network, or times out under
    # load (load average 20-60 on a busy Mac), and the same commit passes on the next run: up to two retries, each
    # from a fresh app start after a 10 s gap, each failure logged with the load average (pb-20261204-08).
    local attempt
    for attempt in 1 2 3; do
        if E2E_PASSPHRASE=$(passphrase) node "$helpers/phone.mjs" join --address "10.0.2.2:$MESH_PORT" --name "$PHONE_NAME"; then break; fi
        say "the phone's join failed (attempt $attempt of 3); load average:$(uptime | sed 's/.*load averages*://')"
        [ "$attempt" -lt 3 ] || die "the phone could not join after 3 attempts"
        sleep 10
        adb shell am force-stop "$APP_ID"
        adb shell am start -n "$APP_ID/.MainActivity" >/dev/null
        sleep 5
    done
    # shellcheck disable=SC2046
    node "$helpers/daemon.mjs" approve $(daemon_flags) --phone "$PHONE_NAME"
}

cmd_verify() {
    use_env
    use_serial
    [ -s "$E2E_DIR/seed.json" ] || die "no mesh yet; run: scripts/android-e2e.sh node start"
    node "$helpers/phone.mjs" verify --seed "$E2E_DIR/seed.json"
}

cmd_shot() {
    local out
    use_env
    use_serial
    ensure_state
    out=$E2E_DIR/shots/$(date +%Y%m%dT%H%M%S).png
    adb exec-out screencap -p >"$out"
    printf '%s\n' "$out"
}

cmd_logs() {
    use_env
    use_serial
    printf '%s\n' '--- the app (adb logcat) ---'
    adb logcat -d --pid="$(adb shell pidof "$APP_ID" | tr -d '\r' | awk '{print $1}')" | tail -n 80 || true
    printf '%s\n' '--- the node ---'
    tail -n 40 "$E2E_DIR/logs/node.log" 2>/dev/null || true
}

# ---- the whole run ----

cmd_up() {
    local fresh=0 headless=0 build=1 cold=0
    while [ $# -gt 0 ]; do
        case "$1" in
            --fresh) fresh=1 ;;
            --headless) headless=1 ;;
            --no-build) build=0 ;;
            --cold) cold=1 ;;
            *) die "up: unknown option $1" ;;
        esac
        shift
    done
    checks >&2
    [ "$fail" = 0 ] || die "not ready; fix what is MISSING above (setup does most of it)"
    use_env

    if [ "$fresh" = 1 ]; then
        say "starting over: a new mesh and clean app data"
        node_stop
        rm -rf "$E2E_DIR/node" "$E2E_DIR/passphrase" "$E2E_DIR/seed.json"
        # The projects the sessions work in too: a file an earlier run's edit made would turn this
        # run's `!edit` into "file has not been read yet" instead of a permission request.
        rm -rf "${E2E_DIR:?}/project" "${E2E_DIR:?}/alpha-app" "${E2E_DIR:?}/beta-lib"
    fi
    if [ "$build" = 1 ]; then
        node_stop
        cmd_build all
    else
        [ -f "$E2E_DIR/stamp/apk" ] && [ -f "$E2E_DIR/stamp/node" ] || die "--no-build, but nothing was built yet"
        [ "$(stamp_get apk id)" = "$(source_id)" ] && [ "$(stamp_get node id)" = "$(source_id)" ] ||
            warn "the builds are of $(stamp_get apk id) and $(stamp_get node id), not of what is checked out now ($(source_id))"
    fi

    mock_start
    node_start
    node_seed
    isolate_avd
    emulator_start "$headless" "$cold"
    # Package presence proves nothing (pb-20261212-19): compare the installed bytes with the built APK.
    intended_apk
    if [ "$build" = 1 ] || [ "$(apk_state)" != match ]; then
        if [ "$fresh" = 1 ]; then cmd_install --fresh; else cmd_install; fi
    else
        say "installed APK already matches sha256 $APK_SHA; reusing it"
        if [ "$fresh" = 1 ]; then adb shell pm clear "$APP_ID" >/dev/null; fi
    fi
    cmd_join
    cmd_verify
    cmd_shot >/dev/null
    printf '\nThe phone and the node are the same source, %s.\n' "$(stamp_get node id)"
    cmd_status
}

# `test` stops what it started on every way out: success, a failing scenario, `die`, set -e, Ctrl-C, SIGTERM
# (a timeout). A subshell keeps `die`'s exit from skipping the lock release below.
TEARDOWN=0
arm_test_teardown() {
    TEARDOWN=1
    trap '[ "$TEARDOWN" = 0 ] || ( cmd_down --emulator ) || true; rm -rf "$E2E_LOCK"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
}

cmd_test() {
    local only="" up=1 keep=0 build_flag=""
    while [ $# -gt 0 ]; do
        case "$1" in
            --only) only=${2:?--only needs a list}; shift ;;
            --no-up) up=0 ;;
            --keep) keep=1 ;;
            --no-build) build_flag=--no-build ;;
            --list) node "$helpers/scenarios.mjs" --list; return ;;
            *) die "test: unknown option $1" ;;
        esac
        shift
    done
    local rc=0
    arm_test_teardown
    if [ "$up" = 1 ]; then
        # shellcheck disable=SC2086
        # In a subshell: `die` exits, and the EXIT trap then stops what `up` already started.
        ( cmd_up --fresh --headless $build_flag ) || die "the stack did not come up; no scenario ran"
        MOCK_PORT=${PATCHBAY_E2E_MOCK_PORT:-$(cat "$E2E_DIR/mock.port" 2>/dev/null || echo 8766)} # up may have picked another port in the subshell
    fi
    use_env
    use_serial
    # shellcheck disable=SC2046
    node "$helpers/daemon.mjs" more-sessions $(daemon_flags) --root "$E2E_DIR" --mock-url "http://127.0.0.1:$MOCK_PORT/v1"
    # shellcheck disable=SC2046
    node "$helpers/scenarios.mjs" --seed "$E2E_DIR/seed.json" --src "$top" $(daemon_flags) ${only:+--only "$only"} || rc=$?
    [ "$keep" = 0 ] || TEARDOWN=0
    return "$rc"
}

cmd_status() {
    local serial token apk_id node_id installed
    ensure_state
    printf 'Checkout     %s (%s)\n' "$top" "$(source_id)"
    if [ -n "${ISOLATE_NONE:-}" ]; then printf 'Isolated run %s: none started yet (state %s)\n' "$RUN_ID" "$E2E_DIR"; return 0; fi
    [ -z "$ISOLATE" ] || printf 'Isolated run %s: state %s, AVD %s, web %s, mesh %s, mock %s, emulator %s\n' "$RUN_ID" "$E2E_DIR" "$AVD" "$WEB_PORT" "$MESH_PORT" "$MOCK_PORT" "${EMU_PORT:-unreserved}"
    apk_id=$(stamp_get apk id)
    node_id=$(stamp_get node id)
    printf 'APK built    %s\n' "${apk_id:-never}${apk_id:+ at $(stamp_get apk at)}"
    printf 'Node built   %s\n' "${node_id:-never}${node_id:+ at $(stamp_get node at)}"
    if [ -n "$apk_id" ] && [ -n "$node_id" ]; then
        if [ "$apk_id" = "$node_id" ]; then printf 'Same source  yes\n'; else printf 'Same source  NO: rebuild with up\n'; fi
    fi
    if node_running; then
        token=$(cat "$E2E_DIR/node/web-token" 2>/dev/null || true)
        printf 'Node         running, desktop UI http://127.0.0.1:%s/#token=%s\n' "$WEB_PORT" "$token"
        # shellcheck disable=SC2046
        printf 'Mesh         %s\n' "$(node "$helpers/daemon.mjs" status $(daemon_flags) 2>&1 || true)"
    else
        printf 'Node         stopped\n'
    fi
    if is_mock "$(listening_pid "$MOCK_PORT")"; then printf 'Mock model   running on %s\n' "$MOCK_PORT"; else printf 'Mock model   stopped\n'; fi
    if have adb || [ -x "$sdk/platform-tools/adb" ]; then
        PATH="$sdk/platform-tools:$PATH"
        if serial=$(emulator_serial 2>/dev/null); then
            installed=$(adb -s "$serial" shell dumpsys package "$APP_ID" 2>/dev/null | sed -n 's/.*versionName=//p' | head -n1 | tr -d '\r' || true)
            printf 'Emulator     %s running as %s, app %s\n' "$AVD" "$serial" "${installed:-not installed}"
            if [ -n "$(stamp_get apk sha256)" ]; then
                APK_SHA=$(stamp_get apk sha256)
                printf 'Installed    %s (APK digest %s; read-only check)\n' "$(ANDROID_SERIAL=$serial apk_state)" "$APK_SHA"
            fi
        else
            printf 'Emulator     %s not running\n' "$AVD"
        fi
    fi
}

cmd_down() {
    node_stop
    mock_stop
    if [ "${1:-}" = --emulator ]; then
        use_env
        emulator_stop
        isolate_release
    fi
    if [ -n "$ISOLATE" ] && [ "${1:-}" = --emulator ]; then say "stopped; this isolated run's AVD, node data and scoped keychain item are released."
    else say "stopped. The mesh, chat and session are kept in $E2E_DIR/node; up --fresh starts over."; fi
}

usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; }

# One run at a time: every command that touches $E2E_DIR state or the emulator takes this lock, because two
# runs wipe each other's seed.json (pb-20261107-24) and the e2e is load-sensitive anyway. mkdir(2) is atomic and
# portable (macOS has no flock). Interactive runs fail fast; from the pre-push gate (a git hook) or with
# PATCHBAY_E2E_LOCK_WAIT=<seconds> the run queues, naming the holder once and then every 60s, and dies at the deadline.
# A lock whose pid is dead is stale: it is renamed away (one contender wins the rename) before the retry.
E2E_LOCK=$E2E_DIR/lock
# Create a directory as a lock: succeeds only for the caller whose mkdir(2) made it. Not mkdir(1): uutils mkdir
# 0.10.0 (/usr/bin/mkdir on Ubuntu 26.04, the GitHub runner image) reports success to a racer that lost to another
# mkdir of the same path (fixed in uutils 0.11.0), so two runs held the alloc lock at once and reserved the same
# ports in CI. perl's mkdir is the system call itself, and perl is already required.
mkdir_excl() { perl -e 'mkdir(shift) or exit 1' "$1"; } # script-level so the EXIT trap can still see it
take_lock() {
    local holder lock=$E2E_LOCK wait=${PATCHBAY_E2E_LOCK_WAIT:-${from_hook:+1800}} deadline next=0 stale
    wait=${wait:-0}
    [[ $wait =~ ^[0-9]+$ ]] || die "PATCHBAY_E2E_LOCK_WAIT must be whole seconds, got: $wait"
    deadline=$((SECONDS + wait))
    mkdir -p "$E2E_DIR"
    until mkdir_excl "$lock" 2>/dev/null; do
        holder=$(cat "$lock/pid" 2>/dev/null || true)
        if [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; then
            stale=$lock.stale.$$
            if mv "$lock" "$stale" 2>/dev/null; then
                # shortcut: if a live run re-took the lock between our read and the rename we put it back; a third mkdir in that gap wins, upgrade to flock if this bites
                if [ "$(cat "$stale/pid" 2>/dev/null || true)" = "$holder" ]; then rm -rf "$stale"; else mv "$stale" "$lock" 2>/dev/null || rm -rf "$stale"; fi
            fi
            continue
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            die "another android-e2e run holds $lock (pid ${holder:-unknown}, $(cat "$lock/cmd" 2>/dev/null || echo '?'))$([ "$wait" -gt 0 ] && echo "; waited ${wait}s"); two runs wipe each other's seed. Wait for it to finish, or stop it (kill ${holder:-<pid>}), then retry."
        fi
        if [ "$SECONDS" -ge "$next" ]; then
            say "waiting for the android-e2e run holding $lock (pid ${holder:-unknown}, $(cat "$lock/cmd" 2>/dev/null || echo '?')); up to $((deadline - SECONDS))s left"
            next=$((SECONDS + 60))
        fi
        sleep 1
    done
    printf '%s\n' "$$" >"$lock/pid"
    printf '%s\n' "$cmd $* (from $top)" >"$lock/cmd"
    trap 'rm -rf "$E2E_LOCK"' EXIT
}

# ---- isolated runs (PATCHBAY_E2E_ISOLATE=1) ----

# The ports other isolated runs have reserved, one per line.
# Each run mirrors its ports file into $E2E_ROOT/reserved/<id>, so a run with a custom PATCHBAY_E2E_DIR is seen too.
reserved_ports() { cat "$E2E_ROOT"/reserved/* 2>/dev/null | sed -n 's/^[a-z]*=//p'; }
port_taken() { # port: reserved by another run, or listening now
    grep -qx "$1" < <(reserved_ports) || [ -n "$(listening_pid "$1")" ]
}
pick_port() { # loopback port the OS says is free, not reserved, not a well-known Patchbay port
    local p
    while :; do
        p=$(perl -MIO::Socket::INET -e 'print IO::Socket::INET->new(Listen => 1, LocalAddr => "127.0.0.1", LocalPort => 0)->sockport') || die "no free port"
        case "$p" in 4420 | 8765 | 41890 | 55[5-9][0-9] | 56[0-8][0-9]) continue ;; esac
        port_taken "$p" || { printf '%s\n' "$p"; return; }
    done
}
pick_emu_port() { # even console port; the emulator also takes +1 for adb
    local p
    for ((p = 5554; p <= 5680; p += 2)); do
        port_taken "$p" || port_taken $((p + 1)) || { printf '%s\n' "$p"; return; }
    done
    die "no free emulator console port in 5554-5680"
}

# Mirror a ports file into the registry. Atomically (copy to a dot file, which reserved_ports' glob skips, then
# rename): cp truncates the entry in place, and a run reserving at that moment read it empty and took the same
# emulator console port (the only port picked deterministically, so the one that collided in CI).
register_ports() { # ports file
    local t=$E2E_ROOT/reserved/.$RUN_ID.$$
    cp "$1" "$t" && mv -f "$t" "$E2E_ROOT/reserved/$RUN_ID"
}

# Reserve this run's ports once (under a short global lock so two runs never pick the same one), then reload them
# on every later command, so status and down address the same run. An explicit PATCHBAY_E2E_*_PORT wins.
isolate_init() { # command
    local f=$E2E_DIR/ports lk=$E2E_ROOT/alloc.lock i=0 holder w m mp e wait=${PATCHBAY_E2E_ALLOC_WAIT:-60} p
    mkdir -p "$E2E_ROOT/reserved"
    if [ -s "$E2E_DIR/identity" ] && [ "$(sed -n 's/^checkout=//p' "$E2E_DIR/identity")" != "$top" ]; then
        die "state $E2E_DIR belongs to $(sed -n 's/^checkout=//p' "$E2E_DIR/identity"), not $top; refusing to share it"
    fi
    if [ ! -s "$f" ]; then
        # Nothing reserved yet: these commands must not reserve, and must not fall back to the shared ports.
        case "$1" in status | logs | down) ISOLATE_NONE=1; return 0 ;; esac
        mkdir -p "$E2E_DIR"
        # The lock records its owner; one whose owner is gone (killed or died while picking) is taken over.
        until mkdir_excl "$lk" 2>/dev/null; do
            holder=$(cat "$lk/pid" 2>/dev/null || true)
            # A lock whose pid file is still empty may belong to a run that just took it and has not
            # written its pid yet, so reap it only once it is old: the wait counter cannot say that,
            # it counts every wait of this process, and after a long wait it would delete a fresh
            # owner's lock and let two runs reserve ports at once (seen as duplicate ports in CI).
            # -1 once the lock is gone (its owner released it since mkdir failed): retry at once. Read as an age, a
            # missing lock looked decades old and was "reaped", deleting a lock another run had just taken.
            age=$(perl -e 'my @s = stat($ARGV[0]); print @s ? time - $s[9] : -1' "$lk" 2>/dev/null || echo 0)
            [ "$age" -ge 0 ] || continue
            if { [ -n "$holder" ] && ! kill -0 "$holder" 2>/dev/null; } || { [ -z "$holder" ] && [ "$age" -ge 10 ]; }; then
                # Only one reaper at a time (a second mkdir lock), and the owner is read again under it: a lock that a live
                # run took in the meantime is left alone. Renaming it away and back, as take_lock does, leaves a gap in which
                # a third run takes the lock and the live run's lock is lost.
                if mkdir_excl "$lk.reap" 2>/dev/null; then
                    printf '%s\n' "$$" >"$lk.reap/pid"
                    w=$(cat "$lk/pid" 2>/dev/null || true)
                    # An empty owner is checked for age again: the old lock may have gone and a fresh one, not yet
                    # stamped with its pid, taken its place.
                    if [ -z "$holder" ]; then
                        age=$(perl -e 'my @s = stat($ARGV[0]); print @s ? time - $s[9] : -1' "$lk" 2>/dev/null || echo 0)
                        [ "$age" -ge 10 ] || w=-
                    fi
                    if [ "$w" = "$holder" ]; then rm -rf "$lk"; fi
                    rm -rf "$lk.reap"
                else
                    # a reaper killed mid-way leaves its lock behind: clear it once its owner is gone
                    w=$(cat "$lk.reap/pid" 2>/dev/null || true)
                    if [ -n "$w" ] && ! kill -0 "$w" 2>/dev/null; then rm -rf "$lk.reap"; fi
                    reap_waits=$((${reap_waits:-0} + 1))
                    [ "$reap_waits" -lt 300 ] || die "cannot clear $lk.reap (a run reaping the stale lock is stuck)"
                    sleep 0.2
                fi
                continue
            fi
            i=$((i + 1))
            [ "$i" -lt "$wait" ] || die "cannot take $lk (held by pid ${holder:-unknown}, another run reserving ports)"
            sleep 1
        done
        printf '%s\n' "$$" >"$lk/pid"
        # Another command for this checkout (build + up) may have reserved while we waited for the lock: keep its ports.
        if [ ! -s "$f" ]; then
            w=$(pick_port); printf 'web=%s\n' "$w" >"$f.new"
            m=$(pick_port); while [ "$m" = "$w" ]; do m=$(pick_port); done
            mp=$(pick_port); while [ "$mp" = "$w" ] || [ "$mp" = "$m" ]; do mp=$(pick_port); done
            e=$(pick_emu_port)
            printf 'mesh=%s\nmock=%s\nemu=%s\n' "$m" "$mp" "$e" >>"$f.new"
            register_ports "$f.new"
            mv "$f.new" "$f"
        fi
        rm -rf "$lk"
    fi
    register_ports "$f"
    printf 'checkout=%s\navd=%s\nid=%s\n' "$top" "$AVD" "$RUN_ID" >"$E2E_DIR/identity"
    [ -n "${PATCHBAY_E2E_WEB_PORT:-}" ] || WEB_PORT=$(sed -n 's/^web=//p' "$f")
    [ -n "${PATCHBAY_E2E_MESH_PORT:-}" ] || MESH_PORT=$(sed -n 's/^mesh=//p' "$f")
    [ -n "${PATCHBAY_E2E_MOCK_PORT:-}" ] || [ -s "$E2E_DIR/mock.port" ] || MOCK_PORT=$(sed -n 's/^mock=//p' "$f")
    EMU_PORT=$(sed -n 's/^emu=//p' "$f")
    # The ports the live app and the scratch rig own (4420, 8765, 41890) are never this run's, even when asked for.
    for p in "$WEB_PORT" "$MESH_PORT" "$MOCK_PORT"; do
        case "$p" in 4420 | 8765 | 41890) die "isolated runs never use port $p (the live app's); choose another PATCHBAY_E2E_*_PORT" ;; esac
    done
}

# The per-run AVD, made on demand; the marker says it is ours to delete.
isolate_avd() {
    [ -n "$ISOLATE" ] || return 0
    [ -d "$avd_home/$AVD.avd" ] && return 0
    # Marker first: an interrupted creation leaves a half AVD that teardown then deletes (release checks the marker).
    : >"$E2E_DIR/avd.owned"
    setup_avd
}

# Full teardown of an isolated run, after its processes are stopped: only what it owns.
isolate_release() {
    [ -n "$ISOLATE" ] || return 0
    if [ -f "$E2E_DIR/avd.owned" ]; then
        if [ -d "$avd_home/$AVD.avd" ]; then
            avdmanager delete avd --name "$AVD" >/dev/null 2>&1 || rm -rf "$avd_home/$AVD.avd" "$avd_home/$AVD.ini"
        fi
        if [ -d "$avd_home/$AVD.avd" ]; then warn "could not delete AVD $AVD"; else rm -f "$E2E_DIR/avd.owned"; fi
    fi
    # The node's keychain items are scoped to its data dir (mesh::keys); without them that dir is unusable, so both go.
    if [ "$os" = mac ] && [ -d "$E2E_DIR/node" ]; then
        python3 -c 'import sys;sys.path.insert(0,sys.argv[1]);import scratch_rig as r;print("keychain released:",r.delete_scoped_keychain(r.scope_tag(sys.argv[2])))' "$top/scripts" "$E2E_DIR/node" ||
            warn "could not release the scoped keychain item for $E2E_DIR/node"
    fi
    rm -rf "$E2E_DIR/node" "$E2E_DIR/ports" "$E2E_DIR/mock.port" "$E2E_DIR/identity" "$E2E_ROOT/reserved/$RUN_ID"
}

# Sourced (scripts/android-e2e-teardown.selftest.sh), not run: stop after the function definitions.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi
cmd=${1:-help}
[ $# -gt 0 ] && shift

[ -z "$ISOLATE" ] || case "$cmd" in doctor | help | -h | --help) ;; *) isolate_init "$cmd" ;; esac
if [ -n "${ISOLATE_NONE:-}" ]; then case "$cmd" in down | logs) say "no isolated run for $top yet; nothing to do"; exit 0 ;; esac; fi
case "$cmd" in doctor | status | logs | help | -h | --help) ;; *) take_lock "$@" ;; esac
case "$cmd" in
    doctor) cmd_doctor ;;
    setup) cmd_setup "$@" ;;
    build) cmd_build "$@" ;;
    emulator) cmd_emulator "$@" ;;
    node) cmd_node "$@" ;;
    install) cmd_install "$@" ;;
    join) cmd_join ;;
    verify) cmd_verify ;;
    shot) cmd_shot ;;
    logs) cmd_logs ;;
    up) cmd_up "$@" ;;
    test) cmd_test "$@" ;;
    status) cmd_status ;;
    down) cmd_down "$@" ;;
    help | -h | --help) usage ;;
    *) usage >&2; exit 2 ;;
esac
