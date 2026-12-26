package dev.nuvirahub.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class TouchQueueTest {
    @Test
    fun aSecondClickWaitsForTheFirst() {
        val queue = TouchQueue<Int>()
        queue.press(1000, 1)
        assertTrue(queue.release(1060))
        val first = queue.current!!
        // The first is still being played when the second comes.
        queue.press(1100, 2)
        assertTrue(queue.move(3))
        assertTrue(queue.release(1150))
        assertSame(first, queue.current)
        assertEquals(listOf(1), first.points)
        queue.lifted(first, 1155)
        val second = queue.current!!
        assertEquals(listOf(2, 3), second.points)
        assertEquals(50, second.upAt - second.downAt)
        // Far enough from the first for a double tap.
        assertEquals(TouchQueue.GAP_MS, queue.pause(1155))
        assertEquals(10L, queue.pause(1195))
        assertEquals(0L, queue.pause(1300))
        queue.lifted(second, 1300)
        assertNull(queue.current)
    }

    @Test
    fun movesAndReleasesWithoutAPressAreIgnored() {
        val queue = TouchQueue<Int>()
        assertFalse(queue.move(1))
        assertFalse(queue.release(5))
        assertEquals(0L, queue.pause(5))
        queue.press(10, 1)
        // Pressed twice without a release: one finger.
        queue.press(20, 2)
        assertTrue(queue.release(30))
        assertFalse(queue.move(3))
        assertEquals(listOf(1), queue.current!!.points)
        queue.lifted(queue.current!!, 40)
        assertNull(queue.current)
    }

    @Test
    fun aBurstIsCut() {
        val queue = TouchQueue<Int>()
        for (i in 1..TouchQueue.MAX_TOUCHES + 5) {
            queue.press(i * 10L, i)
            queue.release(i * 10L + 5)
        }
        // The release of a press not taken changes nothing.
        assertFalse(queue.release(999))
        var played = 0
        while (true) {
            queue.lifted(queue.current ?: break, 1000)
            played++
        }
        assertEquals(TouchQueue.MAX_TOUCHES, played)
    }

    @Test
    fun theSessionsEndKeepsOnlyTheFingerDown() {
        val queue = TouchQueue<Int>()
        queue.press(10, 1)
        queue.release(20)
        val first = queue.current!!
        queue.press(30, 2)
        queue.dropWaiting()
        assertSame(first, queue.current)
        assertFalse(queue.release(40))
        queue.lifted(first, 50)
        assertNull(queue.current)
        queue.press(60, 3)
        queue.clear()
        // Late news of a touch already gone.
        queue.lifted(first, 70)
        assertNull(queue.current)
    }
}
