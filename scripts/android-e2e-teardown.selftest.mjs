/**
 * Run: node scripts/android-e2e-teardown.selftest.mjs
 *
 * pb-20261203-18: the Android e2e left scripts/mock-llm.py running as an orphan (ppid 1) after a run
 * that failed part way. This starts the mock through the script's real `mock_start`, arms the real
 * `test` teardown, ends the run each way that used to leak, and asserts by pid that the mock (and its
 * process group) is gone. A control run that does not arm the teardown must leave it running: a test
 * that cannot fail would prove nothing.
 *
 * pb-20261224-13: the teardown also stops the emulator, found by AVD name, so with the real SDK every run of this
 * test shut down an emulator another checkout's e2e was using. The SDK here is a stub whose adb only logs its calls.
 */
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const alive = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (what, f, ms = 20000) => {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(100)) if (f()) return;
  throw new Error(`timed out: ${what}`);
};
const freePort = () =>
  new Promise((res) => {
    const s = createServer().listen(0, "127.0.0.1", () => {
      const { port } = s.address();
      s.close(() => res(port));
    });
  });

/** Logs its arguments to adb.log beside itself; `devices` prints only the header, so no emulator is found. */
const ADB_STUB = `#!/bin/sh
echo "$*" >>"$0.log"
[ "$1" != devices ] || echo "List of devices attached"
`;

/** Run `body` in bash after the mock started via the real path; resolves with { pid, child, ready }. */
async function run(label, body, { arm }) {
  const dir = mkdtempSync(join(tmpdir(), "pb-e2e-teardown-"));
  const sdk = join(dir, "sdk");
  mkdirSync(join(sdk, "platform-tools"), { recursive: true });
  writeFileSync(join(sdk, "platform-tools", "adb"), ADB_STUB, { mode: 0o755 });
  const env = {
    ...process.env,
    PATCHBAY_E2E_DIR: dir,
    PATCHBAY_E2E_PYTHON: "python3",
    PATCHBAY_E2E_MOCK_PORT: String(await freePort()),
    PATCHBAY_E2E_ISOLATE: "", // an isolated teardown also releases this checkout's port reservation under ~/.cache
    ANDROID_HOME: sdk,
    ANDROID_SDK_ROOT: sdk,
    ANDROID_AVD_HOME: join(dir, "avd"), // use_env creates it
  };
  const script = `set -euo pipefail
source scripts/android-e2e.sh
mkdir -p "$E2E_DIR"
mock_start
${arm ? "arm_test_teardown" : ""}
echo READY
${body}`;
  const child = spawn("bash", ["-c", script], { cwd: root, env, stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => (out += d));
  child.stderr.on("data", (d) => (out += d));
  const exited = new Promise((r) => child.on("exit", (code, sig) => r({ code, sig })));
  await until(`${label}: mock started`, () => out.includes("READY") || child.exitCode !== null);
  const pid = Number(readFileSync(join(dir, "mock.pid"), "utf8"));
  return { dir, pid, child, exited, out: () => out };
}

const failures = [];
const check = (ok, msg) => {
  if (!ok) failures.push(msg);
  console.log(`${ok ? "ok  " : "FAIL"} ${msg}`);
};

/** The armed teardown went through the stub adb and killed no emulator. Without a JDK 21 it stops before adb. */
async function checkAdb(label, r) {
  const log = join(r.dir, "sdk", "platform-tools", "adb.log");
  const noJdk = () => r.out().includes("no JDK 21");
  await until(`${label}: adb called`, () => existsSync(log) || noJdk(), 5000).catch(() => {});
  if (!existsSync(log) && noJdk()) return console.log(`skip ${label}: no JDK 21, so the teardown never reached adb`);
  const calls = existsSync(log) ? readFileSync(log, "utf8") : "";
  check(calls.includes("devices"), `${label}: the teardown used the stub adb`);
  check(!calls.includes("emu kill"), `${label}: no emulator was killed`);
}

// Control: no teardown armed, the shell ends, the mock lives on. Then clean it up.
{
  const r = await run("control", "exit 0", { arm: false });
  await r.exited;
  await sleep(500);
  check(alive(r.pid), "control: without the teardown the mock survives (the test can fail)");
  spawnSync("kill", ["--", `-${r.pid}`]);
  await until("control cleanup", () => !alive(r.pid));
  rmSync(r.dir, { recursive: true, force: true });
}

// A run that fails part way: set -e ends the shell, the EXIT trap stops the mock.
{
  const r = await run("failing run", "false", { arm: true });
  await r.exited;
  await until("failing run: mock gone", () => !alive(r.pid), 15000).catch(() => {});
  check(!alive(r.pid), "a failing run leaves no mock-llm.py");
  await checkAdb("failing run", r);
  rmSync(r.dir, { recursive: true, force: true });
}

// A timeout (SIGTERM) and Ctrl-C (SIGINT) while the run is busy.
for (const sig of ["SIGTERM", "SIGINT"]) {
  const r = await run(sig, "sleep 60 & wait", { arm: true });
  check(alive(r.pid), `${sig}: the mock is up before the signal`);
  r.child.kill(sig);
  await r.exited;
  await until(`${sig}: mock gone`, () => !alive(r.pid), 15000).catch(() => {});
  check(!alive(r.pid), `${sig} leaves no mock-llm.py`);
  await checkAdb(sig, r);
  rmSync(r.dir, { recursive: true, force: true });
}

if (failures.length) {
  console.error(`android-e2e teardown selftest: ${failures.length} failed`);
  process.exit(1);
}
console.log("android-e2e teardown selftest: ok");
// The interrupted runs leave an orphaned `sleep 60` that holds their output pipes; do not wait for it.
process.exit(0);
