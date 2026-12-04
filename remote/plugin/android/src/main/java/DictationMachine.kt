package dev.patchbay.remote.platform

/**
 * The turn-taking logic of push-to-talk dictation, with no Android types so a unit test can drive it
 * without a phone (pb-20261106-08). The recognizer, the clock and the timers are the caller's: it feeds
 * in what happened ([DictationMachine.on]) and does what comes back ([DictationAction]).
 *
 * What it settles, from the Phase 0 measurements on a real phone:
 *  - the recognizer's own endpointing ends it at the first natural pause, so a final result while the
 *    button is still held is appended and the recognizer is armed again: one press is one utterance;
 *  - `ERROR_SERVER_DISCONNECTED` (11) at start hit half of the starts, and a retry nearly always worked:
 *    transient errors are retried with a short backoff, up to [MAX_RETRIES], and the user hears nothing
 *    of it unless every try fails;
 *  - a silence (`ERROR_SPEECH_TIMEOUT`, `ERROR_NO_MATCH`) while the button is held is not a failure.
 *
 * Nothing here ever holds the spoken text beyond the transcript it hands back; [DictationRun] (the
 * telemetry) carries counts and timings only.
 */
sealed class DictationInput {
    /** The button went down. */
    object Press : DictationInput()
    /** The button came up. */
    object Release : DictationInput()
    /** The recognizer is listening (`onReadyForSpeech`). */
    object Ready : DictationInput()
    /** Speech began (`onBeginningOfSpeech`). */
    object Begin : DictationInput()
    /** The recognizer decided the speech ended (`onEndOfSpeech`). */
    object EndOfSpeech : DictationInput()
    class Partial(val text: String) : DictationInput()
    /** A final result (`onResults`). */
    class Results(val text: String) : DictationInput()
    class Error(val code: Int) : DictationInput()
    /** A timer the machine asked for ([DictationAction.Schedule]) has fired. */
    class Timer(val kind: TimerKind) : DictationInput()
}

enum class TimerKind { RESTART, WATCHDOG, HOLD_LIMIT }

sealed class DictationAction {
    /** Create a recognizer and start listening (destroying any earlier one). */
    object StartRecognizer : DictationAction()
    /** Ask the running recognizer to finish what it has heard. */
    object StopListening : DictationAction()
    /** Throw the recognizer away. */
    object Destroy : DictationAction()
    class Schedule(val kind: TimerKind, val delayMs: Long) : DictationAction()
    class CancelTimer(val kind: TimerKind) : DictationAction()
    /** Show the user what has been heard so far (everything accumulated plus the live partial). */
    class Partial(val text: String) : DictationAction()
    /** The recognizer is listening: the user may speak. */
    object Listening : DictationAction()
    /** The utterance is over; `text` may be empty (nothing was heard). */
    class Final(val text: String) : DictationAction()
    /** Every try failed, or the error cannot be retried. `code` is the recognizer's error code (or -1). */
    class Failed(val code: Int, val reason: String) : DictationAction()
    class Telemetry(val run: DictationRun) : DictationAction()
}

/** One dictation run, as numbers: never the spoken text. Times are milliseconds on the caller's clock; -1 = did not happen. */
data class DictationRun(
    val startToReadyMs: Long,
    val readyToBeginMs: Long,
    val beginToEndMs: Long,
    val endToFinalMs: Long,
    val partialCount: Int,
    val finalLength: Int,
    /** Error codes with the time since the press: `[[code, ms], ...]`. */
    val errors: List<Pair<Int, Long>>,
    /** Starts repeated after a transient error. */
    val retries: Int,
    /** Starts repeated because the recognizer ended on a pause while the button was held. */
    val reArms: Int,
    /** The recognizer ended (END) on its own while the button was still held. */
    val earlyCutoff: Boolean,
    /** Time from the last partial to END; -1 when there was none. */
    val lastPartialToEndMs: Long,
    val heldMs: Long,
    /** "final", "empty", "failed" or "cancelled". */
    val outcome: String,
) {
    /** A single JSON line for the log. Numbers and fixed words only. */
    fun toJson(): String = buildString {
        append('{')
        append("\"startToReadyMs\":$startToReadyMs,\"readyToBeginMs\":$readyToBeginMs,\"beginToEndMs\":$beginToEndMs,")
        append("\"endToFinalMs\":$endToFinalMs,\"partialCount\":$partialCount,\"finalLength\":$finalLength,")
        append("\"errors\":[")
        append(errors.joinToString(",") { "[${it.first},${it.second}]" })
        append("],\"retries\":$retries,\"reArms\":$reArms,\"earlyCutoff\":$earlyCutoff,")
        append("\"lastPartialToEndMs\":$lastPartialToEndMs,\"heldMs\":$heldMs,\"outcome\":\"$outcome\"")
        append('}')
    }
}

class DictationMachine(private val now: () -> Long) {
    companion object {
        /** Retries after a transient error, with these pauses before each. */
        val BACKOFF_MS = longArrayOf(100, 250, 600)
        val MAX_RETRIES = BACKOFF_MS.size
        /** A short pause before arming the recognizer again after a final result: it is not ready the instant it ends. */
        const val REARM_DELAY_MS = 60L
        /** After the button comes up, how long to wait for the recognizer's final result before using what we have. */
        const val FINISH_WATCHDOG_MS = 2_500L
        /** The longest one press is allowed to listen. */
        const val HOLD_LIMIT_MS = 60_000L
        /** Errors kept per run, so a long re-arm loop cannot grow the log line. */
        const val MAX_ERRORS = 20

        // SpeechRecognizer error codes (android.speech.SpeechRecognizer), spelled out so no Android class is needed here.
        const val ERROR_NETWORK_TIMEOUT = 1
        const val ERROR_NETWORK = 2
        const val ERROR_AUDIO = 3
        const val ERROR_SERVER = 4
        const val ERROR_CLIENT = 5
        const val ERROR_SPEECH_TIMEOUT = 6
        const val ERROR_NO_MATCH = 7
        const val ERROR_RECOGNIZER_BUSY = 8
        const val ERROR_INSUFFICIENT_PERMISSIONS = 9
        const val ERROR_SERVER_DISCONNECTED = 11

        /** Worth trying again: the service was not there yet, or the link blipped. */
        fun retryable(code: Int) = code in setOf(
            ERROR_NETWORK_TIMEOUT, ERROR_NETWORK, ERROR_AUDIO, ERROR_SERVER, ERROR_CLIENT, ERROR_RECOGNIZER_BUSY, ERROR_SERVER_DISCONNECTED,
        )

        /** Silence, not a fault. */
        fun quiet(code: Int) = code == ERROR_SPEECH_TIMEOUT || code == ERROR_NO_MATCH
    }

    private enum class Phase { IDLE, STARTING, LISTENING, WAITING_RESTART, FINISHING, DONE }

    private var phase = Phase.IDLE
    private var held = false
    private var accumulated = ""
    private var partial = ""

    // telemetry
    private var tPress = -1L
    private var tReady = -1L
    private var tBegin = -1L
    private var tEnd = -1L
    private var tLastPartial = -1L
    private var tRelease = -1L
    private var tFinal = -1L
    private var partialCount = 0
    private var retries = 0
    private var reArms = 0
    private var earlyCutoff = false
    private var lastPartialToEnd = -1L
    private var beginToEnd = -1L
    private var endToFinal = -1L
    private val errors = mutableListOf<Pair<Int, Long>>()
    /** Consecutive transient errors since the recognizer last became ready. */
    private var failedStarts = 0

    val active: Boolean get() = phase != Phase.IDLE && phase != Phase.DONE

    fun on(input: DictationInput): List<DictationAction> {
        val out = mutableListOf<DictationAction>()
        when (input) {
            DictationInput.Press -> press(out)
            DictationInput.Release -> release(out)
            DictationInput.Ready -> if (phase == Phase.STARTING) {
                if (tReady < 0) tReady = now()
                failedStarts = 0
                phase = Phase.LISTENING
                out += DictationAction.Listening
            }
            DictationInput.Begin -> if (tBegin < 0 && active) tBegin = now()
            DictationInput.EndOfSpeech -> if (active) {
                val t = now()
                tEnd = t
                if (tBegin >= 0 && beginToEnd < 0) beginToEnd = t - tBegin
                if (tLastPartial >= 0) lastPartialToEnd = t - tLastPartial
                if (held) earlyCutoff = true
            }
            is DictationInput.Partial -> if (active && input.text.isNotBlank()) {
                partialCount++
                tLastPartial = now()
                partial = input.text
                out += DictationAction.Partial(join(accumulated, partial))
            }
            is DictationInput.Results -> results(input.text, out)
            is DictationInput.Error -> error(input.code, out)
            is DictationInput.Timer -> timer(input.kind, out)
        }
        return out
    }

    private fun press(out: MutableList<DictationAction>) {
        if (active) return
        reset()
        held = true
        tPress = now()
        phase = Phase.STARTING
        out += DictationAction.StartRecognizer
        out += DictationAction.Schedule(TimerKind.HOLD_LIMIT, HOLD_LIMIT_MS)
    }

    private fun release(out: MutableList<DictationAction>) {
        if (!held || !active) return
        held = false
        tRelease = now()
        out += DictationAction.CancelTimer(TimerKind.HOLD_LIMIT)
        when (phase) {
            Phase.LISTENING -> {
                // Whatever the recognizer is holding comes back as a final result; do not wait for ever.
                phase = Phase.FINISHING
                out += DictationAction.StopListening
                out += DictationAction.Schedule(TimerKind.WATCHDOG, FINISH_WATCHDOG_MS)
            }
            // Not listening yet, or between two starts: nothing more will be heard.
            // Words from earlier in this press are kept; a tap with nothing heard is a cancel.
            Phase.STARTING, Phase.WAITING_RESTART -> finish(out, cancelled = accumulated.isBlank())
            else -> {}
        }
    }

    private fun results(text: String, out: MutableList<DictationAction>) {
        if (!active) return
        val t = now()
        if (tEnd >= 0 && endToFinal < 0) endToFinal = t - tEnd
        tFinal = t
        accumulated = join(accumulated, text)
        partial = ""
        if (held) {
            // The recognizer ended on a pause, the user has not. Listen on.
            if (accumulated.isNotEmpty()) out += DictationAction.Partial(accumulated)
            rearm(out)
        } else {
            finish(out)
        }
    }

    private fun error(code: Int, out: MutableList<DictationAction>) {
        if (!active) return
        if (errors.size < MAX_ERRORS) errors += code to (now() - tPress)
        when {
            quiet(code) -> {
                // Heard nothing (yet). While held: keep listening. After release: use what there is.
                if (held) rearm(out) else finish(out)
            }
            retryable(code) && failedStarts < MAX_RETRIES -> {
                val delay = BACKOFF_MS[failedStarts]
                failedStarts++
                retries++
                if (!held && phase == Phase.FINISHING) {
                    // Released already: never listen again with nobody holding the button.
                    finish(out)
                } else {
                    scheduleRestart(out, delay)
                }
            }
            else -> {
                if (!held && join(accumulated, partial).isNotEmpty()) {
                    // The user already let go and we have their words: better those than an error.
                    finish(out)
                } else {
                    fail(out, code, if (retryable(code)) "the recognizer kept failing (code $code)" else "the recognizer refused (code $code)")
                }
            }
        }
    }

    private fun timer(kind: TimerKind, out: MutableList<DictationAction>) {
        when (kind) {
            TimerKind.RESTART -> if (phase == Phase.WAITING_RESTART) {
                phase = Phase.STARTING
                out += DictationAction.StartRecognizer
            }
            TimerKind.WATCHDOG -> if (phase == Phase.FINISHING) {
                // The final result did not come: the live partial is what we have.
                accumulated = join(accumulated, partial)
                partial = ""
                finish(out)
            }
            TimerKind.HOLD_LIMIT -> if (held && active) release(out)
        }
    }

    private fun rearm(out: MutableList<DictationAction>) {
        reArms++
        scheduleRestart(out, REARM_DELAY_MS)
    }

    private fun scheduleRestart(out: MutableList<DictationAction>, delayMs: Long) {
        phase = Phase.WAITING_RESTART
        out += DictationAction.Destroy
        out += DictationAction.Schedule(TimerKind.RESTART, delayMs)
    }

    private fun finish(out: MutableList<DictationAction>, cancelled: Boolean = false) {
        if (!active) return
        // A live partial that never became final is still what the user said.
        accumulated = join(accumulated, partial)
        partial = ""
        val text = accumulated.trim()
        phase = Phase.DONE
        out += DictationAction.CancelTimer(TimerKind.RESTART)
        out += DictationAction.CancelTimer(TimerKind.WATCHDOG)
        out += DictationAction.CancelTimer(TimerKind.HOLD_LIMIT)
        out += DictationAction.Destroy
        out += DictationAction.Final(if (cancelled) "" else text)
        out += DictationAction.Telemetry(run(if (cancelled) "cancelled" else if (text.isEmpty()) "empty" else "final", text.length))
    }

    private fun fail(out: MutableList<DictationAction>, code: Int, reason: String) {
        if (!active) return
        phase = Phase.DONE
        out += DictationAction.CancelTimer(TimerKind.RESTART)
        out += DictationAction.CancelTimer(TimerKind.WATCHDOG)
        out += DictationAction.CancelTimer(TimerKind.HOLD_LIMIT)
        out += DictationAction.Destroy
        out += DictationAction.Failed(code, reason)
        out += DictationAction.Telemetry(run("failed", 0))
    }

    private fun run(outcome: String, finalLength: Int): DictationRun {
        val t = now()
        return DictationRun(
            startToReadyMs = if (tReady >= 0) tReady - tPress else -1,
            readyToBeginMs = if (tReady >= 0 && tBegin >= 0) tBegin - tReady else -1,
            beginToEndMs = beginToEnd,
            endToFinalMs = endToFinal,
            partialCount = partialCount,
            finalLength = finalLength,
            errors = errors.toList(),
            retries = retries,
            reArms = reArms,
            earlyCutoff = earlyCutoff,
            lastPartialToEndMs = lastPartialToEnd,
            heldMs = (if (tRelease >= 0) tRelease else t) - tPress,
            outcome = outcome,
        )
    }

    private fun reset() {
        accumulated = ""
        partial = ""
        tReady = -1; tBegin = -1; tEnd = -1; tLastPartial = -1; tRelease = -1; tFinal = -1
        partialCount = 0; retries = 0; reArms = 0; earlyCutoff = false
        lastPartialToEnd = -1; beginToEnd = -1; endToFinal = -1
        errors.clear()
        failedStarts = 0
    }

    private fun join(a: String, b: String) = listOf(a.trim(), b.trim()).filter { it.isNotEmpty() }.joinToString(" ")
}
