package dev.nuvirahub.app

import org.junit.Assert.assertEquals
import org.junit.Test
import java.io.File

class SessionFilesTest {
    @Test
    fun aNameOfTheComputerStaysInItsFolder() {
        val folder = File("folder").absoluteFile
        for (name in listOf("../../shared_prefs/x.xml", "..\\x", "/etc/hosts", "C:\\x", "..", ".", "", " ", "a\u0000b")) {
            val file = File(folder, SessionFiles.safe(name)).canonicalFile
            assertEquals(name, folder.canonicalFile, file.parentFile)
        }
        assertEquals("file", SessionFiles.safe(".."))
        assertEquals(".._x", SessionFiles.safe("../x"))
        assertEquals("Relazione è 1.pdf", SessionFiles.safe("Relazione è 1.pdf"))
    }
}
