/**
 * The copy / read aloud row under a message must be reachable on every input (pb-20261117-21).
 * Run: node --experimental-strip-types src/lib/actionRows.selftest.ts
 *
 * Tailwind 4 wraps `group-hover:` in `@media (hover: hover)`: on a screen whose primary input cannot hover
 * the hover-revealed row never appears. These checks pin (1) the CSS that shows `.action-row` there, (2) that
 * the two message rows (chat reply, Code agent reply) still carry `action-row` and both buttons, and (3) that no
 * other hover-revealed row appears without `action-row` (or a keyboard way in) unnoticed.
 */
// @ts-expect-error node:fs is not part of the app tsconfig
import { readFileSync, readdirSync, statSync } from "node:fs";

function assert(ok: unknown, msg: string): asserts ok {
  if (!ok) throw new Error(`actionRows selftest failed: ${msg}`);
}
const read = (rel: string): string => readFileSync(new URL(rel, import.meta.url), "utf8");

// (1) The CSS: on a screen that cannot hover, the row is shown, outside any @layer so it beats the opacity-0 utility.
const css = read("../index.css");
const rule = /@media\s*\(hover:\s*none\)\s*\{\s*\.action-row\s*\{\s*opacity:\s*1;?\s*\}\s*\}/.exec(css);
assert(rule, "index.css has no `@media (hover: none) { .action-row { opacity: 1 } }`");
// Unlayered = at brace depth 0 (a rule inside `@layer x { ... }` would lose to the layered opacity-0 utility's priority rules the other way round).
const depth = [...css.slice(0, rule.index).replace(/\/\*[\s\S]*?\*\//g, "")].reduce((d, c) => d + (c === "{" ? 1 : c === "}" ? -1 : 0), 0);
assert(depth === 0, `the rule must not sit inside a block such as an @layer (depth ${depth})`);
assert(/\.action-row\s*\{\s*opacity:\s*1;?\s*\}/.test(read("../remote/remote.css")), "the phone shows the row always");

// (2) The Code agent reply row: Read aloud and Copy Markdown, in a row that carries `action-row`.
const code = read("../code/CodeView.tsx");
const agent = code.slice(code.indexOf("function AgentEntry"), code.indexOf("type Permission"));
assert(agent.length > 100, "AgentEntry not found");
const row = agent.slice(agent.indexOf("action-row"));
assert(agent.includes("action-row"), "the Code agent reply's row lost its action-row class");
assert(/<ReadAloudButton id=\{speechId\} text=\{text\} \/>/.test(row), "the Code agent reply has no Read aloud button in its action row");
assert(/<CopyButton text=\{text\} label="Copy Markdown"/.test(row), "the Code agent reply has no Copy Markdown button in its action row");
assert(/settled && text\.trim\(\)/.test(agent), "the row shows for every settled reply with text");

// The chat reply row, the same two buttons.
const chat = read("../chat/ChatView.tsx");
const reply = chat.slice(chat.indexOf("action-row mt-2"));
assert(reply.includes("<ReadAloudButton id={m.id} text={m.content} />"), "the chat reply has no Read aloud button");
assert(reply.includes('label="Copy Markdown"'), "the chat reply has no Copy Markdown button");

// (3) A hover-revealed row (opacity-0 + group-hover:opacity-100) anywhere else needs `action-row` or a keyboard way in.
function walk(dir: string, out: string[] = []): string[] {
  for (const name of readdirSync(new URL(dir, import.meta.url))) {
    const rel = `${dir}${name}`;
    if (statSync(new URL(rel, import.meta.url)).isDirectory()) walk(`${rel}/`, out);
    else if (rel.endsWith(".tsx")) out.push(rel);
  }
  return out;
}
const known = new Set(["../code/PaneHost.tsx", "../code/CodeSidebar.tsx"]); // drag handles and a sidebar row's buttons, reachable by focus
for (const file of walk("../")) {
  if (known.has(file)) continue;
  const src = read(file);
  for (const m of src.matchAll(/className=(?:"([^"]*)"|\{`([^`]*)`\})/g)) {
    const cls = m[1] ?? m[2] ?? "";
    if (cls.includes("group-hover:opacity-100")) {
      assert(cls.includes("action-row"), `${file}: a hover-revealed row without action-row: ${cls.slice(0, 90)}`);
    }
  }
}

console.log("actionRows selftest: ok");
