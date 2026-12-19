import remarkGfm from "remark-gfm";

// remark-gfm 4 strikes through single ~text~ by default. Agents write ~ for a home dir or
// "approximately" (`ledger=~/a, prs=~/b`, `~200k`), and two of them in one paragraph struck
// the text between. Only ~~double~~ strikes.
export const gfmPlugin = [remarkGfm, { singleTilde: false }] as const;
