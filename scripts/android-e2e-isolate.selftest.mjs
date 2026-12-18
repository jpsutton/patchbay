/**
 * Run: node scripts/android-e2e-isolate.selftest.mjs
 *
 * pb-20261212-20: PATCHBAY_E2E_ISOLATE=1 gives each checkout its own state dir, AVD, ports and emulator console
 * port; a second invocation finds the same identity; a state dir of another checkout is refused; release removes
 * only the caller's files; shared mode is unchanged. Synthetic: two copies of the script in a temp HOME, no
 * emulator, no keychain (the release step only touches the keychain when a node data dir exists, and none does).
 */
import { spawn, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const repo = join(dirname(fileURLToPath(import.meta.url)), "..");
const home = realpathSync(mkdtempSync(join(tmpdir(), "e2e-iso-")));
const failures = [];
const check = (ok, what) => {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
};
const checkout = (name) => {
  const d = join(home, name);
  mkdirSync(join(d, "scripts"), { recursive: true });
  mkdirSync(join(d, "remote/docker"), { recursive: true });
  cpSync(join(repo, "scripts/android-e2e.sh"), join(d, "scripts/android-e2e.sh"));
  cpSync(join(repo, "remote/docker/Dockerfile"), join(d, "remote/docker/Dockerfile"));
  return d;
};
const env = (extra = {}) => ({ PATH: process.env.PATH, HOME: home, ...extra });
const bash = (d, body, extra) =>
  new Promise((res) => {
    const c = spawn("bash", ["-c", `set -euo pipefail; source scripts/android-e2e.sh; ${body}`], { cwd: d, env: env(extra) });
    let out = "";
    c.stdout.on("data", (b) => (out += b));
    c.stderr.on("data", (b) => (out += b));
    c.on("close", (code) => res({ code, out: out.trim() }));
  });
const show = 'isolate_init up; echo "$E2E_DIR|$AVD|$WEB_PORT|$MESH_PORT|$MOCK_PORT|$EMU_PORT"';

try {
  const a = checkout("a"), b = checkout("b");
  const [ra, rb] = await Promise.all([bash(a, show, { PATCHBAY_E2E_ISOLATE: "1" }), bash(b, show, { PATCHBAY_E2E_ISOLATE: "1" })]);
  check(ra.code === 0 && rb.code === 0, `both concurrent inits succeed (${ra.out} / ${rb.out})`);
  const pa = ra.out.split("|"), pb = rb.out.split("|");
  check(pa[0] !== pb[0] && pa[1] !== pb[1], "distinct state dirs and AVD names");
  const ports = [...pa.slice(2), ...pb.slice(2)];
  check(new Set(ports).size === 8 && ports.every((p) => /^\d+$/.test(p)), `eight distinct ports (${ports})`);
  check(Number(pa[5]) % 2 === 0 && Number(pb[5]) % 2 === 0, "emulator console ports are even");
  const again = await bash(a, show, { PATCHBAY_E2E_ISOLATE: "1" });
  check(again.out === ra.out, "a later invocation finds the same identity");
  const st = await bash(a, 'isolate_init status; echo "$WEB_PORT"', { PATCHBAY_E2E_ISOLATE: "1" });
  check(st.out === pa[2], "status binds to the same ports");

  const foreign = await bash(a, `echo checkout=/elsewhere >"$E2E_DIR/identity"; isolate_init up`, { PATCHBAY_E2E_ISOLATE: "1" });
  check(foreign.code !== 0 && /refusing to share/.test(foreign.out), `another checkout's state dir is refused (${foreign.out.split("\n").pop()})`);

  await bash(a, 'isolate_init up; ' + 'echo checkout=$top >"$E2E_DIR/identity"', { PATCHBAY_E2E_ISOLATE: "1" });
  const rel = await bash(a, "isolate_release", { PATCHBAY_E2E_ISOLATE: "1" });
  check(rel.code === 0 && !existsSync(join(pa[0], "ports")), "release removes this run's ports file");
  check(existsSync(join(pb[0], "ports")) && existsSync(join(pb[0], "identity")), "and leaves the other run's state alone");

  const shared = await bash(a, 'echo "$E2E_DIR|$AVD|[$EMU_PORT]|[$ISOLATE]"', {});
  check(shared.out === `${home}/.cache/patchbay-android-e2e|patchbay-e2e|[]|[]`, `shared mode is unchanged (${shared.out})`);
  const off = await bash(a, 'echo "[$ISOLATE]"', { PATCHBAY_E2E_ISOLATE: "0" });
  check(off.out === "[]", "ISOLATE=0 is shared mode");

  // --- review follow-ups: custom dir, locks, AVD marker, ownership, refused ports, status/down with nothing reserved ---
  const home2 = realpathSync(mkdtempSync(join(tmpdir(), "e2e-iso2-")));
  try {
    const c = checkout("c"), d = checkout("d");
    const cust = (n) => ({ PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_DIR: join(home, "custom", n) });
    const [rc, rd] = await Promise.all([bash(c, show, cust("c")), bash(d, show, cust("d"))]);
    check(rc.code === 0 && rd.code === 0, `custom PATCHBAY_E2E_DIR: both inits succeed (${rc.out.split("|").slice(2)} / ${rd.out.split("|").slice(2)})`);
    check(new Set([...rc.out.split("|").slice(2), ...rd.out.split("|").slice(2)]).size === 8, "custom-dir runs see each other's ports through the registry");

    const lockDir = join(home, ".cache/patchbay-android-e2e/alloc.lock");
    const dead = spawnSync("true").pid; // exited, so its pid is not alive
    const e = checkout("e");
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(join(lockDir, "pid"), `${dead}\n`);
    const stale = await bash(e, show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "5" });
    check(stale.code === 0 && !existsSync(lockDir), "a stale alloc lock (dead owner) is taken over and released");

    const sleeper = spawn("sleep", ["30"]);
    const f = checkout("f");
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(join(lockDir, "pid"), `${sleeper.pid}\n`);
    const t0 = Date.now();
    const held = await bash(f, show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "2" });
    check(held.code !== 0 && /held by pid/.test(held.out) && existsSync(lockDir), `a lock held by a live owner is not taken over (${Date.now() - t0} ms)`);
    sleeper.kill();
    rmSync(lockDir, { recursive: true, force: true });

    // A mkdir(1) that reports success when the directory already exists (uutils mkdir 0.10.0 does this to the loser of a
    // race, and it is /usr/bin/mkdir on the Ubuntu 26.04 runners) must not let a run take a lock a live owner holds.
    const realMkdir = spawnSync("sh", ["-c", "command -v mkdir"], { encoding: "utf8" }).stdout.trim();
    const shimBin = join(home, "lying-mkdir");
    mkdirSync(shimBin);
    writeFileSync(join(shimBin, "mkdir"), `#!/bin/sh\n"${realMkdir}" "$@" 2>/dev/null\nexit 0\n`, { mode: 0o755 });
    const holder = spawn("sleep", ["30"]);
    const f2 = checkout("f2");
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(join(lockDir, "pid"), `${holder.pid}\n`);
    const lied = await bash(f2, show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "2", PATH: `${shimBin}:${process.env.PATH}` });
    check(
      lied.code !== 0 && /held by pid/.test(lied.out) && readFileSync(join(lockDir, "pid"), "utf8").trim() === String(holder.pid),
      `a mkdir(1) that always reports success does not let a run take a held lock (${lied.out.split("\n").pop()})`,
    );
    holder.kill();
    rmSync(lockDir, { recursive: true, force: true });

    // Takeover race: between reading the dead owner and clearing the lock, another run took it over and now holds a LIVE
    // lock. The reaper reads the owner again under its own mutex and must leave that lock alone and wait for it.
    const live = spawn("sleep", ["30"]);
    const g2 = checkout("g2");
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(join(lockDir, "pid"), `${dead}\n`);
    const raced = await bash(
      g2,
      `HOOK="${home}/raced.once"; mkdir_excl() { if [ "\${1##*/}" = alloc.lock.reap ] && [ ! -e "$HOOK" ]; then : >"$HOOK"; command rm -rf "\${1%.reap}"; command mkdir "\${1%.reap}"; echo ${live.pid} >"\${1%.reap}/pid"; fi; perl -e 'mkdir(shift) or exit 1' "$1"; }; isolate_init up`,
      { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "2" },
    );
    check(
      raced.code !== 0 && /held by pid/.test(raced.out) && existsSync(lockDir) && readFileSync(join(lockDir, "pid"), "utf8").trim() === String(live.pid),
      `a takeover that finds a live lock under the reap mutex leaves it alone and waits (${raced.out.split("\n").pop()})`,
    );
    check(!existsSync(`${lockDir}.reap`), "the reap mutex is released");
    live.kill();
    rmSync(lockDir, { recursive: true, force: true });

    // Stale lock, four checkouts racing for it: every port set is distinct.
    mkdirSync(lockDir, { recursive: true });
    writeFileSync(join(lockDir, "pid"), `${dead}\n`);
    const racers = await Promise.all(["r1", "r2", "r3", "r4"].map((n) => bash(checkout(n), show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "20" })));
    const rports = racers.flatMap((r) => r.out.split("|").slice(2));
    check(racers.every((r) => r.code === 0) && new Set(rports).size === 16 && !existsSync(lockDir), `four runs racing for one stale lock get 16 distinct ports (${rports.length} ports, ${new Set(rports).size} distinct; ${racers.map((r) => `${r.code}:${r.out.split("\\n").pop().slice(-90)}`).join(" / ")})`);

    // Two commands for the SAME checkout (build + up) at once: one reservation, both see it.
    const same = checkout("same");
    const twins = await Promise.all([1, 2, 3, 4, 5, 6].map(() => bash(same, show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_ALLOC_WAIT: "20" })));
    const sets = new Set(twins.map((t) => t.out));
    const regDir = join(home, ".cache/patchbay-android-e2e/reserved");
    const regEntry = readFileSync(join(regDir, twins[0].out.split("|")[0].split("/").pop()), "utf8");
    check(twins.every((t) => t.code === 0) && sets.size === 1, `six concurrent inits for one checkout share one port set (${sets.size} distinct)`);
    check(regEntry.includes(`web=${twins[0].out.split("|")[2]}`), "the registry entry matches the ports the runs use");

    // AVD marker: release deletes only an AVD this run marked; the marker is written before creation starts.
    const g = checkout("g");
    mkdirSync(join(home2, "bin"));
    writeFileSync(
      join(home2, "bin/avdmanager"),
      `#!/bin/sh\necho "$@" >>"${home2}/avd.log"\nrm -rf "$HOME/.android/avd/$4.avd"\n`,
      { mode: 0o755 },
    );
    const gEnv = { PATCHBAY_E2E_ISOLATE: "1", PATH: `${home2}/bin:${process.env.PATH}` };
    const avdInit = `isolate_init up; mkdir -p "$avd_home/$AVD.avd"; `;
    await bash(g, avdInit + "isolate_release", gEnv);
    check(!existsSync(join(home2, "avd.log")), "release without the marker does not delete the AVD");
    await bash(g, avdInit + 'touch "$E2E_DIR/avd.owned"; isolate_release', gEnv);
    check(/delete avd --name patchbay-e2e-/.test(readFileSync(join(home2, "avd.log"), "utf8")), "release with the marker deletes it");
    const half = await bash(g, 'isolate_init up; rm -f "$E2E_DIR/avd.owned"; setup_avd() { test -f "$E2E_DIR/avd.owned" && echo marker-first; return 1; }; rm -rf "$avd_home/$AVD.avd"; isolate_avd || true', gEnv);
    check(/marker-first/.test(half.out), "the marker exists before AVD creation starts, so an interrupted creation is cleaned up");

    // Ownership: a process that is not ours is neither seen as ours nor stopped.
    const stand = (argv0) => {
      const p = spawn("bash", ["-c", `exec -a '${argv0}' sleep 30`], { stdio: "ignore", detached: true });
      return p;
    };
    const h = checkout("h");
    const mine = stand("patchbayd --data-dir /x/node --listen 127.0.0.1:1");
    const theirs = stand("patchbayd --data-dir /y/node --listen 127.0.0.1:1");
    await new Promise((r) => setTimeout(r, 300));
    const own1 = await bash(
      h,
      `D=$(mktemp -d); E2E_DIR=$D; echo ${mine.pid} >$E2E_DIR/node.pid; ps -p ${mine.pid} -o command=; node_running && echo mine-running || echo mine-not-ours`,
      { PATCHBAY_E2E_ISOLATE: "1" },
    );
    check(/mine-not-ours/.test(own1.out), "node_running: a node with another --data-dir is not this run's");
    // The command line of a shared-mode node as the script starts it: `... patchbayd --data-dir <E2E_DIR>/node --listen ...`.
    const sharedDir = join(home2, "shared");
    mkdirSync(sharedDir);
    const sharedNode = stand(`patchbayd --data-dir ${sharedDir}/node --listen 127.0.0.1:1`);
    await new Promise((r) => setTimeout(r, 300));
    for (const [label, extra] of [["shared mode", {}], ["isolated mode", { PATCHBAY_E2E_ISOLATE: "1" }]]) {
      const r = await bash(h, `E2E_DIR=${sharedDir}; echo ${sharedNode.pid} >$E2E_DIR/node.pid; node_running && echo running`, extra);
      check(/running/.test(r.out), `node_running matches a node started by the script (${label})`);
    }
    const stop = await bash(h, `E2E_DIR=${sharedDir}; echo ${theirs.pid} >$E2E_DIR/node.pid; node_stop; kill -0 ${theirs.pid} && echo still-alive`, {});
    check(/still-alive/.test(stop.out) && /leaving it alone/.test(stop.out), "node_stop leaves a process with another data dir alone");

    const emu = stand("emulator -avd patchbay-e2e-1234 -port 5554 -no-window");
    await new Promise((r) => setTimeout(r, 300));
    const ea = (avd, iso) => bash(h, `AVD=${avd}; emulator_alive ${emu.pid} && echo alive || echo not-alive`, iso ? { PATCHBAY_E2E_ISOLATE: "1" } : {});
    check(/^alive/m.test((await ea("patchbay-e2e-1234", true)).out), "emulator_alive: matching AVD");
    check(/not-alive/.test((await ea("patchbay-e2e", true)).out), "emulator_alive: an AVD whose name is a prefix is not ours");
    check(/^alive/m.test((await ea("patchbay-e2e", false)).out), "emulator_alive: shared mode keeps its old match");
    for (const p of [mine, theirs, sharedNode, emu]) p.kill();

    // Refused ports, and nothing reserved yet.
    const j = checkout("j");
    const bad = await bash(j, show, { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_WEB_PORT: "4420" });
    check(bad.code !== 0 && /never use port 4420/.test(bad.out), "PATCHBAY_E2E_WEB_PORT=4420 is refused");
    const k = checkout("k");
    const kEnv = { PATCHBAY_E2E_ISOLATE: "1", PATCHBAY_E2E_WEB_PORT: "4431" };
    const down = spawnSync("bash", ["scripts/android-e2e.sh", "down"], { cwd: k, env: env(kEnv), encoding: "utf8" });
    check(down.status === 0 && /nothing to do/.test(down.stderr), `down with no isolated run does nothing (${down.stderr.trim()})`);
    const status = spawnSync("bash", ["scripts/android-e2e.sh", "status"], { cwd: k, env: env({ PATCHBAY_E2E_ISOLATE: "1" }), encoding: "utf8" });
    check(/none started yet/.test(status.stdout) && !/Node +(running|stopped)/.test(status.stdout), "status with no isolated run says so and reports no shared node");
  } finally {
    rmSync(home2, { recursive: true, force: true });
  }
} finally {
  rmSync(home, { recursive: true, force: true });
}
if (failures.length) {
  console.error(`android-e2e isolate selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e isolate selftest: ok");
