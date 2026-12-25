// Two icons of Material Symbols that the small icon set lacks (the full set is
// too large for the app), drawn from their path data (Apache License 2.0).

package dev.nuvirahub.app

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.PathFillType
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.addPathNodes
import androidx.compose.ui.unit.dp

object AppIcons {
    private fun icon(name: String, path: String) = ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f)
        .addPath(addPathNodes(path), fill = SolidColor(Color.Black))
        .build()

    /** An outline: the inner shape is a hole (even-odd). */
    private fun outline(name: String, path: String) = ImageVector.Builder(name, 24.dp, 24.dp, 24f, 24f)
        .addPath(addPathNodes(path), pathFillType = PathFillType.EvenOdd, fill = SolidColor(Color.Black))
        .build()

    // Android's three navigation buttons, drawn as Android draws them: for a remote phone.
    /** Back: a triangle pointing left. */
    val NavBack = outline("NavBack", "M18,3.8V20.2L4.6,12ZM16,7.4L8.4,12L16,16.6Z")
    /** Home: a circle. */
    val NavHome = outline("NavHome", "M4,12a8,8 0 1,0 16,0a8,8 0 1,0 -16,0zM6,12a6,6 0 1,0 12,0a6,6 0 1,0 -12,0z")
    /** Recent apps: a square. */
    val NavRecents = outline("NavRecents", "M5,5h14v14H5zM7,7v10h10V7z")

    val Keyboard = icon(
        "Keyboard",
        "M20,5H4c-1.1,0 -1.99,0.9 -1.99,2L2,17c0,1.1 0.9,2 2,2h16c1.1,0 2,-0.9 2,-2V7c0,-1.1 -0.9,-2 -2,-2z" +
            "M11,8h2v2h-2zM11,11h2v2h-2zM8,8h2v2H8zM8,11h2v2H8zM7,13H5v-2h2v2zM7,10H5V8h2v2z" +
            "M16,17H8v-2h8v2zM16,13h-2v-2h2v2zM16,10h-2V8h2v2zM19,13h-2v-2h2v2zM19,10h-2V8h2v2z",
    )

    val Computer = icon(
        "Computer",
        "M20,18c1.1,0 1.99,-0.9 1.99,-2L22,6c0,-1.1 -0.9,-2 -2,-2H4c-1.1,0 -2,0.9 -2,2v10c0,1.1 0.9,2 2,2H0v2h24v-2h-4z" +
            "M4,6h16v10H4V6z",
    )

    /** Material "close_fullscreen": fold the session bar into one button. */
    val Fold = icon(
        "Fold",
        "M22,3.41l-5.29,5.29L20,12h-8V4l3.29,3.29L20.59,2L22,3.41zM3.41,22l5.29,-5.29L12,20v-8H4l3.29,3.29L2,20.59L3.41,22z",
    )

    /** Material "open_in_full": open the folded session bar. */
    val Unfold = icon(
        "Unfold",
        "M21,11V3h-8l3.29,3.29l-10,10L3,13v8h8l-3.29,-3.29l10,-10L21,11z",
    )
}
