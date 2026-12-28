mod web;

pub use web::*;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

////////////////////////////////////////////////////////////////////////////
// JSON‑RPC Types
////////////////////////////////////////////////////////////////////////////
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct JsonRpcRequest<T> {
    pub jsonrpc: String,
    pub id: u32,
    pub method: String,
    pub params: T,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct JsonRpcResponse<T> {
    pub jsonrpc: String,
    pub id: u32,
    pub result: T,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct JsonRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct JsonRpcResponseWithError<T> {
    pub jsonrpc: String,
    pub id: u32,
    pub result: Option<T>,
    pub error: Option<JsonRpcError>,
}

////////////////////////////////////////////////////////////////////////////
// Account Subscription Request/Response Types
////////////////////////////////////////////////////////////////////////////
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AccountSubscribeConfig {
    pub encoding: String,
    pub commitment: String,
}

////////////////////////////////////////////////////////////////////////////
// Account Notification Types
////////////////////////////////////////////////////////////////////////////
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountContext {
    pub slot: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountNotification {
    pub data: Vec<String>,
    pub executable: bool,
    pub lamports: u64,
    pub owner: String,
    // Some RPC gateways pass u64::MAX through JavaScript and round it beyond Rust's u64 range.
    // This metadata is not used by account subscribers, so preserve its wire value as JSON.
    #[serde(rename = "rentEpoch")]
    pub rent_epoch: serde_json::Value,
    pub space: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountNotificationResult {
    pub context: AccountContext,
    pub value: AccountNotification,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountNotificationEnvelope {
    pub jsonrpc: String,
    pub method: String,
    pub params: AccountNotificationParams,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountNotificationParams {
    pub result: AccountNotificationResult,
    pub subscription: u64,
}

/// One demuxed websocket frame.
///
/// Subscribe and unsubscribe acknowledgements share the socket with
/// `accountNotification` pushes. The reader classifies each frame so a
/// response wait never discards a notification.
#[derive(Debug)]
pub enum IncomingMessage {
    Notification(AccountNotificationEnvelope),
    Response {
        id: u32,
        result: Result<serde_json::Value, String>,
    },
    /// A notification frame that could not be decoded. The socket stays up.
    Malformed(String),
    Ignored,
}

fn parse_response_id(value: &serde_json::Value) -> Option<u32> {
    let n = value.get("id")?.as_u64()?;
    u32::try_from(n).ok()
}

/// Classify a text websocket frame without consuming any other frame.
pub fn classify_message(text: &str) -> IncomingMessage {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return IncomingMessage::Ignored;
    };

    if value.get("method").and_then(|method| method.as_str()) == Some("accountNotification") {
        return match serde_json::from_value::<AccountNotificationEnvelope>(value) {
            Ok(envelope) => IncomingMessage::Notification(envelope),
            Err(err) => IncomingMessage::Malformed(err.to_string()),
        };
    }

    let Some(id) = parse_response_id(&value) else {
        return IncomingMessage::Ignored;
    };
    if let Some(error) = value.get("error") {
        if !error.is_null() {
            let message = error
                .get("message")
                .and_then(|message| message.as_str())
                .unwrap_or("Unknown RPC error")
                .to_string();
            return IncomingMessage::Response {
                id,
                result: Err(message),
            };
        }
    }
    if let Some(result) = value.get("result") {
        return IncomingMessage::Response {
            id,
            result: Ok(result.clone()),
        };
    }
    IncomingMessage::Ignored
}

////////////////////////////////////////////////////////////////////////////
// Subscription Trait
////////////////////////////////////////////////////////////////////////////

/// Socket client whose reader is independent of subscribe and unsubscribe.
///
/// `send_*` only writes a request. `recv_incoming` is the sole reader and
/// returns whatever frame arrived, including notifications that show up
/// while a subscribe acknowledgement is still outstanding.
#[async_trait(?Send)]
pub trait AccountSubscribe: Sized {
    async fn connect(url: &str) -> Result<Self, SubscriptionError>;
    async fn send_subscribe(
        &mut self,
        account: &str,
        request_id: u32,
    ) -> Result<(), SubscriptionError>;
    async fn send_unsubscribe(
        &mut self,
        subscription: u64,
        request_id: u32,
    ) -> Result<(), SubscriptionError>;
    async fn send_ping(&mut self) -> Result<(), SubscriptionError>;
    async fn recv_incoming(&mut self) -> Result<IncomingMessage, SubscriptionError>;
}

#[derive(Debug)]
pub enum SubscriptionError {
    ConnectionError(String),
    ParseError(String),
    #[allow(dead_code)]
    RpcError(String),
    Other(String),
}

impl std::fmt::Display for SubscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectionError(msg) => write!(f, "Connection error: {}", msg),
            Self::ParseError(msg) => write!(f, "Parse error: {}", msg),
            Self::RpcError(msg) => write!(f, "RPC error: {}", msg),
            Self::Other(msg) => write!(f, "Other error: {}", msg),
        }
    }
}

impl std::error::Error for SubscriptionError {}

#[cfg(test)]
mod tests {
    use super::AccountNotificationEnvelope;

    #[test]
    fn parses_javascript_rounded_rent_epoch_notifications() {
        let payload = r#"{
            "jsonrpc":"2.0",
            "method":"accountNotification",
            "params":{
                "result":{
                    "context":{"slot":438461458},
                    "value":{
                        "data":["","base64"],
                        "executable":false,
                        "lamports":1169280,
                        "owner":"Sysvar1111111111111111111111111111111111111",
                        "rentEpoch":18446744073709552000,
                        "space":40
                    }
                },
                "subscription":574975
            }
        }"#;

        let notification = serde_json::from_str::<AccountNotificationEnvelope>(payload).unwrap();
        assert_eq!(notification.params.subscription, 574975);
    }
}

#[cfg(test)]
mod classify_tests {
    use super::classify_message;
    use super::IncomingMessage;

    fn notification(subscription: u64, slot: u64) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","method":"accountNotification","params":{{"result":{{"context":{{"slot":{slot}}},"value":{{"lamports":1,"data":["AAAA","base64"],"owner":"11111111111111111111111111111111","executable":false,"rentEpoch":0,"space":4}}}},"subscription":{subscription}}}}}"#
        )
    }

    #[test]
    fn notifications_around_a_subscribe_ack_are_all_kept() {
        let frames = [
            notification(7, 10),
            r#"{"jsonrpc":"2.0","result":7,"id":42}"#.to_string(),
            notification(7, 11),
        ];

        let mut subscriptions = Vec::new();
        let mut response_ids = Vec::new();
        for frame in &frames {
            match classify_message(frame) {
                IncomingMessage::Notification(envelope) => {
                    subscriptions.push(envelope.params.subscription);
                }
                IncomingMessage::Response { id, result } => {
                    response_ids.push((id, result.unwrap().as_u64().unwrap()));
                }
                other => panic!("frame was dropped: {other:?}"),
            }
        }

        assert_eq!(subscriptions, vec![7, 7]);
        assert_eq!(response_ids, vec![(42, 7)]);
    }

    #[test]
    fn rpc_error_is_a_response() {
        let frame =
            r#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"Invalid request"},"id":9}"#;
        match classify_message(frame) {
            IncomingMessage::Response { id, result } => {
                assert_eq!(id, 9);
                assert_eq!(result.unwrap_err(), "Invalid request");
            }
            other => panic!("expected response, got {other:?}"),
        }
    }

    #[test]
    fn unreadable_notification_does_not_look_like_a_response() {
        let frame =
            r#"{"jsonrpc":"2.0","method":"accountNotification","params":{"subscription":1}}"#;
        match classify_message(frame) {
            IncomingMessage::Malformed(_) => {}
            other => panic!("expected malformed notification, got {other:?}"),
        }
    }
}