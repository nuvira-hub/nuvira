package dev.nuvirahub.app

import android.media.AudioAttributes
import android.media.AudioManager
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SoundPlayerTest {
    @Test
    fun silentForAnAlarmOrACallOnly() {
        val normal = AudioManager.MODE_NORMAL
        val media = AudioAttributes.USAGE_MEDIA
        assertFalse(holdsSound(emptyList(), normal))
        // The phone's music, and this player itself.
        assertFalse(holdsSound(listOf(media, media, AudioAttributes.USAGE_NOTIFICATION), normal))
        assertTrue(holdsSound(listOf(media, AudioAttributes.USAGE_ALARM), normal))
        assertTrue(holdsSound(listOf(AudioAttributes.USAGE_NOTIFICATION_RINGTONE), normal))
        assertTrue(holdsSound(listOf(AudioAttributes.USAGE_VOICE_COMMUNICATION), normal))
        assertTrue(holdsSound(emptyList(), AudioManager.MODE_RINGTONE))
        assertTrue(holdsSound(listOf(media), AudioManager.MODE_IN_CALL))
        assertTrue(holdsSound(emptyList(), AudioManager.MODE_IN_COMMUNICATION))
    }
}
