use super::*;
use crate::runtime::outbox_store::{OutboxLocation, OutboxStore};
use summon_core::outbox::OutboxKind;

/// Only closed stage labels and numeric codes may enter the exportable log.
pub(super) fn record(
    name: &str,
    chat_type: &str,
    chat_id: &str,
    stage: &'static str,
    attempt: u32,
    error: Option<&anyhow::Error>,
) {
    let tag = chat_tag(chat_type, chat_id);
    let (http, code) = error
        .map(crate::frontend::client::delivery_error_codes)
        .unwrap_or_default();
    log(&summon_i18n::format!("reply_receipt.log"));
}

fn requested_event_id(card: &CardActionMsg, name: &str) -> Option<String> {
    let created = card.value["created_ms"].as_u64()?;
    let nonce = card.value["nonce"].as_str()?;
    if nonce.len() != 8
        || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        || name.contains(['/', '\\'])
        || card.chat_id.trim().is_empty()
        || card.operator_open_id.trim().is_empty()
        || card.message_id.trim().is_empty()
    {
        return None;
    }
    Some(summon_core::outbox::format_id(created, name, nonce))
}

// Caller holds OUTBOX_WRITERS across the read and rewrite. The drain owns all
// network sends, so a click cannot recreate an archived event or fork a retry.
fn expedite(
    store: &OutboxStore,
    agent: &Agent,
    scope: &str,
    card: &CardActionMsg,
    union: &str,
    now: u64,
) -> Option<(&'static str, String, Option<String>)> {
    let id = requested_event_id(card, &agent.name)?;
    let (location, mut event) = store.find(&id).ok()??;
    let OutboxKind::TurnReply {
        chat_id,
        chat_type,
        parent_message_id,
        ..
    } = &event.kind
    else {
        return None;
    };
    if event.agent != agent.name
        || event.id != id
        || scope.is_empty()
        || event.delivery_scope != scope
        || chat_id != &card.chat_id
        || !agent.can_operate(
            &card.operator_open_id,
            union,
            chat_type != "p2p",
            OperateScope::Chat(chat_id),
        )
    {
        return None;
    }
    let status = match location {
        OutboxLocation::Archive => summon_i18n::text!("reply_receipt.archive"),
        OutboxLocation::Dead => summon_i18n::text!("reply_receipt.unavailable"),
        OutboxLocation::Pending => {
            if event.next_attempt_ms > now {
                event.next_attempt_ms = now;
                store.record_failure(&event).ok()?;
                record(
                    &agent.name,
                    chat_type,
                    chat_id,
                    "expedited",
                    event.attempts,
                    None,
                );
            }
            summon_i18n::text!("reply_receipt.ready")
        }
    };
    Some((status, chat_type.clone(), parent_message_id.clone()))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn retry(
    agent: &Agent,
    fc: &FeishuClient,
    epoch: &FeishuEpochIdentity,
    store: &OutboxStore,
    wal: &crate::runtime::inbox_wal::InboxWal,
    bridge: &crate::bridge::store::BridgeStore,
    card: &CardActionMsg,
    kind: &str,
) {
    let union = fc.resolve_union_id(&card.operator_open_id);
    let Some(current) = agent.reread() else {
        return;
    };
    if !current.is_routable()
        || !epoch.matches_current(&current)
        || !wal.agent_enabled(&current.name).unwrap_or(false)
        || crate::remote::inbound::remote_bound(&current, &card.chat_id)
        || super::outbox_drain::ensure_local_delivery_bridge_clear(
            epoch,
            "group",
            &card.chat_id,
            bridge,
        )
        .is_err()
    {
        return;
    }
    let result = crate::runtime::agent_retirement::OUTBOX_WRITERS
        .try_lock()
        .ok()
        .and_then(|_writer| {
            expedite(
                store,
                &current,
                &epoch.storage_scope().key,
                card,
                &union,
                now_unix_ms(),
            )
        });
    let (status, chat_type, anchor) = result.unwrap_or_else(|| {
        (
            summon_i18n::text!("reply_receipt.unavailable"),
            kind.to_string(),
            None,
        )
    });
    let _ = crate::frontend::outbound::send_markdown_archived_anchored(
        fc,
        &current.state_dir(),
        &chat_type,
        &card.chat_id,
        anchor.as_deref(),
        status,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reply_receipt_only_expedites_the_same_authorized_pending_event() {
        let (agent, tmp) = crate::test_support::agent_dir(
            "codex",
            "feishu:\n  app_id_env: TEST_APP\n  allowed_users: [ou_owner]\n",
        );
        let store = OutboxStore::new(tmp.path().join("outbox"));
        let mut card = CardActionMsg {
            chat_id: "oc_a".into(),
            message_id: "om_retry".into(),
            operator_open_id: "ou_owner".into(),
            event_id: "event".into(),
            value: serde_json::json!({"action":"retry_delivery","created_ms":123,"nonce":"01234567"}),
            wal_id: None,
            wal_replayed: false,
        };
        let id = summon_core::outbox::format_id(123, &agent.name, "01234567");
        let mut ev = summon_core::outbox::OutboxEvent {
            id: id.clone(),
            agent: agent.name.clone(),
            delivery_scope: "scope".into(),
            created_ms: 123,
            attempts: 3,
            next_attempt_ms: 999,
            last_error: Some("failure".into()),
            kind: OutboxKind::TurnReply {
                chat_type: "group".into(),
                chat_id: "oc_a".into(),
                parent_message_id: Some("om_anchor".into()),
                text: "reply".into(),
            },
        };
        store.enqueue(&ev).unwrap();
        let click = |c: &CardActionMsg| expedite(&store, &agent, "scope", c, "", 500);
        assert!(expedite(&store, &agent, "wrong", &card, "", 500).is_none());
        card.chat_id = "oc_b".into();
        assert!(click(&card).is_none());
        card.chat_id = "oc_a".into();
        card.operator_open_id = "ou_guest".into();
        assert!(click(&card).is_none());
        card.operator_open_id = "ou_owner".into();
        card.value["nonce"] = serde_json::json!("../abcde");
        assert!(requested_event_id(&card, &agent.name).is_none());
        card.value["nonce"] = serde_json::json!("01234567");
        assert!(store.list_due(500).is_empty());
        assert_eq!(click(&card).unwrap().2.as_deref(), Some("om_anchor"));
        assert_eq!(
            click(&card).unwrap().0,
            summon_i18n::text!("reply_receipt.ready")
        );
        ev.next_attempt_ms = 500;
        assert_eq!(store.list_due(500), vec![ev]);
        store.ack(&id);
        assert_eq!(
            click(&card).unwrap().0,
            summon_i18n::text!("reply_receipt.archive")
        );
        assert!(store.list_due(u64::MAX).is_empty());
    }
}
