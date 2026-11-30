package app.myco.ui.screens

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.buffer
import kotlinx.coroutines.flow.callbackFlow

/** Invalidations for the Permissions page; collected only while resumed. */
internal fun permissionRefreshes(
    revisions: Flow<Int>,
    tunnelUp: Flow<Boolean>,
    relevantKeys: Set<String>,
    registerPreferenceListener: ((String?) -> Unit) -> (() -> Unit),
): Flow<Unit> = callbackFlow {
    val unregister = registerPreferenceListener { key ->
        if (key == null || key in relevantKeys) trySend(Unit)
    }
    launch(start = CoroutineStart.UNDISPATCHED) {
        revisions.drop(1).collect { trySend(Unit) }
    }
    launch(start = CoroutineStart.UNDISPATCHED) {
        tunnelUp.drop(1).collect { trySend(Unit) }
    }
    trySend(Unit)
    awaitClose { unregister() }
}.buffer(Channel.CONFLATED)
