use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use oauth2::TokenResponse;
use reqwest::{Client, StatusCode, header};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, AuthorizationRequest,
    AuthorizationSession, CredentialStore, InMemoryCredentialStore, StoredCredentials,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{query, query_scalar};
use tokio::sync::Mutex;
use url::Url;

use crate::{
    config::{Config, Result, production},
    db::{DashboardConnection, Db, StorageResult},
};

const SESSION_LIFETIME: Duration = Duration::from_secs(600);
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const CALLBACK: &str = "/mcp/oauth/callback";
const CLIENT_METADATA: &str = "/mcp/oauth/client.json";

pub fn random_id() -> Result<String> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| "Could not generate an OAuth session identifier")?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

pub struct OAuthRuntime {
    db: Db,
    legacy_directory: PathBuf,
    cipher: Option<Arc<LessSafeKey>>,
    pending: Mutex<HashMap<String, Pending>>,
    operations: Mutex<()>,
}

struct Pending {
    name: String,
    id: String,
    expires: Instant,
    session: AuthorizationSession,
    metadata: AuthorizationMetadata,
    store: InMemoryCredentialStore,
}

#[derive(Serialize, Deserialize)]
struct OAuthRecord {
    metadata: AuthorizationMetadata,
    credentials: StoredCredentials,
}

struct DatabaseStore {
    db: Db,
    cipher: Arc<LessSafeKey>,
    id: String,
    metadata: AuthorizationMetadata,
}

#[derive(Default, Deserialize)]
pub struct Callback {
    pub state: Option<String>,
    pub code: Option<String>,
    pub iss: Option<String>,
    pub error: Option<String>,
}

impl OAuthRuntime {
    pub fn new(db: Db, legacy_directory: PathBuf, key: Option<&str>) -> Result<Self> {
        let cipher = key
            .map(|value| {
                let bytes = STANDARD
                    .decode(value)
                    .map_err(|_| "OAUTH_ENCRYPTION_KEY must be 32 bytes encoded as base64")?;
                let key = UnboundKey::new(&AES_256_GCM, &bytes)
                    .map_err(|_| "OAUTH_ENCRYPTION_KEY must be 32 bytes encoded as base64")?;
                Ok::<_, &'static str>(Arc::new(LessSafeKey::new(key)))
            })
            .transpose()?;
        Ok(Self {
            db,
            legacy_directory,
            cipher,
            pending: Mutex::default(),
            operations: Mutex::default(),
        })
    }

    pub async fn authorized(&self, id: &str) -> bool {
        let Some(cipher) = &self.cipher else {
            return false;
        };
        match self.db.oauth_payload(id).await {
            Ok(Some(payload)) => decrypt(cipher, id, payload),
            Ok(None) => self.read_legacy(id),
            Err(reason) => Err(reason),
        }
        .ok()
        .flatten()
        .is_some_and(|record| record.credentials.token_response.is_some())
    }

    pub async fn migrate_legacy(&self) -> Result<()> {
        if self.cipher.is_none() || !self.legacy_directory.exists() {
            return Ok(());
        }
        let ids: Vec<String> = query_scalar("SELECT id FROM dashboard_connections WHERE oauth=1")
            .fetch_all(&self.db.pool)
            .await
            .db()?;
        let _guard = self.operations.lock().await;
        for id in ids {
            self.load(&id).await?;
        }
        Ok(())
    }

    fn key(&self) -> Result<&Arc<LessSafeKey>> {
        self.cipher
            .as_ref()
            .ok_or("Set OAUTH_ENCRYPTION_KEY to use browser OAuth")
    }

    async fn load(&self, id: &str) -> Result<Option<OAuthRecord>> {
        let cipher = self.key()?;
        if let Some(payload) = self.db.oauth_payload(id).await? {
            let record = decrypt(cipher, id, payload)?;
            self.delete_legacy(id)?;
            return Ok(record);
        }
        let Some(record) = self.read_legacy(id)? else {
            return Ok(None);
        };
        self.db
            .save_oauth_payload(id, &encrypt(cipher, id, &record)?)
            .await?;
        self.delete_legacy(id)?;
        Ok(Some(record))
    }

    pub async fn start(
        &self,
        http: &Client,
        config: &Config,
        name: &str,
        connection: &DashboardConnection,
        endpoint: &Url,
    ) -> Result<Url> {
        tokio::time::timeout(
            AUTH_TIMEOUT,
            self.start_inner(http, config, name, connection, endpoint),
        )
        .await
        .map_err(|_| "OAuth discovery timed out")?
    }

    async fn start_inner(
        &self,
        http: &Client,
        config: &Config,
        name: &str,
        connection: &DashboardConnection,
        endpoint: &Url,
    ) -> Result<Url> {
        let base = config.oauth_base()?;
        let callback = base
            .join(CALLBACK)
            .map_err(|_| "Invalid dashboard callback URL")?;
        let stored = {
            let _guard = self.operations.lock().await;
            self.load(&connection.id).await?
        };
        let mut manager = AuthorizationManager::new(endpoint.clone())
            .await
            .map_err(|_| "Could not initialize OAuth discovery")?;
        let challenge = authorization_challenge(http, endpoint).await?;
        let resolution = manager
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
            .map_err(|_| "Could not discover this MCP server’s OAuth provider")?;
        if !resolution.source.is_discovered() {
            return Err("This MCP server did not publish OAuth metadata");
        }
        let metadata = resolution.metadata;
        if !metadata
            .code_challenge_methods_supported
            .as_ref()
            .is_some_and(|methods| methods.iter().any(|method| method == "S256"))
        {
            return Err("The OAuth provider must support PKCE with S256");
        }
        validate_provider(&metadata, endpoint)?;
        let mut request = AuthorizationRequest::new(callback.to_string())
            .with_client_name("Discord AI Bot")
            .with_application_type(if base.scheme() == "https" {
                "web"
            } else {
                "native"
            })
            .with_initial_scope_selection()
            .with_scopes(connection.scopes.split_whitespace());
        if let Some(client_id) = &connection.client_id {
            request = request.with_preregistered_client(client_id);
        } else if let Some(previous) = stored.filter(|file| {
            file.metadata.issuer == metadata.issuer
                && file.metadata.token_endpoint == metadata.token_endpoint
        }) {
            request = request.with_preregistered_client(previous.credentials.client_id);
        } else if base.scheme() == "https" {
            request = request.with_client_metadata_url(
                base.join(CLIENT_METADATA)
                    .map_err(|_| "Invalid OAuth client metadata URL")?
                    .to_string(),
            );
        }
        manager.set_metadata(metadata.clone());
        let store = InMemoryCredentialStore::new();
        manager.set_credential_store(store.clone());
        let session = AuthorizationSession::new(manager, request).await.map_err(|_| {
            "Could not register the OAuth client. Check the provider or enter its public client ID."
        })?;
        let authorization = Url::parse(session.get_authorization_url())
            .map_err(|_| "The provider returned an invalid authorization URL")?;
        if authorization.scheme() != "https"
            && !(endpoint.scheme() == "http"
                && endpoint.origin() == authorization.origin()
                && !production())
        {
            return Err("The OAuth provider must use HTTPS");
        }
        let state = authorization
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned())
            .ok_or("OAuth session did not contain state")?;
        let mut pending = self.pending.lock().await;
        pending.retain(|_, entry| entry.expires > Instant::now() && entry.id != connection.id);
        if pending.len() >= 16 {
            return Err("Too many pending OAuth authorizations. Try again shortly.");
        }
        pending.insert(
            state,
            Pending {
                name: name.into(),
                id: connection.id.clone(),
                expires: Instant::now() + SESSION_LIFETIME,
                session,
                metadata,
                store,
            },
        );
        Ok(authorization)
    }

    pub async fn complete(&self, callback: Callback) -> Result<()> {
        let state = callback
            .state
            .as_deref()
            .ok_or("The OAuth callback was missing state")?;
        let pending = self
            .pending
            .lock()
            .await
            .remove(state)
            .filter(|entry| entry.expires > Instant::now())
            .ok_or("The OAuth session expired. Authorize the connection again.")?;
        if callback.error.is_some() {
            return Err("OAuth authorization was declined or interrupted");
        }
        let code = callback
            .code
            .as_deref()
            .ok_or("The OAuth callback was missing its code")?;
        tokio::time::timeout(
            AUTH_TIMEOUT,
            pending
                .session
                .handle_callback_with_issuer(code, state, callback.iss.as_deref()),
        )
        .await
        .map_err(|_| "The OAuth token exchange timed out")?
        .map_err(|_| "The OAuth provider did not accept the sign-in")?;
        let credentials = pending
            .store
            .load()
            .await
            .map_err(|_| "Could not read OAuth credentials")?
            .filter(|credentials| credentials.token_response.is_some())
            .ok_or("The provider returned no access token")?;
        let _guard = self.operations.lock().await;
        if self
            .db
            .selection(&pending.name)
            .await?
            .and_then(|entry| entry.dashboard)
            .is_none_or(|entry| entry.id != pending.id)
        {
            return Err("The MCP connection was removed before authorization completed");
        }
        self.store(&pending.id, pending.metadata)?
            .save(credentials)
            .await
            .map_err(|_| "Could not save OAuth credentials")?;
        self.delete_legacy(&pending.id)
    }

    pub async fn token(&self, http: &Client, endpoint: &Url, id: &str) -> Result<String> {
        let _guard = self.operations.lock().await;
        let file = self
            .load(id)
            .await?
            .ok_or("Authorize this MCP connection in the dashboard")?;
        let mut manager = AuthorizationManager::new(endpoint.clone())
            .await
            .map_err(|_| "Could not initialize OAuth")?;
        if needs_refresh(&file.credentials) {
            let challenge = authorization_challenge(http, endpoint).await?;
            let resolution = manager
                .resolve_metadata_from_challenge(challenge.as_deref())
                .await
                .map_err(|_| "Could not rediscover the OAuth provider")?;
            if !resolution.source.is_discovered()
                || file.metadata.issuer != resolution.metadata.issuer
                || file.metadata.token_endpoint != resolution.metadata.token_endpoint
            {
                return Err("The OAuth provider changed. Authorize the connection again.");
            }
        }
        manager.set_metadata(file.metadata.clone());
        manager.set_credential_store(self.store(id, file.metadata)?);
        if !manager
            .initialize_from_store()
            .await
            .map_err(|_| "Could not load OAuth credentials")?
        {
            return Err("Authorize this MCP connection in the dashboard");
        }
        manager
            .get_access_token()
            .await
            .map_err(|error| match error {
                AuthError::AuthorizationRequired => {
                    "The MCP sign-in expired. Authorize it again in the dashboard."
                }
                _ => "Could not refresh the MCP sign-in",
            })
    }

    pub async fn remove_connection(&self, name: &str) -> Result<()> {
        let _guard = self.operations.lock().await;
        if let Some(connection) = self
            .db
            .selection(name)
            .await?
            .and_then(|entry| entry.dashboard)
        {
            self.pending
                .lock()
                .await
                .retain(|_, entry| entry.id != connection.id);
            self.delete_legacy(&connection.id)?;
        }
        self.db.remove_connection(name).await
    }

    fn store(&self, id: &str, metadata: AuthorizationMetadata) -> Result<DatabaseStore> {
        Ok(DatabaseStore {
            db: self.db.clone(),
            cipher: self.key()?.clone(),
            id: id.into(),
            metadata,
        })
    }

    fn legacy_path(&self, id: &str) -> Result<PathBuf> {
        if URL_SAFE_NO_PAD
            .decode(id)
            .ok()
            .is_none_or(|bytes| bytes.len() != 32)
        {
            return Err("Invalid OAuth connection ID");
        }
        Ok(self.legacy_directory.join(format!("{id}.json")))
    }

    fn read_legacy(&self, id: &str) -> Result<Option<OAuthRecord>> {
        let path = self.legacy_path(id)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o077 == 0 => {
                let bytes =
                    fs::read(&path).map_err(|_| "Could not read the old OAuth credential file")?;
                serde_json::from_slice(&bytes)
                    .map(Some)
                    .map_err(|_| "Invalid old OAuth credential file")
            }
            Ok(_) => Err("The old OAuth credential file must be private"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err("Could not read the old OAuth credential file"),
        }
    }

    fn delete_legacy(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.legacy_path(id)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Could not remove the old OAuth credential file"),
        }
    }

    #[cfg(test)]
    pub(crate) async fn simulate_old_authorization(&self, id: &str) {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};

        let mut record = self.load(id).await.unwrap().unwrap();
        record.credentials.token_received_at = Some(1);
        fs::create_dir_all(&self.legacy_directory).unwrap();
        let path = self.legacy_path(id).unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&record).unwrap())
            .unwrap();
        query("DELETE FROM oauth_credentials WHERE connection_id=$1")
            .bind(id)
            .execute(&self.db.pool)
            .await
            .db()
            .unwrap();
    }
}

fn needs_refresh(credentials: &StoredCredentials) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    credentials
        .token_response
        .as_ref()
        .and_then(TokenResponse::expires_in)
        .zip(credentials.token_received_at)
        .is_some_and(|(ttl, issued)| {
            let ttl = ttl.as_secs();
            let remaining = ttl.saturating_sub(now.saturating_sub(issued));
            remaining <= 60_u64.min(ttl / 2).max(1)
        })
}

fn validate_provider(metadata: &AuthorizationMetadata, endpoint: &Url) -> Result<()> {
    for value in [
        Some(metadata.authorization_endpoint.as_str()),
        Some(metadata.token_endpoint.as_str()),
        metadata.registration_endpoint.as_deref(),
        metadata.issuer.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let url = Url::parse(value).map_err(|_| "Invalid OAuth provider URL")?;
        if url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !(url.scheme() == "https"
                || !production()
                    && endpoint.scheme() == "http"
                    && endpoint.origin() == url.origin())
        {
            return Err("OAuth provider endpoints must use HTTPS");
        }
    }
    Ok(())
}

pub fn client_metadata(config: &Config) -> Option<Value> {
    let origin = config
        .admin_public_url
        .as_ref()
        .filter(|url| url.scheme() == "https")?;
    Some(json!({
        "client_id": origin.join(CLIENT_METADATA).ok()?,
        "client_name": "Discord AI Bot",
        "redirect_uris": [origin.join(CALLBACK).ok()?],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": "web"
    }))
}

async fn authorization_challenge(http: &Client, url: &Url) -> Result<Option<String>> {
    let response = http.post(url.clone()).header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "discord-ai-bot", "version": env!("CARGO_PKG_VERSION")}}
        })).send().await.map_err(|_| "Could not reach this MCP server")?;
    Ok((response.status() == StatusCode::UNAUTHORIZED)
        .then(|| {
            response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
        .flatten())
}

const RECORD_VERSION: u8 = 1;
const NONCE_BYTES: usize = 12;

fn associated_data(id: &str) -> String {
    format!("discord-ai-bot/oauth/v{RECORD_VERSION}/{id}")
}

fn encrypt(cipher: &LessSafeKey, id: &str, record: &OAuthRecord) -> Result<Vec<u8>> {
    let mut nonce = [0; NONCE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| "Could not generate an OAuth encryption nonce")?;
    let mut ciphertext =
        serde_json::to_vec(record).map_err(|_| "Could not encode OAuth credentials")?;
    cipher
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(associated_data(id)),
            &mut ciphertext,
        )
        .map_err(|_| "Could not encrypt OAuth credentials")?;
    let mut payload = Vec::with_capacity(1 + NONCE_BYTES + ciphertext.len());
    payload.push(RECORD_VERSION);
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&ciphertext);
    Ok(payload)
}

fn decrypt(cipher: &LessSafeKey, id: &str, mut payload: Vec<u8>) -> Result<Option<OAuthRecord>> {
    let invalid = "Could not decrypt saved OAuth credentials. Check OAUTH_ENCRYPTION_KEY.";
    if payload.first().copied() != Some(RECORD_VERSION) {
        return Err(invalid);
    }
    let nonce = Nonce::try_assume_unique_for_key(payload.get(1..=NONCE_BYTES).ok_or(invalid)?)
        .map_err(|_| invalid)?;
    let plaintext = cipher
        .open_in_place(
            nonce,
            Aad::from(associated_data(id)),
            &mut payload[1 + NONCE_BYTES..],
        )
        .map_err(|_| invalid)?;
    serde_json::from_slice(plaintext)
        .map(Some)
        .map_err(|_| "Invalid saved OAuth credentials")
}

#[async_trait::async_trait]
impl CredentialStore for DatabaseStore {
    async fn load(&self) -> std::result::Result<Option<StoredCredentials>, AuthError> {
        let result = async {
            let Some(payload) = self.db.oauth_payload(&self.id).await? else {
                return Ok(None);
            };
            Ok(decrypt(&self.cipher, &self.id, payload)?.map(|record| record.credentials))
        }
        .await;
        result.map_err(|error: &'static str| AuthError::CredentialStoreError(error.into()))
    }

    async fn save(&self, credentials: StoredCredentials) -> std::result::Result<(), AuthError> {
        let result = async {
            let record = OAuthRecord {
                metadata: self.metadata.clone(),
                credentials,
            };
            let payload = encrypt(&self.cipher, &self.id, &record)?;
            self.db.save_oauth_payload(&self.id, &payload).await
        }
        .await;
        result.map_err(|error| AuthError::CredentialStoreError(error.into()))
    }

    async fn clear(&self) -> std::result::Result<(), AuthError> {
        query("DELETE FROM oauth_credentials WHERE connection_id=$1")
            .bind(&self.id)
            .execute(&self.db.pool)
            .await
            .db()
            .map(|_| ())
            .map_err(|error| AuthError::CredentialStoreError(error.into()))
    }
}

impl Db {
    pub(crate) async fn oauth_payload(&self, id: &str) -> Result<Option<Vec<u8>>> {
        query_scalar("SELECT ciphertext FROM oauth_credentials WHERE connection_id=$1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .db()
    }

    async fn save_oauth_payload(&self, id: &str, payload: &[u8]) -> Result<()> {
        let changed = query(
            "INSERT INTO oauth_credentials (connection_id, ciphertext)
             SELECT id,$1 FROM dashboard_connections WHERE id=$2 AND oauth=1
             ON CONFLICT(connection_id) DO UPDATE SET ciphertext=excluded.ciphertext",
        )
        .bind(payload)
        .bind(id)
        .execute(&self.pool)
        .await
        .db()?
        .rows_affected();
        (changed == 1)
            .then_some(())
            .ok_or("The MCP connection was removed before credentials could be saved")
    }
}
