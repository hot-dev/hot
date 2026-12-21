use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Pool, Sqlite};
use std::error::Error;
use std::fmt;
use uuid::Uuid;

#[derive(Debug)]
pub enum ApiKeyError {
    Database(sqlx::Error),
    NotFound,
    InvalidKey,
    HashingError,
    SerializationError,
    /// A rotation's overlap is running, and the previous secret works until
    /// this time. Only a rotation with no overlap may end it early.
    OverlapRunning(DateTime<Utc>),
    /// The key is revoked, which is permanent.
    Revoked,
}

impl fmt::Display for ApiKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiKeyError::Database(e) => write!(f, "Database error: {}", e),
            ApiKeyError::NotFound => write!(f, "API key not found"),
            ApiKeyError::InvalidKey => write!(f, "Invalid API key"),
            ApiKeyError::HashingError => write!(f, "Failed to hash API key"),
            ApiKeyError::SerializationError => write!(f, "Failed to serialize API key data"),
            ApiKeyError::OverlapRunning(until) => {
                write!(f, "The previous secret works until {until}")
            }
            ApiKeyError::Revoked => write!(f, "API key is revoked"),
        }
    }
}

impl Error for ApiKeyError {}

impl From<sqlx::Error> for ApiKeyError {
    fn from(error: sqlx::Error) -> Self {
        ApiKeyError::Database(error)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiKey {
    pub api_key_id: Uuid,
    pub env_id: Uuid,
    pub description: String,
    pub key_data: serde_json::Value,
    pub active: bool,
    pub created_by_user_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub updated_by_user_id: Option<Uuid>,
    pub active_toggle_at: Option<DateTime<Utc>>,
    pub active_toggle_by_user_id: Option<Uuid>,
    /// Unified permissions map for this API key.
    /// Stored as JSON: {"resource:path": ["action1", "action2"], ...}
    /// Empty {} means no access. {"*:*": ["*"]} means full access.
    pub permissions: serde_json::Value,
}

/// Result of single-query API key verification together with its issuer link,
/// owning environment/org admission status, and billing root organization ID.
#[derive(Debug, Clone)]
pub struct VerifiedApiKeyWithEnv {
    pub key: ApiKey,
    pub issuer_org_api_key_id: Option<Uuid>,
    pub env_info: Option<crate::db::org::AdmittedEnvInfo>,
    pub root_org_id: Option<Uuid>,
}

impl ApiKey {
    /// Verify a `hot_<uuid>_<secret>` API key and fetch its credential state,
    /// optional org-key issuer, environment/org admission state, and billing
    /// root org ID in ONE single query (replacing 4 separate DB transactions on
    /// every authenticated API request).
    pub async fn verify_api_key_with_env(
        db: &crate::db::DatabasePool,
        api_key: &str,
    ) -> Result<Option<VerifiedApiKeyWithEnv>, ApiKeyError> {
        let (api_key_id, random_hex) = match Self::parse_api_key(api_key) {
            Ok(result) => result,
            Err(ApiKeyError::InvalidKey) => return Ok(None),
            Err(e) => return Err(e),
        };

        #[derive(FromRow)]
        struct JoinedRow {
            api_key_id: Uuid,
            env_id: Uuid,
            description: String,
            key_data: serde_json::Value,
            active: bool,
            created_by_user_id: Uuid,
            created_at: DateTime<Utc>,
            updated_at: DateTime<Utc>,
            updated_by_user_id: Option<Uuid>,
            active_toggle_at: Option<DateTime<Utc>>,
            active_toggle_by_user_id: Option<Uuid>,
            permissions: serde_json::Value,
            expires_at: Option<DateTime<Utc>>,
            previous_key_data_raw: Option<String>,
            previous_key_expires_at: Option<DateTime<Utc>>,
            revoked_at: Option<DateTime<Utc>>,
            issuer_org_api_key_id: Option<Uuid>,
            admitted_env_id: Option<Uuid>,
            org_id: Option<Uuid>,
            env_name: Option<String>,
            org_slug: Option<String>,
            admitted: Option<bool>,
            root_org_id: Option<Uuid>,
        }

        let pg_sql = "SELECT ak.api_key_id, ak.env_id, ak.description, ak.key_data, ak.active, \
                             ak.created_by_user_id, ak.created_at, ak.updated_at, ak.updated_by_user_id, \
                             ak.active_toggle_at, ak.active_toggle_by_user_id, ak.permissions, \
                             ak.expires_at, CAST(ak.previous_key_data AS TEXT) AS previous_key_data_raw, \
                             ak.previous_key_expires_at, ak.revoked_at, aki.issuer_org_api_key_id, \
                             e.env_id AS admitted_env_id, e.org_id, e.name AS env_name, o.slug AS org_slug, \
                             (e.active AND o.active AND r.active \
                              AND o.lifecycle_state = 'active' \
                              AND r.lifecycle_state = 'active' \
                              AND r.parent_org_id IS NULL) AS admitted, \
                             r.org_id AS root_org_id \
                      FROM api_key ak \
                      LEFT JOIN api_key_issuer aki ON aki.api_key_id = ak.api_key_id \
                      LEFT JOIN env e ON e.env_id = ak.env_id \
                      LEFT JOIN org o ON o.org_id = e.org_id \
                      LEFT JOIN org r ON r.org_id = CASE WHEN o.parent_org_id IS NULL THEN o.org_id ELSE o.parent_org_id END \
                      WHERE ak.api_key_id = $1";
        let row: Option<JoinedRow> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as(pg_sql)
                    .bind(api_key_id)
                    .fetch_optional(pg_pool)
                    .await?
            }
            crate::db::DatabasePool::Sqlite(_) => {
                // On SQLite keep the existing verified path + resolve_admitted_env_with_root.
                let Some(key) = Self::verify_api_key(db, api_key).await? else {
                    return Ok(None);
                };
                let issuer_org_api_key_id =
                    crate::db::org_api_key::OrgApiKey::issuer_of_env_key(db, key.api_key_id)
                        .await
                        .map_err(|_| ApiKeyError::InvalidKey)?;
                let resolved = crate::db::Org::resolve_admitted_env_with_root(
                    db,
                    &key.env_id,
                    crate::db::BootstrapOperation::Authentication,
                )
                .await
                .map_err(|e| match e {
                    crate::db::OrgError::Database(e) => ApiKeyError::Database(e),
                    _ => ApiKeyError::NotFound,
                })?;
                let (env_info, root_org_id) = match resolved {
                    Some((info, root)) => (Some(info), Some(root)),
                    None => (None, None),
                };
                return Ok(Some(VerifiedApiKeyWithEnv {
                    key,
                    issuer_org_api_key_id,
                    env_info,
                    root_org_id,
                }));
            }
        };

        let Some(JoinedRow {
            api_key_id,
            env_id,
            description,
            key_data,
            active,
            created_by_user_id,
            created_at,
            updated_at,
            updated_by_user_id,
            active_toggle_at,
            active_toggle_by_user_id,
            permissions,
            expires_at,
            previous_key_data_raw,
            previous_key_expires_at,
            revoked_at,
            issuer_org_api_key_id,
            admitted_env_id,
            org_id,
            env_name,
            org_slug,
            admitted,
            root_org_id,
        }) = row
        else {
            return Ok(None);
        };

        if !active {
            return Ok(None);
        }
        let state = ApiKeyCredentialState {
            expires_at,
            previous_key_data: previous_key_data_raw
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| ApiKeyError::SerializationError)?,
            previous_key_expires_at,
            revoked_at,
        };
        if state.is_expired() || state.revoked_at.is_some() {
            return Ok(None);
        }
        let key_record = ApiKey {
            api_key_id,
            env_id,
            description,
            key_data,
            active,
            created_by_user_id,
            created_at,
            updated_at,
            updated_by_user_id,
            active_toggle_at,
            active_toggle_by_user_id,
            permissions,
        };
        let verified = if Self::secret_matches(&random_hex, &key_record.key_data)? {
            true
        } else {
            matches!(
                (&state.previous_key_data, state.previous_key_expires_at),
                (Some(previous), Some(until))
                    if until > Utc::now() && Self::secret_matches(&random_hex, previous)?
            )
        };
        if !verified {
            return Ok(None);
        }
        let env_info = match (admitted_env_id, org_id, env_name, org_slug, admitted) {
            (Some(env_id), Some(org_id), Some(env_name), Some(org_slug), Some(admitted)) => {
                Some(crate::db::org::AdmittedEnvInfo {
                    env_id,
                    org_id,
                    env_name,
                    org_slug,
                    admitted,
                })
            }
            _ => None,
        };
        Ok(Some(VerifiedApiKeyWithEnv {
            key: key_record,
            issuer_org_api_key_id,
            env_info,
            root_org_id,
        }))
    }
}

impl ApiKey {
    // ========================================================================
    // Permission checking
    // ========================================================================

    /// Get the unified permissions for this API key.
    pub fn get_permissions(
        &self,
    ) -> Result<crate::permission::Permissions, crate::permission::PermissionError> {
        crate::permission::Permissions::from_json(&self.permissions)
    }

    /// Check if this key has full (unrestricted) access via the permissions column.
    pub fn has_full_permissions(&self) -> bool {
        if let Ok(perms) = crate::permission::Permissions::from_json(&self.permissions) {
            perms.has_permission("*:*", "*")
        } else {
            false
        }
    }

    // ========================================================================
    // Database operations
    // ========================================================================

    /// Get API key by ID
    pub async fn get_api_key(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
    ) -> Result<ApiKey, ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => Self::get_api_key_sqlite(db, api_key_id).await,
            crate::db::DatabasePool::Postgres(db) => {
                Self::get_api_key_postgres(db, api_key_id).await
            }
        }
    }

    async fn get_api_key_sqlite(
        db: &Pool<Sqlite>,
        api_key_id: &Uuid,
    ) -> Result<ApiKey, ApiKeyError> {
        let row = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT api_key_id, env_id, description, key_data, active,
                   created_by_user_id, created_at, updated_at, updated_by_user_id,
                   active_toggle_at, active_toggle_by_user_id, permissions
            FROM api_key
            WHERE api_key_id = ?
            "#,
        )
        .bind(api_key_id)
        .fetch_one(db)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiKeyError::NotFound,
            other => ApiKeyError::Database(other),
        })?;

        Ok(row)
    }

    async fn get_api_key_postgres(
        db: &crate::db::ScopedPgPool,
        api_key_id: &Uuid,
    ) -> Result<ApiKey, ApiKeyError> {
        let row = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT api_key_id, env_id, description, key_data, active,
                   created_by_user_id, created_at, updated_at, updated_by_user_id,
                   active_toggle_at, active_toggle_by_user_id, permissions
            FROM api_key
            WHERE api_key_id = $1
            "#,
        )
        .bind(api_key_id)
        .fetch_one(db)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiKeyError::NotFound,
            other => ApiKeyError::Database(other),
        })?;

        Ok(row)
    }

    /// API keys of an environment, newest first. `None` limit returns every key.
    pub async fn get_api_keys_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => {
                Self::get_api_keys_by_env_sqlite(db, env_id, limit, offset).await
            }
            crate::db::DatabasePool::Postgres(db) => {
                Self::get_api_keys_by_env_postgres(db, env_id, limit, offset).await
            }
        }
    }

    async fn get_api_keys_by_env_sqlite(
        db: &Pool<Sqlite>,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        // SQLite treats a negative LIMIT as no limit.
        let limit = limit.unwrap_or(-1);
        let offset = offset.unwrap_or(0);

        let rows = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT api_key_id, env_id, description, key_data, active,
                   created_by_user_id, created_at, updated_at, updated_by_user_id,
                   active_toggle_at, active_toggle_by_user_id, permissions
            FROM api_key
            WHERE env_id = ?
            ORDER BY created_at DESC, api_key_id DESC
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(env_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;

        Ok(rows)
    }

    async fn get_api_keys_by_env_postgres(
        db: &crate::db::ScopedPgPool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        // PostgreSQL treats LIMIT NULL as no limit.
        let offset = offset.unwrap_or(0);

        let rows = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT api_key_id, env_id, description, key_data, active,
                   created_by_user_id, created_at, updated_at, updated_by_user_id,
                   active_toggle_at, active_toggle_by_user_id, permissions
            FROM api_key
            WHERE env_id = $1
            ORDER BY created_at DESC, api_key_id DESC
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(env_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;

        Ok(rows)
    }

    /// Number of API keys in an environment.
    pub async fn count_api_keys_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<i64, ApiKeyError> {
        let sql = "SELECT COUNT(*) FROM api_key WHERE env_id = $1";
        Ok(match db {
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query_scalar(sql).bind(env_id).fetch_one(pool).await?
            }
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query_scalar(sql).bind(env_id).fetch_one(pool).await?
            }
        })
    }

    /// Get the most recently created active API key for an environment that
    /// no org API key issued. Dashboard service keys take this key as
    /// their parent, and an issued key's grants stay bounded by its issuer.
    pub async fn get_active_api_key_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<Option<ApiKey>, ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => Ok(sqlx::query_as::<_, ApiKey>(
                r#"
                SELECT api_key_id, env_id, description, key_data, active,
                       created_by_user_id, created_at, updated_at, updated_by_user_id,
                       active_toggle_at, active_toggle_by_user_id, permissions
                FROM api_key
                WHERE env_id = ? AND active = 1 AND NOT EXISTS (SELECT 1 FROM api_key_issuer m WHERE m.api_key_id=api_key.api_key_id)
                ORDER BY created_at DESC
                LIMIT 1
                "#,
            )
            .bind(env_id)
            .fetch_optional(db)
            .await?),
            crate::db::DatabasePool::Postgres(db) => Ok(sqlx::query_as::<_, ApiKey>(
                r#"
                SELECT api_key_id, env_id, description, key_data, active,
                       created_by_user_id, created_at, updated_at, updated_by_user_id,
                       active_toggle_at, active_toggle_by_user_id, permissions
                FROM api_key
                WHERE env_id = $1 AND active = TRUE AND NOT EXISTS (SELECT 1 FROM api_key_issuer m WHERE m.api_key_id=api_key.api_key_id)
                ORDER BY created_at DESC
                LIMIT 1
                "#,
            )
            .bind(env_id)
            .fetch_optional(db)
            .await?),
        }
    }

    /// API keys of an organization's environments, newest first. `None` limit
    /// returns every key.
    pub async fn get_api_keys_by_org(
        db: &crate::db::DatabasePool,
        org_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => {
                Self::get_api_keys_by_org_sqlite(db, org_id, limit, offset).await
            }
            crate::db::DatabasePool::Postgres(db) => {
                Self::get_api_keys_by_org_postgres(db, org_id, limit, offset).await
            }
        }
    }

    async fn get_api_keys_by_org_sqlite(
        db: &Pool<Sqlite>,
        org_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        let limit = limit.unwrap_or(-1);
        let offset = offset.unwrap_or(0);

        let rows = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT ak.api_key_id, ak.env_id, ak.description, ak.key_data, ak.active,
                   ak.created_by_user_id, ak.created_at, ak.updated_at, ak.updated_by_user_id,
                   ak.active_toggle_at, ak.active_toggle_by_user_id, ak.permissions
            FROM api_key ak
            JOIN env e ON ak.env_id = e.env_id
            WHERE e.org_id = ?
            ORDER BY ak.created_at DESC, ak.api_key_id DESC
            LIMIT ? OFFSET ?
            "#,
        )
        .bind(org_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;

        Ok(rows)
    }

    async fn get_api_keys_by_org_postgres(
        db: &crate::db::ScopedPgPool,
        org_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<ApiKey>, ApiKeyError> {
        let offset = offset.unwrap_or(0);

        let rows = sqlx::query_as::<_, ApiKey>(
            r#"
            SELECT ak.api_key_id, ak.env_id, ak.description, ak.key_data, ak.active,
                   ak.created_by_user_id, ak.created_at, ak.updated_at, ak.updated_by_user_id,
                   ak.active_toggle_at, ak.active_toggle_by_user_id, ak.permissions
            FROM api_key ak
            JOIN env e ON ak.env_id = e.env_id
            WHERE e.org_id = $1
            ORDER BY ak.created_at DESC, ak.api_key_id DESC
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(org_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;

        Ok(rows)
    }

    /// Insert a new API key
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_api_key(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        env_id: &Uuid,
        description: &str,
        key_data: &serde_json::Value,
        created_by_user_id: &Uuid,
        permissions: &serde_json::Value,
    ) -> Result<(), ApiKeyError> {
        Self::insert_expiring_api_key(
            db,
            api_key_id,
            env_id,
            description,
            key_data,
            created_by_user_id,
            permissions,
            None,
        )
        .await
    }

    /// Insert a new API key that stops working at `expires_at`, if given.
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_expiring_api_key(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        env_id: &Uuid,
        description: &str,
        key_data: &serde_json::Value,
        created_by_user_id: &Uuid,
        permissions: &serde_json::Value,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(), ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => {
                Self::insert_api_key_sqlite(
                    db,
                    api_key_id,
                    env_id,
                    description,
                    key_data,
                    created_by_user_id,
                    permissions,
                    expires_at,
                )
                .await
            }
            crate::db::DatabasePool::Postgres(db) => {
                Self::insert_api_key_postgres(
                    db,
                    api_key_id,
                    env_id,
                    description,
                    key_data,
                    created_by_user_id,
                    permissions,
                    expires_at,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_api_key_sqlite(
        db: &Pool<Sqlite>,
        api_key_id: &Uuid,
        env_id: &Uuid,
        description: &str,
        key_data: &serde_json::Value,
        created_by_user_id: &Uuid,
        permissions: &serde_json::Value,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(), ApiKeyError> {
        let key_data_str =
            serde_json::to_string(key_data).map_err(|_| ApiKeyError::SerializationError)?;
        let permissions_str =
            serde_json::to_string(permissions).map_err(|_| ApiKeyError::SerializationError)?;

        sqlx::query(
            r#"
            INSERT INTO api_key (api_key_id, env_id, description, key_data, created_by_user_id, permissions, expires_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(api_key_id)
        .bind(env_id)
        .bind(description)
        .bind(key_data_str)
        .bind(created_by_user_id)
        .bind(permissions_str)
        .bind(expires_at)
        .execute(db)
        .await?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_api_key_postgres(
        db: &crate::db::ScopedPgPool,
        api_key_id: &Uuid,
        env_id: &Uuid,
        description: &str,
        key_data: &serde_json::Value,
        created_by_user_id: &Uuid,
        permissions: &serde_json::Value,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(), ApiKeyError> {
        sqlx::query(
            r#"
            INSERT INTO api_key (api_key_id, env_id, description, key_data, created_by_user_id, permissions, expires_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(api_key_id)
        .bind(env_id)
        .bind(description)
        .bind(key_data)
        .bind(created_by_user_id)
        .bind(permissions)
        .bind(expires_at)
        .execute(db)
        .await?;

        Ok(())
    }

    /// Update API key permissions
    pub async fn update_permissions(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        permissions: &serde_json::Value,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => {
                let permissions_str = serde_json::to_string(permissions)
                    .map_err(|_| ApiKeyError::SerializationError)?;

                sqlx::query(
                    r#"
                    UPDATE api_key
                    SET permissions = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ?
                    WHERE api_key_id = ?
                    "#,
                )
                .bind(permissions_str)
                .bind(updated_by_user_id)
                .bind(api_key_id)
                .execute(db)
                .await?;
            }
            crate::db::DatabasePool::Postgres(db) => {
                sqlx::query(
                    r#"
                    UPDATE api_key
                    SET permissions = $1, updated_at = now(), updated_by_user_id = $2
                    WHERE api_key_id = $3
                    "#,
                )
                .bind(permissions)
                .bind(updated_by_user_id)
                .bind(api_key_id)
                .execute(db)
                .await?;
            }
        }
        Ok(())
    }

    /// Update API key description
    pub async fn update_description(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        description: &str,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        match db {
            crate::db::DatabasePool::Sqlite(db) => {
                Self::update_description_sqlite(db, api_key_id, description, updated_by_user_id)
                    .await
            }
            crate::db::DatabasePool::Postgres(db) => {
                Self::update_description_postgres(db, api_key_id, description, updated_by_user_id)
                    .await
            }
        }
    }

    async fn update_description_sqlite(
        db: &Pool<Sqlite>,
        api_key_id: &Uuid,
        description: &str,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        sqlx::query(
            r#"
            UPDATE api_key
            SET description = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ?
            WHERE api_key_id = ?
            "#,
        )
        .bind(description)
        .bind(updated_by_user_id)
        .bind(api_key_id)
        .execute(db)
        .await?;

        Ok(())
    }

    async fn update_description_postgres(
        db: &crate::db::ScopedPgPool,
        api_key_id: &Uuid,
        description: &str,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        sqlx::query(
            r#"
            UPDATE api_key
            SET description = $1, updated_at = now(), updated_by_user_id = $2
            WHERE api_key_id = $3
            "#,
        )
        .bind(description)
        .bind(updated_by_user_id)
        .bind(api_key_id)
        .execute(db)
        .await?;

        Ok(())
    }

    /// Turn a key on or off. A revoked key fails with [`ApiKeyError::Revoked`]:
    /// only an unrevoked key has this switch.
    pub async fn toggle_active(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        active: bool,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        let updated = match db {
            crate::db::DatabasePool::Sqlite(pool) => {
                Self::toggle_active_sqlite(pool, api_key_id, active, updated_by_user_id).await?
            }
            crate::db::DatabasePool::Postgres(pool) => {
                Self::toggle_active_postgres(pool, api_key_id, active, updated_by_user_id).await?
            }
        };
        if updated == 0 {
            // Fails with NotFound when the key doesn't exist.
            Self::get_credential_state(db, api_key_id).await?;
            return Err(ApiKeyError::Revoked);
        }
        Ok(())
    }

    /// Revoke a key for good. Revoking it again changes nothing. Everything
    /// that depends on the key stops on its next request.
    pub async fn revoke(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        updated_by_user_id: &Uuid,
    ) -> Result<(), ApiKeyError> {
        let sql = "UPDATE api_key SET active = $1, revoked_at = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = $2, active_toggle_at = CURRENT_TIMESTAMP, active_toggle_by_user_id = $2 WHERE api_key_id = $3 AND revoked_at IS NULL";
        let updated = match db {
            crate::db::DatabasePool::Sqlite(pool) => sqlx::query(sql)
                .bind(false)
                .bind(updated_by_user_id)
                .bind(api_key_id)
                .execute(pool)
                .await?
                .rows_affected(),
            crate::db::DatabasePool::Postgres(pool) => sqlx::query(sql)
                .bind(false)
                .bind(updated_by_user_id)
                .bind(api_key_id)
                .execute(pool)
                .await?
                .rows_affected(),
        };
        if updated == 0 {
            // Fails with NotFound when the key doesn't exist.
            Self::get_credential_state(db, api_key_id).await?;
        }
        Ok(())
    }

    async fn toggle_active_sqlite(
        db: &Pool<Sqlite>,
        api_key_id: &Uuid,
        active: bool,
        updated_by_user_id: &Uuid,
    ) -> Result<u64, ApiKeyError> {
        let active_int = if active { 1 } else { 0 };

        let result = sqlx::query(
            r#"
            UPDATE api_key
            SET active = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ?,
                active_toggle_at = CURRENT_TIMESTAMP, active_toggle_by_user_id = ?
            WHERE api_key_id = ? AND revoked_at IS NULL
            "#,
        )
        .bind(active_int)
        .bind(updated_by_user_id)
        .bind(updated_by_user_id)
        .bind(api_key_id)
        .execute(db)
        .await?;

        Ok(result.rows_affected())
    }

    async fn toggle_active_postgres(
        db: &crate::db::ScopedPgPool,
        api_key_id: &Uuid,
        active: bool,
        updated_by_user_id: &Uuid,
    ) -> Result<u64, ApiKeyError> {
        let result = sqlx::query(
            r#"
            UPDATE api_key
            SET active = $1, updated_at = now(), updated_by_user_id = $2,
                active_toggle_at = now(), active_toggle_by_user_id = $2
            WHERE api_key_id = $3 AND revoked_at IS NULL
            "#,
        )
        .bind(active)
        .bind(updated_by_user_id)
        .bind(api_key_id)
        .execute(db)
        .await?;

        Ok(result.rows_affected())
    }

    /// Generate a new API key and return both the key and its hash.
    ///
    /// New keys use SHA-256 hashing (fast, appropriate for high-entropy secrets).
    /// Existing keys with PBKDF2 hashes continue to verify correctly thanks to
    /// algorithm dispatch in `verify_password`.
    pub fn generate_api_key(api_key_id: &Uuid) -> Result<(String, String), ApiKeyError> {
        // Generate 32 random bytes and convert to 64 hex characters
        let mut random_bytes = [0u8; 32];
        use rand::Rng;
        rand::rng().fill_bytes(&mut random_bytes);

        // Convert to hex string (64 characters)
        let random_hex = hex::encode(random_bytes);

        // Remove dashes from UUID for the API key format
        let uuid_no_dashes = api_key_id.to_string().replace("-", "");

        // Create the API key in the format: hot_<uuid_without_dashes>_<64_hex>
        let api_key = format!("hot_{}_{}", uuid_no_dashes, random_hex);

        // Hash only the random hex portion using SHA-256.
        // SHA-256 is appropriate here because the secret has 256 bits of entropy.
        let key_data_json =
            crate::auth::hash_secret_sha256(&random_hex).map_err(|_| ApiKeyError::HashingError)?;

        Ok((api_key, key_data_json))
    }

    /// Parse an API key to extract UUID and random hex parts
    pub fn parse_api_key(key: &str) -> Result<(Uuid, String), ApiKeyError> {
        // Expected format: hot_<uuid_without_dashes>_<64_hex>
        if !key.starts_with("hot_") {
            return Err(ApiKeyError::InvalidKey);
        }

        let parts: Vec<&str> = key.split('_').collect();
        if parts.len() != 3 {
            return Err(ApiKeyError::InvalidKey);
        }

        let uuid_no_dashes = parts[1];
        let random_hex = parts[2];

        // Validate UUID format (32 hex characters)
        if uuid_no_dashes.len() != 32 || !uuid_no_dashes.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ApiKeyError::InvalidKey);
        }

        // Validate random hex (64 hex characters)
        if random_hex.len() != 64 || !random_hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ApiKeyError::InvalidKey);
        }

        // Convert UUID back to standard format with dashes
        let uuid_with_dashes = format!(
            "{}-{}-{}-{}-{}",
            &uuid_no_dashes[0..8],
            &uuid_no_dashes[8..12],
            &uuid_no_dashes[12..16],
            &uuid_no_dashes[16..20],
            &uuid_no_dashes[20..32]
        );

        let uuid = Uuid::parse_str(&uuid_with_dashes).map_err(|_| ApiKeyError::InvalidKey)?;

        Ok((uuid, random_hex.to_string()))
    }

    /// Verify an API key against stored hash data
    pub fn verify_key(key: &str, key_data: &serde_json::Value) -> Result<bool, ApiKeyError> {
        // Parse the API key to extract the random hex portion
        let (_, random_hex) = match Self::parse_api_key(key) {
            Ok(result) => result,
            Err(ApiKeyError::InvalidKey) => {
                // Invalid key format should return false, not an error
                return Ok(false);
            }
            Err(e) => return Err(e), // Other errors should still be propagated
        };

        // Convert the key_data to a compact JSON string format that auth::verify_password expects
        let key_data_str =
            serde_json::to_string(key_data).map_err(|_| ApiKeyError::SerializationError)?;

        // Use the auth module's verification function on only the random hex portion
        crate::auth::verify_password(&random_hex, &key_data_str)
            .map_err(|_| ApiKeyError::HashingError)
    }

    /// Verify an API key and return the associated API key record if valid and active
    pub async fn verify_api_key(
        db: &crate::db::DatabasePool,
        api_key: &str,
    ) -> Result<Option<ApiKey>, ApiKeyError> {
        // Parse the API key once to extract both the api_key_id and random portion
        let (api_key_id, random_hex) = match Self::parse_api_key(api_key) {
            Ok(result) => result,
            Err(ApiKeyError::InvalidKey) => {
                // Invalid key format should return None, not an error
                return Ok(None);
            }
            Err(e) => return Err(e), // Other errors should still be propagated
        };

        // Look up the API key record directly by api_key_id
        let key_record = match Self::get_api_key(db, &api_key_id).await {
            Ok(key) => key,
            Err(ApiKeyError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };

        // Check if the key is active
        if !key_record.active {
            return Ok(None);
        }
        let state = Self::get_credential_state(db, &api_key_id).await?;
        if state.is_expired() || state.revoked_at.is_some() {
            return Ok(None);
        }

        // Verify the random portion directly against the stored hash data
        if Self::secret_matches(&random_hex, &key_record.key_data)? {
            return Ok(Some(key_record));
        }
        // A rotated key's previous secret works until its overlap ends.
        match (&state.previous_key_data, state.previous_key_expires_at) {
            (Some(previous), Some(until))
                if until > Utc::now() && Self::secret_matches(&random_hex, previous)? =>
            {
                Ok(Some(key_record))
            }
            _ => Ok(None),
        }
    }

    pub(crate) fn secret_matches(
        random_hex: &str,
        key_data: &serde_json::Value,
    ) -> Result<bool, ApiKeyError> {
        let key_data_str =
            serde_json::to_string(key_data).map_err(|_| ApiKeyError::SerializationError)?;
        crate::auth::verify_password(random_hex, &key_data_str)
            .map_err(|_| ApiKeyError::HashingError)
    }

    /// Expiry, rotation and revocation state. Kept out of `ApiKey` so existing queries and
    /// constructors do not change.
    pub async fn get_credential_state(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
    ) -> Result<ApiKeyCredentialState, ApiKeyError> {
        type Row = (
            Option<DateTime<Utc>>,
            Option<String>,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
        );
        let sql = "SELECT expires_at, CAST(previous_key_data AS TEXT), previous_key_expires_at, revoked_at FROM api_key WHERE api_key_id = $1";
        let row: Row = match db {
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query_as(sql).bind(api_key_id).fetch_one(pool).await
            }
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query_as(sql).bind(api_key_id).fetch_one(pool).await
            }
        }
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiKeyError::NotFound,
            other => ApiKeyError::Database(other),
        })?;
        Ok(ApiKeyCredentialState {
            expires_at: row.0,
            previous_key_data: row
                .1
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| ApiKeyError::SerializationError)?,
            previous_key_expires_at: row.2,
            revoked_at: row.3,
        })
    }

    /// Issue a new secret for the same key ID. The previous secret keeps
    /// working until `overlap` ends; lineage, grants and expiry are unchanged.
    ///
    /// A key keeps one previous secret, so a rotation during a running overlap
    /// would stop that secret before the time the last rotation promised. It
    /// fails with [`ApiKeyError::OverlapRunning`], unless `overlap` is zero:
    /// then the caller is ending the overlap, and every older secret stops.
    pub async fn rotate(
        db: &crate::db::DatabasePool,
        api_key_id: &Uuid,
        overlap: chrono::Duration,
        updated_by_user_id: &Uuid,
    ) -> Result<RotatedSecret, ApiKeyError> {
        let (token, hash) = Self::generate_api_key(api_key_id)?;
        let key_data: serde_json::Value =
            serde_json::from_str(&hash).map_err(|_| ApiKeyError::SerializationError)?;
        // Read before the update: once it succeeds, only the new secret works
        // for long, so nothing after it may fail.
        let key_expires_at = Self::get_credential_state(db, api_key_id).await?.expires_at;
        let now = Utc::now();
        let until = now + overlap;
        let ends_overlap = overlap.is_zero();
        // The overlap is checked by the update, so that of two rotations at
        // once only one can pass it.
        let result = match db {
            crate::db::DatabasePool::Sqlite(pool) => {
                sqlx::query("UPDATE api_key SET previous_key_data = key_data, previous_key_expires_at = ?, key_data = ?, updated_at = CURRENT_TIMESTAMP, updated_by_user_id = ? WHERE api_key_id = ? AND active = 1 AND (? OR previous_key_expires_at IS NULL OR previous_key_expires_at <= ?)")
                    .bind(until)
                    .bind(key_data.to_string())
                    .bind(updated_by_user_id)
                    .bind(api_key_id)
                    .bind(ends_overlap)
                    .bind(now)
                    .execute(pool)
                    .await?
                    .rows_affected()
            }
            crate::db::DatabasePool::Postgres(pool) => {
                sqlx::query("UPDATE api_key SET previous_key_data = key_data, previous_key_expires_at = $1, key_data = $2, updated_at = now(), updated_by_user_id = $3 WHERE api_key_id = $4 AND active AND ($5 OR previous_key_expires_at IS NULL OR previous_key_expires_at <= $6)")
                    .bind(until)
                    .bind(&key_data)
                    .bind(updated_by_user_id)
                    .bind(api_key_id)
                    .bind(ends_overlap)
                    .bind(now)
                    .execute(pool)
                    .await?
                    .rows_affected()
            }
        };
        if result == 0 {
            let state = Self::get_credential_state(db, api_key_id).await?;
            let active = Self::get_api_key(db, api_key_id).await?.active;
            return Err(state
                .previous_secret_expires_at()
                .filter(|_| active)
                .map_or(ApiKeyError::NotFound, ApiKeyError::OverlapRunning));
        }
        Ok(RotatedSecret {
            token,
            previous_secret_expires_at: key_expires_at.map_or(until, |at| at.min(until)),
        })
    }
}

/// A rotation's new secret, and when the secret it replaced stops working.
#[derive(Debug, Clone)]
pub struct RotatedSecret {
    pub token: String,
    pub previous_secret_expires_at: DateTime<Utc>,
}

/// When a rotated key's previous secret stops working, while it still does.
/// It can't outlive the key.
pub(crate) fn previous_secret_expiry(
    previous_key_expires_at: Option<DateTime<Utc>>,
    key_expires_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let until = previous_key_expires_at.filter(|until| *until > Utc::now())?;
    Some(key_expires_at.map_or(until, |at| at.min(until)))
}

/// Expiry, rotation and revocation state of an environment API key.
#[derive(Debug, Clone, Default)]
pub struct ApiKeyCredentialState {
    pub expires_at: Option<DateTime<Utc>>,
    pub previous_key_data: Option<serde_json::Value>,
    pub previous_key_expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl ApiKeyCredentialState {
    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= Utc::now())
    }

    /// When the previous secret stops working, during a rotation's overlap.
    pub fn previous_secret_expires_at(&self) -> Option<DateTime<Utc>> {
        previous_secret_expiry(self.previous_key_expires_at, self.expires_at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revoking_is_permanent_and_disabling_is_not() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let id = Uuid::now_v7();
        let (token, hash) = ApiKey::generate_api_key(&id).unwrap();
        ApiKey::insert_api_key(
            &db,
            &id,
            &data.env_id,
            "to revoke",
            &serde_json::from_str(&hash).unwrap(),
            &data.user_id,
            &serde_json::json!({"*:*": ["*"]}),
        )
        .await
        .unwrap();

        ApiKey::toggle_active(&db, &id, false, &data.user_id)
            .await
            .unwrap();
        assert!(ApiKey::verify_api_key(&db, &token).await.unwrap().is_none());
        ApiKey::toggle_active(&db, &id, true, &data.user_id)
            .await
            .unwrap();
        assert!(ApiKey::verify_api_key(&db, &token).await.unwrap().is_some());

        ApiKey::revoke(&db, &id, &data.user_id).await.unwrap();
        let revoked_at = ApiKey::get_credential_state(&db, &id)
            .await
            .unwrap()
            .revoked_at;
        assert!(revoked_at.is_some());
        assert!(ApiKey::verify_api_key(&db, &token).await.unwrap().is_none());
        assert!(matches!(
            ApiKey::toggle_active(&db, &id, true, &data.user_id).await,
            Err(ApiKeyError::Revoked)
        ));
        ApiKey::revoke(&db, &id, &data.user_id).await.unwrap();
        assert_eq!(
            ApiKey::get_credential_state(&db, &id)
                .await
                .unwrap()
                .revoked_at,
            revoked_at,
            "revoking again changes nothing"
        );
        assert!(matches!(
            ApiKey::toggle_active(&db, &Uuid::now_v7(), true, &data.user_id).await,
            Err(ApiKeyError::NotFound)
        ));
        assert!(matches!(
            ApiKey::revoke(&db, &Uuid::now_v7(), &data.user_id).await,
            Err(ApiKeyError::NotFound)
        ));

        // The database holds the line against any other writer.
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            return;
        };
        for sql in [
            "UPDATE api_key SET active = 1 WHERE api_key_id = ?",
            "UPDATE api_key SET revoked_at = NULL WHERE api_key_id = ?",
        ] {
            assert!(
                sqlx::query(sql).bind(id).execute(pool).await.is_err(),
                "{sql}"
            );
        }
    }

    #[tokio::test]
    async fn a_new_key_can_carry_an_expiry() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let id = Uuid::now_v7();
        let (token, hash) = ApiKey::generate_api_key(&id).unwrap();
        ApiKey::insert_expiring_api_key(
            &db,
            &id,
            &data.env_id,
            "short-lived",
            &serde_json::from_str(&hash).unwrap(),
            &data.user_id,
            &serde_json::json!({"*:*": ["*"]}),
            Some(Utc::now() - chrono::Duration::seconds(1)),
        )
        .await
        .unwrap();
        assert!(ApiKey::verify_api_key(&db, &token).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn default_environment_key_skips_org_key_issued_keys() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let crate::db::DatabasePool::Sqlite(pool) = &db else {
            return;
        };
        let issued = Uuid::now_v7();
        ApiKey::insert_api_key(
            &db,
            &issued,
            &data.env_id,
            "issued",
            &serde_json::json!({}),
            &data.user_id,
            &serde_json::json!({"*:*": ["*"]}),
        )
        .await
        .unwrap();
        // The issued key is the environment's newest.
        sqlx::query("UPDATE api_key SET created_at=datetime('now','+1 minute') WHERE api_key_id=?")
            .bind(issued)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO api_key_issuer(api_key_id,issuer_org_api_key_id) VALUES(?,?)")
            .bind(issued)
            .bind(Uuid::now_v7())
            .execute(pool)
            .await
            .unwrap();
        let chosen = ApiKey::get_active_api_key_by_env(&db, &data.env_id)
            .await
            .unwrap();
        assert!(chosen.is_none_or(|key| key.api_key_id != issued));
    }

    #[tokio::test]
    async fn a_rotation_during_an_overlap_is_refused_unless_it_ends_the_overlap() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let id = Uuid::now_v7();
        ApiKey::insert_api_key(
            &db,
            &id,
            &data.env_id,
            "rotated",
            &serde_json::json!({}),
            &data.user_id,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        let overlap = chrono::Duration::seconds(60);
        let first = ApiKey::rotate(&db, &id, overlap, &data.user_id)
            .await
            .unwrap();
        let state = ApiKey::get_credential_state(&db, &id).await.unwrap();
        assert_eq!(
            state.previous_secret_expires_at(),
            Some(first.previous_secret_expires_at)
        );

        let error = ApiKey::rotate(&db, &id, overlap, &data.user_id)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ApiKeyError::OverlapRunning(until)
                if until == first.previous_secret_expires_at),
            "{error:?}"
        );

        ApiKey::rotate(&db, &id, chrono::Duration::zero(), &data.user_id)
            .await
            .unwrap();
        let state = ApiKey::get_credential_state(&db, &id).await.unwrap();
        assert_eq!(state.previous_secret_expires_at(), None);
    }

    #[tokio::test]
    async fn environment_key_listing_has_no_default_cap() {
        let db = crate::db::test_db().await;
        let data = crate::db::insert_test_data(&db).await.unwrap();
        let before = ApiKey::count_api_keys_by_env(&db, &data.env_id)
            .await
            .unwrap();
        for n in 0..12 {
            ApiKey::insert_api_key(
                &db,
                &Uuid::now_v7(),
                &data.env_id,
                &format!("key {n}"),
                &serde_json::json!({}),
                &data.user_id,
                &serde_json::json!({}),
            )
            .await
            .unwrap();
        }
        let total = ApiKey::count_api_keys_by_env(&db, &data.env_id)
            .await
            .unwrap();
        assert_eq!(total, before + 12);
        let all = ApiKey::get_api_keys_by_env(&db, &data.env_id, None, None)
            .await
            .unwrap();
        assert_eq!(all.len() as i64, total);
        // Pages follow one stable order, even for keys created in the same instant.
        let mut paged = Vec::new();
        for offset in (0..total).step_by(5) {
            paged.extend(
                ApiKey::get_api_keys_by_env(&db, &data.env_id, Some(5), Some(offset))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|key| key.api_key_id),
            );
        }
        assert_eq!(
            paged,
            all.iter().map(|key| key.api_key_id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_api_key_generation() {
        let api_key_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let (full_key, hash_data_json) = ApiKey::generate_api_key(&api_key_id).unwrap();

        // Check format - should start with "hot_" and have correct structure
        assert!(full_key.starts_with("hot_"));

        // Should have 3 parts when split by '_'
        let parts: Vec<&str> = full_key.split('_').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "hot");

        // UUID part should be 32 hex characters (UUID without dashes)
        assert_eq!(parts[1].len(), 32);
        assert!(parts[1].chars().all(|c| c.is_ascii_hexdigit()));

        // Random part should be 64 hex characters
        assert_eq!(parts[2].len(), 64);
        assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()));

        // Verify we can parse the hash data as JSON
        let _hash_data: serde_json::Value = serde_json::from_str(&hash_data_json).unwrap();

        // Test that verification works
        assert!(ApiKey::verify_key(&full_key, &_hash_data).unwrap());

        // Test that wrong key fails verification
        assert!(!ApiKey::verify_key("hot_550e8400e29b41d4a716446655440000_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", &_hash_data).unwrap());
    }

    #[test]
    fn test_api_key_parsing() {
        let valid_key = "hot_550e8400e29b41d4a716446655440000_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let (uuid, random_hex) = ApiKey::parse_api_key(valid_key).unwrap();

        assert_eq!(
            uuid,
            Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap()
        );
        assert_eq!(
            random_hex,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );

        // Test invalid formats
        assert!(ApiKey::parse_api_key("invalid_key").is_err());
        assert!(ApiKey::parse_api_key("hot_invalid_uuid").is_err());
        assert!(ApiKey::parse_api_key("hot_550e8400e29b41d4a716446655440000_short").is_err());
        assert!(ApiKey::parse_api_key("hot_550e8400e29b41d4a716446655440000").is_err()); // Missing random part
    }

    #[test]
    fn test_api_key_verification() {
        let api_key_id = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let (api_key, hash_data_json) = ApiKey::generate_api_key(&api_key_id).unwrap();
        let hash_data: serde_json::Value = serde_json::from_str(&hash_data_json).unwrap();

        // Correct key should verify
        assert!(ApiKey::verify_key(&api_key, &hash_data).unwrap());

        // Wrong key should not verify (different random hex)
        assert!(!ApiKey::verify_key("hot_550e8400e29b41d4a716446655440000_1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef", &hash_data).unwrap());

        // Empty key should not verify
        assert!(!ApiKey::verify_key("", &hash_data).unwrap());

        // Invalid format should not verify
        assert!(!ApiKey::verify_key("invalid-key", &hash_data).unwrap());
    }
}
