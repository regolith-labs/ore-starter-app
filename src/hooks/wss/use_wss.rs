use dioxus::prelude::*;
use futures::{
    channel::mpsc::{self, Receiver, Sender},
    FutureExt, SinkExt, StreamExt,
};
use solana_sdk::pubkey::Pubkey;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::gateway::{
    AccountNotificationParams, AccountSubscribe, AccountSubscribeGateway, GatewayError,
    IncomingMessage,
};
use crate::hooks::use_rpc_url::rpc_to_wss_url;
use crate::utils::sleep;

pub type FromWss = Signal<HashMap<SubRequestId, SubId>>;
pub type ToWss = Coroutine<ToWssMsg>;

/// Per-subscription notification storage - maps subscription ID to latest notification
pub type NotifStore = Signal<HashMap<SubId, AccountNotificationParams>>;
/// Version counter that increments on any notification, triggering subscriber effects
pub type NotifVersion = Signal<u64>;

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum ToWssMsg {
    Subscribe(SubRequestId, Pubkey),
    Unsubscribe(SubId),
    Reconnect,
}
pub type SubId = u64;
pub type SubRequestId = u32;

// JSON-RPC IDs pass through browser and provider JavaScript, where arbitrary u64 values
// lose precision. A process-wide u32 counter stays exactly representable and unique.
static NEXT_SUB_REQUEST_ID: AtomicU32 = AtomicU32::new(1);

pub(super) fn next_sub_request_id() -> SubRequestId {
    loop {
        let request_id = NEXT_SUB_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        if request_id != 0 {
            return request_id;
        }
    }
}

/// Two way channel backed by a WebSocket
/// for subscribing to notifications from the RPC server.
pub(super) fn use_wss() -> (FromWss, ToWss) {
    let from = use_context::<FromWss>();
    let to = use_coroutine_handle::<ToWssMsg>();
    (from, to)
}

/// Accessor for per-subscription notification store
pub(super) fn use_notif_store() -> (NotifStore, NotifVersion) {
    let store = use_context::<NotifStore>();
    let version = use_context::<NotifVersion>();
    (store, version)
}

/// Impl
///
/// Two way channel backed by a WebSocket
/// for subscribing to notifications from the RPC server.
pub fn use_wss_provider(rpc_url: Signal<String>) {
    // Init from wss (subscription ID map: request_id -> sub_id)
    let mut from_wss = use_context_provider(|| Signal::new(HashMap::<SubRequestId, SubId>::new()));
    // Init notification store (per-subscription latest notification)
    let mut notif_store =
        use_context_provider(|| Signal::new(HashMap::<SubId, AccountNotificationParams>::new()));
    // Init notification version counter (triggers subscriber effects)
    let mut notif_version = use_context_provider(|| Signal::new(0u64));
    // Init to wss
    let _to_wss = use_coroutine(move |mut rx: UnboundedReceiver<ToWssMsg>| async move {
        if let Err(err) = async {
            // Create channel for sending commands to the WebSocket worker
            let (cmd_tx, cmd_rx) = mpsc::channel::<WssCommand>(100);

            // Spawn the WebSocket worker task that owns the WebSocket connection exclusively
            spawn(wss_worker(
                cmd_rx,
                from_wss.clone(),
                notif_store.clone(),
                notif_version.clone(),
                rpc_url,
            ));

            // Handle UI commands and forward them to the WebSocket worker
            while let Some(msg) = rx.next().await {
                match msg {
                    ToWssMsg::Subscribe(request_id, pubkey) => {
                        // Create a one-shot channel for the subscription ID response
                        let (sub_resp_tx, mut sub_resp_rx) = mpsc::channel::<SubId>(1);

                        // Send the subscribe command to the worker
                        if let Err(e) = cmd_tx
                            .clone()
                            .send(WssCommand::Subscribe(request_id, pubkey, sub_resp_tx))
                            .await
                        {
                            log::error!("Failed to send subscribe command: {:?}", e);
                            continue;
                        }

                        // Wait for the subscription ID response
                        if let Some(sub_id) = sub_resp_rx.next().await {
                            from_wss.write().insert(request_id, sub_id);
                        }
                    }
                    ToWssMsg::Unsubscribe(sub_id) => {
                        // Send the unsubscribe command to the worker
                        if let Err(e) = cmd_tx.clone().send(WssCommand::Unsubscribe(sub_id)).await {
                            log::error!("Failed to send unsubscribe command: {:?}", e);
                        }
                    }
                    ToWssMsg::Reconnect => {
                        // Send reconnect command to the worker
                        if let Err(e) = cmd_tx.clone().send(WssCommand::Reconnect).await {
                            log::error!("Failed to send reconnect command: {:?}", e);
                        }
                    }
                }
            }

            Ok::<_, GatewayError>(())
        }
        .await
        {
            log::error!("{:?}", err);
        }
    });
}

/// A subscribe that still needs an acknowledgement, including across reconnects.
struct SubRequest {
    pubkey: Pubkey,
    request_id: SubRequestId,
    resp_tx: Option<Sender<SubId>>,
}

enum PendingRpc {
    Subscribe(SubRequest),
    Unsubscribe,
}

/// WebSocket worker function that owns the WebSocket connection exclusively.
///
/// The socket has one reader. Subscribe and unsubscribe only send a request and
/// register a waiter; the read arm classifies every frame. An account
/// notification that arrives before its subscribe acknowledgement is stored
/// under the server subscription id instead of being discarded.
async fn wss_worker(
    mut cmd_rx: Receiver<WssCommand>,
    mut from_wss: FromWss,
    mut notif_store: NotifStore,
    mut notif_version: NotifVersion,
    rpc_url: Signal<String>,
) {
    let mut restore: Vec<SubRequest> = Vec::new();
    let mut retry_delay_ms = 1000u64;
    const MAX_RETRY_DELAY_MS: u64 = 60 * 1000;

    'reconnect: loop {
        let wss_url = rpc_to_wss_url(&rpc_url());

        log::info!("Attempting WebSocket connection to {}...", wss_url);
        let mut wss = match AccountSubscribeGateway::connect(&wss_url).await {
            Ok(wss) => {
                log::info!("WebSocket connected successfully.");
                retry_delay_ms = 1000;
                wss
            }
            Err(e) => {
                log::error!(
                    "Failed to connect to WebSocket: {:?}. Retrying in {}ms...",
                    e,
                    retry_delay_ms
                );
                unsafe { sleep(retry_delay_ms).await };
                retry_delay_ms = (retry_delay_ms * 2).min(MAX_RETRY_DELAY_MS);
                continue 'reconnect;
            }
        };

        let mut active_subscriptions: HashMap<SubId, (Pubkey, SubRequestId)> = HashMap::new();
        let mut pending: HashMap<SubRequestId, PendingRpc> = HashMap::new();

        let queued = std::mem::take(&mut restore);
        log::info!("Attempting to restore {} subscriptions...", queued.len());
        let mut queued = queued.into_iter();
        let mut send_failed = false;
        while let Some(request) = queued.next() {
            if let Err(err) = wss
                .send_subscribe(&request.pubkey.to_string(), request.request_id)
                .await
            {
                log::error!(
                    "Failed to send re-subscribe for {} (request_id {}): {:?}",
                    request.pubkey,
                    request.request_id,
                    err
                );
                restore.push(request);
                restore.extend(queued);
                send_failed = true;
                break;
            }
            pending.insert(request.request_id, PendingRpc::Subscribe(request));
        }
        if send_failed {
            salvage_subscriptions(
                &mut restore,
                &mut pending,
                &mut active_subscriptions,
                &mut notif_store,
            );
            log::warn!(
                "WebSocket write failed during restore. Attempting reconnect after {}ms delay...",
                retry_delay_ms
            );
            unsafe { sleep(retry_delay_ms).await };
            retry_delay_ms = (retry_delay_ms * 2).min(MAX_RETRY_DELAY_MS);
            continue 'reconnect;
        }

        let mut ping = unsafe { sleep(10_000) }.boxed_local().fuse();
        loop {
            futures::select! {
                _ = ping => {
                    ping = unsafe { sleep(10_000) }.boxed_local().fuse();
                    if let Err(e) = wss.send_ping().await {
                        log::error!("WebSocket ping failed: {:?}. Triggering reconnect.", e);
                        break;
                    }
                }

                cmd = cmd_rx.next() => {
                    match cmd {
                        Some(WssCommand::Subscribe(request_id, pubkey, resp_tx)) => {
                            let request = SubRequest {
                                pubkey,
                                request_id,
                                resp_tx: Some(resp_tx),
                            };
                            if let Err(err) = wss
                                .send_subscribe(&pubkey.to_string(), request_id)
                                .await
                            {
                                log::error!(
                                    "WSS worker: Failed to send subscribe for {} (request_id {}): {:?}",
                                    pubkey,
                                    request_id,
                                    err
                                );
                                restore.push(request);
                                break;
                            }
                            pending.insert(request_id, PendingRpc::Subscribe(request));
                        }
                        Some(WssCommand::Unsubscribe(sub_id)) => {
                            if let Some((_pubkey, _request_id)) =
                                active_subscriptions.remove(&sub_id)
                            {
                                notif_store.write().remove(&sub_id);
                                let unsub_id = fresh_request_id(&pending);
                                if let Err(err) = wss.send_unsubscribe(sub_id, unsub_id).await {
                                    log::error!("Failed to send unsubscribe for sub_id {}: {:?}", sub_id, err);
                                    break;
                                }
                                pending.insert(unsub_id, PendingRpc::Unsubscribe);
                            } else {
                                log::warn!("Attempted to unsubscribe unknown sub_id: {}", sub_id);
                            }
                        }
                        Some(WssCommand::Reconnect) => {
                            log::info!("RPC URL changed. Triggering WebSocket reconnect...");
                            break;
                        }
                        None => {
                            log::info!("Command channel closed. Exiting WebSocket worker.");
                            return;
                        }
                    }
                }

                incoming = wss.recv_incoming().fuse() => {
                    match incoming {
                        Ok(IncomingMessage::Notification(envelope)) => {
                            let params = envelope.params;
                            if !active_subscriptions.contains_key(&params.subscription) {
                                log::debug!(
                                    "Queued account notification for sub_id {} before subscribe ack",
                                    params.subscription
                                );
                            }
                            notif_store.write().insert(params.subscription, params);
                            notif_version.set(notif_version() + 1);
                        }
                        Ok(IncomingMessage::Response { id, result }) => {
                            match pending.remove(&id) {
                                Some(PendingRpc::Subscribe(request)) => {
                                    if let Err(()) = finish_subscribe(
                                        &mut wss,
                                        &mut pending,
                                        &mut active_subscriptions,
                                        &mut notif_store,
                                        &mut from_wss,
                                        request,
                                        result,
                                    ).await {
                                        break;
                                    }
                                }
                                Some(PendingRpc::Unsubscribe) => {
                                    match result {
                                        Err(message) => {
                                            log::error!("Unsubscribe {} failed: {}", id, message);
                                        }
                                        Ok(value) if value.as_bool() == Some(false) => {
                                            log::error!("Unsubscribe {} was rejected", id);
                                        }
                                        Ok(_) => {}
                                    }
                                }
                                None => {
                                    if id != 0 {
                                        log::debug!("Ignoring unmatched websocket response {}", id);
                                    }
                                }
                            }
                        }
                        Ok(IncomingMessage::Malformed(err)) => {
                            log::warn!("Ignoring malformed account notification: {}", err);
                        }
                        Ok(IncomingMessage::Ignored) => {}
                        Err(err) => {
                            log::error!("WebSocket notification error: {:?}. Triggering reconnect.", err);
                            break;
                        }
                    }
                }

                complete => break,
            }
        }

        salvage_subscriptions(
            &mut restore,
            &mut pending,
            &mut active_subscriptions,
            &mut notif_store,
        );
        log::warn!(
            "WebSocket connection lost or error occurred. Attempting reconnect after {}ms delay...",
            retry_delay_ms
        );
        unsafe { sleep(retry_delay_ms).await };
        retry_delay_ms = (retry_delay_ms * 2).min(MAX_RETRY_DELAY_MS);
    }
}

fn fresh_request_id(pending: &HashMap<SubRequestId, PendingRpc>) -> SubRequestId {
    loop {
        let id = next_sub_request_id();
        if !pending.contains_key(&id) {
            return id;
        }
    }
}

/// Keep established and in-flight subscribes so the next connection can send
/// them again. Drop stale notification payloads keyed by the old subscription id.
fn salvage_subscriptions(
    restore: &mut Vec<SubRequest>,
    pending: &mut HashMap<SubRequestId, PendingRpc>,
    active: &mut HashMap<SubId, (Pubkey, SubRequestId)>,
    notif_store: &mut NotifStore,
) {
    for (sub_id, (pubkey, request_id)) in active.drain() {
        notif_store.write().remove(&sub_id);
        restore.push(SubRequest {
            pubkey,
            request_id,
            resp_tx: None,
        });
    }
    for (_id, item) in pending.drain() {
        if let PendingRpc::Subscribe(request) = item {
            restore.push(request);
        }
    }
}

async fn finish_subscribe(
    wss: &mut AccountSubscribeGateway,
    pending: &mut HashMap<SubRequestId, PendingRpc>,
    active: &mut HashMap<SubId, (Pubkey, SubRequestId)>,
    notif_store: &mut NotifStore,
    from_wss: &mut FromWss,
    request: SubRequest,
    result: Result<serde_json::Value, String>,
) -> Result<(), ()> {
    let SubRequest {
        pubkey,
        request_id,
        resp_tx,
    } = request;
    let value = match result {
        Ok(value) => value,
        Err(message) => {
            log::error!(
                "Subscribe pubkey {} (request_id {}) was rejected: {}",
                pubkey,
                request_id,
                message
            );
            return Ok(());
        }
    };
    let Some(sub_id) = value.as_u64() else {
        log::error!(
            "Subscribe pubkey {} (request_id {}) returned a non-numeric id",
            pubkey,
            request_id
        );
        return Ok(());
    };

    active.insert(sub_id, (pubkey, request_id));
    from_wss.write().insert(request_id, sub_id);

    let Some(mut resp_tx) = resp_tx else {
        return Ok(());
    };
    if resp_tx.send(sub_id).await.is_ok() {
        return Ok(());
    }

    log::warn!(
        "Subscribe caller gone for {} (sub_id {}). Unsubscribing.",
        pubkey,
        sub_id
    );
    active.remove(&sub_id);
    notif_store.write().remove(&sub_id);
    let unsub_id = fresh_request_id(pending);
    if let Err(err) = wss.send_unsubscribe(sub_id, unsub_id).await {
        log::error!("Failed to auto-unsubscribe sub_id {}: {:?}", sub_id, err);
        return Err(());
    }
    pending.insert(unsub_id, PendingRpc::Unsubscribe);
    Ok(())
}

// Internal message types for the WebSocket worker
#[derive(Debug)]
enum WssCommand {
    Subscribe(SubRequestId, Pubkey, Sender<SubId>),
    Unsubscribe(SubId),
    Reconnect,
}

#[cfg(test)]
mod tests {
    use super::SubRequestId;

    #[test]
    fn subscription_request_ids_fit_json_number_precision() {
        const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;
        assert!((SubRequestId::MAX as u64) <= MAX_SAFE_INTEGER);
    }
}