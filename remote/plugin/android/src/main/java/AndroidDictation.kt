package dev.patchbay.remote.platform

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.speech.RecognitionListener
import android.speech.RecognizerIntent
import android.speech.SpeechRecognizer
import android.util.Log

/** What the app hears from a dictation: JSON-ish events `{kind, ...}`. Text rides only on `partial` and `final`. */
typealias DictationEmit = (kind: String, text: String?, code: Int?, reason: String?, runJson: String?) -> Unit

/**
 * Push-to-talk dictation on the phone's own recognizer. The turn-taking is [DictationMachine]; this
 * class owns the Android side (a [SpeechRecognizer] on the main looper, timers) and does what the
 * machine says. Everything runs on the main thread.
 */
class AndroidDictation(private val context: Context, private val emit: DictationEmit) {
    companion object {
        const val TAG = "PBDictation"

        /**
         * How long the recognizer waits after speech before it decides the user is done. Longer than the
         * default so a thinking pause does not end the utterance; the machine listens on past an early END
         * anyway. These are hints, and many recognizers ignore them.
         */
        const val COMPLETE_SILENCE_MS = 2_000L
        const val POSSIBLY_COMPLETE_SILENCE_MS = 1_500L
        const val MINIMUM_LENGTH_MS = 1_000L

        fun available(context: Context) = SpeechRecognizer.isRecognitionAvailable(context)
    }

    private val main = Handler(Looper.getMainLooper())
    private val machine = DictationMachine { SystemClock.elapsedRealtime() }
    private val timers = mutableMapOf<TimerKind, Runnable>()
    private var recognizer: SpeechRecognizer? = null
    /** Bumped on every start so a late callback from a destroyed recognizer is ignored. */
    private var generation = 0

    val active: Boolean get() = machine.active

    fun press() = main.post { apply(machine.on(DictationInput.Press)) }

    fun release() = main.post { apply(machine.on(DictationInput.Release)) }

    /** Drop the run (the app went away). Nothing is emitted for the text. */
    fun cancel() = main.post {
        if (machine.active) {
            machine.on(DictationInput.Release)
            destroyRecognizer()
            clearTimers()
        }
    }

    fun destroy() {
        main.post {
            destroyRecognizer()
            clearTimers()
        }
    }

    private fun feed(input: DictationInput) = apply(machine.on(input))

    private fun apply(actions: List<DictationAction>) {
        for (a in actions) when (a) {
            DictationAction.StartRecognizer -> startRecognizer()
            DictationAction.StopListening -> recognizer?.stopListening()
            DictationAction.Destroy -> destroyRecognizer()
            is DictationAction.Schedule -> schedule(a.kind, a.delayMs)
            is DictationAction.CancelTimer -> timers.remove(a.kind)?.let { main.removeCallbacks(it) }
            is DictationAction.Partial -> emit("partial", a.text, null, null, null)
            DictationAction.Listening -> emit("listening", null, null, null, null)
            is DictationAction.Final -> emit("final", a.text, null, null, null)
            is DictationAction.Failed -> emit("failed", null, a.code, a.reason, null)
            is DictationAction.Telemetry -> {
                val json = a.run.toJson()
                // Numbers and fixed words only: the spoken text is never logged, in any build.
                Log.i(TAG, json)
                emit("telemetry", null, null, null, json)
            }
        }
    }

    private fun schedule(kind: TimerKind, delayMs: Long) {
        timers.remove(kind)?.let { main.removeCallbacks(it) }
        val r = Runnable { timers.remove(kind); feed(DictationInput.Timer(kind)) }
        timers[kind] = r
        main.postDelayed(r, delayMs)
    }

    private fun clearTimers() {
        timers.values.forEach { main.removeCallbacks(it) }
        timers.clear()
    }

    private fun startRecognizer() {
        destroyRecognizer()
        val gen = ++generation
        val r = try {
            SpeechRecognizer.createSpeechRecognizer(context)
        } catch (e: Exception) {
            null
        }
        if (r == null) {
            main.post { if (gen == generation) feed(DictationInput.Error(DictationMachine.ERROR_CLIENT)) }
            return
        }
        recognizer = r
        r.setRecognitionListener(object : RecognitionListener {
            private fun live() = gen == generation
            override fun onReadyForSpeech(params: Bundle?) { if (live()) feed(DictationInput.Ready) }
            override fun onBeginningOfSpeech() { if (live()) feed(DictationInput.Begin) }
            override fun onEndOfSpeech() { if (live()) feed(DictationInput.EndOfSpeech) }
            override fun onError(error: Int) { if (live()) feed(DictationInput.Error(error)) }
            override fun onResults(results: Bundle?) { if (live()) feed(DictationInput.Results(best(results))) }
            override fun onPartialResults(partialResults: Bundle?) {
                if (live()) feed(DictationInput.Partial(best(partialResults)))
            }
            override fun onRmsChanged(rmsdB: Float) {}
            override fun onBufferReceived(buffer: ByteArray?) {}
            override fun onEvent(eventType: Int, params: Bundle?) {}
        })
        val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
            .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
            .putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true)
            .putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1)
            .putExtra(RecognizerIntent.EXTRA_CALLING_PACKAGE, context.packageName)
            .putExtra(RecognizerIntent.EXTRA_SPEECH_INPUT_COMPLETE_SILENCE_LENGTH_MILLIS, COMPLETE_SILENCE_MS)
            .putExtra(RecognizerIntent.EXTRA_SPEECH_INPUT_POSSIBLY_COMPLETE_SILENCE_LENGTH_MILLIS, POSSIBLY_COMPLETE_SILENCE_MS)
            .putExtra(RecognizerIntent.EXTRA_SPEECH_INPUT_MINIMUM_LENGTH_MILLIS, MINIMUM_LENGTH_MS)
        try {
            r.startListening(intent)
        } catch (e: Exception) {
            main.post { if (gen == generation) feed(DictationInput.Error(DictationMachine.ERROR_CLIENT)) }
        }
    }

    private fun destroyRecognizer() {
        val r = recognizer ?: return
        recognizer = null
        generation++
        try { r.cancel() } catch (_: Exception) {}
        try { r.destroy() } catch (_: Exception) {}
    }

    private fun best(b: Bundle?): String =
        b?.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION)?.firstOrNull().orEmpty()
}
