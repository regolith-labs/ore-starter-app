use async_trait::async_trait;
use futures_util::SinkExt;
use futures_util::StreamExt;
use gloo_net::websocket::futures::WebSocket;
use gloo_net::websocket::Message as GlooMessage;
use serde::Serialize;

use super::{
    classify_message, AccountSubscribe, AccountSubscribeConfig, IncomingMessage, JsonRpcRequest,
    SubscriptionError,
};

/// WebSocket client for account subscriptions.
///
/// Writing a request never reads the socket. The worker is the only caller of
/// `recv_incoming`, so an `accountNotification` that arrives before a subscribe
/// acknowledgement stays in the stream until that call takes it.
pub struct AccountSubscribeGateway {
    writer: futures_util::stream::SplitSink<WebSocket, GlooMessage>,
    reader: futures_util::stream::SplitStream<WebSocket>,
}

impl AccountSubscribeGateway {
    async fn send_request<T: Serialize>(
        &mut self,
        request: &JsonRpcRequest<T>,
    ) -> Result<(), SubscriptionError> {
        let req_json = serde_json::to_string(&request)
            .map_err(|e| SubscriptionError::ParseError(e.to_string()))?;
        self.writer
            .send(GlooMessage::Text(req_json))
            .await
            .map_err(|e| SubscriptionError::Other(e.to_string()))
    }
}

#[async_trait(?Send)]
impl AccountSubscribe for AccountSubscribeGateway {
    async fn connect(url: &str) -> Result<Self, SubscriptionError> {
        let ws = WebSocket::open(url)
            .map_err(|e| SubscriptionError::ConnectionError(format!("{:?}", e)))?;
        let (writer, reader) = ws.split();
        Ok(Self { writer, reader })
    }

    async fn send_subscribe(
        &mut self,
        account: &str,
        request_id: u32,
    ) -> Result<(), SubscriptionError> {
        let config = AccountSubscribeConfig {
            encoding: "base64".to_string(),
            commitment: "confirmed".to_string(),
        };
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: request_id,
            method: "accountSubscribe".to_string(),
            params: (account.to_string(), config),
        };
        self.send_request(&request).await
    }

    async fn send_unsubscribe(
        &mut self,
        subscription: u64,
        request_id: u32,
    ) -> Result<(), SubscriptionError> {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: request_id,
            method: "accountUnsubscribe".to_string(),
            params: (subscription,),
        };
        self.send_request(&request).await
    }

    async fn send_ping(&mut self) -> Result<(), SubscriptionError> {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: 0,
            method: "ping".to_string(),
            params: (),
        };
        self.send_request(&request).await
    }

    async fn recv_incoming(&mut self) -> Result<IncomingMessage, SubscriptionError> {
        match self.reader.next().await {
            Some(Ok(GlooMessage::Text(text))) => Ok(classify_message(&text)),
            Some(Ok(_)) => {
                log::info!("Ignoring non-text websocket message");
                Ok(IncomingMessage::Ignored)
            }
            Some(Err(e)) => Err(SubscriptionError::ConnectionError(e.to_string())),
            None => Err(SubscriptionError::Other(
                "WebSocket stream ended".to_string(),
            )),
        }
    }
}