use super::session::Session;
use super::turn_context::TurnContext;
use crate::context::ContextualUserFragment;
use crate::context::EconomicContextIntro;
use crate::context::EconomicContextReminder;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub(super) async fn maybe_record_economic_context(
    sess: &Session,
    turn_context: &TurnContext,
    window_id: &str,
) {
    let Some(cfg) = turn_context.config.economic_context.as_ref() else {
        return;
    };
    let model = turn_context.model_info().slug.clone();
    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let pending = {
        let mut state = sess.state.lock().await;
        let rate_limits = state.latest_rate_limits.clone();
        state.economic_context.next_fragments(
            cfg,
            &model,
            window_id,
            rate_limits.as_ref(),
            now_unix_secs,
        )
    };

    let mut items = Vec::new();
    if let Some(intro) = pending.intro {
        items.push(ContextualUserFragment::into(EconomicContextIntro {
            text: intro,
        }));
    }
    if let Some(reminder) = pending.reminder {
        items.push(ContextualUserFragment::into(EconomicContextReminder {
            text: reminder,
        }));
    }
    if !items.is_empty() {
        sess.record_conversation_items(turn_context, turn_context.model_info(), &items)
            .await;
    }
}
