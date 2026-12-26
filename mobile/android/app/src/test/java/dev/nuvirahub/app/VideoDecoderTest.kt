package dev.nuvirahub.app

import org.junit.Assert.assertEquals
import org.junit.Test

class VideoDecoderTest {
    @Test
    fun aDecoderThatKeepsFailingIsTriedLessAndLess() {
        assertEquals(listOf(0L, 0L, 1000L, 2000L, 4000L, 8000L, 10_000L, 10_000L), (1..8).map(::decoderPause))
        assertEquals(10_000L, decoderPause(Int.MAX_VALUE))
    }
}
