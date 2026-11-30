#!/usr/bin/env python3
"""Planted-difference proof that linux_gate.py only tests the worktree it is given (pb-20261130-12).

    gate_isolation_repro.py [--gate scripts/ci/linux_gate.py]

Makes two throwaway worktrees A and B of HEAD whose `crates/patchbay-mesh/PLANT` differ, then drives
the gate (through its --cmd harness hook) A, B, A, plus a deleted-file case, and a repeat run for the
reuse timing. Each run asserts the tree it was given, so a run that tested another tree FAILs.
Prints one line per run; exit 0 only when every expectation held. Needs docker/colima like the gate.
"""
import argparse
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PLANTED = (
    "fn planted() {\n"
    '    let want = std::env::var("WANT").unwrap();\n'
    '    assert_eq!(include_str!("../PLANT").trim(), want);\n'
    "    assert_eq!(patchbay_mesh::planted_value(), want);\n"
    "}\n"
)
CMD = "cd crates/patchbay-mesh && WANT={want} cargo test --locked --test planted 2>&1 | tail -4"


def git(*a, cwd=ROOT):
    return subprocess.run(["git", *a], cwd=cwd, check=True, capture_output=True, text=True).stdout


def make_tree(base, name, plant):
    wt = base / name
    git("worktree", "add", "--detach", str(wt), "HEAD")
    m = wt / "crates/patchbay-mesh"
    (m / "tests").mkdir(exist_ok=True)
    (m / "tests/planted.rs").write_text("#[test]\n" + PLANTED)
    (m / "PLANT").write_text(plant + "\n")
    # The SAME function body differs between the two trees, and so does a non-.rs input.
    with open(m / "src/lib.rs", "a") as f:
        f.write(f'\npub fn planted_value() -> &\'static str {{\n    "{plant}"\n}}\n')
    (m / "tests/gone.rs").write_text("#[test]\nfn gone() {}\n")
    return wt


def clean_pass(rc, out):
    """A real PASS: exit 0 and the verdict line itself, not a NOT RUN."""
    return rc == 0 and "linux: PASS" in out and "linux: NOT RUN" not in out


def run(gate, wt, cmd):
    t = time.time()
    r = subprocess.run([sys.executable, str(gate), "--repo", str(wt), "--cmd", cmd], capture_output=True, text=True)
    out = (r.stdout + r.stderr).strip().splitlines()
    return r.returncode, time.time() - t, "\n".join(out[-6:])


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--gate", default=str(ROOT / "scripts/ci/linux_gate.py"))
    args = ap.parse_args()
    # Under $HOME so the colima VM shares it; created fresh and removed at the end.
    base = Path(tempfile.mkdtemp(prefix="gate-iso-", dir=Path.home() / ".cache"))
    bad = []
    try:
        a, b = make_tree(base, "A", "A"), make_tree(base, "B", "B")
        plan = [("A (cold or warm)", a, "A", 0), ("B", b, "B", 0), ("A again, after B", a, "A", 0),
                ("A repeat, nothing changed", a, "A", 0)]
        for label, wt, want, expect in plan:
            rc, secs, out = run(args.gate, wt, CMD.format(want=want))
            ok = clean_pass(rc, out)
            print(f"{'ok  ' if ok else 'FAIL'} {label}: gate rc={rc} {secs:.0f}s\n{out}\n", flush=True)
            bad += [] if ok else [label]
        # Two gates started together on different trees: the second waits for the first's WHOLE run (the first
        # re-executes its test binary after a pause, which would break if the other rebuilt it meanwhile).
        slow = "(" + CMD.format(want="A") + "); sleep 10; (" + CMD.format(want="A") + ")"
        pa = subprocess.Popen([sys.executable, args.gate, "--repo", str(a), "--cmd", slow], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        time.sleep(3)
        t = time.time()
        pb = subprocess.Popen([sys.executable, args.gate, "--repo", str(b), "--cmd", CMD.format(want="B")], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        oa, ob = pa.communicate()[0], pb.communicate()[0]
        waited = time.time() - t
        ok = clean_pass(pa.returncode, oa) and clean_pass(pb.returncode, ob) and "waiting up to" in ob and waited > 5
        print(f"{'ok  ' if ok else 'FAIL'} concurrent A+B: rc {pa.returncode}/{pb.returncode}, B took {waited:.0f}s\nA:\n{oa.strip()}\nB:\n{ob.strip()}\n", flush=True)
        bad += [] if ok else ["concurrent"]
        # Deleted file: tests/gone.rs ran once; after deleting it the target must no longer exist.
        gone = "cd crates/patchbay-mesh && cargo test --locked --test gone 2>&1 | tail -3"
        rc1, _, out1 = run(args.gate, a, gone)
        (a / "crates/patchbay-mesh/tests/gone.rs").unlink()
        rc2, secs, out2 = run(args.gate, a, gone)
        ok = clean_pass(rc1, out1) and rc2 != 0 and "no test target named `gone`" in out2
        print(f"{'ok  ' if ok else 'FAIL'} deleted file: present rc={rc1}, after delete rc={rc2} (must fail: target gone)\n{out2}\n", flush=True)
        bad += [] if ok else ["deleted file"]
    finally:
        for n in ("A", "B"):
            subprocess.run(["git", "worktree", "remove", "--force", str(base / n)], cwd=ROOT, capture_output=True)
        shutil.rmtree(base, ignore_errors=True)
    print("repro:", "PASS" if not bad else "FAIL " + ", ".join(bad))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
