//! MTProto user client — port of `app/modules/telegram/telethon_client.py`
//! (Telethon 1.45) on `grammers` (ADR-192).
//!
//! Same shape as Python: a small client trait the connect and import
//! services use, domain errors instead of library errors, and a client
//! factory tests replace with an in-memory fake (`set_client_factory`).
//! The production path always uses the real grammers client.
//!
//! **Session format.** Sessions are stored exactly as Telethon's
//! `StringSession.save` wrote them, so a session connected by the
//! Python image keeps working and the other way round:
//! `"1" + urlsafe_b64encode(struct.pack(">B{n}sH256s", dc_id, ip, port,
//! auth_key))`, where `ip` is the 4-byte (IPv4, 352 base64 chars) or
//! 16-byte (IPv6) packed address and `auth_key` the 256-byte permanent
//! key of the home datacenter. An empty string means "no auth key"
//! (Telethon returns `""`). Loading one seeds a grammers
//! `MemorySession` with that home DC, address and key; saving reads
//! them back out.

use std::any::Any;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use base64::{engine::general_purpose::URL_SAFE, Engine as _};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Domain errors (`SessionPasswordNeeded`, `CodeExpired`, `CodeInvalid`,
/// `FloodWait`, `NotAuthorized`) plus anything else.
#[derive(Debug, Clone)]
pub enum MtError {
    PasswordNeeded,
    CodeExpired,
    CodeInvalid,
    FloodWait(u32),
    NotAuthorized,
    /// Any other failure (network, RPC, bad password). Python lets
    /// these propagate, so callers turn them into a 500 / job failure.
    Other(String),
}

impl std::fmt::Display for MtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MtError::PasswordNeeded => write!(f, "session password needed"),
            MtError::CodeExpired => write!(f, "login code expired"),
            MtError::CodeInvalid => write!(f, "login code invalid"),
            MtError::FloodWait(s) => write!(f, "flood wait: retry after {s}s"),
            MtError::NotAuthorized => write!(f, "session not authorized"),
            MtError::Other(m) => write!(f, "{m}"),
        }
    }
}

/// `MtprotoMessage` — the minimal message view the import needs.
#[derive(Clone)]
pub struct MtMessage {
    pub id: i64,
    pub text: Option<String>,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    /// `has_media` — Telethon's `msg.file is not None`.
    pub has_media: bool,
    /// The library message media (real adapter only), for download.
    pub raw: Option<Arc<dyn Any + Send + Sync>>,
    /// The bytes a fake client serves on download (tests only).
    pub media_bytes: Option<Vec<u8>>,
}

impl std::fmt::Debug for MtMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MtMessage")
            .field("id", &self.id)
            .field("file_name", &self.file_name)
            .field("mime_type", &self.mime_type)
            .field("has_media", &self.has_media)
            .finish()
    }
}

/// `MtprotoClient` — the contract the connect and import services use.
pub trait MtprotoClient: Send {
    fn connect(&mut self) -> BoxFut<'_, Result<(), MtError>>;
    fn disconnect(&mut self) -> BoxFut<'_, ()>;
    fn is_user_authorized(&mut self) -> BoxFut<'_, Result<bool, MtError>>;
    /// `send_code_request(phone)` → the `phone_code_hash` (`None` when
    /// Telegram returned none).
    fn send_code_request<'a>(
        &'a mut self,
        phone: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, MtError>>;
    fn sign_in_with_code<'a>(
        &'a mut self,
        phone: &'a str,
        code: &'a str,
        phone_code_hash: &'a str,
    ) -> BoxFut<'a, Result<(), MtError>>;
    fn sign_in_with_password<'a>(
        &'a mut self,
        password: &'a str,
    ) -> BoxFut<'a, Result<(), MtError>>;
    /// `StringSession.save` — `""` when there is no auth key yet.
    fn save_session(&self) -> String;
    /// `iter_messages(channel, limit)`, newest first.
    fn iter_messages<'a>(
        &'a mut self,
        channel: &'a str,
        limit: usize,
    ) -> BoxFut<'a, Result<Vec<MtMessage>, MtError>>;
    fn download_media_bytes<'a>(
        &'a mut self,
        message: &'a MtMessage,
    ) -> BoxFut<'a, Result<Vec<u8>, MtError>>;
}

/// `(session_str, api_id, api_hash) → client`.
pub type ClientFactory =
    Arc<dyn Fn(Option<String>, i32, String) -> Box<dyn MtprotoClient> + Send + Sync>;

static FACTORY: RwLock<Option<ClientFactory>> = RwLock::new(None);

/// `set_client_factory` — inject a fake client (tests only).
pub fn set_client_factory(factory: ClientFactory) {
    *FACTORY.write().unwrap_or_else(|p| p.into_inner()) = Some(factory);
}

/// `reset_client_factory`.
pub fn reset_client_factory() {
    *FACTORY.write().unwrap_or_else(|p| p.into_inner()) = None;
}

/// `create_client(session_str, api_id, api_hash)`.
pub fn create_client(
    session: Option<String>,
    api_id: i32,
    api_hash: String,
) -> Box<dyn MtprotoClient> {
    let custom = FACTORY.read().unwrap_or_else(|p| p.into_inner()).clone();
    match custom {
        Some(f) => f(session, api_id, api_hash),
        None => Box::new(RealClient::new(session, api_id, api_hash)),
    }
}

// --- Telethon StringSession -----------------------------------------------------

/// A decoded Telethon `StringSession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelethonSession {
    pub dc_id: u8,
    pub ip: IpAddr,
    pub port: u16,
    pub auth_key: [u8; 256],
}

/// `StringSession.__init__` decode: `""` → `None`; version `1` only.
pub fn decode_string_session(s: &str) -> Result<Option<TelethonSession>, MtError> {
    if s.is_empty() {
        return Ok(None);
    }
    let bad = || MtError::Other("Not a valid string".to_string());
    let (version, body) = s.split_at(1);
    if version != "1" {
        return Err(bad());
    }
    let raw = URL_SAFE.decode(body.as_bytes()).map_err(|_| bad())?;
    let ip_len = if body.len() == 352 { 4 } else { 16 };
    if raw.len() != 1 + ip_len + 2 + 256 {
        return Err(bad());
    }
    let dc_id = raw[0];
    let ip = if ip_len == 4 {
        IpAddr::V4(Ipv4Addr::new(raw[1], raw[2], raw[3], raw[4]))
    } else {
        let mut b = [0u8; 16];
        b.copy_from_slice(&raw[1..17]);
        IpAddr::V6(Ipv6Addr::from(b))
    };
    let p = 1 + ip_len;
    let port = u16::from_be_bytes([raw[p], raw[p + 1]]);
    let mut auth_key = [0u8; 256];
    auth_key.copy_from_slice(&raw[p + 2..p + 2 + 256]);
    Ok(Some(TelethonSession {
        dc_id,
        ip,
        port,
        auth_key,
    }))
}

/// `StringSession.save` encode.
pub fn encode_string_session(s: &TelethonSession) -> String {
    let mut raw = vec![s.dc_id];
    match s.ip {
        IpAddr::V4(v4) => raw.extend_from_slice(&v4.octets()),
        IpAddr::V6(v6) => raw.extend_from_slice(&v6.octets()),
    }
    raw.extend_from_slice(&s.port.to_be_bytes());
    raw.extend_from_slice(&s.auth_key);
    format!("1{}", URL_SAFE.encode(raw))
}

// --- real client (grammers) -----------------------------------------------------

use grammers_client::{media::Media, Client, InvocationError, SenderPool, SignInError};
use grammers_session::storages::MemorySession;
use grammers_session::{Session, SessionData};
use grammers_tl_types as tl;

fn map_invocation(err: InvocationError) -> MtError {
    match &err {
        InvocationError::Rpc(rpc) if rpc.name == "FLOOD_WAIT" => {
            MtError::FloodWait(rpc.value.unwrap_or(0))
        }
        InvocationError::Rpc(rpc) if rpc.code == 401 => MtError::NotAuthorized,
        _ => MtError::Other(err.to_string()),
    }
}

struct Running {
    client: Client,
    thin: grammers_client::sender::SenderPoolHandle,
    pool_task: tokio::task::JoinHandle<()>,
    updates_task: tokio::task::JoinHandle<()>,
}

/// The real adapter: a grammers client over an in-memory session seeded
/// from (and saved back to) the Telethon string.
pub struct RealClient {
    session: Arc<MemorySession>,
    api_id: i32,
    api_hash: String,
    load_error: Option<MtError>,
    running: Option<Running>,
}

impl RealClient {
    pub fn new(session_str: Option<String>, api_id: i32, api_hash: String) -> Self {
        let mut data = SessionData::default();
        let mut load_error = None;
        match decode_string_session(session_str.as_deref().unwrap_or("")) {
            Ok(Some(t)) => {
                let dc_id = i32::from(t.dc_id);
                let mut opt = data.dc_options.get(&dc_id).cloned().unwrap_or_else(|| {
                    // An unknown DC: start from DC 1's addresses and
                    // override with the stored one below.
                    data.dc_options.get(&1).cloned().expect("known dc 1")
                });
                opt.id = dc_id;
                match t.ip {
                    IpAddr::V4(v4) => opt.ipv4 = SocketAddrV4::new(v4, t.port),
                    IpAddr::V6(v6) => opt.ipv6 = SocketAddrV6::new(v6, t.port, 0, 0),
                }
                opt.auth_key = Some(t.auth_key);
                data.dc_options.insert(dc_id, opt);
                data.home_dc = dc_id;
            }
            Ok(None) => {}
            Err(e) => load_error = Some(e),
        }
        Self {
            session: Arc::new(MemorySession::from(data)),
            api_id,
            api_hash,
            load_error,
            running: None,
        }
    }

    fn client(&mut self) -> Result<&Client, MtError> {
        if let Some(e) = &self.load_error {
            return Err(e.clone());
        }
        if self.running.is_none() {
            let SenderPool {
                runner,
                handle,
                mut updates,
            } = SenderPool::new(Arc::clone(&self.session), self.api_id);
            let thin = handle.thin.clone();
            let client = Client::new(handle);
            let pool_task = tokio::spawn(runner.run());
            // Nothing here consumes updates; drain them so the bounded
            // channel never backs up.
            let updates_task = tokio::spawn(async move { while updates.recv().await.is_some() {} });
            self.running = Some(Running {
                client,
                thin,
                pool_task,
                updates_task,
            });
        }
        Ok(&self.running.as_ref().unwrap().client)
    }

    fn export(&self) -> String {
        let Ok(home) = self.session.home_dc_id() else {
            return String::new();
        };
        let Ok(Some(opt)) = self.session.dc_option(home) else {
            return String::new();
        };
        let Some(key) = opt.auth_key else {
            return String::new();
        };
        // Telethon keeps the IPv4 address unless `use_ipv6` was set.
        encode_string_session(&TelethonSession {
            dc_id: u8::try_from(home).unwrap_or(0),
            ip: IpAddr::V4(*opt.ipv4.ip()),
            port: opt.ipv4.port(),
            auth_key: key,
        })
    }
}

/// `utils.parse_username` for the import channel: `@name`,
/// `t.me/name`, `https://t.me/name` → `name`.
pub fn parse_username(channel: &str) -> String {
    let mut s = channel.trim();
    for prefix in ["https://", "http://"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    for prefix in ["www.", "t.me/", "telegram.me/", "telegram.dog/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    let s = s.strip_prefix('@').unwrap_or(s);
    s.trim_end_matches('/').to_string()
}

fn wrap_message(msg: &grammers_client::message::Message) -> MtMessage {
    let text = Some(msg.text().to_string()).filter(|t| !t.is_empty());
    let media = msg.media();
    let (has_media, file_name, mime_type, file_size) = match &media {
        Some(Media::Photo(p)) => (
            true,
            None,
            Some("image/jpeg".to_string()),
            p.size().map(|s| s as i64),
        ),
        Some(Media::Document(d)) => (
            true,
            d.name().map(str::to_string),
            d.mime_type().map(str::to_string),
            d.size().map(|s| s as i64),
        ),
        Some(Media::Sticker(s)) => (
            true,
            s.document.name().map(str::to_string),
            s.document.mime_type().map(str::to_string),
            s.document.size().map(|s| s as i64),
        ),
        _ => (false, None, None, None),
    };
    MtMessage {
        id: i64::from(msg.id()),
        text,
        file_name,
        mime_type,
        file_size,
        has_media,
        raw: if has_media {
            media.map(|m| Arc::new(m) as Arc<dyn Any + Send + Sync>)
        } else {
            None
        },
        media_bytes: None,
    }
}

impl MtprotoClient for RealClient {
    fn connect(&mut self) -> BoxFut<'_, Result<(), MtError>> {
        // grammers connects on the first request; creating the pool is
        // the connect step.
        Box::pin(async move { self.client().map(|_| ()) })
    }

    fn disconnect(&mut self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            if let Some(r) = self.running.take() {
                r.client.disconnect();
                drop(r.client);
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), r.pool_task).await;
                r.updates_task.abort();
            }
        })
    }

    fn is_user_authorized(&mut self) -> BoxFut<'_, Result<bool, MtError>> {
        Box::pin(async move {
            let client = self.client()?;
            match client.is_authorized().await {
                Ok(b) => Ok(b),
                // Telethon's is_user_authorized answers False on any RPC error.
                Err(InvocationError::Rpc(_)) => Ok(false),
                Err(e) => Err(map_invocation(e)),
            }
        })
    }

    fn send_code_request<'a>(
        &'a mut self,
        phone: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, MtError>> {
        Box::pin(async move {
            let api_id = self.api_id;
            let request = tl::functions::auth::SendCode {
                phone_number: phone.to_string(),
                api_id,
                api_hash: self.api_hash.clone(),
                settings: tl::types::CodeSettings {
                    allow_flashcall: false,
                    current_number: false,
                    allow_app_hash: false,
                    allow_missed_call: false,
                    allow_firebase: false,
                    logout_tokens: None,
                    token: None,
                    app_sandbox: None,
                    unknown_number: false,
                }
                .into(),
            };
            let session = Arc::clone(&self.session);
            let client = self.client()?.clone();
            let thin = self.running.as_ref().map(|r| r.thin.clone());
            use tl::enums::auth::SentCode as SC;
            let sent = match client.invoke(&request).await {
                Ok(x) => x,
                // PHONE_MIGRATE_X / NETWORK_MIGRATE_X: Telethon switches
                // its home DC (new auth key there) and asks again.
                Err(InvocationError::Rpc(err)) if err.code == 303 => {
                    let old_dc = session
                        .home_dc_id()
                        .map_err(|e| MtError::Other(e.to_string()))?;
                    let new_dc = err.value.unwrap_or(0) as i32;
                    if let Some(t) = &thin {
                        t.disconnect_from_dc(old_dc);
                    }
                    session
                        .set_home_dc_id(new_dc)
                        .await
                        .map_err(|e| MtError::Other(e.to_string()))?;
                    client.invoke(&request).await.map_err(map_invocation)?
                }
                Err(e) => return Err(map_invocation(e)),
            };
            Ok(match sent {
                SC::Code(code) => Some(code.phone_code_hash).filter(|h| !h.is_empty()),
                // No phone_code_hash to keep → Python's 502 telegram_code_failed.
                _ => None,
            })
        })
    }

    fn sign_in_with_code<'a>(
        &'a mut self,
        phone: &'a str,
        code: &'a str,
        phone_code_hash: &'a str,
    ) -> BoxFut<'a, Result<(), MtError>> {
        Box::pin(async move {
            let client = self.client()?;
            let req = tl::functions::auth::SignIn {
                phone_number: phone.to_string(),
                phone_code_hash: phone_code_hash.to_string(),
                phone_code: Some(code.to_string()),
                email_verification: None,
            };
            match client.invoke(&req).await {
                Ok(tl::enums::auth::Authorization::Authorization(_)) => Ok(()),
                Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => {
                    Err(MtError::Other("sign up required".to_string()))
                }
                Err(e) if e.is("SESSION_PASSWORD_NEEDED") => Err(MtError::PasswordNeeded),
                Err(e) if e.is("PHONE_CODE_EXPIRED") => Err(MtError::CodeExpired),
                Err(e) if e.is("PHONE_CODE_INVALID") || e.is("PHONE_CODE_EMPTY") => {
                    Err(MtError::CodeInvalid)
                }
                Err(e) => Err(map_invocation(e)),
            }
        })
    }

    fn sign_in_with_password<'a>(
        &'a mut self,
        password: &'a str,
    ) -> BoxFut<'a, Result<(), MtError>> {
        Box::pin(async move {
            let client = self.client()?;
            let info: tl::types::account::Password = client
                .invoke(&tl::functions::account::GetPassword {})
                .await
                .map_err(map_invocation)?
                .into();
            let token = grammers_client::client::PasswordToken::new(info);
            match client.check_password(token, password.as_bytes()).await {
                Ok(_) => Ok(()),
                Err(SignInError::InvalidPassword(_)) => {
                    Err(MtError::Other("PasswordHashInvalidError".to_string()))
                }
                Err(SignInError::Other(e)) => Err(map_invocation(e)),
                Err(e) => Err(MtError::Other(e.to_string())),
            }
        })
    }

    fn save_session(&self) -> String {
        self.export()
    }

    fn iter_messages<'a>(
        &'a mut self,
        channel: &'a str,
        limit: usize,
    ) -> BoxFut<'a, Result<Vec<MtMessage>, MtError>> {
        Box::pin(async move {
            let client = self.client()?;
            let username = parse_username(channel);
            let peer = client
                .resolve_username(&username)
                .await
                .map_err(map_invocation)?
                .ok_or_else(|| {
                    MtError::Other(format!(
                        "Cannot find any entity corresponding to \"{channel}\""
                    ))
                })?;
            let peer_ref = peer
                .to_ref()
                .await
                .map_err(|e| MtError::Other(e.to_string()))?
                .ok_or_else(|| MtError::Other("peer is not usable".to_string()))?;
            let mut it = client.iter_messages(peer_ref).limit(limit);
            let mut out = Vec::new();
            while let Some(msg) = it.next().await.map_err(map_invocation)? {
                out.push(wrap_message(&msg));
            }
            Ok(out)
        })
    }

    fn download_media_bytes<'a>(
        &'a mut self,
        message: &'a MtMessage,
    ) -> BoxFut<'a, Result<Vec<u8>, MtError>> {
        Box::pin(async move {
            let media = message
                .raw
                .as_ref()
                .and_then(|r| r.downcast_ref::<Media>())
                .cloned()
                .ok_or_else(|| {
                    MtError::Other("real adapter requires the raw message media".to_string())
                })?;
            let client = self.client()?;
            let mut it = client.iter_download(&media);
            let mut buf = Vec::new();
            while let Some(chunk) = it.next().await.map_err(map_invocation)? {
                buf.extend_from_slice(&chunk);
            }
            if buf.is_empty() {
                return Err(MtError::Other("empty media download".to_string()));
            }
            Ok(buf)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_session_round_trip_ipv4() {
        let mut key = [0u8; 256];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        let s = TelethonSession {
            dc_id: 4,
            ip: IpAddr::V4(Ipv4Addr::new(149, 154, 167, 91)),
            port: 443,
            auth_key: key,
        };
        let enc = encode_string_session(&s);
        assert!(enc.starts_with('1'));
        assert_eq!(
            enc.len(),
            353,
            "Telethon: 352 base64 chars for IPv4 + version"
        );
        assert_eq!(decode_string_session(&enc).unwrap(), Some(s));
        assert_eq!(decode_string_session("").unwrap(), None);
        assert!(decode_string_session("2abc").is_err());
    }

    #[test]
    fn string_session_ipv6() {
        let s = TelethonSession {
            dc_id: 2,
            ip: IpAddr::V6("2001:67c:4e8:f002::a".parse().unwrap()),
            port: 443,
            auth_key: [9u8; 256],
        };
        let enc = encode_string_session(&s);
        assert_eq!(decode_string_session(&enc).unwrap(), Some(s));
    }

    #[test]
    fn telethon_python_fixture_decodes() {
        // Python: StringSession.save with dc 2, 149.154.167.51:443,
        // auth_key = bytes(range(256)) — computed with
        // `"1" + base64.urlsafe_b64encode(struct.pack(">B4sH256s", ...))`.
        let key: Vec<u8> = (0..=255u8).collect();
        let mut raw = vec![2u8, 149, 154, 167, 51, 0x01, 0xbb];
        raw.extend_from_slice(&key);
        let s = format!("1{}", URL_SAFE.encode(&raw));
        let d = decode_string_session(&s).unwrap().unwrap();
        assert_eq!(d.dc_id, 2);
        assert_eq!(d.port, 443);
        assert_eq!(d.ip, IpAddr::V4(Ipv4Addr::new(149, 154, 167, 51)));
        assert_eq!(&d.auth_key[..], &key[..]);
        // The real adapter seeds and re-exports the same string.
        let c = RealClient::new(Some(s.clone()), 1, "h".to_string());
        assert_eq!(c.save_session(), s);
        // No session → no auth key → "".
        let c = RealClient::new(None, 1, "h".to_string());
        assert_eq!(c.save_session(), "");
    }

    #[test]
    fn usernames() {
        assert_eq!(parse_username("@chan"), "chan");
        assert_eq!(parse_username("https://t.me/chan/"), "chan");
        assert_eq!(parse_username("t.me/chan"), "chan");
        assert_eq!(parse_username("chan"), "chan");
    }
}
