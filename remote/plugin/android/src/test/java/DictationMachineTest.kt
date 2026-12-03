package dev.patchbay.remote.platform

import org.junit.Assert.*
import org.junit.Test

class DictationMachineTest {
    private var clock = 1_000L
    private val m = DictationMachine { clock }

    private fun at(ms: Long) { clock = ms }
    private fun feed(i: DictationInput) = m.on(i)
    private inline fun <reified T : DictationAction> List<DictationAction>.one(): T = filterIsInstance<T>().single()
    private inline fun <reified T : DictationAction> List<DictationAction>.has() = any { it is T }
    private fun List<DictationAction>.timer(kind: TimerKind) =
        filterIsInstance<DictationAction.Schedule>().single { it.kind == kind }

    private fun startListening() {
        feed(DictationInput.Press)
        feed(DictationInput.Ready)
    }

    @Test fun pressStartsRecognizerAndHoldLimit() {
        val out = feed(DictationInput.Press)
        assertTrue(out.has<DictationAction.StartRecognizer>())
        assertEquals(DictationMachine.HOLD_LIMIT_MS, out.timer(TimerKind.HOLD_LIMIT).delayMs)
        assertTrue(m.active)
    }

    @Test fun retriesTransientErrorsInvisibly() {
        feed(DictationInput.Press)
        at(1_050)
        val out = feed(DictationInput.Error(DictationMachine.ERROR_SERVER_DISCONNECTED))
        assertFalse(out.has<DictationAction.Failed>())
        assertEquals(100L, out.timer(TimerKind.RESTART).delayMs)
        assertTrue(feed(DictationInput.Timer(TimerKind.RESTART)).has<DictationAction.StartRecognizer>())
        at(1_300)
        feed(DictationInput.Ready)
        val out2 = feed(DictationInput.Release)
        assertTrue(out2.has<DictationAction.StopListening>())
        at(1_400)
        val fin = feed(DictationInput.Results("hello"))
        assertEquals("hello", fin.one<DictationAction.Final>().text)
        val run = fin.one<DictationAction.Telemetry>().run
        assertEquals(1, run.retries)
        assertEquals(listOf(11 to 50L), run.errors)
        assertEquals("final", run.outcome)
    }

    @Test fun backoffGrowsThenFails() {
        feed(DictationInput.Press)
        val delays = mutableListOf<Long>()
        repeat(3) {
            val out = feed(DictationInput.Error(11))
            delays += out.timer(TimerKind.RESTART).delayMs
            feed(DictationInput.Timer(TimerKind.RESTART))
        }
        assertEquals(listOf(100L, 250L, 600L), delays)
        val out = feed(DictationInput.Error(11))
        val f = out.one<DictationAction.Failed>()
        assertEquals(11, f.code)
        assertEquals("failed", out.one<DictationAction.Telemetry>().run.outcome)
        assertFalse(m.active)
    }

    @Test fun successfulStartResetsRetryBudget() {
        feed(DictationInput.Press)
        repeat(2) { feed(DictationInput.Error(11)); feed(DictationInput.Timer(TimerKind.RESTART)) }
        feed(DictationInput.Ready)
        // A later transient error gets the first backoff again.
        val out = feed(DictationInput.Error(11))
        assertEquals(100L, out.timer(TimerKind.RESTART).delayMs)
    }

    @Test fun nonRetryableErrorFailsAtOnce() {
        feed(DictationInput.Press)
        val out = feed(DictationInput.Error(DictationMachine.ERROR_INSUFFICIENT_PERMISSIONS))
        assertEquals(9, out.one<DictationAction.Failed>().code)
    }

    @Test fun quietErrorWhileHeldRearms() {
        startListening()
        val out = feed(DictationInput.Error(DictationMachine.ERROR_SPEECH_TIMEOUT))
        assertFalse(out.has<DictationAction.Failed>())
        assertEquals(DictationMachine.REARM_DELAY_MS, out.timer(TimerKind.RESTART).delayMs)
        assertTrue(m.active)
    }

    @Test fun finalWhileHeldAppendsAndRearms() {
        startListening()
        feed(DictationInput.Begin)
        feed(DictationInput.EndOfSpeech)
        val out = feed(DictationInput.Results("first part"))
        assertEquals("first part", out.one<DictationAction.Partial>().text)
        assertTrue(out.has<DictationAction.Destroy>())
        feed(DictationInput.Timer(TimerKind.RESTART))
        feed(DictationInput.Ready)
        feed(DictationInput.Release)
        val fin = feed(DictationInput.Results("second part"))
        assertEquals("first part second part", fin.one<DictationAction.Final>().text)
        val run = fin.one<DictationAction.Telemetry>().run
        assertEquals(1, run.reArms)
        assertTrue(run.earlyCutoff)
    }

    @Test fun partialShowsAccumulatedPlusLive() {
        startListening()
        feed(DictationInput.Results("one"))
        feed(DictationInput.Timer(TimerKind.RESTART))
        feed(DictationInput.Ready)
        assertEquals("one two", feed(DictationInput.Partial("two")).one<DictationAction.Partial>().text)
    }

    @Test fun releaseAfterRearmKeepsAccumulatedWords() {
        startListening()
        feed(DictationInput.Results("kept words"))
        // Between two starts.
        val out = feed(DictationInput.Release)
        assertEquals("kept words", out.one<DictationAction.Final>().text)
        assertEquals("final", out.one<DictationAction.Telemetry>().run.outcome)
    }

    @Test fun tapWithNothingHeardIsCancelled() {
        feed(DictationInput.Press)
        val out = feed(DictationInput.Release)
        assertEquals("", out.one<DictationAction.Final>().text)
        assertEquals("cancelled", out.one<DictationAction.Telemetry>().run.outcome)
    }

    @Test fun releaseWaitsForFinalThenWatchdogUsesPartial() {
        startListening()
        feed(DictationInput.Partial("almost"))
        val rel = feed(DictationInput.Release)
        assertEquals(DictationMachine.FINISH_WATCHDOG_MS, rel.timer(TimerKind.WATCHDOG).delayMs)
        val out = feed(DictationInput.Timer(TimerKind.WATCHDOG))
        assertEquals("almost", out.one<DictationAction.Final>().text)
    }

    @Test fun watchdogWithNothingIsEmpty() {
        startListening()
        feed(DictationInput.Release)
        val out = feed(DictationInput.Timer(TimerKind.WATCHDOG))
        assertEquals("empty", out.one<DictationAction.Telemetry>().run.outcome)
    }

    @Test fun quietErrorAfterReleaseFinishes() {
        startListening()
        feed(DictationInput.Release)
        val out = feed(DictationInput.Error(DictationMachine.ERROR_NO_MATCH))
        assertTrue(out.has<DictationAction.Final>())
        assertFalse(out.has<DictationAction.Failed>())
    }

    @Test fun releasedWithPartialAndHardErrorKeepsWords() {
        startListening()
        feed(DictationInput.Partial("spoken"))
        feed(DictationInput.Release)
        val out = feed(DictationInput.Error(DictationMachine.ERROR_SERVER))
        assertEquals("spoken", out.one<DictationAction.Final>().text)
    }

    @Test fun transientErrorAfterReleaseWithNothingHeardFinishesWithoutRestart() {
        startListening()
        feed(DictationInput.Release)
        val out = feed(DictationInput.Error(DictationMachine.ERROR_SERVER_DISCONNECTED))
        assertFalse(out.has<DictationAction.StartRecognizer>())
        assertTrue(out.none { it is DictationAction.Schedule })
        assertEquals("", out.one<DictationAction.Final>().text)
        assertTrue(out.has<DictationAction.Telemetry>())
        assertFalse(m.active)
    }

    @Test fun errorListIsCapped() {
        startListening()
        repeat(DictationMachine.MAX_ERRORS + 15) {
            feed(DictationInput.Error(DictationMachine.ERROR_NO_MATCH))
            feed(DictationInput.Timer(TimerKind.RESTART))
            feed(DictationInput.Ready)
        }
        val run = feed(DictationInput.Release).let { feed(DictationInput.Timer(TimerKind.WATCHDOG)) }.one<DictationAction.Telemetry>().run
        assertEquals(DictationMachine.MAX_ERRORS, run.errors.size)
    }

    @Test fun holdLimitActsLikeRelease() {
        startListening()
        val out = feed(DictationInput.Timer(TimerKind.HOLD_LIMIT))
        assertTrue(out.has<DictationAction.StopListening>())
    }

    @Test fun stragglersAfterDoneAreIgnored() {
        startListening()
        feed(DictationInput.Release)
        feed(DictationInput.Results("x"))
        assertFalse(m.active)
        assertTrue(feed(DictationInput.Results("late")).isEmpty())
        assertTrue(feed(DictationInput.Error(11)).isEmpty())
    }

    @Test fun secondPressWhileActiveIsIgnored() {
        feed(DictationInput.Press)
        assertTrue(feed(DictationInput.Press).isEmpty())
    }

    @Test fun machineIsReusableAndResets() {
        startListening()
        feed(DictationInput.Release)
        feed(DictationInput.Results("a"))
        startListening()
        feed(DictationInput.Release)
        val out = feed(DictationInput.Results("b"))
        assertEquals("b", out.one<DictationAction.Final>().text)
        assertEquals(0, out.one<DictationAction.Telemetry>().run.reArms)
    }

    @Test fun telemetryTimings() {
        at(1_000); feed(DictationInput.Press)
        at(1_200); feed(DictationInput.Ready)
        at(1_700); feed(DictationInput.Begin)
        at(1_900); feed(DictationInput.Partial("hi"))
        at(2_000); feed(DictationInput.Partial("hi there"))
        at(2_600); feed(DictationInput.EndOfSpeech)
        at(2_700); feed(DictationInput.Release)
        at(2_900)
        val run = feed(DictationInput.Results("hi there")).one<DictationAction.Telemetry>().run
        assertEquals(200L, run.startToReadyMs)
        assertEquals(500L, run.readyToBeginMs)
        assertEquals(900L, run.beginToEndMs)
        assertEquals(300L, run.endToFinalMs)
        assertEquals(2, run.partialCount)
        assertEquals(8, run.finalLength)
        assertEquals(600L, run.lastPartialToEndMs)
        assertEquals(1_700L, run.heldMs)
        assertTrue("END while the button was still held is an early cutoff", run.earlyCutoff)
        assertEquals("final", run.outcome)
    }

    @Test fun earlyCutoffFlagWhenEndWhileHeld() {
        startListening()
        feed(DictationInput.Partial("x"))
        at(clock + 400)
        feed(DictationInput.EndOfSpeech)
        feed(DictationInput.Release)
        val run = feed(DictationInput.Results("x")).one<DictationAction.Telemetry>().run
        assertTrue(run.earlyCutoff)
        assertEquals(400L, run.lastPartialToEndMs)
    }

    @Test fun missingPhasesReportMinusOne() {
        feed(DictationInput.Press)
        val run = feed(DictationInput.Error(9)).one<DictationAction.Telemetry>().run
        assertEquals(-1L, run.startToReadyMs)
        assertEquals(-1L, run.readyToBeginMs)
        assertEquals(-1L, run.beginToEndMs)
        assertEquals(-1L, run.endToFinalMs)
        assertEquals(-1L, run.lastPartialToEndMs)
    }

    // --- Privacy: telemetry never carries the spoken text. ---

    @Test fun runHasNoStringFieldDerivedFromResults() {
        val strings = DictationRun::class.java.declaredFields
            .filter { !java.lang.reflect.Modifier.isStatic(it.modifiers) }
            .filter { it.type == String::class.java || CharSequence::class.java.isAssignableFrom(it.type) }
            .map { it.name }
        assertEquals("only the fixed outcome word may be a string", listOf("outcome"), strings)
        // Collections hold numbers only.
        val errors = DictationRun::class.java.getDeclaredField("errors")
        assertEquals(java.util.List::class.java, errors.type)
    }

    @Test fun spokenTextNeverAppearsInTelemetryOutput() {
        val secret = "my secret passphrase"
        startListening()
        feed(DictationInput.Partial("my secret"))
        feed(DictationInput.Release)
        val run = feed(DictationInput.Results(secret)).one<DictationAction.Telemetry>().run
        for (s in listOf(run.toJson(), run.toString())) {
            assertFalse(s, s.contains("secret"))
            assertFalse(s, s.contains("passphrase"))
        }
        assertEquals(secret.length, run.finalLength)
    }

    @Test fun failedReasonHasNoSpokenText() {
        startListening()
        feed(DictationInput.Partial("hush hush"))
        val out = feed(DictationInput.Error(DictationMachine.ERROR_INSUFFICIENT_PERMISSIONS))
        // Held, so it fails; the reason names only the code.
        assertFalse(out.one<DictationAction.Failed>().reason.contains("hush"))
        assertFalse(out.one<DictationAction.Telemetry>().run.toJson().contains("hush"))
    }
}
