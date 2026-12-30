import { readText as nativeRead, writeText as nativeWrite } from "@tauri-apps/plugin-clipboard-manager";
import { isWeb } from "./platform";

// The app's webviews can't be relied on to read the clipboard (WebKitGTK denies it), so the
// native app goes through the clipboard plugin. A browser served by patchbayd, or the dev fake
// backend, uses the browser's own clipboard.
const native = () => "__TAURI_INTERNALS__" in window && !isWeb();

/** The older copy command. It needs no secure page, only a tap or key press. */
function copyBySelection(text: string): boolean {
  const before = document.activeElement as HTMLElement | null;
  const box = document.createElement("textarea");
  box.value = text;
  box.readOnly = true; // no on-screen keyboard
  // 16px: Safari on iOS zooms in on a focused field with smaller text.
  box.style.cssText = "position:fixed;top:0;left:0;opacity:0;font-size:16px";
  document.body.appendChild(box);
  try {
    box.focus({ preventScroll: true });
    box.setSelectionRange(0, text.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    box.remove();
    before?.focus?.({ preventScroll: true });
  }
}

/** Copy from a page. A page opened over plain HTTP (Browser access) has no `navigator.clipboard`. */
export async function browserCopy(text: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(text);
  } catch (e) {
    if (!copyBySelection(text)) throw e;
  }
}

export async function copyText(text: string): Promise<void> {
  if (native()) {
    try {
      return await nativeWrite(text);
    } catch {
      /* fall back to the browser's clipboard */
    }
  }
  await browserCopy(text);
}

export async function pasteText(): Promise<string> {
  if (native()) {
    try {
      return (await nativeRead()) ?? "";
    } catch {
      /* fall back to the browser's clipboard */
    }
  }
  return navigator.clipboard.readText();
}
