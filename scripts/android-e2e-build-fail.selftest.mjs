/**
 * Run: node scripts/android-e2e-build-fail.selftest.mjs
 *
 * pb-20261224-21: a build that failed, or ended without an APK, was still stamped as built, so the run went on and
 * failed later with "no recorded APK digest" while the real error was lost. This sources the script's real
 * `build_apk`, `build_node` and `cmd_build` and runs them in a temporary folder with stand-ins for the build tools.
 */
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
let failed = false;

/** Runs `build all`, inside `||` as `test` does, with a stand-in `tauri` and `cargo`; returns the exit code, output and what was stamped. */
function build({ tauri, cargo = "exit 0", pnpm = "return 0" }) {
  const dir = mkdtempSync(join(tmpdir(), "pb-e2e-build-"));
  mkdirSync(join(dir, "remote/src-tauri"), { recursive: true });
  mkdirSync(join(dir, "src-tauri"));
  mkdirSync(join(dir, "node_modules/.bin"), { recursive: true });
  const exe = (path, body) => writeFileSync(join(dir, path), `#!/bin/bash\n${body}\n`, { mode: 0o755 });
  exe("node_modules/.bin/tauri", tauri);
  exe("fake-cargo", cargo);
  const script = `
    set -euo pipefail
    source scripts/android-e2e.sh
    cd "${dir}"
    use_env() { :; }
    pnpm() { ${pnpm}; }
    node() { echo 0.0.0; }
    stamp_write() { echo "$1" >>"${dir}/stamped"; }
    cmd_build all || exit 1`;
  const env = { ...process.env, PATCHBAY_E2E_DIR: join(dir, "state"), PATCHBAY_E2E_CARGO: join(dir, "fake-cargo") };
  const r = spawnSync("bash", ["-c", script], { cwd: root, encoding: "utf8", env });
  const s = spawnSync("sort", [join(dir, "stamped")], { encoding: "utf8" });
  rmSync(dir, { recursive: true, force: true });
  return { rc: r.status, out: r.stdout + r.stderr, stamped: s.stdout.split("\n").filter(Boolean).join(",") };
}

function check(name, r, want) {
  const ok = (r.rc === 0) === want.ok && r.stamped === want.stamped && r.out.includes(want.says ?? "");
  if (!ok) failed = true;
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${ok ? "" : `: rc=${r.rc} stamped=${r.stamped}\n${r.out}`}`);
}

const out = "src-tauri/gen/android/app/build/outputs/apk/debug";
const makesApk = `mkdir -p ${out} && echo apk >${out}/app-debug.apk`;
check("a build that worked is stamped", build({ tauri: makesApk }), { ok: true, stamped: "apk,node" });
check("a failed APK build stops the run and shows its error", build({ tauri: "echo gradle broke; exit 1" }), {
  ok: false,
  stamped: "node",
  says: "gradle broke",
});
check("a failed APK build is not hidden by an older APK", build({ tauri: `${makesApk}; exit 1` }), { ok: false, stamped: "node" });
check("a build that made no APK stops the run", build({ tauri: "exit 0" }), {
  ok: false,
  stamped: "node",
  says: "without an APK",
});
check("a failed daemon build stops the run", build({ tauri: makesApk, cargo: "exit 1" }), { ok: false, stamped: "apk" });
check("a failed frontend build stops the run", build({ tauri: makesApk, pnpm: "return 1" }), { ok: false, stamped: "" });
process.exit(failed ? 1 : 0);
