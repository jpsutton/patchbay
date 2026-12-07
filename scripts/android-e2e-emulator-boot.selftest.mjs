/**
 * Run: node scripts/android-e2e-emulator-boot.selftest.mjs
 *
 * pb-20261207-07: the emulator boot wait was bounded in iterations only, and each adb call was not
 * bounded at all, so with no emulator behind a stale adb serial a pre-push run sat for 27 minutes at
 * ~0 CPU holding the e2e lock. This sources the script's real `adb_bounded`, `take_lock` and
 * `emulator_start` against a fake SDK/AVD/adb: a hanging adb is cut off, and an emulator that exits
 * ends the boot wait at once with a clear message and no lock left behind.
 */
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const failures = [];
const check = (ok, msg) => {
  if (!ok) failures.push(msg);
  console.log(`${ok ? "ok  " : "FAIL"} ${msg}`);
};

const dir = mkdtempSync(join(tmpdir(), "pb-e2e-boot-"));
const bin = join(dir, "bin");
const sdk = join(dir, "sdk");
const avd = join(dir, "avd");
const e2e = join(dir, "e2e");
mkdirSync(bin);
mkdirSync(join(sdk, "emulator"), { recursive: true });
mkdirSync(join(avd, "patchbay-e2e.avd"), { recursive: true });
const exe = (path, body) => {
  writeFileSync(path, body);
  chmodSync(path, 0o755);
};
// adb that stalls like one holding a dead transport; an emulator that exits at once.
exe(join(bin, "adb"), "#!/bin/sh\nexec sleep 2\n");
exe(join(sdk, "emulator", "emulator"), "#!/bin/sh\nexit 0\n");
const env = { ...process.env, ANDROID_HOME: sdk, ANDROID_AVD_HOME: avd, PATCHBAY_E2E_DIR: e2e, PATH: `${bin}:/usr/bin:/bin` };

// adb_bounded: one second, not the fake adb's two.
{
  const t0 = Date.now();
  const r = spawnSync("bash", ["-c", 'set -euo pipefail; source scripts/android-e2e.sh; if adb_bounded 1 devices; then echo bounded-failed; else echo rc=$?; fi'], {
    cwd: root,
    encoding: "utf8",
    env,
  });
  const ms = Date.now() - t0;
  check(ms < 10_000, `adb_bounded cuts a hanging adb off (took ${ms} ms)`);
  check(/rc=[1-9]/.test(r.stdout), `and reports it as a failure (${r.stdout.trim()})`);
}

// A dead emulator: the boot wait must end with a message, not run out its deadline, and the lock goes.
{
  const script = `set -euo pipefail
source scripts/android-e2e.sh
mkdir -p "$E2E_DIR"
cmd=emulator
take_lock start
emulator_start 1 0`;
  const t0 = Date.now();
  const r = spawnSync("bash", ["-c", script], { cwd: root, encoding: "utf8", env, timeout: 120_000 });
  const ms = Date.now() - t0;
  const out = r.stdout + r.stderr;
  check(r.status !== 0, `a dead emulator fails the boot wait (exit ${r.status}, signal ${r.signal})`);
  check(/the emulator exited/.test(out), `and says why (${out.trim().split("\n").pop()})`);
  check(ms < 30_000, `within a bounded time (took ${ms} ms)`);
  check(!existsSync(join(e2e, "lock")), "the lock is released on that failure");
}

rmSync(dir, { recursive: true, force: true });

if (failures.length) {
  console.error(`android-e2e emulator-boot selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e emulator-boot selftest: ok");
