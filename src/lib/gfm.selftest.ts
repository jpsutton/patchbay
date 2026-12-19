/**
 * Run: node --experimental-strip-types src/lib/gfm.selftest.ts
 */
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import ReactMarkdown from "react-markdown";
import { gfmPlugin } from "./gfm.ts";

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) throw new Error(`gfm selftest failed: ${msg}`);
}
const html = (md: string) => renderToStaticMarkup(createElement(ReactMarkdown, { remarkPlugins: [[...gfmPlugin]] }, md));

const status = "Session status: state=done | ask=none | ledger=~/.hub/a.md, prs=~/b.md | leftovers=worktree ~/.hub/x, ~200k tokens";
assert(!html(status).includes("<del>"), "single tildes in a status line must not strike");
assert(html(status).includes("~/.hub/a.md, prs=~/b.md"), "status line text kept verbatim");
assert(!html("used ~200k~ tokens").includes("<del>"), "~text~ is not strikethrough");
assert(html("a ~~real~~ strike").includes("<del>real</del>"), "~~double~~ still strikes");
console.log("gfm selftest ok");
