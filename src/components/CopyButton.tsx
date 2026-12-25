import { useState, type ReactNode } from "react";
import { CheckIcon } from "./icons";
import { browserCopy } from "../lib/clipboard";
import { errorText } from "../lib/ipc";
import { isRemoteApp } from "../lib/platform";
import { useStore } from "../lib/store";

/** A copy failed: show the text to copy by hand. The phone app has no such dialog and says so. */
export function copyFailed(text: string, e: unknown) {
  const st = useStore.getState();
  if (isRemoteApp()) st.setToast(`Could not copy: ${errorText(e)}`);
  else st.setManualCopy(text);
}

/** Copy to the clipboard; when that is refused, offers the text (`copyFailed`) and resolves false. */
export async function copyText(text: string): Promise<boolean> {
  try {
    await browserCopy(text);
    return true;
  } catch (e) {
    copyFailed(text, e);
    return false;
  }
}

/** A text link, or with `icon` a small square icon button labelled by `label`. */
export function CopyButton({
  text,
  label = "Copy",
  icon,
}: {
  text: string | (() => string);
  label?: string;
  icon?: ReactNode;
}) {
  const [done, setDone] = useState(false);
  const onClick = async () => {
    if (!(await copyText(typeof text === "function" ? text() : text))) return;
    setDone(true);
    setTimeout(() => setDone(false), 1200);
  };
  if (icon) {
    return (
      <button
        className={`flex h-7 w-7 items-center justify-center rounded-md hover:bg-panel-2 hover:text-fg ${done ? "text-ok" : ""}`}
        onClick={onClick}
        title={done ? "Copied" : label}
        aria-label={label}
      >
        {done ? <CheckIcon size={15} /> : icon}
      </button>
    );
  }
  return (
    <button className="hover:text-fg" onClick={onClick}>
      {done ? "Copied" : label}
    </button>
  );
}
