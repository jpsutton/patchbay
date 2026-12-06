/**
 * Run: node --experimental-strip-types src/lib/updateLogic.selftest.ts
 */
import { checkMessage, runCheck, subscribe, type UpdateInfo } from "./updateLogic.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`updateLogic.selftest: ${msg}`);
}

const info: UpdateInfo = { version: "0.30.1", notes: null };
let support = true;
const mk = (check: () => Promise<UpdateInfo | null>, start: UpdateInfo | null = null) => {
  const st = { available: start };
  return { st, deps: { check, setAvailable: (u: UpdateInfo | null) => void (st.available = u), errorText: (e: unknown) => String(e), supported: async () => support } };
};

// available / current
let t = mk(async () => info);
let r = await runCheck(t.deps);
assert(r.kind === "available" && t.st.available === info, "available result sets state");
assert(checkMessage(r).includes("0.30.1"), "available message names the version");
t = mk(async () => null, info);
r = await runCheck(t.deps);
assert(r.kind === "current" && t.st.available === null, "no update is 'current'");
assert(checkMessage(r) === "Patchbay is up to date.", "current message");

// a build that updates through a package manager is never 'up to date'
support = false;
t = mk(async () => null);
r = await runCheck(t.deps);
assert(r.kind === "unsupported" && !checkMessage(r).includes("up to date"), "package-manager install is 'unsupported', not 'up to date'");
support = true;

// offline must NEVER read as up to date
t = mk(async () => { throw "offline"; });
r = await runCheck(t.deps);
assert(r.kind === "failed", "a failed check is 'failed', not 'current'");
assert(!checkMessage(r).includes("up to date") && checkMessage(r).includes("offline"), "failure message is not 'up to date'");
// failure keeps the offer by default; clearOnFail drops it (pending already consumed)
t = mk(async () => { throw "offline"; }, info);
await runCheck(t.deps);
assert(t.st.available === info, "background failure keeps a still-valid offer");
await runCheck(t.deps, { clearOnFail: true });
assert(t.st.available === null, "clearOnFail drops the offer");

// remount leaves exactly one listener
let n = 0;
const live = () => n;
const listen = (_h: () => void) => { n++; return Promise.resolve(() => void n--); };
const settle = () => new Promise((res) => setTimeout(res, 0));
const off1 = subscribe(listen, () => {});
await settle();
off1();
const off2 = subscribe(listen, () => {});
await settle();
assert(live() === 1, `remount leaves one listener, got ${live()}`);
off2();
assert(live() === 0, "unmount removes the listener");
// unmount before the listen promise settles must still unlisten
const off3 = subscribe(listen, () => {});
off3();
await settle();
assert(live() === 0, "cleanup before listen settles still unlistens");
console.log("updateLogic.selftest: ok");
