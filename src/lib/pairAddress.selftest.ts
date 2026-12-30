/** Run: node --experimental-strip-types src/lib/pairAddress.selftest.ts */
import assert from "node:assert/strict";
import { isLoopbackUrl, pairAddress } from "./pairAddress.ts";

const LAN = "http://192.168.1.5:4420/";
const VPN = "http://10.147.17.2:4420/";
const VPN6 = "http://[fd00::7]:4420/";
const LO = "http://127.0.0.1:4420/";
const LO6 = "http://[::1]:4420/";

assert.deepEqual([LO, LO6, "http://127.0.0.2:4420/"].map(isLoopbackUrl), [true, true, true]);
assert.deepEqual([LAN, VPN, VPN6, "http://[::1234]:4420/"].map(isLoopbackUrl), [false, false, false, false]);

assert.equal(pairAddress([LO, LAN, VPN], null), LAN, "the first one another computer can reach");
assert.equal(pairAddress([VPN, LAN, LO], null), VPN, "in whatever order they come");
assert.equal(pairAddress([LO6, VPN6], null), VPN6, "IPv6 loopback is skipped too");
assert.equal(pairAddress([LO], null), LO, "loopback when there is nothing else");
assert.equal(pairAddress([], null), null);
assert.equal(pairAddress([LAN, VPN], VPN), VPN, "the choice wins over the order");
assert.equal(pairAddress([LAN], VPN), null, "a choice that disappeared is not replaced silently");
assert.equal(pairAddress([LAN, VPN], VPN), VPN, "and counts again when it is back");

console.log("pairAddress selftest ok");
