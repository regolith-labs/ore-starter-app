use dioxus::prelude::*;
use futures::StreamExt;
use solana_sdk::pubkey::Pubkey;

use crate::gateway::{AccountNotificationParams, GatewayResult};

use super::{next_sub_request_id, use_notif_store, use_wss, ToWssMsg};

/// End to end management of websocket subscriptions.
///
/// We have exactly one wss connection and all notifications come thru the same channel.
/// This means we need to differentiate between subscribers, and route the correct notifs to
/// the respective subscribing components.
///
/// This hook manages
/// 1) Creating new subscriptions
/// 2) Routing notifications
/// 3) Closing subscriptions when the parent component unmounts
pub fn use_wss_subscription<T, U>(
    mut data: Signal<GatewayResult<T>>,
    update_callback: U,
) -> Coroutine<Pubkey>
where
    T: Clone + 'static,
    U: Fn(&AccountNotificationParams) -> GatewayResult<T> + 'static,
{
    let (from_wss, to_wss) = use_wss();
    let (mut notif_store, notif_version) = use_notif_store();
    let mut sub_id = use_signal(|| 0u64);
    let mut sub_request_id = use_signal(|| 0u32);
    let mut last_processed_version = use_signal(|| 0u64);
    let mut last_applied_sub_id = use_signal(|| 0u64);

    // Subscribe when component mounts
    let pubkey_tx = use_coroutine(move |mut rx: UnboundedReceiver<Pubkey>| async move {
        while let Some(pubkey) = rx.next().await {
            // Unsubscribe from previous subscription first
            let current_sub_id = sub_id();
            if current_sub_id > 0 {
                to_wss.send(ToWssMsg::Unsubscribe(current_sub_id));
                // Clean up stale notification and reset sub_id so the data effect
                // won't replay old data while waiting for the new subscription ID
                notif_store.write().remove(&current_sub_id);
                sub_id.set(0);
            }

            // Skip subscribing to Pubkey::default() (wallet disconnected)
            if pubkey == Pubkey::default() {
                sub_request_id.set(0);
                continue;
            }

            let rid = next_sub_request_id();
            sub_request_id.set(rid);
            to_wss.send(ToWssMsg::Subscribe(rid, pubkey));
        }
    });

    // Handle subscription ID tracking
    use_effect(move || {
        let map = from_wss();
        let my_rid = sub_request_id();
        if my_rid == 0 {
            return;
        }
        if let Some(&sid) = map.get(&my_rid) {
            sub_id.set(sid);
        }
    });

    // Handle data updates from the per-subscription notification store.
    // A notification can be stored before this subscriber learns its subscription
    // id (the server often pushes the account snapshot before the subscribe ack).
    // `advance_cursor` still applies that payload when the id arrives, instead of
    // treating the version as already consumed.
    use_effect(move || {
        let my_sub_id = sub_id();
        let current_version = notif_version();
        let has_payload = my_sub_id != 0 && notif_store.read().contains_key(&my_sub_id);
        let decision = advance_cursor(
            my_sub_id,
            current_version,
            *last_processed_version.peek(),
            *last_applied_sub_id.peek(),
            has_payload,
        );
        // Copy the payload out before writing `data`. The callback reads other
        // signals, and holding the store borrow across that write panics.
        let stored = if decision.apply {
            notif_store.read().get(&my_sub_id).cloned()
        } else {
            None
        };
        if let Some(notif) = stored {
            data.set(update_callback(&notif));
        }
        if *last_processed_version.peek() != decision.last_processed_version {
            last_processed_version.set(decision.last_processed_version);
        }
        if *last_applied_sub_id.peek() != decision.last_applied_sub_id {
            last_applied_sub_id.set(decision.last_applied_sub_id);
        }
    });

    // Unsubscribe and clean up when component is dropped
    crate::dioxus_core::use_drop(move || {
        let current_sub_id = sub_id();
        if current_sub_id > 0 {
            to_wss.send(ToWssMsg::Unsubscribe(current_sub_id));
            // Clean up our entry from the notification store
            notif_store.write().remove(&current_sub_id);
        }
    });

    pubkey_tx
}

#[derive(Debug, PartialEq, Eq)]
struct CursorUpdate {
    apply: bool,
    last_processed_version: u64,
    last_applied_sub_id: u64,
}

/// Decide whether a subscriber should copy its store entry into component state.
///
/// `last_processed_version` is not moved forward while `sub_id` is still 0, and
/// a change of subscription id applies a payload that was stored earlier under
/// that id even when the global version did not move again.
fn advance_cursor(
    sub_id: u64,
    current_version: u64,
    last_processed_version: u64,
    last_applied_sub_id: u64,
    has_payload: bool,
) -> CursorUpdate {
    if sub_id == 0 {
        return CursorUpdate {
            apply: false,
            last_processed_version,
            last_applied_sub_id,
        };
    }

    let version_advanced = current_version > last_processed_version;
    let subscription_changed = last_applied_sub_id != sub_id;
    if !version_advanced && !subscription_changed {
        return CursorUpdate {
            apply: false,
            last_processed_version,
            last_applied_sub_id,
        };
    }

    CursorUpdate {
        apply: has_payload,
        last_processed_version: if version_advanced {
            current_version
        } else {
            last_processed_version
        },
        last_applied_sub_id: if has_payload || subscription_changed {
            sub_id
        } else {
            last_applied_sub_id
        },
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::{advance_cursor, CursorUpdate};

    #[test]
    fn unknown_subscription_does_not_consume_the_version() {
        let update = advance_cursor(0, 10, 4, 0, false);
        assert_eq!(
            update,
            CursorUpdate {
                apply: false,
                last_processed_version: 4,
                last_applied_sub_id: 0,
            }
        );
    }

    #[test]
    fn payload_stored_before_the_ack_is_applied_when_the_id_arrives() {
        // Version 10 was observed while sub_id was still 0, so it was not consumed.
        // The ack then binds sub_id 7 and the snapshot is already in the store.
        let update = advance_cursor(7, 10, 4, 0, true);
        assert_eq!(
            update,
            CursorUpdate {
                apply: true,
                last_processed_version: 10,
                last_applied_sub_id: 7,
            }
        );
    }

    #[test]
    fn reconnect_applies_the_new_id_even_if_the_version_was_already_seen() {
        // The effect ran against the previous subscription id and consumed version 10.
        // The map then publishes the restored id, whose snapshot is already stored.
        let update = advance_cursor(12, 10, 10, 5, true);
        assert_eq!(
            update,
            CursorUpdate {
                apply: true,
                last_processed_version: 10,
                last_applied_sub_id: 12,
            }
        );
    }

    #[test]
    fn steady_subscription_waits_for_the_next_version() {
        let update = advance_cursor(7, 10, 10, 7, true);
        assert!(!update.apply);
    }
}