import { useState } from "react";
import { Row } from "./PreferencesPage";
import { Toggle } from "../components/Toggle";
import { clearLog, loadLog, logText } from "../lib/dictation";
import { useStore } from "../lib/store";

/** Hold-to-talk dictation on the phone: the send behaviour and the run log (numbers only, never what was said). */
export function DictationSettings() {
  const autoSend = useStore((s) => s.prefs.dictationAutoSend);
  const update = useStore((s) => s.updatePrefs);
  const setToast = useStore((s) => s.setToast);
  const [runs, setRuns] = useState(() => loadLog().length);
  const btn = "rounded-md border border-border px-2.5 py-1 text-[13px] text-muted hover:bg-panel-2/60 hover:text-fg disabled:opacity-40";
  return (
    <>
      <Row label="Send when I let go" hint="Off: the transcript waits in the box so you can check it first. On: it is sent as soon as you release the mic button. Uses the phone's speech recognizer; on many phones audio goes to Google.">
        <Toggle
          label="Send when I let go"
          checked={autoSend}
          onChange={(v) => void update({ dictationAutoSend: v }).then((err) => err && setToast(err))}
        />
      </Row>
      <Row label="Dictation log" hint={`Timings and counts for the last ${runs} of up to 50 presses, kept on this phone. It never holds what you said. Copy it to share how dictation behaved.`}>
        <div className="flex gap-2">
          <button
            className={btn}
            disabled={runs === 0}
            onClick={() =>
              void navigator.clipboard.writeText(logText()).then(
                () => setToast("Dictation log copied"),
                () => setToast("Could not copy the dictation log"),
              )
            }
          >
            Copy
          </button>
          <button
            className={btn}
            disabled={runs === 0}
            onClick={() => {
              clearLog();
              setRuns(0);
            }}
          >
            Clear
          </button>
        </div>
      </Row>
    </>
  );
}
