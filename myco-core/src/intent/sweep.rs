use super::*;

impl NappletHost {
    /// A window closed: what was bound to it, and the questions it asked, go
    /// with it. This cleanup is immediate, not gated by the expiry cache.
    pub(crate) fn drop_intents_of(&self, session_id: &str) {
        self.intents
            .pending
            .lock()
            .unwrap()
            .retain(|_, p| p.bound.as_deref() != Some(session_id));
        self.intents
            .choosers
            .lock()
            .unwrap()
            .retain(|_, c| c.caller != session_id);
        self.intents.last_invoke.lock().unwrap().remove(session_id);
    }

    /// Drop expired payloads (failing unanswered callers), choosers, install
    /// waits, and invocation cooldowns. Replies are sent outside state locks.
    pub(crate) fn sweep_intents(&self, now: Instant) {
        let mut expired = Vec::new();
        self.intents
            .pending
            .lock()
            .unwrap()
            .sweep(now, false, |pending| {
                let tokens: Vec<String> = pending
                    .iter()
                    .filter(|(_, p)| now.saturating_duration_since(p.created) > p.ttl)
                    .map(|(t, _)| t.clone())
                    .collect();
                expired = tokens.iter().filter_map(|t| pending.remove(t)).collect();
                pending
                    .values()
                    .map(|p| p.created.checked_add(p.ttl).unwrap_or(now))
                    .min()
            });
        for mut p in expired {
            if !p.delivered {
                tracing::info!(topic = %p.convention, bound = ?p.bound, "intent payload expired");
            }
            if let Some(request) = p.request.take() {
                self.send_to(&p.caller, reply(&request, request.failed(INVOKE_FAILED)));
            }
        }
        self.intents
            .choosers
            .lock()
            .unwrap()
            .sweep(now, false, |choosers| {
                choosers.retain(|_, c| now.saturating_duration_since(c.created) <= CHOOSER_TTL);
                choosers
                    .values()
                    .map(|c| c.created.checked_add(CHOOSER_TTL).unwrap_or(now))
                    .min()
            });
        self.intents
            .awaiting
            .lock()
            .unwrap()
            .sweep(now, false, |awaiting| {
                awaiting.retain(|a| {
                    let keep = now.saturating_duration_since(a.created) <= AWAITING_INSTALL_TTL;
                    if !keep {
                        tracing::info!(hint = %a.hint.address, "intent awaiting install expired");
                    }
                    keep
                });
                awaiting
                    .iter()
                    .map(|a| a.created.checked_add(AWAITING_INSTALL_TTL).unwrap_or(now))
                    .min()
            });
        self.intents
            .last_invoke
            .lock()
            .unwrap()
            .sweep(now, true, |last| {
                last.retain(|_, t| now.saturating_duration_since(*t) < INVOKE_COOLDOWN);
                last.values()
                    .map(|t| t.checked_add(INVOKE_COOLDOWN).unwrap_or(now))
                    .min()
            });
    }
}
