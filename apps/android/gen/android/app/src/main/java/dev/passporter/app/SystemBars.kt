package dev.passporter.app

import android.view.View
import android.view.ViewGroup.MarginLayoutParams
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.updateLayoutParams

/** Fit the WebView inside system bars, display cutouts and the on-screen keyboard. */
internal object SystemBars {
    fun fit(view: View) {
        ViewCompat.setOnApplyWindowInsetsListener(view) { content, insets ->
            val occupied = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.ime()
            )
            content.updateLayoutParams<MarginLayoutParams> {
                setMargins(occupied.left, occupied.top, occupied.right, occupied.bottom)
            }
            // The margins already resize the WebView for these insets.
            WindowInsetsCompat.CONSUMED
        }
        ViewCompat.requestApplyInsets(view)
    }
}
