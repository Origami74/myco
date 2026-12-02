package app.myco.neighbor

import androidx.lifecycle.Lifecycle
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest

/** Refresh on start/resume; cancel the pending delay as soon as the sheet stops. */
internal suspend fun runInviteCountdown(
    states: StateFlow<Lifecycle.State>,
    expiresAt: Long?,
    nowSeconds: () -> Long,
    onTick: (Long) -> Unit,
) {
    states.collectLatest { state ->
        if (!state.isAtLeast(Lifecycle.State.STARTED)) return@collectLatest
        var now = nowSeconds()
        onTick(now)
        while (expiresAt != null && expiresAt > 0 && now < expiresAt) {
            delay(1000)
            now = nowSeconds()
            onTick(now)
        }
    }
}
