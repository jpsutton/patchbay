import { preferenceWriter } from "./preferenceWriter.ts";

const initial = { defaultSystemPrompt: "", expandReasoning: false };
let saved = initial;
let writes = 0;
const update = preferenceWriter(
  () => saved,
  async () => {
    await Promise.resolve();
    if (++writes === 3) throw new Error("offline");
  },
  (next) => { saved = next; },
);

const results = await Promise.all([
  update({ defaultSystemPrompt: "Keep this" }),
  update({ expandReasoning: true }),
]);
if (results.some(Boolean) || saved.defaultSystemPrompt !== "Keep this" || !saved.expandReasoning) {
  throw new Error("A second save must preserve the first patch");
}
const [failure, retry] = await Promise.all([
  update({ defaultSystemPrompt: "Rejected" }),
  update({ expandReasoning: false }),
]);
if (failure !== "Error: offline" || retry !== null || saved.defaultSystemPrompt !== "Keep this" || saved.expandReasoning) {
  throw new Error("A failed write must not leak into or block the next patch");
}

const [blur, reset] = await Promise.all([
  update({ defaultSystemPrompt: "Last edit" }),
  update(async () => {
    if (saved.defaultSystemPrompt !== "Last edit") throw new Error("Reset overtook blur");
    return { ...saved, defaultSystemPrompt: "Inherited" };
  }),
]);
if (blur || reset || String(saved.defaultSystemPrompt) !== "Inherited") throw new Error("Reset must follow pending edits");
console.log("preferenceWriter.selftest: ok");
