use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

pub type ClientId = Uuid;
pub type Room = String;

#[derive(Debug, Error)]
pub enum WsError {
    #[error("Authentication failed: {0}")]
    AuthFailed(String),
    /// The validator could not decide (its store did not answer). This is
    /// not a refusal: see [`WsServer::with_unavailable_grace`].
    #[error("Token validation unavailable: {0}")]
    ValidatorUnavailable(String),
    #[error("Connection closed")]
    ConnectionClosed,
    #[error("Room not found: {0}")]
    RoomNotFound(String),
    #[error("WebSocket error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("Send error: {0}")]
    Send(String),
}

pub type WsResult<T> = Result<T, WsError>;

/// Rooms one client may hold at a time.
pub const MAX_ROOMS_PER_CLIENT: usize = 64;

/// Whether a client of `tenant_id` may join `room`: only the tenant's own
/// rooms (`tenant:{tenant_id}:...`, see `live_updates`).
#[must_use]
pub fn room_belongs_to_tenant(room: &str, tenant_id: &str) -> bool {
    room.strip_prefix("tenant:")
        .and_then(|rest| rest.strip_prefix(tenant_id))
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|rest| !rest.is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthToken {
    pub user_id: String,
    pub tenant_id: String,
    pub permissions: Vec<String>,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub client_id: ClientId,
    pub user_id: String,
    pub tenant_id: String,
    pub rooms: HashSet<Room>,
    pub connected_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WsClientMessage {
    #[serde(rename_all = "camelCase")]
    Authenticate {
        token: String,
    },
    #[serde(rename_all = "camelCase")]
    Subscribe {
        room: Room,
    },
    #[serde(rename_all = "camelCase")]
    Unsubscribe {
        room: Room,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WsServerMessage {
    #[serde(rename_all = "camelCase")]
    Authenticated {
        client_id: ClientId,
    },
    #[serde(rename_all = "camelCase")]
    Subscribed {
        room: Room,
    },
    #[serde(rename_all = "camelCase")]
    Unsubscribed {
        room: Room,
    },
    #[serde(rename_all = "camelCase")]
    RoomMessage {
        room: Room,
        payload: serde_json::Value,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        message: String,
    },
    Pong,
}

#[async_trait::async_trait]
pub trait TokenValidator: Send + Sync {
    async fn validate(&self, token: &str) -> WsResult<AuthToken>;
}

pub struct RoomState {
    pub members: HashSet<ClientId>,
    pub broadcast_tx: broadcast::Sender<WsServerMessage>,
}

pub struct WsServer {
    clients: Arc<DashMap<ClientId, ClientInfo>>,
    rooms: Arc<DashMap<Room, RoomState>>,
    token_validator: Arc<dyn TokenValidator>,
    client_senders: Arc<DashMap<ClientId, mpsc::Sender<WsServerMessage>>>,
    shutdown: Arc<RwLock<bool>>,
    recheck_interval: std::time::Duration,
    auth_cache_ttl: std::time::Duration,
    unavailable_grace: std::time::Duration,
}

/// How long a passed check of an open socket covers its next client
/// messages, by default. A revocation takes effect on a socket's messages
/// within this time.
pub const DEFAULT_AUTH_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long an open socket stays open while the validator cannot decide
/// ([`WsError::ValidatorUnavailable`]), by default, counted from its last
/// passed check. Every message and periodic check in that time asks again.
pub const DEFAULT_UNAVAILABLE_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// What an open socket knows about its own authorization.
struct SocketAuth {
    /// When the validator last confirmed the token for this socket.
    confirmed_at: tokio::time::Instant,
}

impl SocketAuth {
    fn confirmed_now() -> Self {
        Self {
            confirmed_at: tokio::time::Instant::now(),
        }
    }
}

/// How often an open socket's token and membership are checked again, by
/// default (besides before a client message, see [`DEFAULT_AUTH_CACHE_TTL`]).
pub const DEFAULT_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

impl WsServer {
    /// Check an open socket's token and membership every `interval` (and
    /// before every client message).
    #[must_use]
    pub fn with_recheck_interval(mut self, interval: std::time::Duration) -> Self {
        self.recheck_interval = interval;
        self
    }

    /// Let a passed check of an open socket cover its client messages for
    /// `ttl` (zero: validate before every message).
    #[must_use]
    pub fn with_auth_cache_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.auth_cache_ttl = ttl;
        self
    }

    /// Keep an open socket for `grace` after its last passed check while
    /// the validator cannot decide (zero: close at once).
    #[must_use]
    pub fn with_unavailable_grace(mut self, grace: std::time::Duration) -> Self {
        self.unavailable_grace = grace;
        self
    }

    /// Whether the socket of `client_id`, opened with `token`, may stay
    /// open: the token still validates (not revoked or expired, the user
    /// still active and a member) for the same user and tenant.
    ///
    /// Before a client message (`for_message`), a check passed within the
    /// cache time is taken as still valid. A refusal always closes the
    /// socket. When the validator cannot decide, the socket stays open
    /// until the grace time since its last passed check is over.
    async fn still_authorized(
        &self,
        client_id: ClientId,
        token: &str,
        auth: &mut SocketAuth,
        for_message: bool,
    ) -> bool {
        if for_message && auth.confirmed_at.elapsed() < self.auth_cache_ttl {
            return true;
        }
        let Some((user, tenant)) = self
            .clients
            .get(&client_id)
            .map(|c| (c.user_id.clone(), c.tenant_id.clone()))
        else {
            return false;
        };
        match self.token_validator.validate(token).await {
            Ok(checked) => {
                let valid = checked.user_id == user
                    && checked.tenant_id == tenant
                    && checked.expires_at > chrono::Utc::now().timestamp();
                if valid {
                    auth.confirmed_at = tokio::time::Instant::now();
                }
                valid
            }
            Err(WsError::ValidatorUnavailable(reason)) => {
                let keep = auth.confirmed_at.elapsed() < self.unavailable_grace;
                tracing::warn!(
                    %client_id,
                    %reason,
                    keep,
                    "token validation unavailable for an open socket"
                );
                keep
            }
            Err(_) => false,
        }
    }

    pub fn new(token_validator: Arc<dyn TokenValidator>) -> Self {
        Self {
            clients: Arc::new(DashMap::new()),
            rooms: Arc::new(DashMap::new()),
            token_validator,
            client_senders: Arc::new(DashMap::new()),
            shutdown: Arc::new(RwLock::new(false)),
            recheck_interval: DEFAULT_RECHECK_INTERVAL,
            auth_cache_ttl: DEFAULT_AUTH_CACHE_TTL,
            unavailable_grace: DEFAULT_UNAVAILABLE_GRACE,
        }
    }

    pub async fn listen(self: &Arc<Self>, addr: SocketAddr) -> WsResult<()> {
        let listener = TcpListener::bind(addr).await?;
        tracing::info!("WebSocket server listening on {addr}");

        loop {
            if *self.shutdown.read().await {
                break;
            }

            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, peer_addr)) => {
                            let server = Arc::clone(self);
                            tokio::spawn(async move {
                                if let Err(e) = server.handle_connection(stream, peer_addr).await {
                                    tracing::warn!("Connection from {peer_addr} error: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            tracing::error!("Accept error: {e}");
                        }
                    }
                }
                () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}

            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        let mut flag = self.shutdown.write().await;
        *flag = true;
    }

    pub async fn handle_connection(
        self: &Arc<Self>,
        stream: TcpStream,
        peer_addr: SocketAddr,
    ) -> WsResult<()> {
        let ws_stream = tokio_tungstenite::accept_async(stream).await?;
        let (mut ws_sender, mut ws_receiver) = ws_stream.split();

        tracing::debug!("New WebSocket connection from {peer_addr}");

        let auth_msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws_receiver.next())
            .await
            .map_err(|_| WsError::AuthFailed("Authentication timeout".into()))?
            .ok_or(WsError::ConnectionClosed)?
            .map_err(WsError::WebSocket)?;

        let client_msg: WsClientMessage = match auth_msg {
            Message::Text(text) => serde_json::from_str(&text)?,
            _ => return Err(WsError::AuthFailed("Expected text message".into())),
        };

        let token = match client_msg {
            WsClientMessage::Authenticate { token } => token,
            _ => {
                return Err(WsError::AuthFailed(
                    "First message must be Authenticate".into(),
                ));
            }
        };

        let auth_token = self.token_validator.validate(&token).await?;
        let client_id = Uuid::new_v4();
        let now = chrono::Utc::now().timestamp();

        let client_info = ClientInfo {
            client_id,
            user_id: auth_token.user_id.clone(),
            tenant_id: auth_token.tenant_id.clone(),
            rooms: HashSet::new(),
            connected_at: now,
        };

        self.clients.insert(client_id, client_info);

        let auth_response = WsServerMessage::Authenticated { client_id };
        let auth_json = serde_json::to_string(&auth_response)?;
        ws_sender.send(Message::Text(auth_json.into())).await?;

        let (msg_tx, mut msg_rx) = mpsc::channel::<WsServerMessage>(256);
        self.client_senders.insert(client_id, msg_tx);

        let server = Arc::clone(self);
        let mut recheck = tokio::time::interval(self.recheck_interval);
        recheck.tick().await;
        let mut socket_auth = SocketAuth::confirmed_now();
        let result: WsResult<()> = async {
            loop {
                tokio::select! {
                    _ = recheck.tick() => {
                        if !server.still_authorized(client_id, &token, &mut socket_auth, false).await {
                            let _ = ws_sender.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    incoming = ws_receiver.next() => {
                        match incoming {
                            Some(Ok(Message::Text(text))) => {
                                if !server.still_authorized(client_id, &token, &mut socket_auth, true).await {
                                    let _ = ws_sender.send(Message::Close(None)).await;
                                    break;
                                }
                                let msg: WsClientMessage = serde_json::from_str(&text)?;
                                let response = server.handle_client_message(client_id, msg).await?;
                                if let Some(resp) = response {
                                    let json = serde_json::to_string(&resp)?;
                                    ws_sender.send(Message::Text(json.into())).await?;
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => {
                                break;
                            }
                            Some(Ok(Message::Ping(data))) => {
                                ws_sender.send(Message::Pong(data)).await?;
                            }
                            Some(Err(e)) => {
                                tracing::warn!("WebSocket receive error for {client_id}: {e}");
                                break;
                            }
                            _ => {}
                        }
                    }
                    outgoing = msg_rx.recv() => {
                        match outgoing {
                            Some(msg) => {
                                let json = serde_json::to_string(&msg)?;
                                ws_sender.send(Message::Text(json.into())).await?;
                            }
                            None => break,
                        }
                    }
                }
            }
            Ok(())
        }
        .await;

        self.disconnect_client(client_id).await;
        result
    }

    async fn handle_client_message(
        &self,
        client_id: ClientId,
        msg: WsClientMessage,
    ) -> WsResult<Option<WsServerMessage>> {
        match msg {
            WsClientMessage::Subscribe { room } => {
                let Some((tenant_id, held)) = self
                    .clients
                    .get(&client_id)
                    .map(|c| (c.tenant_id.clone(), c.rooms.len()))
                else {
                    return Err(WsError::ConnectionClosed);
                };
                if !room_belongs_to_tenant(&room, &tenant_id) {
                    return Ok(Some(WsServerMessage::Error {
                        message: format!("room {room} is not a room of your tenant"),
                    }));
                }
                if held >= MAX_ROOMS_PER_CLIENT {
                    return Ok(Some(WsServerMessage::Error {
                        message: format!("at most {MAX_ROOMS_PER_CLIENT} rooms per connection"),
                    }));
                }
                self.subscribe_to_room(client_id, &room).await?;
                Ok(Some(WsServerMessage::Subscribed { room }))
            }
            WsClientMessage::Unsubscribe { room } => {
                self.unsubscribe_from_room(client_id, &room).await;
                Ok(Some(WsServerMessage::Unsubscribed { room }))
            }
            WsClientMessage::Ping => Ok(Some(WsServerMessage::Pong)),
            WsClientMessage::Authenticate { .. } => Ok(Some(WsServerMessage::Error {
                message: "Already authenticated".into(),
            })),
        }
    }

    async fn subscribe_to_room(&self, client_id: ClientId, room: &str) -> WsResult<()> {
        self.rooms
            .entry(room.to_string())
            .or_insert_with(|| {
                let (tx, _) = broadcast::channel(1024);
                RoomState {
                    members: HashSet::new(),
                    broadcast_tx: tx,
                }
            })
            .members
            .insert(client_id);

        if let Some(mut client) = self.clients.get_mut(&client_id) {
            client.rooms.insert(room.to_string());
        }

        tracing::debug!("Client {client_id} subscribed to room {room}");
        Ok(())
    }

    async fn unsubscribe_from_room(&self, client_id: ClientId, room: &str) {
        if let Some(mut room_state) = self.rooms.get_mut(room) {
            room_state.members.remove(&client_id);
        }
        self.rooms
            .remove_if(room, |_, state| state.members.is_empty());
        if let Some(mut client) = self.clients.get_mut(&client_id) {
            client.rooms.remove(room);
        }
        tracing::debug!("Client {client_id} unsubscribed from room {room}");
    }

    async fn disconnect_client(&self, client_id: ClientId) {
        if let Some((_, client_info)) = self.clients.remove(&client_id) {
            for room in &client_info.rooms {
                if let Some(mut room_state) = self.rooms.get_mut(room) {
                    room_state.members.remove(&client_id);
                }
                self.rooms
                    .remove_if(room, |_, state| state.members.is_empty());
            }
        }
        self.client_senders.remove(&client_id);
        tracing::debug!("Client {client_id} disconnected");
    }

    pub async fn broadcast_to_room(
        &self,
        room: &str,
        payload: serde_json::Value,
    ) -> WsResult<usize> {
        let members: Vec<ClientId> = match self.rooms.get(room) {
            Some(room_state) => room_state.members.iter().copied().collect(),
            None => return Ok(0),
        };

        let msg = WsServerMessage::RoomMessage {
            room: room.to_string(),
            payload,
        };

        let mut sent = 0usize;
        for client_id in &members {
            if let Some(sender) = self.client_senders.get(client_id)
                && sender.send(msg.clone()).await.is_ok()
            {
                sent += 1;
            }
        }
        Ok(sent)
    }

    pub fn connected_clients(&self) -> usize {
        self.clients.len()
    }

    pub fn room_members(&self, room: &str) -> Vec<ClientId> {
        self.rooms
            .get(room)
            .map(|r| r.members.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn client_rooms(&self, client_id: &ClientId) -> HashSet<Room> {
        self.clients
            .get(client_id)
            .map(|c| c.rooms.clone())
            .unwrap_or_default()
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/", get(ws_upgrade_handler))
            .with_state(self)
    }

    async fn handle_axum_socket(self: Arc<Self>, socket: WebSocket) -> WsResult<()> {
        let (mut ws_sender, mut ws_receiver) = socket.split();

        let auth_msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws_receiver.next())
            .await
            .map_err(|_| WsError::AuthFailed("Authentication timeout".into()))?
            .ok_or(WsError::ConnectionClosed)?;

        let client_msg: WsClientMessage = match auth_msg {
            Ok(AxumWsMessage::Text(text)) => serde_json::from_str(text.as_str())?,
            Ok(_) => return Err(WsError::AuthFailed("Expected text message".into())),
            Err(err) => {
                return Err(WsError::Send(format!(
                    "WebSocket auth receive failed: {err}"
                )));
            }
        };

        let token = match client_msg {
            WsClientMessage::Authenticate { token } => token,
            _ => {
                return Err(WsError::AuthFailed(
                    "First message must be Authenticate".into(),
                ));
            }
        };

        let auth_token = self.token_validator.validate(&token).await?;
        let client_id = Uuid::new_v4();
        let now = chrono::Utc::now().timestamp();

        let client_info = ClientInfo {
            client_id,
            user_id: auth_token.user_id.clone(),
            tenant_id: auth_token.tenant_id.clone(),
            rooms: HashSet::new(),
            connected_at: now,
        };

        self.clients.insert(client_id, client_info);

        let auth_response = WsServerMessage::Authenticated { client_id };
        let auth_json = serde_json::to_string(&auth_response)?;
        ws_sender
            .send(AxumWsMessage::Text(auth_json.into()))
            .await
            .map_err(|e| WsError::Send(format!("Failed to send auth response: {e}")))?;

        let (msg_tx, mut msg_rx) = mpsc::channel::<WsServerMessage>(256);
        self.client_senders.insert(client_id, msg_tx);

        let server = Arc::clone(&self);
        let mut recheck = tokio::time::interval(self.recheck_interval);
        recheck.tick().await;
        let mut socket_auth = SocketAuth::confirmed_now();
        let result: WsResult<()> = async {
            loop {
                tokio::select! {
                    _ = recheck.tick() => {
                        if !server.still_authorized(client_id, &token, &mut socket_auth, false).await {
                            let _ = ws_sender.send(AxumWsMessage::Close(None)).await;
                            break;
                        }
                    }
                    incoming = ws_receiver.next() => {
                        match incoming {
                            Some(Ok(AxumWsMessage::Text(text))) => {
                                if !server.still_authorized(client_id, &token, &mut socket_auth, true).await {
                                    let _ = ws_sender.send(AxumWsMessage::Close(None)).await;
                                    break;
                                }
                                let msg: WsClientMessage = serde_json::from_str(text.as_str())?;
                                let response = server.handle_client_message(client_id, msg).await?;
                                if let Some(resp) = response {
                                    let json = serde_json::to_string(&resp)?;
                                    ws_sender.send(AxumWsMessage::Text(json.into())).await.map_err(|e| {
                                        WsError::Send(format!("Failed to send response: {e}"))
                                    })?;
                                }
                            }
                            Some(Ok(AxumWsMessage::Close(_))) | None => {
                                break;
                            }
                            Some(Ok(AxumWsMessage::Ping(data))) => {
                                ws_sender.send(AxumWsMessage::Pong(data)).await.map_err(|e| {
                                    WsError::Send(format!("Failed to send pong: {e}"))
                                })?;
                            }
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                tracing::warn!("WebSocket receive error for {client_id}: {e}");
                                break;
                            }
                        }
                    }
                    outgoing = msg_rx.recv() => {
                        match outgoing {
                            Some(msg) => {
                                let json = serde_json::to_string(&msg)?;
                                ws_sender.send(AxumWsMessage::Text(json.into())).await.map_err(|e| {
                                    WsError::Send(format!("Failed to send outbound room message: {e}"))
                                })?;
                            }
                            None => break,
                        }
                    }
                }
            }
            Ok(())
        }
        .await;

        self.disconnect_client(client_id).await;
        result
    }
}

async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    State(server): State<Arc<WsServer>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| async move {
        if let Err(err) = server.handle_axum_socket(socket).await {
            tracing::warn!("Axum WebSocket connection failed: {err}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockValidator {
        should_fail: AtomicBool,
        unavailable: AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl MockValidator {
        fn new(should_fail: bool) -> Self {
            Self {
                should_fail: AtomicBool::new(should_fail),
                unavailable: AtomicBool::new(false),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl TokenValidator for MockValidator {
        async fn validate(&self, token: &str) -> WsResult<AuthToken> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.unavailable.load(Ordering::Relaxed) {
                return Err(WsError::ValidatorUnavailable("store down".into()));
            }
            if self.should_fail.load(Ordering::Relaxed) {
                return Err(WsError::AuthFailed("Invalid token".into()));
            }
            Ok(AuthToken {
                user_id: format!("user-{token}"),
                tenant_id: "tenant-1".into(),
                permissions: vec!["read".into(), "write".into()],
                expires_at: chrono::Utc::now().timestamp() + 3600,
            })
        }
    }

    /// A client of the axum `/ws` route, authenticated with `token`.
    async fn connected_client(
        server: Arc<WsServer>,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let app = server.router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        let auth =
            serde_json::to_string(&WsClientMessage::Authenticate { token: "t".into() }).unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert!(reply.to_string().contains("authenticated"), "{reply}");
        ws
    }

    /// Whether the server ends the connection within `wait`.
    async fn closed_within(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        wait: std::time::Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, ws.next()).await {
                Err(_) => return false,
                Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => return true,
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    /// C6: a token revoked (or a membership removed) after connect ends the
    /// socket at the next message, not only at the next connect.
    #[tokio::test]
    async fn a_revoked_token_ends_the_socket_at_the_next_message() {
        let validator = Arc::new(MockValidator::new(false));
        let server = Arc::new(
            WsServer::new(validator.clone())
                .with_auth_cache_ttl(std::time::Duration::from_millis(50)),
        );
        let mut ws = connected_client(server).await;
        validator.should_fail.store(true, Ordering::Relaxed);
        // Older than the cache time: the next message is validated again.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let ping = serde_json::to_string(&WsClientMessage::Ping).unwrap();
        ws.send(Message::Text(ping.into())).await.unwrap();
        assert!(
            closed_within(&mut ws, std::time::Duration::from_secs(2)).await,
            "the socket outlived its token"
        );
    }

    /// A passed check covers the messages of the cache time: a burst of
    /// messages does not cost one validation each.
    #[tokio::test]
    async fn a_burst_of_messages_is_validated_once() {
        let validator = Arc::new(MockValidator::new(false));
        let server = Arc::new(WsServer::new(validator.clone()));
        let mut ws = connected_client(server).await;
        let after_connect = validator.calls.load(Ordering::Relaxed);
        let ping = serde_json::to_string(&WsClientMessage::Ping).unwrap();
        for _ in 0..20 {
            ws.send(Message::Text(ping.clone().into())).await.unwrap();
            let pong = ws.next().await.unwrap().unwrap();
            assert!(pong.to_string().to_lowercase().contains("pong"), "{pong}");
        }
        assert_eq!(
            validator.calls.load(Ordering::Relaxed),
            after_connect,
            "messages within the cache time were validated again"
        );
    }

    /// A validator that cannot decide (its store is down) is not a refusal:
    /// the socket stays open and is asked again, and a refusal after the
    /// store is back still closes it.
    #[tokio::test]
    async fn a_validator_outage_does_not_close_the_socket() {
        let validator = Arc::new(MockValidator::new(false));
        let server = Arc::new(
            WsServer::new(validator.clone())
                .with_recheck_interval(std::time::Duration::from_millis(50))
                .with_auth_cache_ttl(std::time::Duration::ZERO),
        );
        let mut ws = connected_client(server).await;
        validator.unavailable.store(true, Ordering::Relaxed);
        let ping = serde_json::to_string(&WsClientMessage::Ping).unwrap();
        ws.send(Message::Text(ping.into())).await.unwrap();
        assert!(
            !closed_within(&mut ws, std::time::Duration::from_millis(400)).await,
            "a validator outage closed the socket"
        );
        validator.unavailable.store(false, Ordering::Relaxed);
        validator.should_fail.store(true, Ordering::Relaxed);
        assert!(
            closed_within(&mut ws, std::time::Duration::from_secs(2)).await,
            "the socket outlived its token after the outage"
        );
    }

    /// An outage keeps a socket only for the grace time since its last
    /// passed check: an unconfirmed socket does not stay open for ever.
    #[tokio::test]
    async fn a_long_validator_outage_closes_the_socket() {
        let validator = Arc::new(MockValidator::new(false));
        let server = Arc::new(
            WsServer::new(validator.clone())
                .with_recheck_interval(std::time::Duration::from_millis(50))
                .with_unavailable_grace(std::time::Duration::from_millis(200)),
        );
        let mut ws = connected_client(server).await;
        validator.unavailable.store(true, Ordering::Relaxed);
        assert!(
            closed_within(&mut ws, std::time::Duration::from_secs(2)).await,
            "the socket stayed open through an outage longer than the grace time"
        );
    }

    /// C6: an idle socket is re-checked periodically.
    #[tokio::test]
    async fn an_idle_socket_is_rechecked_periodically() {
        let validator = Arc::new(MockValidator::new(false));
        let server = Arc::new(
            WsServer::new(validator.clone())
                .with_recheck_interval(std::time::Duration::from_millis(100)),
        );
        let mut ws = connected_client(server).await;
        validator.should_fail.store(true, Ordering::Relaxed);
        assert!(
            closed_within(&mut ws, std::time::Duration::from_secs(2)).await,
            "an idle socket outlived its token"
        );
    }

    #[test]
    fn test_ws_server_creation() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        assert_eq!(server.connected_clients(), 0);
    }

    #[tokio::test]
    async fn test_room_subscription_lifecycle() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let client_info = ClientInfo {
            client_id,
            user_id: "user-1".into(),
            tenant_id: "tenant-1".into(),
            rooms: HashSet::new(),
            connected_at: chrono::Utc::now().timestamp(),
        };
        server.clients.insert(client_id, client_info);

        server
            .subscribe_to_room(client_id, "layer:project:123")
            .await
            .expect("subscribe should succeed");
        assert!(
            server
                .room_members("layer:project:123")
                .contains(&client_id)
        );
        assert!(
            server
                .client_rooms(&client_id)
                .contains("layer:project:123")
        );

        server
            .unsubscribe_from_room(client_id, "layer:project:123")
            .await;
        assert!(
            !server
                .room_members("layer:project:123")
                .contains(&client_id)
        );
    }

    #[tokio::test]
    async fn test_broadcast_to_room() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let client_info = ClientInfo {
            client_id,
            user_id: "user-1".into(),
            tenant_id: "tenant-1".into(),
            rooms: HashSet::new(),
            connected_at: chrono::Utc::now().timestamp(),
        };
        server.clients.insert(client_id, client_info);

        let (tx, mut rx) = mpsc::channel(256);
        server.client_senders.insert(client_id, tx);

        server
            .subscribe_to_room(client_id, "room-a")
            .await
            .expect("subscribe should succeed");

        let payload = serde_json::json!({"event": "test"});
        let sent = server
            .broadcast_to_room("room-a", payload.clone())
            .await
            .expect("broadcast should succeed");
        assert_eq!(sent, 1);

        let received = rx.recv().await.expect("should receive message");
        match received {
            WsServerMessage::RoomMessage { room, payload: p } => {
                assert_eq!(room, "room-a");
                assert_eq!(p, payload);
            }
            other => panic!("Expected RoomMessage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_broadcast_to_empty_room() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);

        let sent = server
            .broadcast_to_room("nonexistent", serde_json::json!({}))
            .await
            .expect("broadcast should succeed");
        assert_eq!(sent, 0);
    }

    #[tokio::test]
    async fn test_disconnect_client_cleanup() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let client_info = ClientInfo {
            client_id,
            user_id: "user-1".into(),
            tenant_id: "tenant-1".into(),
            rooms: HashSet::new(),
            connected_at: chrono::Utc::now().timestamp(),
        };
        server.clients.insert(client_id, client_info);

        let (tx, _rx) = mpsc::channel(256);
        server.client_senders.insert(client_id, tx);

        server
            .subscribe_to_room(client_id, "room-1")
            .await
            .expect("subscribe should succeed");
        server
            .subscribe_to_room(client_id, "room-2")
            .await
            .expect("subscribe should succeed");

        assert_eq!(server.connected_clients(), 1);

        server.disconnect_client(client_id).await;

        assert_eq!(server.connected_clients(), 0);
        assert!(!server.room_members("room-1").contains(&client_id));
        assert!(!server.room_members("room-2").contains(&client_id));
    }

    #[test]
    fn test_client_message_serialization() {
        let msg = WsClientMessage::Subscribe {
            room: "layer:project:abc".into(),
        };
        let json = serde_json::to_string(&msg).expect("serialize should succeed");
        let deserialized: WsClientMessage =
            serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(msg, deserialized);
    }

    #[test]
    fn test_server_message_serialization() {
        let msg = WsServerMessage::RoomMessage {
            room: "room-1".into(),
            payload: serde_json::json!({"key": "value"}),
        };
        let json = serde_json::to_string(&msg).expect("serialize should succeed");
        let deserialized: WsServerMessage =
            serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(msg, deserialized);
    }

    #[tokio::test]
    async fn test_handle_client_message_subscribe() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let client_info = ClientInfo {
            client_id,
            user_id: "user-1".into(),
            tenant_id: "tenant-1".into(),
            rooms: HashSet::new(),
            connected_at: chrono::Utc::now().timestamp(),
        };
        server.clients.insert(client_id, client_info);

        let response = server
            .handle_client_message(
                client_id,
                WsClientMessage::Subscribe {
                    room: "tenant:tenant-1:room-x".into(),
                },
            )
            .await
            .expect("handle should succeed");

        assert_eq!(
            response,
            Some(WsServerMessage::Subscribed {
                room: "tenant:tenant-1:room-x".into()
            })
        );
    }

    #[tokio::test]
    async fn test_handle_client_message_ping() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let response = server
            .handle_client_message(client_id, WsClientMessage::Ping)
            .await
            .expect("handle should succeed");

        assert_eq!(response, Some(WsServerMessage::Pong));
    }

    #[tokio::test]
    async fn test_handle_duplicate_authenticate() {
        let validator = Arc::new(MockValidator::new(false));
        let server = WsServer::new(validator);
        let client_id = Uuid::new_v4();

        let response = server
            .handle_client_message(
                client_id,
                WsClientMessage::Authenticate {
                    token: "abc".into(),
                },
            )
            .await
            .expect("handle should succeed");

        match response {
            Some(WsServerMessage::Error { message }) => {
                assert_eq!(message, "Already authenticated");
            }
            other => panic!("Expected Error, got {other:?}"),
        }
    }

    #[test]
    fn test_ws_error_display() {
        let err = WsError::AuthFailed("bad token".into());
        assert_eq!(err.to_string(), "Authentication failed: bad token");

        let err = WsError::RoomNotFound("room-x".into());
        assert_eq!(err.to_string(), "Room not found: room-x");
    }

    #[tokio::test]
    async fn test_token_validator_success() {
        let validator = MockValidator::new(false);
        let result = validator.validate("test-token").await;
        assert!(result.is_ok());
        let token = result.expect("should be ok");
        assert_eq!(token.user_id, "user-test-token");
        assert_eq!(token.tenant_id, "tenant-1");
    }

    #[tokio::test]
    async fn test_token_validator_failure() {
        let validator = MockValidator::new(true);
        let result = validator.validate("test-token").await;
        assert!(result.is_err());
        match result {
            Err(WsError::AuthFailed(msg)) => assert_eq!(msg, "Invalid token"),
            other => panic!("Expected AuthFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn clients_subscribe_only_to_their_tenants_rooms() {
        let server = WsServer::new(Arc::new(MockValidator::new(false)));
        let client_id = Uuid::new_v4();
        server.clients.insert(
            client_id,
            ClientInfo {
                client_id,
                user_id: "user-1".into(),
                tenant_id: "tenant-1".into(),
                rooms: HashSet::new(),
                connected_at: chrono::Utc::now().timestamp(),
            },
        );
        let subscribe = |room: &str| WsClientMessage::Subscribe { room: room.into() };
        for foreign in [
            "tenant:tenant-2:policy",
            "layer:project:1",
            "tenant:tenant-1",
        ] {
            let reply = server
                .handle_client_message(client_id, subscribe(foreign))
                .await
                .expect("reply");
            assert!(
                matches!(reply, Some(WsServerMessage::Error { .. })),
                "subscribed to {foreign}: {reply:?}"
            );
            assert!(server.room_members(foreign).is_empty(), "{foreign}");
        }
        let own = "tenant:tenant-1:policy";
        let reply = server
            .handle_client_message(client_id, subscribe(own))
            .await
            .expect("reply");
        assert!(matches!(reply, Some(WsServerMessage::Subscribed { .. })));
        assert!(server.room_members(own).contains(&client_id));

        // A client holds a bounded number of rooms.
        for i in 0..MAX_ROOMS_PER_CLIENT {
            let _ = server
                .handle_client_message(client_id, subscribe(&format!("tenant:tenant-1:r{i}")))
                .await;
        }
        let reply = server
            .handle_client_message(client_id, subscribe("tenant:tenant-1:one-too-many"))
            .await
            .expect("reply");
        assert!(matches!(reply, Some(WsServerMessage::Error { .. })));
        // Leaving a room drops it once empty.
        server
            .handle_client_message(client_id, WsClientMessage::Unsubscribe { room: own.into() })
            .await
            .expect("reply");
        assert!(!server.rooms.contains_key(own));
    }
}
