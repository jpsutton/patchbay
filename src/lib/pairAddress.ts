/** Which bound address Settings → Browser access offers a new device (pb-20261212-22). */

/** An address only this computer can open: 127.x.x.x or [::1]. */
export function isLoopbackUrl(url: string): boolean {
  return /^http:\/\/(127\.\d+\.\d+\.\d+|\[::1\])[:/]/.test(url);
}

/**
 * The address to pair on. The user's choice counts only while it is still bound: when it has gone
 * the answer is null, so another one is never used without them picking it. Before any choice, it
 * is the first address another computer can reach, else loopback.
 */
export function pairAddress(urls: string[], chosen: string | null): string | null {
  if (chosen !== null) return urls.includes(chosen) ? chosen : null;
  return urls.find((u) => !isLoopbackUrl(u)) ?? urls[0] ?? null;
}
