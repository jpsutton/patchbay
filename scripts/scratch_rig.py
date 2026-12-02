#!/usr/bin/env python3
"""Run the scratch Patchbay (built with src-tauri/tauri.scratch.conf.json) beside the live app and
prove it cannot touch the live app's data. macOS only. Reads METADATA of the live data folder and
the unscoped keychain entries (names hashed, never a value); launches the scratch .app by full
path (never from /Applications); tears down everything the scratch identifier created.

  scratch_rig.py run <path/to/Patchbay Scratch.app> [--settle SECONDS] [--hold]   # exit 1 on any change

--hold keeps the scratch app running for live testing until it quits or the rig gets Ctrl-C /
SIGTERM / SIGHUP, then runs the same gates and teardown. Teardown kills the app's process group and
every process below it in the tree (agents and PTYs the app put in groups of their own), and the
rig fails if any survives. Its
stdout/stderr go to a private (0600) temp log that teardown deletes.

The scratch app gets its own Claude login: CLAUDE_CONFIG_DIR is set to ~/.claude-patchbay-scratch
(kept across runs, outside the teardown), so its Claude providers and Claude Code sessions never
read or rotate the live app's Claude tokens. The environment is an ALLOWLIST (scratch_env): only
PATH, HOME, USER, LOGNAME, SHELL, TMPDIR, TERM, LANG, LC_* and __CF_USER_TEXT_ENCODING pass, so an
agent launching the rig from the live app cannot pass its identity, API keys (GH_TOKEN, AWS_*,
OPENAI_API_KEY, BRAVE_API_KEY, ...), ssh-agent socket, NODE_OPTIONS or messaging address into
scratch. Gateway mode uses the same environment for every process it starts.

Known limit: scratch keeps the real HOME, so providers that resolve their login from HOME still use
the LIVE accounts: Grok (~/.grok), Antigravity/Gemini (~/.gemini), Codex and Cursor read and may
rotate live tokens, as does a Claude provider pointed at an explicit live config dir. The login
keychain is shared too (same macOS user), so this is cooperative isolation, not a sandbox.

Gateway mode (daemon path for Central mobile slice 5 / pb-20261130-04): starts patchbayd with a
scratch --data-dir (real HOME, no HOME override), mesh listen on loopback (not :41890), seeds a
mock-model Code session with a pending question, can script-approve a joining phone, holds until
interrupt, and removes every keychain item scoped to the rig's data dir.

  scratch_rig.py gateway --bin <patchbayd> [--hold] [--mesh-port N] [--web-port N] ...
  scratch_rig.py gateway-approve --ws-url ws://127.0.0.1:WEB/ws --token-file F --phone NAME
"""
import argparse, hashlib, json, os, pathlib, re, secrets, signal, socket, subprocess, sys, tempfile, time, unicodedata

HOME = pathlib.Path.home()
SCRATCH_CLAUDE = HOME / ".claude-patchbay-scratch"
ENV_ALLOW = {"PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "TERM", "LANG", "__CF_USER_TEXT_ENCODING"}
LIB = HOME / "Library"
LIVE_ID, SCRATCH_ID = "dev.patchbay.app", "dev.patchbay.scratch"
LIVE = LIB / "Application Support" / LIVE_ID
SCRATCH = LIB / "Application Support" / SCRATCH_ID
LSREGISTER = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
SCRATCH_ROOTS = ["Application Support", "Caches", "WebKit", "HTTPStorages", "Preferences", "Saved Application State", "Logs"]
SCRIPTS = pathlib.Path(__file__).resolve().parent
REPO = SCRIPTS.parent
MESH_DEFAULT_PORT = 41890
KEYRING_SERVICE = LIVE_ID
FORBIDDEN_MESH_PORT = MESH_DEFAULT_PORT


def sh(*a, check=False):
    return subprocess.run(a, capture_output=True, text=True, check=check).stdout


def sh_checked(*a):
    """Like sh(), but raise RuntimeError on non-zero exit (fail closed)."""
    r = subprocess.run(a, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(f"{' '.join(a)} exited {r.returncode}: {(r.stderr or r.stdout).strip()[:200]}")
    return r.stdout


def tree_meta(root):
    """name -> (size, mtime_ns) for every file under root; stat only, no reads."""
    out = {}
    for d, _, files in os.walk(root):
        for f in files:
            p = pathlib.Path(d, f)
            try:
                st = p.lstat()
            except OSError:
                continue
            out[str(p.relative_to(root))] = (st.st_size, st.st_mtime_ns)
    return out


def keychain_lines(service):
    """Hashed account names of generic-password items under `service`: attributes only, no values."""
    accts = []
    for rec in re.split(r"\nkeychain:", "\n" + sh("security", "dump-keychain")):
        if f'"svce"<blob>="{service}"' in rec:
            m = re.search(r'"acct"<blob>="([^"]*)"', rec)
            accts.append(m.group(1) if m else "")
    return accts


def keychain_accounts(service):
    """Raw account names (not redacted) under `service`; attributes only, no values.

    Raises RuntimeError if `security dump-keychain` fails (fail closed for cleanup proofs).
    """
    dump = sh_checked("security", "dump-keychain")
    accts = []
    for rec in re.split(r"\nkeychain:", "\n" + dump):
        if f'"svce"<blob>="{service}"' in rec:
            m = re.search(r'"acct"<blob>="([^"]*)"', rec)
            if m:
                accts.append(m.group(1))
    return accts


def redact(acct):
    base, _, scope = acct.partition("#")
    return hashlib.sha256(base.encode()).hexdigest()[:8] + (f"#{scope}" if scope else "")


def snapshot():
    kc = keychain_lines(LIVE_ID)
    unscoped = sorted(redact(a) for a in kc if "#" not in a)
    scoped = sorted(redact(a) for a in kc if "#" in a)
    return {"live_dir_exists": LIVE.is_dir(), "live_files": tree_meta(LIVE) if LIVE.is_dir() else {}, "keychain_unscoped": unscoped, "keychain_scoped": scoped}


def scope_tag(path):
    """Match src-tauri mesh::keys::keyring_scope: first 8 bytes of SHA-256 of the canonical path."""
    p = pathlib.Path(path)
    try:
        p = p.resolve(strict=False)
    except OSError:
        p = p.absolute()
    return hashlib.sha256(str(p).encode()).hexdigest()[:16]


def scratch_leftovers():
    found = []
    for root in SCRATCH_ROOTS:
        base = LIB / root
        if base.is_dir():
            found += [p for p in base.iterdir() if SCRATCH_ID in p.name]
    return found


def lsregistered():
    return sh(LSREGISTER, "-dump").count(SCRATCH_ID)


def listeners(pid, require=False):
    """TCP listen addresses for `pid`. If require=True, raise when lsof fails or returns nothing."""
    r = subprocess.run(
        ["lsof", "-nP", "-a", "-p", str(pid), "-iTCP", "-sTCP:LISTEN"],
        capture_output=True,
        text=True,
    )
    # lsof exits 1 when the process has no LISTEN sockets; treat that as empty, not a crash.
    if r.returncode not in (0, 1):
        raise RuntimeError(f"lsof failed for pid {pid}: {(r.stderr or r.stdout).strip()[:200]}")
    ports = sorted(set(re.findall(r"TCP (\S+) \(LISTEN\)", r.stdout)))
    if require and not ports:
        raise RuntimeError(f"lsof reported no TCP listeners for pid {pid}")
    return ports


def open_paths(pid):
    return [l[1:] for l in sh("lsof", "-nP", "-p", str(pid), "-Fn").splitlines() if l.startswith("n/")]


def diff(a, b):
    return {k: (a[k], b[k]) for k in a if a[k] != b[k]}


def scratch_env(base):
    """Allowlisted copy of `base` for every scratch process, with the scratch Claude login."""
    env = {k: v for k, v in base.items() if k in ENV_ALLOW or k.startswith("LC_")}
    env["CLAUDE_CONFIG_DIR"] = str(SCRATCH_CLAUDE)
    return env


def claude_service(config_dir):
    """Claude Code's Keychain service for CLAUDE_CONFIG_DIR (mirrors claude_auth::keychain_service)."""
    nfc = unicodedata.normalize("NFC", config_dir)
    return "Claude Code-credentials-" + hashlib.sha256(nfc.encode()).hexdigest()[:8]


def scratch_claude_login():
    """Whether the scratch Claude login exists: attributes only, never the secret."""
    try:
        if "claudeAiOauth" in json.loads((SCRATCH_CLAUDE / ".credentials.json").read_text()):
            return True
    except (OSError, ValueError):
        pass
    found = subprocess.run(["security", "find-generic-password", "-s", claude_service(str(SCRATCH_CLAUDE))], capture_output=True)
    return found.returncode == 0


def say(msg, log_path):
    """Print, or once whoever launched the rig is gone, report to the log so teardown still runs."""
    try:
        print(msg, flush=True)
    except OSError:  # BrokenPipeError from a closed pipe, EIO from a closed terminal
        sys.stdout = sys.stderr = open(log_path, "a", buffering=1)
        print(msg)


def hold(proc, log_path, track):
    """Wait until the scratch app quits or the rig is interrupted (run() maps SIGTERM/SIGHUP to Ctrl-C).

    Calls track() every 2 s: if the app exits on its own its children are reparented to launchd,
    and teardown could no longer find them from the app's pid.
    """
    say(f"HOLD scratch app running (pid {proc.pid}); quit it or Ctrl-C / SIGTERM the rig (pid {os.getpid()}) to tear down", log_path)
    try:
        while True:
            track()
            try:
                proc.wait(2)
                break
            except subprocess.TimeoutExpired:
                pass
    except KeyboardInterrupt:
        pass
    say("HOLD ended; tearing down", log_path)


def interrupt(_signum, _frame):
    raise KeyboardInterrupt


def ps_table():
    """{pid: ppid} for every process, or None when ps fails, so callers fail instead of passing on nothing."""
    try:
        ps = sh_checked("/bin/ps", "-axo", "pid=,ppid=")
    except (RuntimeError, OSError):
        return None
    table = {}
    for line in ps.splitlines():
        parts = line.split()
        if len(parts) == 2 and all(x.isdigit() for x in parts):
            table[int(parts[0])] = int(parts[1])
    return table


def descendants(pid, table):
    """PIDs below `pid` in `table`: agents and PTYs the app put in groups or sessions of their own."""
    kids = {}
    for p, pp in table.items():
        kids.setdefault(pp, []).append(p)
    out, todo = [], [pid]
    while todo:
        for c in kids.get(todo.pop(), []):
            out.append(c)
            todo.append(c)
    return out


def sweep(pids):
    """SIGTERM, then SIGKILL, each pid; return the ones still alive."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        live = []
        for p in pids:
            try:
                os.kill(p, sig)
                live.append(p)
            except OSError:  # gone, or the pid now belongs to someone else
                pass
        if not live:
            return []
        time.sleep(2)
        pids = live
    survivors = []
    for p in pids:
        try:
            os.kill(p, 0)
            survivors.append(p)
        except OSError:
            pass
    return survivors


def free_port(prefer=None, forbid=(FORBIDDEN_MESH_PORT, 4420, 8765)):
    """Pick a free loopback TCP port. Prefer `prefer` when free and allowed; never return forbid."""
    if prefer is not None and prefer not in forbid:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", prefer))
                return prefer
            except OSError:
                pass
    for _ in range(64):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        if port not in forbid:
            return port
    raise RuntimeError("could not find a free loopback port")


def is_loopback_listen(addr):
    """True when `addr` (host:port from lsof) is loopback only."""
    host, _, _port = addr.rpartition(":")
    host = host.strip("[]")
    return host in ("127.0.0.1", "::1", "localhost")


def listener_gate_violations(ports, forbidden_port=FORBIDDEN_MESH_PORT):
    """Return human-readable violations for gateway mode. Empty list = pass."""
    bad = []
    for p in ports:
        if p.endswith(f":{forbidden_port}"):
            bad.append(f"forbidden port {forbidden_port} in use: {p}")
        if not is_loopback_listen(p):
            bad.append(f"non-loopback listen: {p}")
    return bad


def delete_scoped_keychain(scope, service=KEYRING_SERVICE, only=None):
    """Delete generic-password items under `service` whose account ends with #<scope>.

    If `only` is a set of redacted account names, delete just those (the ones this run created).
    Returns deleted accounts (redacted). Raises if a targeted delete fails.
    """
    deleted = []
    for acct in keychain_accounts(service):
        if not acct.endswith(f"#{scope}"):
            continue
        red = redact(acct)
        if only is not None and red not in only:
            continue
        r = subprocess.run(
            ["security", "delete-generic-password", "-s", service, "-a", acct],
            capture_output=True,
            text=True,
        )
        if r.returncode != 0:
            raise RuntimeError(f"failed to delete keychain account {red}: {(r.stderr or r.stdout).strip()[:200]}")
        deleted.append(red)
    return sorted(deleted)


def scoped_keychain_left(scope, service=KEYRING_SERVICE):
    return sorted(redact(a) for a in keychain_accounts(service) if a.endswith(f"#{scope}"))


def write_private(path, text):
    """Write `text` to `path` with mode 0600 from creation (no world-readable window).

    Writes via a new temp file created 0600, then atomically replaces `path`, so an
    already-permissive destination cannot be rewritten in place.
    """
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".tmp.{os.getpid()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.write(fd, text.encode())
        os.fchmod(fd, 0o600)
    finally:
        os.close(fd)
    os.replace(tmp, path)


def assert_data_dir_safe(data_dir):
    """Refuse the live app folder and any ancestor that would rm -rf it."""
    data_dir = pathlib.Path(data_dir).expanduser().resolve()
    live = LIVE.resolve()
    if data_dir == live:
        raise ValueError(f"data-dir must not be the live folder {live}")
    if live in data_dir.parents:
        # data_dir is under LIVE — also forbidden (would write into live tree)
        raise ValueError(f"data-dir must not be under the live folder {live}")
    if data_dir in live.parents:
        # data_dir is an ancestor of LIVE — rm -rf would destroy the live app
        raise ValueError(f"data-dir must not be an ancestor of the live folder {live}")
    return data_dir


def require_loopback_ws(url):
    """Refuse non-loopback ws URLs so gateway-approve cannot send the token off-box."""
    m = re.match(r"^wss?://([^/]+)", url)
    if not m:
        raise ValueError(f"bad ws url: {url}")
    hostport = m.group(1)
    host = hostport.rsplit(":", 1)[0].strip("[]")
    if host not in ("127.0.0.1", "::1", "localhost"):
        raise ValueError(f"ws url must be loopback, got {host}")
    return url


def wait_file(path, timeout=60):
    deadline = time.time() + timeout
    path = pathlib.Path(path)
    while time.time() < deadline:
        if path.is_file() and path.stat().st_size > 0:
            return True
        time.sleep(0.2)
    return False


def wait_port(host, port, timeout=60):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=1):
                return True
        except OSError:
            time.sleep(0.2)
    return False


def run(app, settle, hold_open=False):
    exe = pathlib.Path(app) / "Contents/MacOS/patchbay"
    assert str(app).startswith("/Applications") is False, "the scratch .app must never live in /Applications"
    assert not SCRATCH.exists(), f"{SCRATCH} already exists; tear it down first"
    before = snapshot()
    print(f"BEFORE live dir exists={before['live_dir_exists']} files={len(before['live_files'])} unscoped_keychain={len(before['keychain_unscoped'])} scoped_keychain={len(before['keychain_scoped'])}")
    time.sleep(settle)
    control = diff(before["live_files"], snapshot()["live_files"])
    if not scratch_claude_login():
        print(f"WARN no scratch Claude login in {SCRATCH_CLAUDE}; Claude providers in scratch will fail (never falling back to the live login). Once: CLAUDE_CONFIG_DIR={SCRATCH_CLAUDE} claude, then /login")
    fd, log_path = tempfile.mkstemp(prefix="scratch-rig-", suffix=".log")  # 0600, O_EXCL, unpredictable
    try:
        return launch(app, exe, settle, hold_open, before, control, os.fdopen(fd, "w"), log_path)
    finally:
        os.unlink(log_path)


def launch(app, exe, settle, hold_open, before, control, log, log_path):
    # SIGTERM/SIGHUP (terminal closed) act like Ctrl-C so teardown always runs, from launch on.
    for s in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(s, interrupt)
    proc = None
    seen, ps_failed = set(), []
    ok = True

    def track():
        # Drop pids that no longer exist on every pass, so a pid the OS later hands to an unrelated
        # process is never signalled; then add the app's current descendants.
        table = ps_table()
        if table is None:
            ps_failed.append(True)
            return
        seen.intersection_update(table)
        seen.update(descendants(proc.pid, table))

    try:
        # start_new_session: the app leads its own process group (pgid == pid) for killpg.
        proc = subprocess.Popen([str(exe)], stdout=log, stderr=subprocess.STDOUT, start_new_session=True, env=scratch_env(os.environ))
        deadline = time.time() + 90
        while time.time() < deadline and not (SCRATCH / "patchbay.sqlite").exists():
            time.sleep(0.5)
        time.sleep(settle)
        during = snapshot()
        paths = open_paths(proc.pid)
        live_open = [p for p in paths if f"/{LIVE_ID}/" in p or p.endswith(f"/{LIVE_ID}")]
        scratch_open = [p for p in paths if SCRATCH_ID in p]
        ports = listeners(proc.pid)
        print(f"DURING pid={proc.pid} binary={exe}")
        print(f"  scratch data dir created={SCRATCH.is_dir()} files={sorted(os.listdir(SCRATCH)) if SCRATCH.is_dir() else []}")
        print(f"  fds under live dir={live_open} fds under scratch id={len(scratch_open)} listening={ports}")
        ok &= SCRATCH.is_dir() and not live_open and not any(p.endswith(":4420") for p in ports)
        ok &= before["keychain_unscoped"] == during["keychain_unscoped"]
        if hold_open:
            hold(proc, log_path, track)
    except KeyboardInterrupt:
        say("interrupted before the gates finished; tearing down", log_path)
        ok = False
    finally:
        # A second Ctrl-C / SIGTERM / SIGHUP must not cut the teardown short.
        for s in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(s, signal.SIG_IGN)
        # The app's own group misses agents it started with process_group(0) and PTYs (setsid),
        # and SIGTERM skips its shutdown cleanup, so take the tree while the app is still its parent.
        if proc:
            track()
        tree = sorted(seen)
        stop_proc(proc, "scratch app")
        survivors = sweep(tree)
        log.close()
    if ps_failed:
        print("error: ps failed; the app's descendants could not all be listed or swept")
        ok = False
    print(f"TEARDOWN app descendants={len(tree)} survivors={survivors}")
    ok &= not survivors
    time.sleep(1)
    after = snapshot()
    # The live app is running and writes its own sqlite/WAL/session files, so mtimes cannot be a
    # gate; they are reported with a control window so a reader can tell churn from interference.
    churn = sorted(diff(before["live_files"], after["live_files"]))
    print(f"AFTER live files whose size/mtime moved ({len(churn)}), control churn without scratch={len(control)}:", churn[:8])
    print("AFTER live files added/removed:", sorted(set(after["live_files"]) ^ set(before["live_files"]))[:8] or "none")
    print("AFTER unscoped keychain lines unchanged:", before["keychain_unscoped"] == after["keychain_unscoped"])
    ok &= before["keychain_unscoped"] == after["keychain_unscoped"]
    print("TEARDOWN scratch footprint:", [str(p) for p in scratch_leftovers()])
    registered = lsregistered()
    subprocess.run(["rm", "-rf", *map(str, scratch_leftovers())])
    sh(LSREGISTER, "-u", str(app))
    final = snapshot()
    left = scratch_leftovers()
    print(f"TEARDOWN done: leftovers={left} lsregister before={registered} after={lsregistered()} scoped keychain={final['keychain_scoped']}")
    ok &= not left and before["keychain_unscoped"] == final["keychain_unscoped"] and before["keychain_scoped"] == final["keychain_scoped"]
    print("RIG", "PASS" if ok else "FAIL")
    return 0 if ok else 1


def ensure_ui_dir(ui_dir):
    """Minimal index.html so patchbayd --web can start; WS does not need the JS assets."""
    ui_dir = pathlib.Path(ui_dir)
    ui_dir.mkdir(parents=True, exist_ok=True)
    index = ui_dir / "index.html"
    if not index.is_file():
        index.write_text("<!doctype html><title>rig-gateway</title><body>rig gateway</body>\n")
    return ui_dir


def make_project(path):
    path = pathlib.Path(path)
    if not (path / ".git").is_dir():
        path.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "-q"], cwd=path, check=True)
        (path / "README.md").write_text("# Rig gateway project\n")
        subprocess.run(["git", "add", "README.md"], cwd=path, check=True)
        subprocess.run(
            ["git", "-c", "user.name=rig", "-c", "user.email=rig@localhost", "commit", "-q", "-m", "start"],
            cwd=path,
            check=True,
        )
    return path


def ws_cmd(*args, env=None, check=True):
    script = SCRIPTS / "scratch_rig_ws.mjs"
    if not script.is_file():
        raise FileNotFoundError(f"missing {script}")
    cmd = ["node", str(script), *args]
    r = subprocess.run(cmd, capture_output=True, text=True, env=env if env is not None else scratch_env(os.environ))
    if check and r.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed ({r.returncode}): {r.stderr.strip() or r.stdout.strip()}")
    return r


def stop_proc(proc, label):
    """SIGTERM the process group `proc` leads, then SIGKILL what is left, even if the leader already quit."""
    if proc is None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(20)
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(proc.pid, signal.SIGKILL)  # children the leader left behind
    except ProcessLookupError:
        pass
    proc.wait(5)
    print(f"STOPPED {label} pid={proc.pid}")


def gateway_final_verdict(*, ok: bool, gate_failed: bool, interrupted: bool) -> str:
    """Final GATEWAY status word. Interrupted runs never report PASS (slice-5 gate)."""
    if interrupted:
        return "INTERRUPTED"
    if gate_failed:
        return "GATE_FAIL"
    if ok:
        return "PASS"
    return "FAIL"


def gateway(args):
    """Start an isolated patchbayd mesh node for Central mobile tests. See module docstring."""
    bin_path = pathlib.Path(args.bin or os.environ.get("PATCHBAYD_BIN", "")).expanduser()
    if not args.bin and not bin_path.is_file():
        cand = REPO / "src-tauri" / "target" / "debug" / "patchbayd"
        if cand.is_file():
            bin_path = cand
    if not bin_path.is_file():
        print("error: patchbayd binary required (--bin or PATCHBAYD_BIN)", file=sys.stderr)
        return 2
    try:
        data_dir = assert_data_dir_safe(args.data_dir)
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2

    # Ports: refuse the live mesh default unless this is an explicit gate-fail probe.
    force_listen = args.force_mesh_listen
    if force_listen:
        mesh_listen = force_listen
        mesh_port = int(force_listen.rsplit(":", 1)[-1])
        web_port = free_port(args.web_port)
    else:
        if args.mesh_port == FORBIDDEN_MESH_PORT:
            print(f"error: --mesh-port {FORBIDDEN_MESH_PORT} is forbidden (live mesh default)", file=sys.stderr)
            return 2
        mesh_port = free_port(args.mesh_port, forbid=(FORBIDDEN_MESH_PORT, 4420, 8765))
        web_port = free_port(args.web_port, forbid=(FORBIDDEN_MESH_PORT, 4420, 8765, mesh_port))
        mesh_listen = f"127.0.0.1:{mesh_port}"
    mock_port = free_port(args.mock_port, forbid=(FORBIDDEN_MESH_PORT, 4420, 8765, mesh_port, web_port))

    data_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(data_dir, 0o700)
    scope = scope_tag(data_dir)
    ui_dir = ensure_ui_dir(args.ui_dir or (data_dir / "ui"))
    project = make_project(args.project or (data_dir / "project"))
    passphrase = secrets.token_hex(16)
    pass_file = data_dir / "passphrase"
    write_private(pass_file, passphrase + "\n")
    seed_file = data_dir / "seed.json"
    join_file = data_dir / "join.json"
    log_dir = data_dir / "logs"
    log_dir.mkdir(exist_ok=True)

    before_scoped = set(scoped_keychain_left(scope))
    # Fail-closed unscoped account set (checked dump), not the soft snapshot used by `run`.
    before_unscoped = sorted(redact(a) for a in keychain_accounts(KEYRING_SERVICE) if "#" not in a)
    mock = daemon = approve_proc = None
    ok = True
    gate_failed = False
    interrupted = False
    cleaned = False
    token_file = data_dir / "web-token"

    def cleanup():
        nonlocal ok, cleaned
        if cleaned:
            return
        cleaned = True
        # Stop children first (bounded leave can hang while a turn is open); then drop
        # scoped keychain entries this run created. Never touch the live data folder.
        if approve_proc and approve_proc.poll() is None:
            stop_proc(approve_proc, "approve")
        stop_proc(daemon, "patchbayd")
        stop_proc(mock, "mock-llm")
        created = set(scoped_keychain_left(scope)) - before_scoped
        try:
            deleted = delete_scoped_keychain(scope, only=created) if created else []
        except RuntimeError as e:
            print(f"error: keychain cleanup: {e}", file=sys.stderr)
            ok = False
            deleted = []
        left_new = set(scoped_keychain_left(scope)) - before_scoped
        if not args.keep_data and data_dir.exists():
            # assert_data_dir_safe already refused LIVE and its ancestors.
            subprocess.run(["rm", "-rf", str(data_dir)])
        try:
            after_unscoped = sorted(redact(a) for a in keychain_accounts(KEYRING_SERVICE) if "#" not in a)
            unscoped_ok = before_unscoped == after_unscoped
        except RuntimeError as e:
            print(f"error: unscoped keychain re-check failed: {e}", file=sys.stderr)
            unscoped_ok = False
            ok = False
        print(f"TEARDOWN scope={scope} deleted_keychain={deleted} left_new_scoped={sorted(left_new)}")
        print(f"TEARDOWN unscoped_keychain_unchanged={unscoped_ok} data_dir_exists={data_dir.exists()}")
        if left_new:
            print(f"error: scoped keychain leftovers remain: {sorted(left_new)}", file=sys.stderr)
            ok = False
        if not unscoped_ok:
            print("error: unscoped keychain accounts changed or could not be verified", file=sys.stderr)
            ok = False
        if not args.keep_data and data_dir.exists():
            print(f"error: data-dir still present: {data_dir}", file=sys.stderr)
            ok = False
        # Slice-5 / CI gates on GATEWAY PASS — never print PASS after SIGINT/SIGTERM.
        print("GATEWAY", gateway_final_verdict(ok=ok, gate_failed=gate_failed, interrupted=interrupted))

    def _on_signal(signum, _frame):
        nonlocal interrupted
        print(f"signal {signum}; tearing down", flush=True)
        interrupted = True
        cleanup()
        raise SystemExit(1)

    # Catch SIGTERM/SIGINT/SIGHUP for the whole gateway run (not only --hold).
    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGHUP, _on_signal)

    print(f"GATEWAY starting bin={bin_path} data_dir={data_dir} scope={scope}")
    print(f"GATEWAY ports web={web_port} mesh={mesh_port} mock={mock_port} listen={mesh_listen}")

    try:
        mock_log = open(log_dir / "mock-llm.log", "w")
        mock = subprocess.Popen(
            [sys.executable, str(SCRIPTS / "mock-llm.py"), "--port", str(mock_port)],
            stdout=mock_log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            env=scratch_env(os.environ),
        )
        if not wait_port("127.0.0.1", mock_port, timeout=30):
            print("error: mock-llm did not start", file=sys.stderr)
            ok = False
            return 1

        daemon_log = open(log_dir / "patchbayd.log", "w")
        # Real HOME (never override). Isolated via --data-dir only.
        daemon = subprocess.Popen(
            [
                str(bin_path),
                "--data-dir", str(data_dir),
                "--listen", f"127.0.0.1:{web_port}",
                "--ui-dir", str(ui_dir),
            ],
            stdout=daemon_log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            env=scratch_env(os.environ),
            cwd=str(REPO) if (REPO / "dist").is_dir() else None,
        )
        if not wait_port("127.0.0.1", web_port, timeout=60):
            print("error: patchbayd did not start; see", log_dir / "patchbayd.log", file=sys.stderr)
            ok = False
            return 1
        if not wait_file(token_file, timeout=30):
            print("error: web-token never appeared", file=sys.stderr)
            ok = False
            return 1

        seed_env = scratch_env(os.environ)
        seed_env["E2E_PASSPHRASE"] = passphrase
        try:
            seed = ws_cmd(
                "seed",
                "--ws", f"ws://127.0.0.1:{web_port}/ws",
                "--token-file", str(token_file),
                "--name", args.name,
                "--listen", mesh_listen,
                "--mock-url", f"http://127.0.0.1:{mock_port}/v1",
                "--project", str(project),
                env=seed_env,
            )
            seed_json = json.loads(seed.stdout.strip().splitlines()[-1])
            write_private(seed_file, json.dumps(seed_json, indent=2) + "\n")
            print(f"GATEWAY seeded session={seed_json.get('session')} mesh={seed_json.get('meshName')}")
        except Exception as e:
            print(f"error: seed failed: {e}", file=sys.stderr)
            ok = False
            return 1

        # Listener gate after mesh is listening. Fail closed if lsof cannot show listeners.
        time.sleep(args.settle)
        try:
            ports = listeners(daemon.pid, require=True)
        except RuntimeError as e:
            print(f"error: listener gate: {e}", file=sys.stderr)
            gate_failed = True
            ok = False
            return 1
        print(f"GATEWAY listening={ports}")
        violations = listener_gate_violations(ports)
        if not force_listen:
            mesh_addrs = [p for p in ports if p.endswith(f":{mesh_port}")]
            if not mesh_addrs:
                violations.append(f"mesh port {mesh_port} not listening")
            for p in mesh_addrs:
                if not is_loopback_listen(p):
                    violations.append(f"mesh not on loopback: {p}")
        elif not violations:
            # Force-fail probe must produce a visible violation; empty/pass is itself a failure.
            violations.append(f"force-mesh-listen {force_listen} produced no gate violation")
        if violations:
            for v in violations:
                print(f"error: listener gate: {v}", file=sys.stderr)
            gate_failed = True
            ok = False
            return 1

        if not args.skip_pending:
            try:
                pend = ws_cmd(
                    "pending",
                    "--ws", f"ws://127.0.0.1:{web_port}/ws",
                    "--token-file", str(token_file),
                    "--timeout", str(args.pending_timeout),
                )
                print(f"GATEWAY pending {pend.stdout.strip()}")
            except Exception as e:
                print(f"error: pending question seed failed: {e}", file=sys.stderr)
                ok = False
                return 1

        join_info = {
            "meshPort": mesh_port,
            "meshListen": mesh_listen,
            "webPort": web_port,
            "ws": f"ws://127.0.0.1:{web_port}/ws",
            "meshName": args.name,
            "phone": args.phone,
            "passphraseFile": str(pass_file),
            "tokenFile": str(token_file),
            "seedFile": str(seed_file),
            "dataDir": str(data_dir),
            "scope": scope,
            "joinHint": f"127.0.0.1:{mesh_port}",
            "emulatorJoinHint": f"10.0.2.2:{mesh_port}",
        }
        write_private(join_file, json.dumps(join_info, indent=2) + "\n")
        print("GATEWAY ready")
        print(f"  mesh_port={mesh_port}")
        print(f"  mesh_listen={mesh_listen}")
        print(f"  join={join_info['joinHint']} (emulator: {join_info['emulatorJoinHint']})")
        print(f"  mesh_name={args.name}")
        print(f"  passphrase_file={pass_file} (mode 0600; not printed)")
        print(f"  token_file={token_file}")
        print(f"  seed_file={seed_file}")
        print(f"  join_file={join_file}")
        print(f"  approve: python3 {SCRIPTS / 'scratch_rig.py'} gateway-approve --ws-url ws://127.0.0.1:{web_port}/ws --token-file {token_file} --phone {args.phone}")

        if args.auto_approve:
            approve_proc = subprocess.Popen(
                [
                    "node", str(SCRIPTS / "scratch_rig_ws.mjs"), "approve",
                    "--ws", f"ws://127.0.0.1:{web_port}/ws",
                    "--token-file", str(token_file),
                    "--phone", args.phone,
                    "--timeout", str(args.approve_timeout),
                    "--role", args.approve_role,
                ],
                stdout=open(log_dir / "approve.log", "w"),
                stderr=subprocess.STDOUT,
                start_new_session=True,
                env=scratch_env(os.environ),
            )
            print(f"GATEWAY auto-approve watching for phone={args.phone} role={args.approve_role} (pid {approve_proc.pid})")

        if args.hold:
            print(f"HOLD gateway up (patchbayd pid {daemon.pid}); Ctrl-C / SIGTERM to tear down")
            while daemon.poll() is None:
                time.sleep(0.5)
        else:
            time.sleep(args.settle)
    finally:
        cleanup()
    return 0 if ok and not gate_failed else 1


def gateway_approve(args):
    try:
        require_loopback_ws(args.ws_url)
    except ValueError as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    r = ws_cmd(
        "approve",
        "--ws", args.ws_url,
        "--token-file", args.token_file,
        "--phone", args.phone,
        "--timeout", str(args.timeout),
        "--role", args.role,
        check=False,
    )
    sys.stdout.write(r.stdout)
    sys.stderr.write(r.stderr)
    return r.returncode


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)

    r = sub.add_parser("run")
    r.add_argument("app")
    r.add_argument("--settle", type=float, default=8)
    r.add_argument("--hold", action="store_true", help="keep the scratch app running until it quits or the rig is interrupted")

    g = sub.add_parser("gateway", help="isolated patchbayd mesh node for Central mobile tests")
    g.add_argument("--bin", help="path to patchbayd (or set PATCHBAYD_BIN)")
    g.add_argument("--data-dir", default=str(pathlib.Path(tempfile.gettempdir()) / f"patchbay-rig-gateway-{os.getpid()}"))
    g.add_argument("--ui-dir", default=None, help="built web UI dir (default: <data-dir>/ui stub)")
    g.add_argument("--project", default=None, help="cwd for the seeded Code session")
    g.add_argument("--web-port", type=int, default=None)
    g.add_argument("--mesh-port", type=int, default=None)
    g.add_argument("--mock-port", type=int, default=None)
    g.add_argument("--name", default="rig-gateway")
    g.add_argument("--phone", default="central-phone", help="phone name gateway-approve will accept")
    g.add_argument("--hold", action="store_true", help="keep the node up until Ctrl-C / SIGTERM")
    g.add_argument("--auto-approve", action="store_true", help="while held, approve --phone when it requests to join")
    g.add_argument(
        "--approve-role",
        default="remote",
        choices=("remote", "observer", "any"),
        help="auto-approve only phones with this role (default remote), or any role with matching --phone",
    )
    g.add_argument("--approve-timeout", type=int, default=300)
    g.add_argument("--settle", type=float, default=2)
    g.add_argument("--skip-pending", action="store_true", help="do not seed a pending !ask question")
    g.add_argument("--pending-timeout", type=int, default=60)
    g.add_argument("--keep-data", action="store_true", help="do not rm the data-dir on exit (debug)")
    g.add_argument(
        "--force-mesh-listen",
        default=None,
        help="bind mesh to this address (e.g. 0.0.0.0:41890) to prove the listener gate fails",
    )

    ga = sub.add_parser("gateway-approve", help="approve a joining phone on a running gateway")
    ga.add_argument("--ws-url", required=True)
    ga.add_argument("--token-file", required=True)
    ga.add_argument("--phone", required=True)
    ga.add_argument("--timeout", type=int, default=90)
    ga.add_argument("--role", default="remote", choices=("remote", "observer", "any"))

    a = ap.parse_args()
    if a.cmd == "run":
        sys.exit(run(a.app, a.settle, a.hold))
    if a.cmd == "gateway":
        sys.exit(gateway(a))
    if a.cmd == "gateway-approve":
        sys.exit(gateway_approve(a))
    ap.error(f"unknown command {a.cmd}")
