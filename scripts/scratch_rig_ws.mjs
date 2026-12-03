#!/usr/bin/env node
// WebSocket driver for scratch_rig.py gateway mode. Same protocol as
// scripts/android-e2e/daemon.mjs (seed / approve), plus `pending` which starts
// the seeded Code session and prompts `!ask` so a joined client sees a
// pending question.
//
//   scratch_rig_ws.mjs seed    --ws URL --token-file F --name N --listen ADDR --mock-url URL --project DIR
//   scratch_rig_ws.mjs pending --ws URL --token-file F [--title TITLE] [--timeout SECS]
//   scratch_rig_ws.mjs approve --ws URL --token-file F --phone NAME [--timeout SECS]
//   scratch_rig_ws.mjs status  --ws URL --token-file F
//   scratch_rig_ws.mjs leave   --ws URL --token-file F
//
// Passphrase for seed comes from E2E_PASSPHRASE (not argv). Needs Node 22+.

import { readFileSync } from "node:fs";

export const CHAT_TITLE = "Rig gateway chat";
export const SESSION_TITLE = "Rig gateway pending ask";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function flags(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith("--")) throw new Error(`unexpected argument ${a}`);
    out[a.slice(2)] = argv[++i];
  }
  return out;
}

function need(f, ...names) {
  for (const n of names) if (!f[n]) throw new Error(`--${n} is required`);
}

class Client {
  #ws;
  #next = 1;
  #pending = new Map();
  #channels = new Map();

  static async open(url, token) {
    const c = new Client();
    // The daemon checks the token in the upgrade request (web.rs), as a subprotocol.
    const hex = Buffer.from(token).toString("hex");
    c.#ws = new WebSocket(url, ["patchbay.v1", `patchbay.auth.${hex}`]);
    await new Promise((resolve, reject) => {
      c.#ws.addEventListener("error", () => reject(new Error(`cannot reach ${url}`)), { once: true });
      c.#ws.addEventListener("open", resolve, { once: true });
    });
    const ready = new Promise((resolve, reject) => {
      c.#ws.addEventListener("message", (ev) => {
        const m = JSON.parse(ev.data);
        if (m.authError) reject(new Error(m.authError));
        else if (m.ready) resolve();
        else c.#dispatch(m);
      });
      setTimeout(() => reject(new Error("the daemon never said ready")), 10_000);
    });
    await ready;
    return c;
  }

  #dispatch(m) {
    if (m.id != null && this.#pending.has(m.id)) {
      const p = this.#pending.get(m.id);
      this.#pending.delete(m.id);
      if (m.err !== undefined) p.reject(new Error(m.err));
      else p.resolve(m.ok);
    } else if (m.chan != null) this.#channels.get(m.chan)?.(m.msg);
  }

  call(cmd, args = {}) {
    const id = this.#next++;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      this.#ws.send(JSON.stringify({ id, cmd, args }));
    });
  }

  channel(onMessage) {
    const n = this.#next++;
    this.#channels.set(n, onMessage);
    return `__CHANNEL__:${n}`;
  }

  close() {
    this.#ws.close();
  }
}

async function connect(f) {
  need(f, "ws", "token-file");
  return Client.open(f.ws, readFileSync(f["token-file"], "utf8").trim());
}

async function ensureMesh(c, f) {
  need(f, "name", "listen");
  const pass = process.env.E2E_PASSPHRASE;
  if (!pass) throw new Error("E2E_PASSPHRASE is not set");
  let st = await c.call("mesh_status");
  if (!st.member) {
    await c.call("mesh_set_config", { name: f.name, listen: f.listen });
    await c.call("mesh_create", { passphrase: pass, name: f.name });
    st = await c.call("mesh_status");
  }
  return st;
}

async function ensureModels(c, f) {
  need(f, "mock-url");
  const providers = await c.call("list_providers");
  let provider = providers.find((p) => p.name === "Rig mock");
  if (!provider || provider.baseUrl !== f["mock-url"]) {
    provider = await c.call("save_provider", {
      input: { id: provider?.id, name: "Rig mock", kind: "openai_chat", baseUrl: f["mock-url"], apiKey: "mock-key" },
    });
  }
  const models = await c.call("list_models");
  const model = async (modelId) =>
    models.find((m) => m.providerId === provider.id && m.modelId === modelId) ??
    (await c.call("save_model", {
      input: { providerId: provider.id, modelId, displayName: modelId, vision: true, contextWindow: 128000 },
    }));
  const echo = await model("mock-echo");
  const agent = await model("mock-agent");
  await c.call("set_setting", { key: "default_model", value: echo.id });
  return { echo, agent, providerId: provider.id };
}

async function ensureChat(c, echo) {
  const have = (await c.call("list_conversations")).find((x) => x.title === CHAT_TITLE);
  if (have) return have;
  const conv = await c.call("create_conversation", { modelRef: echo.id });
  const finished = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("the mock model never finished the reply")), 30_000);
    const onEvent = c.channel((ev) => {
      if (ev.type === "done") (clearTimeout(timer), resolve());
      if (ev.type === "error") (clearTimeout(timer), reject(new Error(`chat failed: ${ev.message}`)));
    });
    c.call("send_chat_message", {
      conversationId: conv.id,
      modelRef: echo.id,
      text: "Is this thing on?",
      attachmentIds: [],
      onEvent,
    }).catch(reject);
  });
  await finished;
  await sleep(1500);
  await c.call("update_conversation", { id: conv.id, title: CHAT_TITLE });
  return { ...conv, title: CHAT_TITLE };
}

async function ensureSession(c, f, agentModel) {
  need(f, "project");
  const agent = f.agent ?? "patchbay";
  const have = (await c.call("list_code_sessions")).find((s) => s.title === SESSION_TITLE);
  if (have) return have;
  const s = await c.call("create_code_session", { cwd: f.project, modelRef: agentModel.id, agent });
  await c.call("update_code_session", { id: s.id, title: SESSION_TITLE });
  return { ...s, title: SESSION_TITLE };
}

async function seed(f) {
  const c = await connect(f);
  try {
    const mesh = await ensureMesh(c, f);
    const { echo, agent, providerId } = await ensureModels(c, f);
    const chat = await ensureChat(c, echo);
    const session = await ensureSession(c, f, agent);
    console.log(
      JSON.stringify({
        nodeId: mesh.nodeId,
        meshName: f.name,
        listen: f.listen,
        providerId,
        chat: { id: chat.id, title: CHAT_TITLE },
        session: { id: session.id, title: SESSION_TITLE, agent: f.agent ?? "patchbay" },
      }),
    );
  } finally {
    c.close();
  }
}

/** Start the seeded session and prompt `!ask`; wait until a question is pending. */
async function pending(f) {
  const title = f.title ?? SESSION_TITLE;
  const deadline = Date.now() + Number(f.timeout ?? 60) * 1000;
  const c = await connect(f);
  try {
    const sessions = await c.call("list_code_sessions");
    const s = sessions.find((x) => x.title === title);
    if (!s) throw new Error(`no code session titled ${title}`);
    try {
      await c.call("code_start", { id: s.id });
    } catch (e) {
      if (!String(e.message || e).toLowerCase().includes("already")) throw e;
    }
    await sleep(800);
    // Fire-and-forget: the turn stays open while the question is pending.
    c.call("code_prompt", {
      id: s.id,
      text: "!ask",
      attachmentIds: [],
      mentions: [],
    }).catch((e) => console.error(`code_prompt: ${e.message}`));
    for (;;) {
      const liveMap = await c.call("code_live", {});
      const row = liveMap?.[s.id] || {};
      const questions = [...(row.questions || [])];
      const permissions = [...(row.permissions || [])];
      if (questions.length || permissions.length) {
        console.log(JSON.stringify({ sessionId: s.id, title, questions, permissions }));
        return;
      }
      if (Date.now() > deadline) {
        throw new Error(`no pending question/approval on ${title} within ${f.timeout ?? 60}s`);
      }
      await sleep(400);
    }
  } finally {
    c.close();
  }
}

async function approve(f) {
  need(f, "phone");
  // Default: only role=remote (phone clients). `--role any` also accepts a full-member
  // join request with the same name (useful for local proofs without an emulator).
  const roleMode = f.role ?? "remote";
  const accept = (p) => p.name === f.phone && (roleMode === "any" || p.role === roleMode);
  const memberOk = (m) =>
    m.name === f.phone &&
    m.state !== "offline" &&
    m.state !== "removed" &&
    (roleMode === "any" || m.role === roleMode);
  const c = await connect(f);
  const deadline = Date.now() + Number(f.timeout ?? 90) * 1000;
  const refused = new Set();
  try {
    for (;;) {
      const st = await c.call("mesh_status");
      for (const p of st.pending ?? []) {
        if (accept(p)) {
          console.error(`approving ${p.name} role=${p.role ?? "computer"} (code ${p.code})`);
          await c.call("mesh_approve", { nodeId: p.nodeId });
        } else if (!refused.has(p.nodeId)) {
          refused.add(p.nodeId);
          console.error(
            `ignoring a request from ${p.name} (${p.role}); only "${f.phone}" with role mode ${roleMode} is approved here`,
          );
        }
      }
      const m = (st.members ?? []).find(memberOk);
      if (m) {
        console.log(JSON.stringify({ phone: m.name, nodeId: m.nodeId, state: m.state, role: m.role ?? null }));
        return;
      }
      if (Date.now() > deadline) throw new Error(`${f.phone} did not join within ${f.timeout ?? 90}s`);
      await sleep(300);
    }
  } finally {
    c.close();
  }
}

async function status(f) {
  const c = await connect(f);
  try {
    const st = await c.call("mesh_status");
    console.log(
      JSON.stringify({
        member: st.member,
        nodeId: st.nodeId,
        name: st.name,
        port: st.port,
        listen: st.listen,
        members: (st.members ?? []).map((m) => ({ name: m.name, role: m.role ?? "computer", state: m.state })),
        pending: (st.pending ?? []).map((p) => ({ name: p.name, role: p.role, code: p.code })),
      }),
    );
  } finally {
    c.close();
  }
}

async function leave(f) {
  const c = await connect(f);
  try {
    await c.call("mesh_leave", {});
    console.log(JSON.stringify({ left: true }));
  } finally {
    c.close();
  }
}

const [cmd, ...rest] = process.argv.slice(2);
const commands = { seed, pending, approve, status, leave };
if (!commands[cmd]) {
  console.error("usage: scratch_rig_ws.mjs seed|pending|approve|status|leave --ws URL --token-file FILE ...");
  process.exit(2);
}
commands[cmd](flags(rest)).catch((e) => {
  console.error(`scratch_rig_ws.mjs ${cmd}: ${e.message}`);
  process.exit(1);
});
