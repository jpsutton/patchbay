/**
 * Run: node scripts/android-e2e-isolate.selftest.mjs
 *
 * pb-20261212-20: PATCHBAY_E2E_ISOLATE=1 gives each checkout its own state dir, AVD, ports and emulator console
 * port; a second invocation finds the same identity; a state dir of another checkout is refused; release removes
 * only the caller's files; shared mode is unchanged. Synthetic: two copies of the script in a temp HOME, no
 * emulator, no keychain (the release step only touches the keychain when a node data dir exists, and none does).
 */
import { spawn, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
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
} finally {
  rmSync(home, { recursive: true, force: true });
}
if (failures.length) {
  console.error(`android-e2e isolate selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e isolate selftest: ok");
