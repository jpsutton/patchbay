/**
 * Run: node scripts/android-e2e-install-verify.selftest.mjs
 *
 * pb-20261212-19: the runner reported matching build stamps while the installed APK differed. This sources the
 * script's real `intended_apk`, `apk_state` and `cmd_install` against a fake `adb` on PATH (two emulators: the
 * owned AVD and another one) and asserts on the installed bytes. Cases: fresh, matching (read-only, no install),
 * stale same-version, unreadable, failed reinstall (error and silent no-op), stale build output, wrong-checkout
 * stamp, and that the other device is never addressed beyond its AVD-name query.
 */
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const tmp = mkdtempSync(join(tmpdir(), "pb-e2e-verify-"));
const bin = join(tmp, "bin");
const fake = join(tmp, "fake");
const state = join(tmp, "state");
for (const d of [bin, fake]) spawnSync("mkdir", ["-p", d]);
writeFileSync(
  join(bin, "adb"),
  `#!/usr/bin/env bash
echo "serial=\${ANDROID_SERIAL:-} args=$*" >>"${fake}/log"
if [ "\${1:-}" = -s ]; then s=$2; shift 2; [ "$s" = emulator-5554 ] && n=patchbay-e2e || n=someone-elses; [ "$*" = "emu avd name" ] && { echo $n; exit 0; }; fi
case "$1 $2" in
  "devices ") printf 'List of devices attached\\nemulator-5554\\tdevice\\nemulator-5556\\tdevice\\n' ;;
  "shell pm") [ -n "\${FAKE_PM_FAIL:-}" ] && exit 1; [ -f "${fake}/installed" ] && echo "package:/data/app/base.apk"; exit 0 ;;
  "pull /data/app/base.apk") [ -n "\${FAKE_PULL_FAIL:-}" ] && exit 1; cp "${fake}/installed" "$3" ;;
  "shell am") ;;
  *) if [ "$1" = install ]; then [ -n "\${FAKE_INSTALL_FAIL:-}" ] && exit 1; [ -n "\${FAKE_INSTALL_NOOP:-}" ] || cp "\${@: -1}" "${fake}/installed"; fi ;;
esac
`,
);
chmodSync(join(bin, "adb"), 0o755);
const apkA = join(tmp, "a.apk");
const apkB = join(tmp, "b.apk");
writeFileSync(apkA, "version 1 contents A");
writeFileSync(apkB, "version 1 contents B");

const sh = (body, env = {}) =>
  spawnSync(
    "bash",
    [
      "-c",
      `set -euo pipefail
source scripts/android-e2e.sh
use_env() { :; }
stamp_write apk 1.0 "${apkB}"
${body}`,
    ],
    { cwd: root, encoding: "utf8", env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, PATCHBAY_E2E_DIR: state, ...env } },
  );
const installed = () => (existsSync(join(fake, "installed")) ? readFileSync(join(fake, "installed"), "utf8") : null);
const reset = (content) => {
  rmSync(join(fake, "installed"), { force: true });
  rmSync(join(fake, "log"), { force: true });
  if (content !== null) writeFileSync(join(fake, "installed"), content);
};
const failures = [];
const check = (ok, msg, extra = "") => {
  if (!ok) failures.push(msg);
  console.log(`${ok ? "ok  " : "FAIL"} ${msg}${ok ? "" : "\n" + extra}`);
};
const install = "intended_apk; cmd_install";
const B = "version 1 contents B";

reset(null);
let r = sh(install);
check(r.status === 0 && installed() === B, "fresh: missing package is installed and verified", r.stderr);

reset(B);
r = sh('intended_apk; use_serial; apk_state');
check(r.status === 0 && r.stdout.trim() === "match", "matching: reported as match", r.stdout + r.stderr);
check(!/args=(-s \S+ )?install|force-stop/.test(readFileSync(join(fake, "log"), "utf8")), "matching: state check never installs (status stays read-only)");

reset("version 1 contents A");
r = sh(install);
check(r.status === 0 && installed() === B, "stale same-version: mismatched bytes are reinstalled and verified", r.stderr);

reset("version 1 contents A");
r = sh('intended_apk; use_serial; apk_state');
check(r.stdout.trim() === "differs", "stale: apk_state says differs", r.stdout);

reset(B);
r = sh('intended_apk; use_serial; apk_state', { FAKE_PULL_FAIL: "1" });
check(r.stdout.trim() === "unreadable", "unreadable: failed pull is not a match", r.stdout);
r = sh('intended_apk; use_serial; apk_state', { FAKE_PM_FAIL: "1" });
check(r.stdout.trim() === "unreadable", "unreadable: failed pm query is not a match", r.stdout);
reset("version 1 contents A");
r = sh(install, { FAKE_PULL_FAIL: "1" });
check(r.status !== 0 && /unreadable after install/.test(r.stderr), "unreadable after install fails the run", r.stderr);

reset("version 1 contents A");
r = sh(install, { FAKE_INSTALL_FAIL: "1" });
check(r.status !== 0 && installed() === "version 1 contents A", "failed reinstall fails the run", r.stderr);
r = sh(install, { FAKE_INSTALL_NOOP: "1" });
check(r.status !== 0 && /differs after install/.test(r.stderr), "silent no-op reinstall fails the run", r.stderr);

reset(null);
r = sh(`echo changed >>"${apkB}"; ${install}`);
check(r.status !== 0 && /stale output/.test(r.stderr) && installed() === null, "stale build output is refused before install", r.stderr);
writeFileSync(apkB, B);

reset(null);
r = sh(`sed -i.bak 's|^repo=.*|repo=/elsewhere|' "$E2E_DIR/stamp/apk"; ${install}`);
check(r.status !== 0 && /not this checkout/.test(r.stderr) && installed() === null, "wrong-checkout stamp is refused before install", r.stderr);

reset("version 1 contents A");
sh(install);
const l = readFileSync(join(fake, "log"), "utf8");
check(!/serial=emulator-5556/.test(l) && !/-s emulator-5556 (?!emu avd name)/.test(l), "other device is only asked its AVD name", l);

rmSync(tmp, { recursive: true, force: true });
if (failures.length) {
  console.error(`android-e2e install-verify selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e install-verify selftest: ok");
