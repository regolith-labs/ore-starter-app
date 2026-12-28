use crate::{
    gateway::{solana::SolanaGateway, GatewayError, GatewayResult, Rpc},
    hooks::{use_gateway, TransactionStatus},
};
use base64::Engine;
use dioxus::{document::eval, prelude::*};
use futures::future::{select, Either};
use solana_sdk::{
    hash::Hash,
    message::VersionedMessage,
    transaction::{Transaction, VersionedTransaction},
};
use std::future::Future;
use std::pin::pin;
use std::time::Duration;

/// How long to wait for the wallet adapter after the waiting toast is shown.
/// Rejection returns immediately through the eval script. This only covers a
/// popup that closes without a callback, or a bridge that never answers.
const WALLET_SIGN_TIMEOUT: Duration = Duration::from_secs(120);

pub async fn _sign_transaction_partial(mut tx: Transaction) -> GatewayResult<(Transaction, Hash)> {
    // set blockhash
    let gateway = use_gateway();
    let hash = gateway.rpc.get_latest_blockhash().await?;
    let message = &mut tx.message;
    message.recent_blockhash = hash;
    // build eval command for wallet signing
    let mut eval = eval(
        r#"
        let msg = await dioxus.recv();
        let signed = await window.WalletSignTransaction({b64: msg});
        dioxus.send(signed);
        "#,
    );
    // serialize transaction to send to wallet
    let vec = bincode::serialize(&tx).map_err(|err| anyhow::anyhow!(err))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(vec);
    let _send = eval
        .send(serde_json::Value::String(b64))
        .map_err(|err| anyhow::anyhow!(err))?;
    // wait on eval
    let res = eval.recv().await;
    // process eval result
    if let Ok(serde_json::Value::String(string)) = res {
        // decode b64 signed transaction
        let buffer = base64::engine::general_purpose::STANDARD
            .decode(string)
            .map_err(|err| anyhow::anyhow!(err))?;
        // deserialize binary to transaction
        let tx =
            bincode::deserialize::<Transaction>(&buffer).map_err(|err| anyhow::anyhow!(err))?;
        Ok((tx, hash))
    } else {
        Err(anyhow::anyhow!("unexpected response format").into())
    }
}

/// signs and submits
// pub fn submit_transaction(mut tx: VersionedTransaction, tx_type: TransactionType) {
pub fn submit_transaction(
    mut tx: VersionedTransaction,
    mut transaction_status: Signal<Option<TransactionStatus>>,
) {
    spawn(async move {
        // Set blockhash. A failed fetch must not fall through to signing.
        let gateway = use_gateway();

        let hash = match blockhash_for_signing(gateway.rpc.get_latest_blockhash().await) {
            Ok(hash) => hash,
            Err(status) => {
                transaction_status.set(Some(status));
                return;
            }
        };
        match &mut tx.message {
            VersionedMessage::V0(message) => {
                message.recent_blockhash = hash;
            }
            VersionedMessage::Legacy(message) => {
                message.recent_blockhash = hash;
            }
        }

        // The adapter rejects by throwing. Without this catch, dioxus.send never
        // runs and the waiting toast stays up. A null return is a rejection too.
        let mut eval = eval(
            r#"
            function walletErrorMessage(err) {
                if (!err) return "Wallet signing failed";
                if (typeof err === "string") return err;
                if (err.code === 4001 || err.code === "4001") return "User rejected the request";
                if (err.message) return String(err.message);
                try { return JSON.stringify(err); } catch (e) { return String(err); }
            }
            try {
                let msg = await dioxus.recv();
                if (typeof window.WalletSignTransaction !== "function") {
                    dioxus.send({ error: "Wallet is not ready" });
                } else {
                    let signed = await window.WalletSignTransaction({b64: msg});
                    if (typeof signed === "string" && signed.length > 0) {
                        dioxus.send(signed);
                    } else if (signed == null) {
                        dioxus.send({ error: "User rejected the request" });
                    } else {
                        dioxus.send({ error: "Wallet returned an unexpected response" });
                    }
                }
            } catch (err) {
                dioxus.send({ error: walletErrorMessage(err) });
            }
            "#,
        );

        // Serialized the transaction to send to wallet
        match bincode::serialize(&tx) {
            Ok(vec) => {
                transaction_status.set(Some(TransactionStatus::Waiting));
                let b64 = base64::engine::general_purpose::STANDARD.encode(vec);
                let res = eval.send(serde_json::Value::String(b64));
                match res {
                    Ok(()) => {
                        // A hung adapter never completes recv(). Bound the wait so
                        // Waiting cannot outlive a closed or silent wallet.
                        let res = match wait_for_wallet_eval(eval.recv::<serde_json::Value>()).await
                        {
                            WalletEvalWait::TimedOut => {
                                log::error!("timed out waiting for wallet signature");
                                transaction_status.set(Some(signing_timeout_status()));
                                return;
                            }
                            WalletEvalWait::Ready(res) => res,
                        };

                        // Process eval result
                        match res {
                            // Process valid signing result
                            Ok(payload) => {
                                let string = match classify_signing_reply(payload) {
                                    SigningReply::Finished(status) => {
                                        transaction_status.set(Some(status));
                                        return;
                                    }
                                    SigningReply::Signed(string) => string,
                                };
                                // Decode signed transaction
                                let gateway = use_gateway();
                                let decode_res = base64::engine::general_purpose::STANDARD
                                    .decode(string)
                                    .ok();
                                let decode_res = decode_res.and_then(|buffer| {
                                    bincode::deserialize::<VersionedTransaction>(&buffer).ok()
                                });

                                // Simulate transaction to check for insufficient funds
                                // let tx_for_simulation = tx.clone();
                                // if let Ok(simulated_tx) =
                                //     gateway.rpc.simulate_transaction(&tx_for_simulation).await
                                // {
                                //     if let Some(err) = simulated_tx.err {
                                //         if let TransactionError::InstructionError(
                                //             _index,
                                //             instruction_error,
                                //         ) = err
                                //         {
                                //             transaction_status.set(Some(TransactionStatus::Error(
                                //                 GatewayError::Custom(instruction_error.to_string()),
                                //             )));
                                //             return;
                                //             // if matches!(
                                //             //     instruction_error,
                                //             //     InstructionError::Custom(1)
                                //             // ) {
                                //             //     transaction_status.set(Some(
                                //             //         TransactionStatus::Error(
                                //             //             GatewayError::InsufficientSOL,
                                //             //         ),
                                //             //     ));
                                //             //     return;
                                //             // }
                                //         }
                                //     }
                                // }

                                // Send transaction to rpc
                                transaction_status.set(Some(TransactionStatus::Sending(0)));
                                let rpc_res = match decode_res {
                                    Some(tx) => gateway.rpc.send_transaction(&tx).await,
                                    None => {
                                        log::info!("error decoding tx");
                                        Err(GatewayError::Unknown)
                                    }
                                };

                                // Confirm transaction
                                match rpc_res {
                                    Ok(sig) => {
                                        let confirmed = gateway.rpc.confirm_signature(sig).await;
                                        if confirmed.is_ok() {
                                            transaction_status
                                                .set(Some(TransactionStatus::Done(sig)));
                                        } else {
                                            transaction_status
                                                .set(Some(TransactionStatus::Timeout));
                                        }
                                    }
                                    Err(err) => {
                                        log::info!("error sending tx");
                                        transaction_status.set(Some(send_error_status(err)))
                                    }
                                }
                            }

                            // Channel closed without a payload (script died before send).
                            Err(err) => {
                                log::error!("error signing transaction: {}", err);
                                transaction_status
                                    .set(Some(TransactionStatus::Error(GatewayError::Unknown)))
                            }
                        };
                    }

                    // Process eval errors
                    Err(err) => {
                        log::error!("error executing wallet signing script: {}", err);
                        transaction_status
                            .set(Some(TransactionStatus::Error(GatewayError::Unknown)))
                    }
                }
            }

            // Process serialization errors
            Err(err) => {
                log::error!("err serializing tx: {}", err);
                transaction_status.set(Some(TransactionStatus::Error(GatewayError::Unknown)))
            }
        };
    });
}

/// Outcome of waiting on the wallet eval channel.
pub enum WalletEvalWait<E> {
    Ready(Result<serde_json::Value, E>),
    TimedOut,
}

/// A signed transaction string continues into submit. Every other payload is a
/// terminal status so the waiting toast cannot stay up.
#[derive(Debug, PartialEq)]
pub(crate) enum SigningReply {
    Signed(String),
    Finished(TransactionStatus),
}

/// Wait for the wallet bridge. Silence past [`WALLET_SIGN_TIMEOUT`] is a timeout
/// rather than a permanent "Waiting for signature" toast.
pub async fn wait_for_wallet_eval<E>(
    recv: impl Future<Output = Result<serde_json::Value, E>>,
) -> WalletEvalWait<E> {
    let recv = pin!(recv);
    let timeout = pin!(async_std::task::sleep(WALLET_SIGN_TIMEOUT));
    match select(recv, timeout).await {
        Either::Left((result, _)) => WalletEvalWait::Ready(result),
        Either::Right((_, _)) => WalletEvalWait::TimedOut,
    }
}

pub(crate) fn classify_signing_reply(payload: serde_json::Value) -> SigningReply {
    match payload {
        serde_json::Value::String(signed) if !signed.is_empty() => SigningReply::Signed(signed),
        serde_json::Value::Null => SigningReply::Finished(TransactionStatus::Denied),
        serde_json::Value::Object(map) => {
            let message = map
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("Wallet signing failed");
            SigningReply::Finished(signing_failure_status(message))
        }
        serde_json::Value::String(_) => SigningReply::Finished(TransactionStatus::Error(
            GatewayError::Custom("Wallet returned an empty signature".to_string()),
        )),
        _ => SigningReply::Finished(TransactionStatus::Error(GatewayError::Unknown)),
    }
}

/// Cancellations use [`TransactionStatus::Denied`], which the toast dismisses.
/// Anything else keeps the adapter's message.
pub(crate) fn signing_failure_status(message: &str) -> TransactionStatus {
    let lower = message.to_lowercase();
    let cancelled = [
        "reject", "denied", "deny", "cancel", "declin", "abort", "dismiss", "closed",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if cancelled {
        TransactionStatus::Denied
    } else {
        let message = message.trim();
        let message = if message.is_empty() {
            "Wallet signing failed"
        } else {
            message
        };
        TransactionStatus::Error(GatewayError::Custom(message.to_string()))
    }
}

pub(crate) fn signing_timeout_status() -> TransactionStatus {
    TransactionStatus::Error(GatewayError::Custom("Wallet did not respond".to_string()))
}

/// A missing blockhash is an error status, so the caller returns before signing.
pub(crate) fn blockhash_for_signing(
    result: Result<Hash, GatewayError>,
) -> Result<Hash, TransactionStatus> {
    result.map_err(TransactionStatus::Error)
}

/// Map a send failure to a status. RPC text is kept as `GatewayError::Custom`.
/// `Unknown` stays `Unknown` so a decode failure still uses the generic toast.
pub(crate) fn send_error_status(err: GatewayError) -> TransactionStatus {
    let err = match err {
        GatewayError::Unknown => GatewayError::Unknown,
        GatewayError::Custom(text) => GatewayError::Custom(text),
        other => GatewayError::Custom(format!("{other:?}")),
    };
    TransactionStatus::Error(err)
}

#[cfg(test)]
mod tests {
    use super::{
        blockhash_for_signing, classify_signing_reply, send_error_status, signing_failure_status,
        signing_timeout_status, SigningReply,
    };
    use crate::gateway::GatewayError;
    use crate::hooks::TransactionStatus;
    use solana_sdk::hash::Hash;

    #[test]
    fn blockhash_failure_is_an_error_status() {
        let status = blockhash_for_signing(Err(GatewayError::NetworkUnavailable));
        assert_eq!(
            status,
            Err(TransactionStatus::Error(GatewayError::NetworkUnavailable))
        );
    }

    #[test]
    fn blockhash_success_returns_the_hash() {
        let hash = Hash::new_from_array([7; 32]);
        assert_eq!(blockhash_for_signing(Ok(hash)), Ok(hash));
    }

    #[test]
    fn send_error_keeps_rpc_text() {
        let status = send_error_status(GatewayError::Custom("Blockhash not found".to_string()));
        assert_eq!(
            status,
            TransactionStatus::Error(GatewayError::Custom("Blockhash not found".to_string()))
        );
    }

    #[test]
    fn decode_failure_stays_unknown() {
        assert_eq!(
            send_error_status(GatewayError::Unknown),
            TransactionStatus::Error(GatewayError::Unknown)
        );
    }

    #[test]
    fn signed_payload_continues_to_submit() {
        let payload = serde_json::Value::String("AQIDBA==".to_string());
        assert_eq!(
            classify_signing_reply(payload),
            SigningReply::Signed("AQIDBA==".to_string())
        );
    }

    #[test]
    fn user_rejection_is_denied() {
        for message in [
            "User rejected the request.",
            "Transaction cancelled",
            "User declined",
            "Popup closed",
        ] {
            assert_eq!(
                signing_failure_status(message),
                TransactionStatus::Denied,
                "{message}"
            );
            let payload = serde_json::json!({ "error": message });
            assert_eq!(
                classify_signing_reply(payload),
                SigningReply::Finished(TransactionStatus::Denied),
                "{message}"
            );
        }
        assert_eq!(
            classify_signing_reply(serde_json::Value::Null),
            SigningReply::Finished(TransactionStatus::Denied)
        );
    }

    #[test]
    fn wallet_error_keeps_the_message() {
        assert_eq!(
            classify_signing_reply(serde_json::json!({ "error": "No wallet connected" })),
            SigningReply::Finished(TransactionStatus::Error(GatewayError::Custom(
                "No wallet connected".to_string()
            )))
        );
        assert_eq!(
            classify_signing_reply(serde_json::json!({ "error": "Wallet is not ready" })),
            SigningReply::Finished(TransactionStatus::Error(GatewayError::Custom(
                "Wallet is not ready".to_string()
            )))
        );
    }

    #[test]
    fn empty_or_unrecognized_payload_is_terminal() {
        assert_eq!(
            classify_signing_reply(serde_json::Value::String(String::new())),
            SigningReply::Finished(TransactionStatus::Error(GatewayError::Custom(
                "Wallet returned an empty signature".to_string()
            )))
        );
        assert_eq!(
            classify_signing_reply(serde_json::Value::Bool(false)),
            SigningReply::Finished(TransactionStatus::Error(GatewayError::Unknown))
        );
    }

    #[test]
    fn signing_timeout_is_a_dismissible_error() {
        assert_eq!(
            signing_timeout_status(),
            TransactionStatus::Error(GatewayError::Custom("Wallet did not respond".to_string()))
        );
    }
}
