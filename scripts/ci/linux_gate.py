#!/usr/bin/env python3
"""Run CI's `linux` job (.github/workflows/checks.yml) in a Linux container on this Mac.

    linux_gate.py --repo <path> [--dry-run] [--colima-profile patchbay-ci]

Called by the local pre-push gate; the caller decides whether the diff needs it (src-tauri/,
crates/, Cargo.lock, checks.yml). Every `run:` step of the repo's `linux` job executes in the
container, in order, so the steps cannot drift from CI; the apt packages come from the repo's
scripts/ci/deps-ubuntu.sh. An empty list of steps parsed from checks.yml is a FAIL, not a pass.
The repo is mounted read-only. Cargo registry and target live in named volumes (warm runs are
incremental). One of the shared cargo-slot build slots is held for the run, and so is one machine-wide
build-lease (weight 6, label `patchbay:<worktree>:gate`) around the docker run only, so `build-lease.sh status`
counts gates (pb-20261205-24). The order is: gate lock, then lease, then docker (gates serialize on the lock anyway, so
a gate queued for the lease blocks nothing that could have run). The lease wait is bounded by
PATCHBAY_GATE_LEASE_TIMEOUT (default 1800 s). A lease wait that times out (build-lease exit 75) FAILs loudly; a missing
build-lease.sh (CI, other machines) is said on stderr and the gate runs unleased: the build-lease is optional machine
tooling, not a project requirement. PATCHBAY_BUILD_LEASE naming a path that is missing or not executable, or a
PATCHBAY_GATE_LEASE_TIMEOUT that is not a number of seconds >= 0, FAILs before anything starts. Docker is addressed
through DOCKER_CONTEXT (default colima-<profile>). The colima profile is started when stopped and
never stopped.

Isolation (pb-20261130-12): all worktrees share one cargo target volume, and cargo decides freshness by
mtime, so an old-mtime tree could be handed another worktree's compiled workspace crates (a false PASS or a
spurious FAIL). Hence, for every run: (1) the tree is copied into /work WITHOUT its mtimes, so every
workspace input (.rs and non-.rs: include_str!, build.rs inputs, Cargo.toml) is newer than any artifact and
the workspace crates always rebuild from this tree; registry dependencies stay shared and warm. (2) The
copy and the whole cargo phase (build and test run) happen under one exclusive lock on the shared target,
so a second gate waits (bounded; it names the holder, and fails on timeout) instead of rebuilding binaries under a running one; the copy is
stamped after the lock is taken, so it is newer than anything the previous holder built.
The first and last stdout lines carry the tested tree: `linux: testing tree <sha> clean|dirty (<n> changed) content <digest>`
and the verdict line ends with the same label; the digest hashes every copied file, so a tree edited mid-run
(even an already-dirty file) FAILs. A killed gate (SIGTERM, SIGHUP, Ctrl-C) removes its container so the released lock never covers a live build.

Disk: after every run (PASS or FAIL), still under the lock, sweep_target() prunes the shared target the way
rust-cache prunes CI's, and `fstrim -a` in the colima VM returns the freed blocks to the Mac. Neither changes the
verdict.

The last stdout line is `linux: PASS <secs>s tree <sha> clean|dirty ... content <digest>` (exit 0), `linux: FAIL ...` (exit 1) or
`linux: NOT RUN (<reason>) <secs>s ...` (exit 0, docker/colima unavailable). A NOT RUN log is NOT
merge evidence for a Rust diff.
"""
import argparse
import fcntl
import hashlib
import os
import re
import shlex
import shutil
import math
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

WORKFLOW = ".github/workflows/checks.yml"
DEPS = "scripts/ci/deps-ubuntu.sh"
DOCKERFILE = Path(__file__).resolve().parent / "linux-gate.Dockerfile"
IMAGE = "patchbay-linux-gate"
VOLUMES = ("patchbay-linux-cargo", "patchbay-linux-target")


def apt_packages(text):
    m = re.search(r"^packages=\(\n(.*?)^\)", text, re.S | re.M)
    return m.group(1).split() if m else []


def linux_steps(text):
    """[(working-directory, script)] for each `run:` step of the `linux` job. No YAML library needed.
    Empty when the job is missing or has no `cargo test` (parsing broke)."""
    m = re.search(r"^  linux:\n(.*?)(?=^  \S|\Z)", text, re.S | re.M)
    steps, wd, lines, i = [], ".", (m.group(1).splitlines() if m else []), 0
    while i < len(lines):
        line = lines[i]
        if re.match(r"\s{6}-\s", line):
            wd = "."
        if w := re.search(r"working-directory:\s*(\S+)", line):
            wd = w.group(1)
        if r := re.match(r"(\s*)(?:- )?run:\s*(.*)$", line):
            if r.group(2) in ("|", ">", "|-"):
                ind = len(r.group(1)) + 2
                body = []
                while i + 1 < len(lines) and (not lines[i + 1].strip() or len(lines[i + 1]) - len(lines[i + 1].lstrip()) >= ind):
                    i += 1
                    body.append(lines[i][ind:])
                steps.append((wd, "\n".join(body)))
            else:
                steps.append((wd, r.group(2)))
        i += 1
    return steps if any("cargo test" in b for _, b in steps) else []


def script_for(steps):
    out = ["set -euo pipefail"]
    for n, (wd, body) in enumerate(steps, 1):
        out.append("echo " + shlex.quote(f"--- step {n}: {wd}: {body.splitlines()[0][:70]}"))
        out.append(f"(cd /work/{wd}\n{body}\n)")
    return "\n".join(out)


TREE = ""  # "tree <sha12> clean|dirty (<n> changed) content <digest12>" of the run in progress, appended to the verdict line


def tree_files(repo):
    """The files the gate copies (and so compiles): tracked plus untracked-not-ignored, NUL-separated. The list
    comes from the host: a worktree's /src/.git points at a host path the container lacks."""
    r = sh("git", "-C", str(repo), "ls-files", "-co", "--exclude-standard", "-z")
    if r.returncode:
        raise RuntimeError(f"git ls-files failed: {r.stderr.strip()[-200:]}")
    return r.stdout


def tree_state(repo, files):
    """(sha, n changed paths, content digest): HEAD, dirtiness, and a hash of every copied file's bytes, so an
    edit to an already-dirty file, or a swap between two dirty files, changes it."""
    sha = sh("git", "-C", str(repo), "rev-parse", "HEAD").stdout.strip()
    dirty = sh("git", "-C", str(repo), "status", "--porcelain=v1", "-uall").stdout
    h = hashlib.sha256()
    for rel in sorted(p for p in files.split("\0") if p):
        p = repo / rel
        h.update(rel.encode() + b"\0")
        try:
            h.update(os.readlink(p).encode() if p.is_symlink() else p.read_bytes())
        except OSError:
            h.update(b"<missing>")
    return sha, len([l for l in dirty.splitlines() if l.strip()]), h.hexdigest()


def tree_label(sha, n, digest=""):
    return f"tree {sha[:12] or 'unknown'} {'dirty (' + str(n) + ' changed)' if n else 'clean'}" + (f" content {digest[:12]}" if digest else "")


def sh(*a, **kw):
    return subprocess.run(a, capture_output=True, text=True, **kw)


def verdict(word, t0, why=""):
    print(f"linux: {word}{' (' + why + ')' if why else ''} {time.time() - t0:.0f}s{' ' + TREE if TREE else ''}", flush=True)
    return 1 if word == "FAIL" else 0


LEASE_WEIGHT = 6
LEASE_TIMEOUT_EXIT = 75  # build-lease's exit code when it gave up waiting for capacity
# Runs the command after recording that the lease was granted: an exit 75 with no record is the lease timing
# out, not the container's own exit code.
_GRANTED = "import os,sys;open(sys.argv[1],'w').close();os.execvp(sys.argv[2],sys.argv[2:])"


def lease_tool():
    """Path of build-lease.sh, or None when this machine has none. PATCHBAY_BUILD_LEASE overrides it (an
    empty value turns the lease off)."""
    given = os.environ.get("PATCHBAY_BUILD_LEASE")
    if given is not None:
        return given or None
    p = Path.home() / ".local" / "bin" / "build-lease.sh"
    return str(p) if p.is_file() and os.access(p, os.X_OK) else None


def lease_timeout():
    """Seconds the gate waits for lease capacity (PATCHBAY_GATE_LEASE_TIMEOUT, default 1800, like the target lock)."""
    return int(float(os.environ.get("PATCHBAY_GATE_LEASE_TIMEOUT") or 1800))


def lease_config_error():
    """Why the lease settings cannot be used, as a verdict reason, or None. Checked once, before anything starts, so a
    bad value is a FAIL line and never a traceback halfway through a run."""
    raw = os.environ.get("PATCHBAY_GATE_LEASE_TIMEOUT")
    if raw:
        try:
            seconds = float(raw)
        except ValueError:
            seconds = None
        if seconds is None or not math.isfinite(seconds) or seconds < 0:
            return "PATCHBAY_GATE_LEASE_TIMEOUT is not a number of seconds >= 0; nothing ran"
    given = os.environ.get("PATCHBAY_BUILD_LEASE")
    if given and not (os.path.isfile(given) and os.access(given, os.X_OK)):  # empty = off; unset falls back to the default
        return "build-lease not runnable; nothing ran"
    return None


def lease_argv(tool, repo, flag, cmd):
    """`cmd` under one build-lease. `flag` is created once the lease is granted and the command starts."""
    label = f"patchbay:{Path(repo).name}:gate"
    return [tool, "run", "--weight", str(LEASE_WEIGHT), "--label", label, "--timeout", str(lease_timeout()), "--",
            sys.executable, "-c", _GRANTED, flag, *cmd]


STOP_SIGNALS = (signal.SIGTERM, signal.SIGHUP, signal.SIGINT)
_CHILDREN = []  # the docker/lease child while it runs, so a signal can stop it
_LEASE_DIRS = []  # temp dirs holding the lease "granted" flag


def stop_child(p, in_handler=False):
    """Stop a child started by run_child and everything it started (build-lease.sh may still be queued).
    In a signal handler the interrupted frame may be inside Popen.wait() holding its non-reentrant lock, so
    there the child is reaped with os.waitpid directly and never through p.wait()."""
    try:
        os.killpg(p.pid, signal.SIGTERM)
    except (ProcessLookupError, PermissionError):
        return
    deadline = time.time() + 10
    while time.time() < deadline:
        if in_handler:
            try:
                if os.waitpid(p.pid, os.WNOHANG)[0]:
                    break
            except ChildProcessError:
                break
            time.sleep(0.05)
        else:
            try:
                p.wait(0.2)
                break
            except subprocess.TimeoutExpired:
                pass
    try:  # whatever still holds the group (the leader may be gone while a member ignores TERM)
        os.killpg(p.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass
    if not in_handler:
        p.wait()


def kill_children(in_handler=False):
    for p in list(_CHILDREN):
        stop_child(p, in_handler)
    for d in list(_LEASE_DIRS):
        shutil.rmtree(d, ignore_errors=True)


def run_child(argv, env, input_text):
    """Run argv with input_text on stdin in its own process group, so a SIGTERM to the gate (or Ctrl-C) can stop a
    lease that is still waiting as well as a running container. Returns the exit code."""
    # The stop signals wait until the child is in _CHILDREN: delivered between Popen and the append, the handler would
    # find nothing to stop and a queued lease would outlive the gate. A blocked signal is delivered on unmask.
    old_mask = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
    try:
        p = subprocess.Popen(argv, env=env, stdin=subprocess.PIPE, text=True, start_new_session=True)
        _CHILDREN.append(p)
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
    try:
        p.communicate(input_text)
    except BaseException:
        stop_child(p)
        raise
    finally:
        _CHILDREN.remove(p)
    return p.returncode


def lease_timed_out(tool, rc, flag):
    return tool is not None and rc == LEASE_TIMEOUT_EXIT and not os.path.exists(flag)


def ensure_docker(profile):
    """Returns an env for docker, or a reason string."""
    if not shutil.which("docker"):
        return "docker not installed"
    if not shutil.which("colima"):
        return "colima not installed"
    env = {**os.environ}
    env.setdefault("DOCKER_CONTEXT", f"colima-{profile}")
    if sh("docker", "info", env=env).returncode == 0:
        return env
    print(f"linux: starting colima profile {profile}", flush=True)
    r = sh("colima", "start", "-p", profile, "--cpu", os.environ.get("PATCHBAY_CI_COLIMA_CPU", "6"),
           "--memory", os.environ.get("PATCHBAY_CI_COLIMA_MEMORY", "10"), "--runtime", "docker")
    if r.returncode or sh("docker", "info", env=env).returncode:
        return f"colima start -p {profile} failed: {(r.stderr or r.stdout).strip()[-200:]}"
    return env


def take_slot():
    """Hold one cargo-slot lock (the same files cargo-slot uses) so the pool still bounds builds."""
    root = Path(os.environ.get("CARGO_SLOT_ROOT") or Path.home() / ".cache" / "cargo-slots")
    n = int(os.environ.get("CARGO_SLOT_COUNT") or 3)
    fhs = []
    for i in range(1, n + 1):
        d = root / f"slot-{i}"
        d.mkdir(parents=True, exist_ok=True)
        fhs.append(open(d / ".cargo-slot.lock", "a+"))
    while True:
        for fh in fhs:
            try:
                fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
                return fh
            except OSError:
                pass
        time.sleep(2)


def take_target_lock(repo):
    """Exclusive lock on the shared cargo target for a whole gate run (copy + build + test). A second gate
    waits, saying who holds it, and fails after PATCHBAY_GATE_LOCK_TIMEOUT seconds (default 1800)."""
    d = Path(os.environ.get("PATCHBAY_GATE_LOCK_DIR") or Path.home() / ".cache" / "patchbay-linux-gate")
    d.mkdir(parents=True, exist_ok=True)
    limit = float(os.environ.get("PATCHBAY_GATE_LOCK_TIMEOUT") or 1800)
    fh = open(d / "target.lock", "a+")
    t, told = time.time(), False
    while True:
        try:
            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
            break
        except OSError:
            fh.seek(0)
            holder = fh.read().strip() or "unknown holder"
            if time.time() - t > limit:
                raise TimeoutError(f"waited {limit:.0f}s for the shared cargo target held by {holder}")
            if not told:
                print(f"linux: another gate holds the shared cargo target ({holder}); waiting up to {limit:.0f}s", flush=True)
                told = True
            time.sleep(min(2, max(0.05, limit / 20)))
    if told:
        print(f"linux: got the shared cargo target after {time.time() - t:.0f}s", flush=True)
    fh.seek(0)
    fh.truncate()
    fh.write(f"pid {os.getpid()}, worktree {repo}")
    fh.flush()
    return fh


SWEEP_KEEP_DAYS = 7
STAMP = ".gate-stamp"  # touched in the shared target by each run before cargo starts


def _dirs(d):
    try:
        return [p for p in d.iterdir() if p.is_dir() and not p.is_symlink()]
    except OSError:
        return []


def _newest(d, attr):
    try:
        return max((getattr(p.stat(), attr) for p in d.iterdir()), default=0)
    except OSError:
        return 0


def _bytes(d):
    return sum(os.lstat(os.path.join(r, f)).st_blocks * 512 for r, _, fs in os.walk(d) for f in fs)


def path_packages(repo, files):
    """Package names of every Cargo.toml in the copied tree (workspace and vendored path crates): the crates every
    run rebuilds, because the copy gives them fresh mtimes."""
    names = set()
    for rel in (p for p in files.split("\0") if p.endswith("Cargo.toml")):
        try:
            m = re.search(r'^\[package\][^\[]*?^name\s*=\s*"([^"]+)"', (repo / rel).read_text(), re.M | re.S)
        except OSError:
            continue
        if m:
            names.add(m.group(1))
    return names


def sweep_target(root, path_pkgs, now=None):
    """Prune the shared cargo target after a run, as Swatinem/rust-cache prunes CI's before saving it. Every run
    rebuilds the path crates (fresh mtimes), and a different dependency graph gives them new unit hashes, so
    without this each graph leaves ~5 GiB of units no later run reuses. Call it under the target lock.
    A path crate keeps only the units (build/<pkg>/<unit>) and incremental dirs (incremental/<crate>-<hash>) this
    run wrote: the others are never reused, since every run rebuilds path crates. Registry dependencies are shared
    across worktrees, so their units go only once no run has read their fingerprint for SWEEP_KEEP_DAYS (relatime
    keeps atime within a day). Returns (dirs removed, bytes freed). Raises OSError when the run's stamp is missing."""
    root = Path(root)
    stamp = (root / STAMP).stat().st_mtime
    cutoff = (now or time.time()) - SWEEP_KEEP_DAYS * 86400
    drop = []
    for prof in _dirs(root):
        for pkg in _dirs(prof / "build"):
            units = _dirs(pkg)
            written = [u for u in units if _newest(u / "fingerprint", "st_mtime") > stamp]
            drop += [u for u in units if u not in written] if written and pkg.name in path_pkgs else \
                [u for u in units if u not in written and _newest(u / "fingerprint", "st_atime") < cutoff]
        crates = {}
        for d in _dirs(prof / "incremental"):
            crates.setdefault(d.name.rsplit("-", 1)[0], []).append(d)
        for group in crates.values():
            used = {d: max(_newest(d, "st_mtime"), d.stat().st_mtime) for d in group}
            if any(t > stamp for t in used.values()):
                drop += [d for d, t in used.items() if t <= stamp]
            else:
                drop += [d for d, t in used.items() if t < cutoff]
    freed = 0
    for d in drop:
        freed += _bytes(d)
        shutil.rmtree(d, ignore_errors=True)
    return len(drop), freed


def sweep_and_trim(env, image, profile, path_pkgs):
    """After a run, still under the target lock: sweep the shared target in a container, then fstrim the colima VM
    so the freed blocks leave the Mac's disk too (the VM's disk file only grows without TRIM). Never changes the
    verdict; prints one line each."""
    code = ("import sys; sys.path.insert(0, '/gate'); import linux_gate as g\n"
            f"n, b = g.sweep_target('/cache/target', {sorted(path_pkgs)!r})\n"
            "print(f'linux: swept shared target: {n} stale dirs, {b / 2**30:.1f} GiB', flush=True)")
    r = sh("docker", "run", "--rm", "-v", f"{VOLUMES[1]}:/cache/target", "-v", f"{Path(__file__).resolve().parent}:/gate:ro",
           image, "python3", "-c", code, env=env)
    print(r.stdout.strip() if r.returncode == 0 else f"linux: sweep skipped: {(r.stderr or r.stdout).strip()[-200:]}", flush=True)
    r = sh("colima", "ssh", "-p", profile, "--", "sudo", "fstrim", "-av")
    print(f"linux: fstrim: {r.stdout.strip().replace(chr(10), '; ')}" if r.returncode == 0
          else f"linux: fstrim skipped: {(r.stderr or r.stdout).strip()[-200:]}", flush=True)


def main():
    t0 = time.time()
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--repo", required=True)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--cmd", help="test harness: run this shell snippet in the mounted tree instead of the workflow steps")
    ap.add_argument("--colima-profile", default="patchbay-ci")
    args = ap.parse_args()
    repo = Path(args.repo).resolve()
    bad = lease_config_error()
    if bad:
        return verdict("FAIL", t0, bad)
    global TREE
    try:
        files = tree_files(repo)
    except RuntimeError as e:
        return verdict("FAIL", t0, str(e))
    state = tree_state(repo, files)
    TREE = tree_label(*state)
    print(f"linux: testing {TREE}", flush=True)
    try:
        steps = [(".", args.cmd)] if args.cmd else linux_steps((repo / WORKFLOW).read_text())
        pkgs = apt_packages((repo / DEPS).read_text())
    except OSError as e:
        return verdict("FAIL", t0, f"cannot read {e.filename}")
    if not steps or not pkgs:
        return verdict("FAIL", t0, f"parsed no cargo test steps or apt packages from {WORKFLOW}/{DEPS}")
    script = script_for(steps)
    if args.dry_run:
        print(f"packages: {' '.join(pkgs)}\n{script}")
        return verdict("PASS", t0, "dry run")
    env = ensure_docker(args.colima_profile)
    if isinstance(env, str):
        return verdict("NOT RUN", t0, env)
    # Tagged by Dockerfile hash (plus the package list it is built with): rebuilt only when either changes.
    tag = hashlib.sha256((" ".join(pkgs) + DOCKERFILE.read_text()).encode()).hexdigest()[:10]
    image = f"{IMAGE}:{tag}"
    if sh("docker", "image", "inspect", image, env=env).returncode:
        print(f"linux: building {image} (cold: apt, git PPA, rust)", flush=True)
        r = subprocess.run(["docker", "build", "-t", image, "-f", str(DOCKERFILE), "--build-arg",
                            f"APT_PACKAGES={' '.join(pkgs)}", str(DOCKERFILE.parent)], env=env)
        if r.returncode:
            return verdict("FAIL", t0, "image build failed")
    try:
        target_lock = take_target_lock(repo)
    except TimeoutError as e:
        return verdict("FAIL", t0, str(e))
    slot = take_slot()
    # /work is container-local (not a volume), so every run starts from an empty tree: no stale files.
    # The repo is mounted read-only and rsynced into /work, so the checks cannot touch it. No -t: the copy
    # gets "now" as its mtime, newer than every artifact in the shared target, so the workspace rebuilds.
    inner = (f"touch /cache/target/{STAMP} && mkdir -p /work && t=$(date +%s%N) && rsync -rlpgoD --from0 --files-from=- /src/ /work/ && "
             'echo "linux: copied tree in $(( ($(date +%s%N) - t) / 1000000 )) ms" && exec bash -c ' + shlex.quote(script))
    name = f"patchbay-linux-gate-{os.getpid()}"

    def kill_container(*_):  # a killed gate must not leave its container building under a released lock
        kill_children(in_handler=True)  # first: a lease still queued would otherwise start the container after we are gone
        subprocess.run(["docker", "rm", "-f", name], env=env, capture_output=True)
        os._exit(143)

    # SIGINT too: the child has its own session now, so Ctrl-C no longer reaches docker by itself.
    for sig in STOP_SIGNALS:
        signal.signal(sig, kill_container)
    docker_run = ["docker", "run", "--rm", "-i", "--name", name, "-v", f"{repo}:/src:ro", "-v", f"{VOLUMES[0]}:/cache/cargo",
                  "-v", f"{VOLUMES[1]}:/cache/target", "-e", "CARGO_TARGET_DIR=/cache/target",
                  "-e", f"CARGO_BUILD_JOBS={os.environ.get('CARGO_BUILD_JOBS', '6')}", "-e", "CARGO_TERM_COLOR=never",
                  "-e", "GITHUB_ACTIONS=true", image, "bash", "-c", inner]
    tool = lease_tool()
    flag = None
    if tool is None:
        print("linux: build-lease.sh not found; running the docker step unleased", file=sys.stderr, flush=True)
    else:
        lease_dir = tempfile.mkdtemp(prefix="gate-lease-")
        _LEASE_DIRS.append(lease_dir)
        flag = os.path.join(lease_dir, "granted")
        print(f"linux: taking a build-lease (weight {LEASE_WEIGHT}, waits up to {lease_timeout()}s; the target lock stays held "
              "meanwhile, build-lease prints the holders if it must wait)", flush=True)
    not_runnable = False
    try:
        rc = run_child(lease_argv(tool, repo, flag, docker_run) if tool else docker_run, env, files)
        timed_out = lease_timed_out(tool, rc, flag)  # before the flag's directory goes
    except OSError:
        if tool is None:
            raise
        not_runnable = True  # the lease tool passed the early check but could not start (a bad interpreter line)
    finally:
        slot.close()
        kill_children()  # no child is left here; this removes the lease temp dirs on every path
    if not_runnable:
        target_lock.close()
        print(f"linux: {tool} could not be started; the gate did not run.", file=sys.stderr, flush=True)
        return verdict("FAIL", t0, "build-lease not runnable; nothing ran")
    if timed_out:
        target_lock.close()
        print("linux: build-lease timed out waiting for capacity (exit 75); the gate did not run. "
              "Run `build-lease.sh status` to see who holds it, then retry.", file=sys.stderr, flush=True)
        return verdict("FAIL", t0, "build-lease timed out; nothing ran")
    try:  # housekeeping: nothing in it may cost the verdict line
        sweep_and_trim(env, image, args.colima_profile, path_packages(repo, files))
    except Exception as e:
        print(f"linux: sweep skipped: {e}", flush=True)
    target_lock.close()
    if rc == 0 and tree_state(repo, tree_files(repo)) != state:
        return verdict("FAIL", t0, "the worktree changed during the run, so the result is not for one tree")
    return verdict("PASS" if rc == 0 else "FAIL", t0, "--cmd harness run, not the workflow" if args.cmd else "")


if __name__ == "__main__":
    sys.exit(main())
