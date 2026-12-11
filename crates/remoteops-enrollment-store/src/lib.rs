//! Durable, single-use MCP enrollment. Only domain-separated credential hashes
//! reach `SQLite`; setup documents and installation tokens never do.

use std::{
    fs::OpenOptions,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use rand::{RngCore as _, rngs::OsRng};
use remoteops_domain::ControllerOwnerId;
use remoteops_enrollment::{
    AdvertisedEndpoints, ClientSummary, CreateGrantRequest, CreateGrantResponse, GrantSummary,
    RedeemRequest, RedeemResponse, SetupDocument,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use uuid::Uuid;
use zeroize::Zeroizing;

const APPLICATION_ID: i64 = 0x524f_454e;
const HUMAN_APPLICATION_ID: i64 = 0x524f_4844;
const SCHEMA_VERSION: i64 = 3;
const GRANT_DOMAIN: &[u8] = b"remoteops-setup-grant-v1\0";
const INSTALLATION_DOMAIN: &[u8] = b"remoteops-installation-v1\0";

/// Public errors intentionally never contain supplied credentials.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("invalid enrollment input: {0}")]
    InvalidInput(String),
    #[error("invalid enrollment credential")]
    InvalidCredential,
    #[error("setup grant has expired")]
    Expired,
    #[error("setup grant or installation has been revoked")]
    Revoked,
    #[error("setup grant or installation is already bound")]
    AlreadyRedeemed,
    #[error("advertised enrollment endpoints are not configured")]
    NotConfigured,
    #[error("enrollment storage unavailable: {0}")]
    Storage(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage("database operation failed".into())
    }
}

/// Short alias for hosts that expose the store's error type.
pub type Error = StoreError;
/// An authenticated installation always belongs to the server-configured owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthenticatedInstallation {
    pub installation_id: Uuid,
    pub owner_id: ControllerOwnerId,
    /// 当前安装实例的工具管理授权；每次管理操作仍须重新读取。
    pub tool_management: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StoreKind {
    Mcp,
    Human,
}

/// `SQLite`-backed enrollment authority. Independent processes coordinate through
/// `SQLite` IMMEDIATE transactions, not only through this process-local mutex.
pub struct EnrollmentStore {
    connection: Mutex<Connection>,
    owner_id: ControllerOwnerId,
    kind: StoreKind,
}

/// Convenient host-facing name.
pub type Store = EnrollmentStore;

#[derive(Clone, Copy, PartialEq)]
enum Redemption {
    Compatible,
    FirstUse,
    Recover,
}

impl EnrollmentStore {
    /// Opens or creates the durable enrollment database. The parent directory
    /// must already exist. An existing database is never reset on error.
    ///
    /// # Errors
    /// Fails closed on unavailable/corrupt storage, unsupported schemas, or a
    /// configured owner that differs from the persisted owner.
    pub fn open(path: impl AsRef<Path>, owner_id: ControllerOwnerId) -> Result<Self, StoreError> {
        Self::open_private(path.as_ref(), owner_id, APPLICATION_ID)
    }

    /// 打开独立的人工设备登记数据库。数据库类型标记用于阻止两种角色混用存储。
    /// # Errors
    /// 拒绝不匹配的身份、数据库类型及不可验证的存储。
    pub fn open_human(
        path: impl AsRef<Path>,
        owner_id: ControllerOwnerId,
    ) -> Result<Self, StoreError> {
        Self::open_private(path.as_ref(), owner_id, HUMAN_APPLICATION_ID)
    }

    fn open_private(
        path: &Path,
        owner_id: ControllerOwnerId,
        application_id: i64,
    ) -> Result<Self, StoreError> {
        create_private_database_file(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::initialize(connection, owner_id, true, application_id)
    }

    /// Creates an ephemeral store for tests or explicitly nonpersistent hosts.
    /// # Errors
    /// Returns an error if `SQLite` initialization fails.
    pub fn in_memory(owner_id: ControllerOwnerId) -> Result<Self, StoreError> {
        Self::initialize(
            Connection::open_in_memory()?,
            owner_id,
            false,
            APPLICATION_ID,
        )
    }

    fn initialize(
        mut connection: Connection,
        owner_id: ControllerOwnerId,
        durable: bool,
        application_id: i64,
    ) -> Result<Self, StoreError> {
        if owner_id.as_uuid().is_nil() {
            return Err(StoreError::InvalidInput("owner must not be nil".into()));
        }
        connection.busy_timeout(Duration::from_secs(1))?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "trusted_schema", false)?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        if durable {
            let mode: String =
                connection.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            if mode != "wal" {
                return Err(corrupt("durable WAL mode is unavailable"));
            }
        }
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let application: i64 =
            transaction.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = transaction.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if application == 0 && version == 0 {
            let tables: i64 = transaction.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )?;
            if tables != 0 {
                return Err(corrupt("unrecognized enrollment database"));
            }
            transaction.execute_batch(SCHEMA)?;
            transaction.execute(
                "INSERT INTO enrollment_meta (key, value) VALUES ('owner_id', ?1)",
                [owner_id.to_string()],
            )?;
            transaction.pragma_update(None, "application_id", application_id)?;
            if application_id == HUMAN_APPLICATION_ID {
                transaction.execute_batch(
                    "CREATE TABLE human_grant_terms (
                    grant_id TEXT PRIMARY KEY REFERENCES enrollment_grants(grant_id),
                    device_until TEXT) STRICT;",
                )?;
            }
        } else if application == application_id && version == 1 {
            transaction.execute_batch(
                "ALTER TABLE enrollment_clients ADD COLUMN tool_management INTEGER NOT NULL DEFAULT 0 CHECK (tool_management IN (0, 1));",
            )?;
        } else if application != application_id || !(2..=SCHEMA_VERSION).contains(&version) {
            return Err(corrupt("unsupported enrollment database schema"));
        }
        if version < 3 {
            transaction.execute_batch(
                "CREATE TABLE enrollment_device_grants (
                    installation_id TEXT NOT NULL REFERENCES enrollment_clients(installation_id) ON DELETE CASCADE,
                    agent_id TEXT NOT NULL,
                    PRIMARY KEY (installation_id, agent_id)
                ) WITHOUT ROWID;",
            )?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        let persisted_owner: String = transaction.query_row(
            "SELECT value FROM enrollment_meta WHERE key = 'owner_id'",
            [],
            |r| r.get(0),
        )?;
        if persisted_owner != owner_id.to_string() {
            return Err(corrupt("configured owner differs from persisted owner"));
        }
        let integrity: String = transaction.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            return Err(corrupt("database integrity check failed"));
        }
        if transaction
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some()
        {
            return Err(corrupt("database relationship check failed"));
        }
        verify_contents(&transaction, owner_id)?;
        transaction.commit()?;
        let kind = if application_id == HUMAN_APPLICATION_ID {
            StoreKind::Human
        } else {
            StoreKind::Mcp
        };
        Ok(Self {
            connection: Mutex::new(connection),
            owner_id,
            kind,
        })
    }

    fn require_kind(&self, expected: StoreKind) -> Result<(), StoreError> {
        if self.kind == expected {
            Ok(())
        } else {
            Err(StoreError::InvalidInput(
                "enrollment store kind mismatch".into(),
            ))
        }
    }

    /// 清除已经失去身份连续性的设备授权。
    ///
    /// # Errors
    /// 无法清除时拒绝注册替代设备。
    pub fn forget_device_grants(&self, agent: Uuid) -> Result<(), StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        self.connection()?.execute(
            "DELETE FROM enrollment_device_grants WHERE agent_id = ?1",
            [agent.to_string()],
        )?;
        Ok(())
    }

    /// 返回指定安装已授权的设备。
    ///
    /// # Errors
    /// 无法读取授权时返回错误。
    pub fn list_device_grants(&self, installation: Uuid) -> Result<Vec<Uuid>, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        let connection = self.connection()?;
        let mut query = connection.prepare(
            "SELECT agent_id FROM enrollment_device_grants JOIN enrollment_clients USING (installation_id)
             WHERE installation_id = ?1 AND revoked = 0 ORDER BY agent_id",
        )?;
        query
            .query_map([installation.to_string()], |row| row.get::<_, String>(0))?
            .map(|id| Uuid::parse_str(&id?).map_err(|_| corrupt("invalid device grant")))
            .collect()
    }

    /// 检查指定安装与设备组合的有效授权。
    ///
    /// # Errors
    /// 数据库不可用时返回错误。
    pub fn has_device_grant(&self, installation: Uuid, agent: Uuid) -> Result<bool, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM enrollment_device_grants JOIN enrollment_clients USING (installation_id)
             WHERE installation_id = ?1 AND agent_id = ?2 AND revoked = 0)",
            params![installation.to_string(), agent.to_string()], |row| row.get(0),
        )?)
    }

    /// 增删单台设备的授权，返回持久化记录是否改变。
    ///
    /// # Errors
    /// 拒绝空设备、未登记或已撤销的安装，存储失败时回滚。
    pub fn set_device_grant(
        &self,
        installation: Uuid,
        agent: Uuid,
        enabled: bool,
    ) -> Result<bool, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        if agent.is_nil() {
            return Err(StoreError::InvalidInput("device must not be nil".into()));
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM enrollment_clients WHERE installation_id = ?1 AND revoked = 0)",
            [installation.to_string()], |row| row.get(0),
        )?;
        if !active {
            return Err(StoreError::InvalidInput(
                "installation is unknown or revoked".into(),
            ));
        }
        let sql = if enabled {
            "INSERT INTO enrollment_device_grants (installation_id, agent_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM enrollment_device_grants WHERE installation_id = ?1 AND agent_id = ?2"
        };
        let changed =
            transaction.execute(sql, params![installation.to_string(), agent.to_string()])? > 0;
        transaction.commit()?;
        Ok(changed)
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.connection
            .lock()
            .map_err(|_| corrupt("database lock is poisoned"))
    }

    /// Returns validated advertised endpoints, if configured.
    /// # Errors
    /// Fails if stored settings cannot be read or validated.
    pub fn settings(&self) -> Result<Option<AdvertisedEndpoints>, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        read_settings(&*self.connection()?)
    }

    /// Atomically updates explicitly advertised endpoints. Existing grants keep
    /// their own endpoint snapshot, including response-loss retries.
    /// # Errors
    /// Rejects invalid endpoints and fails on storage errors.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Owned requests are the host-facing store API"
    )]
    pub fn set_settings(&self, endpoints: AdvertisedEndpoints) -> Result<(), StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        endpoints
            .validate()
            .map_err(|_| StoreError::InvalidInput("invalid advertised endpoints".into()))?;
        let value =
            serde_json::to_string(&endpoints).map_err(|_| corrupt("settings encoding failed"))?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO enrollment_settings (singleton, endpoints_json) VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET endpoints_json = excluded.endpoints_json",
            [value],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// 返回是否允许旧共享 Token 接入；历史数据库缺省允许。
    ///
    /// # Errors
    /// 策略值无效或存储不可用时返回错误，调用方应拒绝旧 Token 接入。
    pub fn allow_legacy_token(&self) -> Result<bool, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        read_allow_legacy_token(&*self.connection()?)
    }

    /// 持久化旧共享 Token 接入策略，不修改独立客户端凭据。
    ///
    /// # Errors
    /// 存储不可用时返回错误，事务失败不改变原策略。
    pub fn set_allow_legacy_token(&self, allow: bool) -> Result<(), StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO enrollment_meta (key, value) VALUES ('allow_legacy_token', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [if allow { "true" } else { "false" }],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Generates a 256-bit one-time grant and returns its secret once.
    /// # Errors
    /// Rejects unsupported lifetimes/names, missing settings, or storage errors.
    pub fn create_grant(
        &self,
        request: CreateGrantRequest,
        now: DateTime<Utc>,
    ) -> Result<CreateGrantResponse, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        self.issue(request, now, None, None)
    }

    /// 签发人工运维登记串，并在同一事务保存设备使用期限。
    /// # Errors
    /// 端点、名称、期限无效或数据库不可用时拒绝签发。
    pub fn create_human_grant(
        &self,
        request: CreateGrantRequest,
        now: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
        endpoints: AdvertisedEndpoints,
    ) -> Result<CreateGrantResponse, StoreError> {
        self.require_kind(StoreKind::Human)?;
        if until.is_some_and(|end| end <= now) {
            return Err(StoreError::InvalidInput(
                "device expiry must be in the future".into(),
            ));
        }
        endpoints
            .validate()
            .map_err(|_| StoreError::InvalidInput("invalid endpoints".into()))?;
        self.issue(request, now, until, Some(endpoints))
    }

    fn issue(
        &self,
        request: CreateGrantRequest,
        now: DateTime<Utc>,
        until: Option<DateTime<Utc>>,
        human_endpoints: Option<AdvertisedEndpoints>,
    ) -> Result<CreateGrantResponse, StoreError> {
        let human = human_endpoints.is_some();
        let CreateGrantRequest {
            client_name,
            expires_in_hours,
        } = request;
        validate_client_name(client_name.as_deref())?;
        let hours = expires_in_hours.unwrap_or(24);
        if !matches!(hours, 1 | 24 | 168) {
            return Err(StoreError::InvalidInput(
                "grant lifetime must be 1, 24, or 168 hours".into(),
            ));
        }
        let expires_at = now
            .checked_add_signed(chrono::Duration::hours(i64::from(hours)))
            .ok_or_else(|| StoreError::InvalidInput("grant expiry is out of range".into()))?;
        let mut secret = Zeroizing::new([0_u8; 32]);
        OsRng
            .try_fill_bytes(secret.as_mut())
            .map_err(|_| corrupt("secure random generation failed"))?;
        let secret_hash = hash_secret(&secret[..], GRANT_DOMAIN);
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let endpoints = match human_endpoints {
            Some(config) => config,
            None => read_settings(&transaction)?.ok_or(StoreError::NotConfigured)?,
        };
        let endpoints_json =
            serde_json::to_string(&endpoints).map_err(|_| corrupt("settings encoding failed"))?;
        let setup = SetupDocument {
            version: 1,
            grant_id: Uuid::new_v4(),
            grant_secret: URL_SAFE_NO_PAD.encode(&secret[..]),
            enrollment_url: endpoints.enrollment_url,
            relay: endpoints.relay,
            server_name: endpoints.server_name,
            relay_ca_pem: endpoints.relay_ca_pem,
            enrollment_ca_pem: endpoints.enrollment_ca_pem,
            expires_at,
        };
        let setup_code = if human {
            setup.encode_human_code()
        } else {
            setup.encode_code()
        }
        .map_err(|_| corrupt("setup encoding failed"))?;
        transaction.execute(
            "INSERT INTO enrollment_grants
             (grant_id, secret_hash, client_name, created_at, expires_at, revoked, endpoints_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![
                setup.grant_id.to_string(),
                &secret_hash[..],
                client_name,
                timestamp(now),
                timestamp(expires_at),
                endpoints_json
            ],
        )?;
        if human {
            transaction.execute(
                "INSERT INTO human_grant_terms (grant_id, device_until) VALUES (?1, ?2)",
                params![setup.grant_id.to_string(), until.map(timestamp)],
            )?;
        }
        transaction.commit()?;
        Ok(CreateGrantResponse { setup, setup_code })
    }

    /// Lists grant metadata without grant secrets or setup codes.
    /// # Errors
    /// Fails on malformed or unavailable stored records.
    pub fn list_grants(&self, now: DateTime<Utc>) -> Result<Vec<GrantSummary>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{GRANT_SELECT} ORDER BY created_at DESC, grant_id"
        ))?;
        let rows = statement.query_map([], GrantRecord::from_row)?;
        rows.map(|row| {
            let grant = row?.validate()?;
            Ok(GrantSummary {
                grant_id: grant.grant_id,
                client_name: grant.client_name,
                created_at: grant.created_at,
                expires_at: grant.expires_at,
                state: if grant.revoked {
                    "revoked"
                } else if grant.installation_id.is_some() {
                    "redeemed"
                } else if now >= grant.expires_at {
                    "expired"
                } else {
                    "pending"
                }
                .into(),
                installation_id: grant.installation_id,
            })
        })
        .collect()
    }

    /// Revokes future grant redemption, including response-loss retries. This
    /// does not revoke an installed client. Returns true only on a state change.
    /// # Errors
    /// Fails on unavailable storage.
    pub fn revoke_grant(&self, grant_id: Uuid) -> Result<bool, StoreError> {
        self.revoke(
            "UPDATE enrollment_grants SET revoked = 1 WHERE grant_id = ?1 AND revoked = 0",
            grant_id,
        )
    }

    /// Revokes an installed credential and its grant retries. Returns true only
    /// on a state change. Grant and client revocation are independently durable.
    /// # Errors
    /// Fails on unavailable storage.
    pub fn revoke_client(&self, installation_id: Uuid) -> Result<bool, StoreError> {
        self.revoke(
            "UPDATE enrollment_clients SET revoked = 1 WHERE installation_id = ?1 AND revoked = 0",
            installation_id,
        )
    }

    /// 修改设置名称，并同步已绑定的客户端；返回 false 表示设置不存在。
    ///
    /// # Errors
    /// 名称无效、绑定关系异常或存储不可用时返回错误，所有更改一起回滚。
    pub fn rename_grant(
        &self,
        grant_id: Uuid,
        client_name: Option<&str>,
    ) -> Result<bool, StoreError> {
        let client_name = normalize_client_name(client_name)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(grant) = read_grant(&transaction, grant_id)? else {
            return Ok(false);
        };
        rename_bound_grant(&transaction, &grant, client_name)?;
        transaction.commit()?;
        Ok(true)
    }

    /// 修改客户端名称，并同步其设置记录；返回 false 表示客户端不存在。
    ///
    /// # Errors
    /// 名称无效、绑定关系异常或存储不可用时返回错误，所有更改一起回滚。
    pub fn rename_client(
        &self,
        installation_id: Uuid,
        client_name: Option<&str>,
    ) -> Result<bool, StoreError> {
        let client_name = normalize_client_name(client_name)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_client(&transaction, installation_id)?.is_none() {
            return Ok(false);
        }
        let grant_id: String = transaction.query_row(
            "SELECT grant_id FROM enrollment_grants WHERE installation_id = ?1",
            [installation_id.to_string()],
            |row| row.get(0),
        )?;
        let grant_id =
            Uuid::parse_str(&grant_id).map_err(|_| corrupt("stored grant identity is invalid"))?;
        let grant = read_grant(&transaction, grant_id)?
            .ok_or_else(|| corrupt("installation grant binding is missing"))?;
        rename_bound_grant(&transaction, &grant, client_name)?;
        transaction.commit()?;
        Ok(true)
    }

    fn revoke(&self, sql: &str, id: Uuid) -> Result<bool, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(sql, [id.to_string()])? != 0;
        transaction.commit()?;
        Ok(changed)
    }

    /// Atomically consumes a grant. Only the exact same installation ID AND
    /// secret may recover a committed response, even after the grant expires.
    /// # Errors
    /// Rejects malformed, mismatched, expired, revoked, or previously bound
    /// credentials; storage failures never fall back to accepting credentials.
    pub fn redeem(
        &self,
        request: RedeemRequest,
        now: DateTime<Utc>,
    ) -> Result<RedeemResponse, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        self.exchange(request, now, Redemption::Compatible)
    }

    /// 兑换人工授权串，只允许一次首次登记。
    /// # Errors
    /// 已消费、到期、撤销或凭据不匹配时拒绝。
    pub fn redeem_human(
        &self,
        request: RedeemRequest,
        now: DateTime<Utc>,
    ) -> Result<RedeemResponse, StoreError> {
        self.require_kind(StoreKind::Human)?;
        self.exchange(request, now, Redemption::FirstUse)
    }

    /// 由已登记的原设备凭据恢复丢失的响应，不创建新的设备或绑定。
    /// # Errors
    /// 尚未登记、凭据不同、设备已到期或撤销时拒绝。
    pub fn recover_human(
        &self,
        request: RedeemRequest,
        now: DateTime<Utc>,
    ) -> Result<RedeemResponse, StoreError> {
        self.require_kind(StoreKind::Human)?;
        self.exchange(request, now, Redemption::Recover)
    }

    fn exchange(
        &self,
        request: RedeemRequest,
        now: DateTime<Utc>,
        mode: Redemption,
    ) -> Result<RedeemResponse, StoreError> {
        if request.grant_id.is_nil() || request.installation_id.is_nil() {
            return Err(StoreError::InvalidCredential);
        }
        let grant_hash = credential_hash(&Zeroizing::new(request.grant_secret), GRANT_DOMAIN)?;
        let installation_hash = credential_hash(
            &Zeroizing::new(request.installation_secret),
            INSTALLATION_DOMAIN,
        )?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let grant =
            read_grant(&transaction, request.grant_id)?.ok_or(StoreError::InvalidCredential)?;
        if !bool::from(grant.secret_hash.ct_eq(&grant_hash)) {
            return Err(StoreError::InvalidCredential);
        }
        if grant.revoked {
            return Err(StoreError::Revoked);
        }
        if mode != Redemption::Compatible {
            let until: Option<String> = transaction.query_row(
                "SELECT device_until FROM human_grant_terms WHERE grant_id = ?1",
                [request.grant_id.to_string()],
                |row| row.get(0),
            )?;
            if until
                .as_deref()
                .map(parse_timestamp)
                .transpose()?
                .is_some_and(|end| end <= now)
            {
                return Err(StoreError::Expired);
            }
        }
        if let Some(installation_id) = grant.installation_id {
            if mode == Redemption::FirstUse || installation_id != request.installation_id {
                return Err(StoreError::AlreadyRedeemed);
            }
            let client = read_client(&transaction, installation_id)?
                .ok_or_else(|| corrupt("grant client is missing"))?;
            if !bool::from(client.secret_hash.ct_eq(&installation_hash)) {
                return Err(StoreError::InvalidCredential);
            }
            if client.revoked {
                return Err(StoreError::Revoked);
            }
            let response = grant.checked_response(self.owner_id)?;
            transaction.commit()?;
            return Ok(response);
        }
        if mode == Redemption::Recover {
            return Err(StoreError::InvalidCredential);
        }
        if now >= grant.expires_at {
            return Err(StoreError::Expired);
        }
        if read_client(&transaction, request.installation_id)?.is_some() {
            return Err(StoreError::AlreadyRedeemed);
        }
        let response = RedeemResponse {
            installation_id: request.installation_id,
            owner_id: self.owner_id,
            relay: grant.endpoints.relay,
            server_name: grant.endpoints.server_name,
            relay_ca_pem: grant.endpoints.relay_ca_pem,
        };
        let response_json =
            serde_json::to_string(&response).map_err(|_| corrupt("response encoding failed"))?;
        transaction.execute(
            "INSERT INTO enrollment_clients
             (installation_id, secret_hash, client_name, created_at, revoked)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![
                request.installation_id.to_string(),
                &installation_hash[..],
                grant.client_name,
                timestamp(now)
            ],
        )?;
        let changed = transaction.execute(
            "UPDATE enrollment_grants SET installation_id = ?1, response_json = ?2
             WHERE grant_id = ?3 AND installation_id IS NULL AND revoked = 0",
            params![
                request.installation_id.to_string(),
                response_json,
                request.grant_id.to_string()
            ],
        )?;
        if changed != 1 {
            return Err(corrupt("grant binding was not atomic"));
        }
        transaction.commit()?;
        Ok(response)
    }

    /// Authenticates a versioned installation credential and durably updates
    /// last-seen time. Hosts must assign the AI role and bind the installation ID.
    /// # Errors
    /// Rejects malformed, unknown, or revoked credentials and storage failures.
    pub fn authenticate_token(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<AuthenticatedInstallation, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        self.authenticate(token, now, "roc1.")
    }

    /// 验证人工设备凭据以及当前使用期限。
    /// # Errors
    /// 无效、已到期或已撤销的凭据均被拒绝。
    pub fn authenticate_human(
        &self,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<AuthenticatedInstallation, StoreError> {
        self.require_kind(StoreKind::Human)?;
        self.authenticate(token, now, "roh1.")
    }

    /// 返回已登记设备的期限。已撤销设备不能续期。
    /// # Errors
    /// 无绑定记录、已撤销或存储不可用时拒绝。
    pub fn device_until(&self, id: Uuid) -> Result<Option<DateTime<Utc>>, StoreError> {
        self.require_kind(StoreKind::Human)?;
        let connection = self.connection()?;
        device_until(&connection, id)
    }

    /// 修改设备使用期限，空值表示永不过期。
    /// # Errors
    /// 无绑定记录、已撤销或存储不可用时拒绝。
    pub fn set_device_until(
        &self,
        id: Uuid,
        until: Option<DateTime<Utc>>,
    ) -> Result<(), StoreError> {
        self.require_kind(StoreKind::Human)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        device_until(&transaction, id)?;
        transaction.execute(
            "UPDATE human_grant_terms SET device_until = ?1 WHERE grant_id = (SELECT grant_id FROM enrollment_grants WHERE installation_id = ?2)",
            params![until.map(timestamp), id.to_string()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn authenticate(
        &self,
        token: &str,
        now: DateTime<Utc>,
        prefix: &str,
    ) -> Result<AuthenticatedInstallation, StoreError> {
        let (installation_id, secret) = parse_token(token, prefix)?;
        let hash = credential_hash(secret, INSTALLATION_DOMAIN)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let client =
            read_client(&transaction, installation_id)?.ok_or(StoreError::InvalidCredential)?;
        if !bool::from(client.secret_hash.ct_eq(&hash)) {
            return Err(StoreError::InvalidCredential);
        }
        if client.revoked {
            return Err(StoreError::Revoked);
        }
        if prefix == "roh1."
            && device_until(&transaction, installation_id)?.is_some_and(|until| now >= until)
        {
            return Err(StoreError::Expired);
        }
        let last_seen = client.last_seen.map_or(now, |previous| previous.max(now));
        transaction.execute(
            "UPDATE enrollment_clients SET last_seen = ?1 WHERE installation_id = ?2",
            params![timestamp(last_seen), installation_id.to_string()],
        )?;
        transaction.commit()?;
        Ok(AuthenticatedInstallation {
            installation_id,
            owner_id: self.owner_id,
            tool_management: client.tool_management,
        })
    }

    /// 单独授予或撤销安装实例的工具管理权限，不改变远程控制权限。
    ///
    /// # Errors
    /// 安装实例不存在、已撤销或存储不可用时拒绝。
    pub fn set_tool_management(
        &self,
        installation_id: Uuid,
        enabled: bool,
    ) -> Result<bool, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let client =
            read_client(&transaction, installation_id)?.ok_or(StoreError::InvalidCredential)?;
        if client.revoked {
            return Err(StoreError::Revoked);
        }
        let changed = client.tool_management != enabled;
        transaction.execute(
            "UPDATE enrollment_clients SET tool_management = ?1 WHERE installation_id = ?2",
            params![enabled, installation_id.to_string()],
        )?;
        transaction.commit()?;
        Ok(changed)
    }

    /// 读取当前工具管理授权；未知或已撤销的安装实例始终没有权限。
    ///
    /// # Errors
    /// 存储不可用或记录损坏时拒绝。
    pub fn has_tool_management(&self, installation_id: Uuid) -> Result<bool, StoreError> {
        self.require_kind(StoreKind::Mcp)?;
        let connection = self.connection()?;
        Ok(read_client(&connection, installation_id)?
            .is_some_and(|client| !client.revoked && client.tool_management))
    }

    /// Lists client metadata only, never credential hashes or tokens.
    /// # Errors
    /// Fails on malformed or unavailable stored records.
    pub fn list_clients(&self) -> Result<Vec<ClientSummary>, StoreError> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{CLIENT_SELECT} ORDER BY created_at DESC, installation_id"
        ))?;
        let rows = statement.query_map([], ClientRecord::from_row)?;
        rows.map(|row| {
            let client = row?.validate()?;
            Ok(ClientSummary {
                installation_id: client.installation_id,
                client_name: client.client_name,
                created_at: client.created_at,
                last_seen: client.last_seen,
                revoked: client.revoked,
                tool_management: client.tool_management,
            })
        })
        .collect()
    }
}

const SCHEMA: &str = "
CREATE TABLE enrollment_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
CREATE TABLE enrollment_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1), endpoints_json TEXT NOT NULL
) STRICT;
CREATE TABLE enrollment_clients (
    installation_id TEXT PRIMARY KEY, secret_hash BLOB NOT NULL CHECK (length(secret_hash) = 32),
    client_name TEXT, created_at TEXT NOT NULL, last_seen TEXT,
    revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
    tool_management INTEGER NOT NULL DEFAULT 0 CHECK (tool_management IN (0, 1))
) STRICT;
CREATE TABLE enrollment_grants (
    grant_id TEXT PRIMARY KEY, secret_hash BLOB NOT NULL CHECK (length(secret_hash) = 32),
    client_name TEXT, created_at TEXT NOT NULL, expires_at TEXT NOT NULL,
    revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)), endpoints_json TEXT NOT NULL,
    installation_id TEXT UNIQUE REFERENCES enrollment_clients(installation_id), response_json TEXT,
    CHECK ((installation_id IS NULL) = (response_json IS NULL))
) STRICT;";

const GRANT_SELECT: &str = "SELECT grant_id, secret_hash, client_name, created_at, expires_at,
    revoked, endpoints_json, installation_id, response_json FROM enrollment_grants";
const CLIENT_SELECT: &str = "SELECT installation_id, secret_hash, client_name, created_at,
    last_seen, revoked, tool_management FROM enrollment_clients";

fn create_private_database_file(path: &Path) -> Result<(), StoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(file) => file
            .sync_all()
            .map_err(|_| corrupt("database file could not be synchronized")),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| corrupt("database file is unavailable"))?;
            if !metadata.is_file() {
                return Err(corrupt("database path must be a regular file"));
            }
            Ok(())
        }
        Err(_) => Err(corrupt("database file is unavailable")),
    }
}

fn corrupt(message: &str) -> StoreError {
    StoreError::Storage(message.into())
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>, StoreError> {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|_| corrupt("stored timestamp is invalid"))
}

fn parse_id(value: &str) -> Result<Uuid, StoreError> {
    let id = Uuid::parse_str(value).map_err(|_| corrupt("stored identifier is invalid"))?;
    if id.is_nil() || id.to_string() != value {
        return Err(corrupt("stored identifier is invalid"));
    }
    Ok(id)
}

fn stored_hash(value: Vec<u8>) -> Result<[u8; 32], StoreError> {
    value
        .try_into()
        .map_err(|_| corrupt("stored credential hash is invalid"))
}

fn stored_bool(value: i64) -> Result<bool, StoreError> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(corrupt("stored revocation state is invalid")),
    }
}

fn rename_bound_grant(
    connection: &Connection,
    grant: &ValidatedGrant,
    client_name: Option<&str>,
) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE enrollment_grants SET client_name = ?1 WHERE grant_id = ?2",
        params![client_name, grant.grant_id.to_string()],
    )?;
    if let Some(installation_id) = grant.installation_id {
        let changed = connection.execute(
            "UPDATE enrollment_clients SET client_name = ?1 WHERE installation_id = ?2",
            params![client_name, installation_id.to_string()],
        )?;
        if changed != 1 {
            return Err(corrupt("grant client is missing"));
        }
    }
    Ok(())
}

fn normalize_client_name(name: Option<&str>) -> Result<Option<&str>, StoreError> {
    // 先检查原始输入，避免 trim 隐藏边缘的换行或制表符。
    if name.is_some_and(|value| value.chars().any(char::is_control)) {
        return Err(StoreError::InvalidInput(
            "client name must not contain control characters".into(),
        ));
    }
    let name = name.map(str::trim).filter(|value| !value.is_empty());
    validate_client_name(name)?;
    Ok(name)
}

fn validate_client_name(name: Option<&str>) -> Result<(), StoreError> {
    if name.is_some_and(|value| {
        value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control)
    }) {
        return Err(StoreError::InvalidInput(
            "client name must be 1–256 bytes without control characters".into(),
        ));
    }
    Ok(())
}

fn hash_secret(secret: &[u8], domain: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(secret);
    hash.finalize().into()
}

fn credential_hash(secret: &str, domain: &[u8]) -> Result<[u8; 32], StoreError> {
    // Bound input before decoding, and reject alternative encodings of the same
    // 256 bits so every credential has one canonical representation.
    if secret.len() != 43 {
        return Err(StoreError::InvalidCredential);
    }
    let bytes = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(secret)
            .map_err(|_| StoreError::InvalidCredential)?,
    );
    if bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&bytes[..]) != secret {
        return Err(StoreError::InvalidCredential);
    }
    Ok(hash_secret(&bytes, domain))
}

fn device_until(connection: &Connection, id: Uuid) -> Result<Option<DateTime<Utc>>, StoreError> {
    let (revoked, until): (bool, Option<String>) = connection.query_row(
        "SELECT c.revoked, t.device_until FROM enrollment_clients c JOIN enrollment_grants g USING (installation_id) JOIN human_grant_terms t USING (grant_id)
        WHERE c.installation_id = ?1", [id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?.ok_or(StoreError::InvalidCredential)?;
    if revoked {
        return Err(StoreError::Revoked);
    }
    until.as_deref().map(parse_timestamp).transpose()
}

fn parse_token<'a>(token: &'a str, prefix: &str) -> Result<(Uuid, &'a str), StoreError> {
    if token.len() != 5 + 36 + 1 + 43 {
        return Err(StoreError::InvalidCredential);
    }
    let remainder = token
        .strip_prefix(prefix)
        .ok_or(StoreError::InvalidCredential)?;
    let (id, secret) = remainder
        .split_once('.')
        .ok_or(StoreError::InvalidCredential)?;
    let installation_id = Uuid::parse_str(id).map_err(|_| StoreError::InvalidCredential)?;
    if installation_id.is_nil() || installation_id.to_string() != id {
        return Err(StoreError::InvalidCredential);
    }
    Ok((installation_id, secret))
}

fn read_settings(connection: &Connection) -> Result<Option<AdvertisedEndpoints>, StoreError> {
    let value: Option<String> = connection
        .query_row(
            "SELECT endpoints_json FROM enrollment_settings WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    value.map(|json| decode_endpoints(&json)).transpose()
}

fn decode_endpoints(json: &str) -> Result<AdvertisedEndpoints, StoreError> {
    let endpoints: AdvertisedEndpoints =
        serde_json::from_str(json).map_err(|_| corrupt("stored endpoints are invalid"))?;
    endpoints
        .validate()
        .map_err(|_| corrupt("stored endpoints are invalid"))?;
    Ok(endpoints)
}

struct GrantRecord {
    grant_id: String,
    secret_hash: Vec<u8>,
    client_name: Option<String>,
    created_at: String,
    expires_at: String,
    revoked: i64,
    endpoints_json: String,
    installation_id: Option<String>,
    response_json: Option<String>,
}

struct ValidatedGrant {
    grant_id: Uuid,
    secret_hash: [u8; 32],
    client_name: Option<String>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    revoked: bool,
    endpoints: AdvertisedEndpoints,
    installation_id: Option<Uuid>,
    response_json: Option<String>,
}

impl GrantRecord {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            grant_id: row.get(0)?,
            secret_hash: row.get(1)?,
            client_name: row.get(2)?,
            created_at: row.get(3)?,
            expires_at: row.get(4)?,
            revoked: row.get(5)?,
            endpoints_json: row.get(6)?,
            installation_id: row.get(7)?,
            response_json: row.get(8)?,
        })
    }

    fn validate(self) -> Result<ValidatedGrant, StoreError> {
        validate_client_name(self.client_name.as_deref())
            .map_err(|_| corrupt("stored client name is invalid"))?;
        let created_at = parse_timestamp(&self.created_at)?;
        let expires_at = parse_timestamp(&self.expires_at)?;
        if expires_at <= created_at
            || self.installation_id.is_some() != self.response_json.is_some()
        {
            return Err(corrupt("stored grant state is invalid"));
        }
        Ok(ValidatedGrant {
            grant_id: parse_id(&self.grant_id)?,
            secret_hash: stored_hash(self.secret_hash)?,
            client_name: self.client_name,
            created_at,
            expires_at,
            revoked: stored_bool(self.revoked)?,
            endpoints: decode_endpoints(&self.endpoints_json)?,
            installation_id: self.installation_id.as_deref().map(parse_id).transpose()?,
            response_json: self.response_json,
        })
    }
}

impl ValidatedGrant {
    fn checked_response(&self, owner_id: ControllerOwnerId) -> Result<RedeemResponse, StoreError> {
        let json = self
            .response_json
            .as_deref()
            .ok_or_else(|| corrupt("stored response is missing"))?;
        let response: RedeemResponse =
            serde_json::from_str(json).map_err(|_| corrupt("stored response is invalid"))?;
        if Some(response.installation_id) != self.installation_id
            || response.owner_id != owner_id
            || response.relay != self.endpoints.relay
            || response.server_name != self.endpoints.server_name
            || response.relay_ca_pem != self.endpoints.relay_ca_pem
        {
            return Err(corrupt("stored response binding is invalid"));
        }
        Ok(response)
    }
}

struct ClientRecord {
    installation_id: String,
    secret_hash: Vec<u8>,
    client_name: Option<String>,
    created_at: String,
    last_seen: Option<String>,
    revoked: i64,
    tool_management: i64,
}

struct ValidatedClient {
    installation_id: Uuid,
    secret_hash: [u8; 32],
    client_name: Option<String>,
    created_at: DateTime<Utc>,
    last_seen: Option<DateTime<Utc>>,
    revoked: bool,
    tool_management: bool,
}

impl ClientRecord {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            installation_id: row.get(0)?,
            secret_hash: row.get(1)?,
            client_name: row.get(2)?,
            created_at: row.get(3)?,
            last_seen: row.get(4)?,
            revoked: row.get(5)?,
            tool_management: row.get(6)?,
        })
    }

    fn validate(self) -> Result<ValidatedClient, StoreError> {
        validate_client_name(self.client_name.as_deref())
            .map_err(|_| corrupt("stored client name is invalid"))?;
        Ok(ValidatedClient {
            installation_id: parse_id(&self.installation_id)?,
            secret_hash: stored_hash(self.secret_hash)?,
            client_name: self.client_name,
            created_at: parse_timestamp(&self.created_at)?,
            last_seen: self.last_seen.as_deref().map(parse_timestamp).transpose()?,
            revoked: stored_bool(self.revoked)?,
            tool_management: stored_bool(self.tool_management)?,
        })
    }
}

fn read_grant(connection: &Connection, id: Uuid) -> Result<Option<ValidatedGrant>, StoreError> {
    connection
        .query_row(
            &format!("{GRANT_SELECT} WHERE grant_id = ?1"),
            [id.to_string()],
            GrantRecord::from_row,
        )
        .optional()?
        .map(GrantRecord::validate)
        .transpose()
}

fn read_client(connection: &Connection, id: Uuid) -> Result<Option<ValidatedClient>, StoreError> {
    connection
        .query_row(
            &format!("{CLIENT_SELECT} WHERE installation_id = ?1"),
            [id.to_string()],
            ClientRecord::from_row,
        )
        .optional()?
        .map(ClientRecord::validate)
        .transpose()
}

fn read_allow_legacy_token(connection: &Connection) -> Result<bool, StoreError> {
    let value: Option<String> = connection
        .query_row(
            "SELECT value FROM enrollment_meta WHERE key = 'allow_legacy_token'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    match value.as_deref() {
        None | Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(_) => Err(corrupt("stored legacy token policy is invalid")),
    }
}

fn verify_contents(connection: &Connection, owner_id: ControllerOwnerId) -> Result<(), StoreError> {
    read_settings(connection)?;
    read_allow_legacy_token(connection)?;
    let mut grants = connection.prepare(GRANT_SELECT)?;
    for row in grants.query_map([], GrantRecord::from_row)? {
        let grant = row?.validate()?;
        if let Some(id) = grant.installation_id {
            grant.checked_response(owner_id)?;
            let client =
                read_client(connection, id)?.ok_or_else(|| corrupt("grant client is missing"))?;
            if client.client_name != grant.client_name {
                return Err(corrupt("client name binding is invalid"));
            }
        }
    }
    let mut clients = connection.prepare(CLIENT_SELECT)?;
    for row in clients.query_map([], ClientRecord::from_row)? {
        let client = row?.validate()?;
        let references: i64 = connection.query_row(
            "SELECT count(*) FROM enrollment_grants WHERE installation_id = ?1",
            [client.installation_id.to_string()],
            |r| r.get(0),
        )?;
        if references != 1 {
            return Err(corrupt("installation grant binding is missing"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
