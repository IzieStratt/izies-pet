//! The real Socket Mode transport: `apps.connections.open` for a one-shot wss URL, then a tokio-tungstenite
//! connection over rustls. Implements [`Transport`], so `socket::run` reconnects and logs like Python's loop.
use super::socket::{open_connection_url, Connection, Transport};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub struct WsTransport {
    pub client: reqwest::Client,
    pub api_base: String,
    pub app_token: String,
}

impl WsTransport {
    pub fn new(app_token: impl Into<String>) -> Self {
        WsTransport { client: crate::http::client().clone(), api_base: super::api::DEFAULT_BASE.into(), app_token: app_token.into() }
    }
}

pub struct WsConnection {
    stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
}

impl Transport for WsTransport {
    type Conn = WsConnection;

    async fn connect(&self) -> Result<WsConnection, String> {
        let url = open_connection_url(&self.client, &self.api_base, &self.app_token).await?;
        connect_url(&url).await
    }
}

/// Connects to an already-open wss URL (split out so a local test server can be used).
pub async fn connect_url(url: &str) -> Result<WsConnection, String> {
    let (stream, _) = tokio_tungstenite::connect_async(url).await.map_err(|e| e.to_string())?;
    Ok(WsConnection { stream })
}

impl Connection for WsConnection {
    async fn recv(&mut self) -> Option<Result<String, String>> {
        loop {
            match self.stream.next().await? {
                Ok(Message::Text(t)) => return Some(Ok(t.to_string())),
                Ok(Message::Ping(p)) => {
                    if let Err(e) = self.stream.send(Message::Pong(p)).await {
                        return Some(Err(e.to_string()));
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(e) => return Some(Err(e.to_string())),
            }
        }
    }

    async fn send(&mut self, text: String) -> Result<(), String> {
        self.stream.send(Message::Text(text.into())).await.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A plaintext ws:// server on localhost: sends hello + an event, expects the ack, then closes.
    #[tokio::test]
    async fn talks_to_a_local_websocket_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            ws.send(Message::Text(r#"{"type":"hello"}"#.into())).await.unwrap();
            ws.send(Message::Ping(vec![1].into())).await.unwrap();
            ws.send(Message::Text(r#"{"type":"events_api","envelope_id":"e1","payload":{}}"#.into())).await.unwrap();
            let ack = loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Text(t) => break t.to_string(),
                    _ => continue,
                }
            };
            ws.close(None).await.ok();
            ack
        });
        let mut conn = connect_url(&format!("ws://{addr}/")).await.unwrap();
        assert_eq!(conn.recv().await.unwrap().unwrap(), r#"{"type":"hello"}"#);
        assert!(conn.recv().await.unwrap().unwrap().contains("events_api"));
        conn.send(r#"{"envelope_id":"e1"}"#.into()).await.unwrap();
        assert!(conn.recv().await.is_none());
        assert_eq!(server.await.unwrap(), r#"{"envelope_id":"e1"}"#);
    }

    #[tokio::test]
    async fn connect_failure_is_an_error_string() {
        assert!(connect_url("ws://127.0.0.1:1/").await.is_err());
    }
}
