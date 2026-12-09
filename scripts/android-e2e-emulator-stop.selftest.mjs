/**
 * Run: node scripts/android-e2e-emulator-stop.selftest.mjs
 *
 * pb-20261204-08: `emulator_stop` returned as soon as adb dropped the serial, while qemu was still exiting (and
 * saving a snapshot), so the next start raced it under load. It now also waits for the recorded process. This
 * sources the script's real `emulator_stop` against a stand-in process whose command line names an emulator.
 * Cases: it waits for the exit; it does not wait for a process that is not the emulator (a reused pid); it gives up
 * after the wait, says so, and still succeeds.
 */
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const failures = [];
const check = (ok, msg) => {
  if (!ok) failures.push(msg);
  console.log(`${ok ? "ok  " : "FAIL"} ${msg}`);
};
// A child this process has not reaped yet is a zombie: not alive for this purpose.
const alive = (pid) => {
  const r = spawnSync("ps", ["-p", String(pid), "-o", "stat="], { encoding: "utf8" });
  return r.status === 0 && r.stdout.trim() !== "" && !r.stdout.trim().startsWith("Z");
};

/** A process that lives `secs` seconds and whose command line is `name ...`. */
function stand(name, secs) {
  const p = spawn("bash", ["-c", `exec -a ${name} sleep ${secs}`], { stdio: "ignore", detached: true });
  p.unref();
  return p;
}

function stop(pid, wait) {
  const dir = mkdtempSync(join(tmpdir(), "pb-e2e-emu-"));
  writeFileSync(join(dir, "emulator.pid"), `${pid}\n`);
  const t0 = Date.now();
  const r = spawnSync(
    "bash",
    ["-c", `set -euo pipefail; source scripts/android-e2e.sh; emulator_stop; echo rc=$?`],
    { cwd: root, encoding: "utf8", env: { ...process.env, PATCHBAY_E2E_DIR: dir, PATCHBAY_E2E_EMULATOR_EXIT_WAIT: String(wait), PATH: "/usr/bin:/bin" } },
  );
  rmSync(dir, { recursive: true, force: true });
  return { ms: Date.now() - t0, out: r.stdout + r.stderr };
}

{
  const p = stand("qemu-system-stand-in", 4);
  await new Promise((r) => setTimeout(r, 300));
  const r = stop(p.pid, 20);
  check(r.ms >= 2500 && r.ms < 12000 && !alive(p.pid), `waits for the emulator process to exit (took ${r.ms} ms)`);
  check(r.out.includes("rc=0"), "and succeeds");
}
{
  const p = stand("not-the-thing", 6);
  await new Promise((r) => setTimeout(r, 300));
  const r = stop(p.pid, 20);
  check(r.ms < 2500 && alive(p.pid), `a process that is not an emulator is not waited for (${r.ms} ms)`);
  process.kill(p.pid);
}
{
  const p = stand("emulator-stand-in", 30);
  await new Promise((r) => setTimeout(r, 300));
  const r = stop(p.pid, 2);
  check(r.ms >= 1800 && r.ms < 8000 && alive(p.pid), `gives up after the wait (${r.ms} ms)`);
  check(r.out.includes("still running after 2s") && r.out.includes("rc=0"), "says so, and still succeeds");
  process.kill(p.pid);
}
{
  const r = stop("", 20);
  check(r.ms < 2500 && r.out.includes("rc=0"), "no recorded pid: nothing to wait for");
}

if (failures.length) {
  console.error(`android-e2e emulator-stop selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e emulator-stop selftest: ok");
