package dev.nuvirahub.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PasswordFieldTest {
    private val saved = mutableMapOf(("111" to "") to "one", ("222" to "") to "two", ("111" to "nas") to "nas one")
    private val field = PasswordField { id, server -> saved[id to server] }

    @Test
    fun aRememberedPasswordGoesWithItsComputer() {
        field.computer("111", "")
        assertEquals("one", field.text)
        field.computer("222", "")
        assertEquals("two", field.text)
        // Another ID without a password of its own (also while it is being typed).
        field.computer("22", "")
        assertEquals("", field.text)
    }

    @Test
    fun aTypedPasswordStaysWhileTheIdIsTyped() {
        field.type("secret")
        field.computer("3", "")
        field.computer("33", "")
        assertEquals("secret", field.text)
        // Changed by hand after it was filled in: typed.
        field.computer("111", "")
        field.type("one!")
        field.computer("112", "")
        assertEquals("one!", field.text)
        // The field giving back its own text is not typing.
        field.computer("111", "")
        field.type("one")
        field.computer("112", "")
        assertEquals("", field.text)
    }

    @Test
    fun aTypedPasswordRememberedInTheSessionIsThatComputers() {
        field.computer("333", "")
        field.type("three")
        // The session failed, or not to be remembered: still typed.
        field.remembered("333", "")
        field.computer("33", "")
        assertEquals("three", field.text)
        field.computer("333", "")
        saved["333" to ""] = "three"
        field.remembered("333", "")
        field.computer("33", "")
        assertEquals("", field.text)
        field.computer("333", "")
        assertEquals("three", field.text)
    }

    @Test
    fun aRecentComputer() {
        field.type("typed")
        field.recent("333", "", typedFor = "333")
        assertEquals("typed", field.text)
        field.recent("333", "", typedFor = "444")
        assertEquals("", field.text)
        field.recent("111", "", typedFor = "333")
        assertEquals("one", field.text)
    }

    @Test
    fun anotherServerIsAnotherComputer() {
        field.computer("222", "")
        assertTrue(field.ready("222", ""))
        assertFalse(field.ready("222", "nas"))
        assertEquals("", field.text)
        // Empty and tried again: the person's choice (a computer without a password).
        assertTrue(field.ready("222", "nas"))
        field.computer("111", "")
        assertTrue(field.ready("111", "nas"))
        assertEquals("nas one", field.text)
        field.type("typed")
        assertTrue(field.ready("111", "other"))
        assertEquals("typed", field.text)
    }
}
