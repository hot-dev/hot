use crate::mcp_auth::McpAuth;
use serde_json::Value as JsonValue;
use sqlx::{FromRow, Pool, Sqlite};
use thiserror::Error;
use uuid::Uuid;

fn auth_setting(meta: Option<&JsonValue>) -> Option<&JsonValue> {
    meta?.get("mcp")?.get("auth")
}

/// A setting that cannot be read is `Required`, so a mistake never opens a tool.
fn auth_from_meta(meta: Option<&JsonValue>) -> McpAuth {
    McpAuth::parse(auth_setting(meta)).unwrap_or(McpAuth::Required)
}

/// The setting to store for a compiled tool. `mode` is what the compiler made
/// of it and wins. For `oauth` that is only the name; the tool's meta has the
/// details.
fn compiled_auth(mode: Option<&str>, meta: Option<&JsonValue>) -> McpAuth {
    match mode {
        None => auth_from_meta(meta),
        Some("none") => McpAuth::None,
        Some("hot") => McpAuth::Hot,
        Some("oauth") => match auth_from_meta(meta) {
            McpAuth::OAuth(oauth) => McpAuth::OAuth(oauth),
            _ => McpAuth::Required,
        },
        Some(_) => McpAuth::Required,
    }
}

fn with_auth(meta: Option<JsonValue>, auth: &McpAuth) -> Option<JsonValue> {
    if meta.is_none() && *auth == McpAuth::Required {
        return None;
    }

    let mut meta_obj = match meta {
        Some(JsonValue::Object(obj)) => obj,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };

    let mut mcp_obj = meta_obj
        .remove("mcp")
        .and_then(|mcp| match mcp {
            JsonValue::Object(obj) => Some(obj),
            _ => None,
        })
        .unwrap_or_default();

    mcp_obj.insert("auth".to_string(), auth.to_json());
    meta_obj.insert("mcp".to_string(), JsonValue::Object(mcp_obj));

    Some(JsonValue::Object(meta_obj))
}

/// Key under a stored tool's `meta.mcp` listing its parameter names in
/// declaration order.
pub const MCP_PARAM_ORDER_KEY: &str = "param-order";

/// The parameter names of a compiled input schema, in `properties` order: a
/// `Val` map keeps insertion order, which is the function's parameter order
/// (or the order an explicit `input-schema` lists them).
fn input_schema_param_order(input_schema: Option<&crate::val::Val>) -> Vec<String> {
    use crate::val::Val;
    let Some(Val::Map(schema)) = input_schema else {
        return Vec::new();
    };
    let Some(Val::Map(properties)) = schema.get(&Val::from("properties")) else {
        return Vec::new();
    };
    properties
        .keys()
        .filter_map(|key| match key {
            Val::Str(name) => Some((**name).to_owned()),
            _ => None,
        })
        .collect()
}

/// Record `params` under `meta.mcp`. PostgreSQL stores the input schema as
/// `jsonb`, which reorders object keys (shorter first, then bytewise), so
/// `properties` cannot tell an MCP call which position each named argument
/// takes; a `jsonb` array keeps its order.
fn with_param_order(meta: Option<JsonValue>, params: Vec<String>) -> Option<JsonValue> {
    if params.is_empty() {
        return meta;
    }
    let mut meta_obj = match meta {
        Some(JsonValue::Object(obj)) => obj,
        Some(other) => return Some(other),
        None => serde_json::Map::new(),
    };
    let mcp = meta_obj
        .entry("mcp")
        .or_insert_with(|| JsonValue::Object(serde_json::Map::new()));
    if let JsonValue::Object(mcp) = mcp {
        mcp.insert(
            MCP_PARAM_ORDER_KEY.to_string(),
            JsonValue::Array(params.into_iter().map(JsonValue::String).collect()),
        );
    }
    Some(JsonValue::Object(meta_obj))
}

/// The parameter order recorded in a stored tool's meta (see
/// `with_param_order`); `None` for tools stored before it was recorded.
pub fn param_order_from_meta(meta: Option<&JsonValue>) -> Option<Vec<String>> {
    let names = meta?.get("mcp")?.get(MCP_PARAM_ORDER_KEY)?.as_array()?;
    names
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

#[derive(Error, Debug)]
pub enum McpToolError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("MCP tool not found")]
    NotFound,
    #[error("Serialization error: {0}")]
    SerializationError(String),
}

#[derive(Debug, Clone, FromRow)]
pub struct McpTool {
    pub mcp_tool_id: Uuid,
    pub build_id: Uuid,
    pub service: String,
    pub ns: String,
    pub var: String,
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<JsonValue>,
    pub output_schema: Option<JsonValue>,
    pub title: Option<String>,
    pub icons: Option<JsonValue>,
    pub annotations: Option<JsonValue>,
    pub meta: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
}

/// When a call becomes a task, for a client that supports MCP tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTaskMode {
    Never,
    /// Once it takes this long.
    After(std::time::Duration),
    /// At once. Other clients cannot call the tool.
    Required,
}

impl McpTaskMode {
    const DEFAULT: Self = Self::After(std::time::Duration::from_secs(10));

    /// The `task` setting in a tool's `mcp` meta: `true` (at once), `false`,
    /// `"required"`, or a number of seconds.
    pub fn parse(setting: Option<&JsonValue>) -> Option<Self> {
        Some(match setting {
            None | Some(JsonValue::Null) => Self::DEFAULT,
            Some(JsonValue::Bool(true)) => Self::After(std::time::Duration::ZERO),
            Some(JsonValue::Bool(false)) => Self::Never,
            Some(JsonValue::String(text)) if text == "required" => Self::Required,
            Some(JsonValue::Number(seconds)) => {
                Self::After(std::time::Duration::try_from_secs_f64(seconds.as_f64()?).ok()?)
            }
            Some(_) => return None,
        })
    }

    pub fn wait(self) -> Option<std::time::Duration> {
        match self {
            Self::Never => None,
            Self::After(wait) => Some(wait),
            Self::Required => Some(std::time::Duration::ZERO),
        }
    }
}

impl McpTool {
    /// When a call of this tool becomes a task.
    pub fn task_mode(&self) -> McpTaskMode {
        let setting = self
            .meta
            .as_ref()
            .and_then(|meta| meta.get("mcp")?.get("task"));
        McpTaskMode::parse(setting).unwrap_or(McpTaskMode::DEFAULT)
    }

    /// Who may call this tool. Only exact `none` is public. Missing, malformed,
    /// or unknown values fail closed as `Required`.
    pub fn auth(&self) -> McpAuth {
        auth_from_meta(self.meta.as_ref())
    }

    /// Returns true if this tool allows unauthenticated access.
    pub fn is_public(&self) -> bool {
        self.auth().is_public()
    }

    /// The tool's parameter names in declaration order, when recorded.
    pub fn param_order(&self) -> Option<Vec<String>> {
        param_order_from_meta(self.meta.as_ref())
    }

    /// Extract user-declared secret header names from top-level `meta.secret-headers`.
    pub fn secret_headers(&self) -> Vec<String> {
        self.meta
            .as_ref()
            .and_then(|m| m.get("secret-headers"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// McpTool with project information for display purposes
#[derive(Debug, FromRow)]
pub struct McpToolWithProject {
    pub mcp_tool_id: Uuid,
    pub build_id: Uuid,
    pub service: String,
    pub ns: String,
    pub var: String,
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<JsonValue>,
    pub output_schema: Option<JsonValue>,
    pub title: Option<String>,
    pub icons: Option<JsonValue>,
    pub annotations: Option<JsonValue>,
    pub meta: Option<JsonValue>,
    pub file: Option<String>,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub position: Option<i32>,
    pub project_id: Uuid,
    pub project_name: String,
}

impl McpToolWithProject {
    /// Who may call this tool, as `McpTool::auth`.
    pub fn auth(&self) -> McpAuth {
        auth_from_meta(self.meta.as_ref())
    }
}

/// Summary of an MCP service for list display
#[derive(Debug, Clone)]
pub struct McpServiceSummary {
    pub service: String,
    pub tool_count: i64,
    pub projects: Vec<String>,
}

impl McpTool {
    /// Get MCP tool by ID
    pub async fn get_mcp_tool(
        db: &crate::db::DatabasePool,
        mcp_tool_id: &Uuid,
    ) -> Result<McpTool, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_mcp_tool_postgres(pg_pool, mcp_tool_id).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_mcp_tool_sqlite(sqlite_pool, mcp_tool_id).await
            }
        }
    }

    async fn get_mcp_tool_sqlite(
        db: &Pool<Sqlite>,
        mcp_tool_id: &Uuid,
    ) -> Result<McpTool, McpToolError> {
        let tool = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description, 
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE mcp_tool_id = ?"#,
        )
        .bind(mcp_tool_id)
        .fetch_one(db)
        .await?;
        Ok(tool)
    }

    async fn get_mcp_tool_postgres(
        db: &crate::db::ScopedPgPool,
        mcp_tool_id: &Uuid,
    ) -> Result<McpTool, McpToolError> {
        let tool = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description,
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE mcp_tool_id = $1"#,
        )
        .bind(mcp_tool_id)
        .fetch_one(db)
        .await?;
        Ok(tool)
    }

    /// Get MCP tools by build ID
    pub async fn get_mcp_tools_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_mcp_tools_by_build_postgres(pg_pool, build_id, limit, offset).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_mcp_tools_by_build_sqlite(sqlite_pool, build_id, limit, offset).await
            }
        }
    }

    async fn get_mcp_tools_by_build_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        let tools = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description,
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE build_id = ? 
               ORDER BY service, name LIMIT ? OFFSET ?"#,
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    async fn get_mcp_tools_by_build_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        let tools = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description,
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE build_id = $1 
               ORDER BY service, name LIMIT $2 OFFSET $3"#,
        )
        .bind(build_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    /// Get MCP tools by build ID and service
    pub async fn get_mcp_tools_by_build_and_service(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        service: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_mcp_tools_by_build_and_service_postgres(
                    pg_pool, build_id, service, limit, offset,
                )
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_mcp_tools_by_build_and_service_sqlite(
                    sqlite_pool,
                    build_id,
                    service,
                    limit,
                    offset,
                )
                .await
            }
        }
    }

    async fn get_mcp_tools_by_build_and_service_sqlite(
        db: &Pool<Sqlite>,
        build_id: &Uuid,
        service: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        let tools = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description,
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE build_id = ? AND service = ?
               ORDER BY name LIMIT ? OFFSET ?"#,
        )
        .bind(build_id)
        .bind(service)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    async fn get_mcp_tools_by_build_and_service_postgres(
        db: &crate::db::ScopedPgPool,
        build_id: &Uuid,
        service: &str,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        let tools = sqlx::query_as::<_, McpTool>(
            r#"SELECT mcp_tool_id, build_id, service, ns, var, name, description,
                      input_schema, output_schema, title, icons, annotations, meta,
                      file, line, "column", position 
               FROM mcp_tool WHERE build_id = $1 AND service = $2
               ORDER BY name LIMIT $3 OFFSET $4"#,
        )
        .bind(build_id)
        .bind(service)
        .bind(limit)
        .bind(offset)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    /// Get MCP tools by environment ID and service
    /// This queries across ALL deployed builds in the environment
    /// Used for MCP tools/list endpoint
    pub async fn get_mcp_tools_by_env_and_service(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        service: &str,
    ) -> Result<Vec<McpTool>, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_mcp_tools_by_env_and_service_postgres(pg_pool, env_id, service).await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_mcp_tools_by_env_and_service_sqlite(sqlite_pool, env_id, service).await
            }
        }
    }

    async fn get_mcp_tools_by_env_and_service_sqlite(
        db: &Pool<Sqlite>,
        env_id: &Uuid,
        service: &str,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let tools = sqlx::query_as::<_, McpTool>(
            r#"
            SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name, 
                   mt.description, mt.input_schema, mt.output_schema, mt.title,
                   mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position
            FROM mcp_tool mt
            INNER JOIN build b ON mt.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = ?
              AND p.active = 1
              AND b.deployed = 1
              AND b.runtime_status = 'ready'
              AND mt.service = ?
            ORDER BY mt.name
            "#,
        )
        .bind(env_id)
        .bind(service)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    async fn get_mcp_tools_by_env_and_service_postgres(
        db: &crate::db::ScopedPgPool,
        env_id: &Uuid,
        service: &str,
    ) -> Result<Vec<McpTool>, McpToolError> {
        let tools = sqlx::query_as::<_, McpTool>(
            r#"
            SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name,
                   mt.description, mt.input_schema, mt.output_schema, mt.title,
                   mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position
            FROM mcp_tool mt
            INNER JOIN build b ON mt.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = $1
              AND p.active = true
              AND b.deployed = true
              AND b.runtime_status = 'ready'
              AND mt.service = $2
            ORDER BY mt.name
            "#,
        )
        .bind(env_id)
        .bind(service)
        .fetch_all(db)
        .await?;
        Ok(tools)
    }

    /// Get MCP tool by environment, service, and tool name
    /// Used for MCP tools/call validation
    pub async fn get_mcp_tool_by_env_service_and_name(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        service: &str,
        name: &str,
    ) -> Result<McpTool, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::get_mcp_tool_by_env_service_and_name_postgres(pg_pool, env_id, service, name)
                    .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::get_mcp_tool_by_env_service_and_name_sqlite(
                    sqlite_pool,
                    env_id,
                    service,
                    name,
                )
                .await
            }
        }
    }

    async fn get_mcp_tool_by_env_service_and_name_sqlite(
        db: &Pool<Sqlite>,
        env_id: &Uuid,
        service: &str,
        name: &str,
    ) -> Result<McpTool, McpToolError> {
        let tool = sqlx::query_as::<_, McpTool>(
            r#"
            SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name,
                   mt.description, mt.input_schema, mt.output_schema, mt.title,
                   mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position
            FROM mcp_tool mt
            INNER JOIN build b ON mt.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = ?
              AND p.active = 1
              AND b.deployed = 1
              AND b.runtime_status = 'ready'
              AND mt.service = ?
              AND mt.name = ?
            LIMIT 1
            "#,
        )
        .bind(env_id)
        .bind(service)
        .bind(name)
        .fetch_optional(db)
        .await?
        .ok_or(McpToolError::NotFound)?;
        Ok(tool)
    }

    async fn get_mcp_tool_by_env_service_and_name_postgres(
        db: &crate::db::ScopedPgPool,
        env_id: &Uuid,
        service: &str,
        name: &str,
    ) -> Result<McpTool, McpToolError> {
        let tool = sqlx::query_as::<_, McpTool>(
            r#"
            SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name,
                   mt.description, mt.input_schema, mt.output_schema, mt.title,
                   mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position
            FROM mcp_tool mt
            INNER JOIN build b ON mt.build_id = b.build_id
            INNER JOIN project p ON b.project_id = p.project_id
            WHERE p.env_id = $1
              AND p.active = true
              AND b.deployed = true
              AND b.runtime_status = 'ready'
              AND mt.service = $2
              AND mt.name = $3
            LIMIT 1
            "#,
        )
        .bind(env_id)
        .bind(service)
        .bind(name)
        .fetch_optional(db)
        .await?
        .ok_or(McpToolError::NotFound)?;
        Ok(tool)
    }

    /// Insert a new MCP tool
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_mcp_tool(
        db: &crate::db::DatabasePool,
        mcp_tool_id: &Uuid,
        build_id: &Uuid,
        service: &str,
        ns: &str,
        var: &str,
        name: &str,
        description: Option<&str>,
        input_schema: Option<&JsonValue>,
        output_schema: Option<&JsonValue>,
        title: Option<&str>,
        icons: Option<&JsonValue>,
        annotations: Option<&JsonValue>,
        meta: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                Self::insert_mcp_tool_postgres(
                    pg_pool,
                    mcp_tool_id,
                    build_id,
                    service,
                    ns,
                    var,
                    name,
                    description,
                    input_schema,
                    output_schema,
                    title,
                    icons,
                    annotations,
                    meta,
                    file,
                    line,
                    column,
                    position,
                )
                .await
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                Self::insert_mcp_tool_sqlite(
                    sqlite_pool,
                    mcp_tool_id,
                    build_id,
                    service,
                    ns,
                    var,
                    name,
                    description,
                    input_schema,
                    output_schema,
                    title,
                    icons,
                    annotations,
                    meta,
                    file,
                    line,
                    column,
                    position,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_mcp_tool_sqlite(
        db: &Pool<Sqlite>,
        mcp_tool_id: &Uuid,
        build_id: &Uuid,
        service: &str,
        ns: &str,
        var: &str,
        name: &str,
        description: Option<&str>,
        input_schema: Option<&JsonValue>,
        output_schema: Option<&JsonValue>,
        title: Option<&str>,
        icons: Option<&JsonValue>,
        annotations: Option<&JsonValue>,
        meta: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), McpToolError> {
        let input_schema_json = input_schema
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| McpToolError::SerializationError(e.to_string()))?;
        let output_schema_json = output_schema
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| McpToolError::SerializationError(e.to_string()))?;
        let icons_json = icons
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| McpToolError::SerializationError(e.to_string()))?;
        let annotations_json = annotations
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| McpToolError::SerializationError(e.to_string()))?;
        let meta_json = meta
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| McpToolError::SerializationError(e.to_string()))?;

        sqlx::query(
            r#"INSERT OR IGNORE INTO mcp_tool 
               (mcp_tool_id, build_id, service, ns, var, name, description, 
                input_schema, output_schema, title, icons, annotations, meta,
                file, line, "column", position) 
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(mcp_tool_id)
        .bind(build_id)
        .bind(service)
        .bind(ns)
        .bind(var)
        .bind(name)
        .bind(description)
        .bind(input_schema_json)
        .bind(output_schema_json)
        .bind(title)
        .bind(icons_json)
        .bind(annotations_json)
        .bind(meta_json)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_mcp_tool_postgres(
        db: &crate::db::ScopedPgPool,
        mcp_tool_id: &Uuid,
        build_id: &Uuid,
        service: &str,
        ns: &str,
        var: &str,
        name: &str,
        description: Option<&str>,
        input_schema: Option<&JsonValue>,
        output_schema: Option<&JsonValue>,
        title: Option<&str>,
        icons: Option<&JsonValue>,
        annotations: Option<&JsonValue>,
        meta: Option<&JsonValue>,
        file: Option<&str>,
        line: Option<i32>,
        column: Option<i32>,
        position: Option<i32>,
    ) -> Result<(), McpToolError> {
        sqlx::query(
            r#"INSERT INTO mcp_tool 
               (mcp_tool_id, build_id, service, ns, var, name, description,
                input_schema, output_schema, title, icons, annotations, meta,
                file, line, "column", position)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
               ON CONFLICT (build_id, service, name) DO NOTHING"#,
        )
        .bind(mcp_tool_id)
        .bind(build_id)
        .bind(service)
        .bind(ns)
        .bind(var)
        .bind(name)
        .bind(description)
        .bind(input_schema)
        .bind(output_schema)
        .bind(title)
        .bind(icons)
        .bind(annotations)
        .bind(meta)
        .bind(file)
        .bind(line)
        .bind(column)
        .bind(position)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Delete MCP tools by build ID
    pub async fn delete_mcp_tools_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<u64, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let result = sqlx::query("DELETE FROM mcp_tool WHERE build_id = $1")
                    .bind(build_id)
                    .execute(pg_pool)
                    .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deleted {} MCP tool(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                Ok(result.rows_affected())
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let result = sqlx::query("DELETE FROM mcp_tool WHERE build_id = ?")
                    .bind(build_id)
                    .execute(sqlite_pool)
                    .await?;
                if result.rows_affected() > 0 {
                    tracing::debug!(
                        "Deleted {} MCP tool(s) for build {}",
                        result.rows_affected(),
                        build_id
                    );
                }
                Ok(result.rows_affected())
            }
        }
    }

    /// Get MCP tools for deployed builds in a specific environment
    pub async fn get_mcp_tools_by_env_deployed(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<Vec<McpToolWithProject>, McpToolError> {
        let limit = limit.unwrap_or(100);
        let offset = offset.unwrap_or(0);

        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let tools = sqlx::query_as::<_, McpToolWithProject>(
                    r#"SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name,
                              mt.description, mt.input_schema, mt.output_schema, mt.title,
                              mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position,
                              p.project_id, p.name as project_name
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE b.deployed = true AND b.runtime_status = 'ready' AND b.active = true AND p.env_id = $1
                       ORDER BY mt.service, mt.name
                       LIMIT $2 OFFSET $3"#
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(pg_pool)
                .await?;
                Ok(tools)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let tools = sqlx::query_as::<_, McpToolWithProject>(
                    r#"SELECT mt.mcp_tool_id, mt.build_id, mt.service, mt.ns, mt.var, mt.name,
                              mt.description, mt.input_schema, mt.output_schema, mt.title,
                              mt.icons, mt.annotations, mt.meta, mt.file, mt.line, mt."column", mt.position,
                              p.project_id, p.name as project_name
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE b.deployed = 1 AND b.runtime_status = 'ready' AND b.active = 1 AND p.env_id = ?
                       ORDER BY mt.service, mt.name
                       LIMIT ? OFFSET ?"#
                )
                .bind(env_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(tools)
            }
        }
    }

    /// Get count of MCP tools by build ID
    pub async fn get_count_by_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
    ) -> Result<i64, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM mcp_tool WHERE build_id = $1",
                )
                .bind(build_id)
                .fetch_one(pg_pool)
                .await?;
                Ok(count)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let count = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM mcp_tool WHERE build_id = ?",
                )
                .bind(build_id)
                .fetch_one(sqlite_pool)
                .await?;
                Ok(count)
            }
        }
    }

    /// Get list of distinct services in an environment
    pub async fn get_services_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<Vec<String>, McpToolError> {
        match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                let services = sqlx::query_scalar::<_, String>(
                    r#"SELECT DISTINCT mt.service
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = $1 AND p.active = true AND b.deployed = true AND b.runtime_status = 'ready'
                       ORDER BY mt.service"#,
                )
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?;
                Ok(services)
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                let services = sqlx::query_scalar::<_, String>(
                    r#"SELECT DISTINCT mt.service
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = ? AND p.active = 1 AND b.deployed = 1 AND b.runtime_status = 'ready'
                       ORDER BY mt.service"#,
                )
                .bind(env_id)
                .fetch_all(sqlite_pool)
                .await?;
                Ok(services)
            }
        }
    }

    /// Get service summaries (name, tool count, contributing projects) for an environment
    pub async fn get_service_summaries_by_env(
        db: &crate::db::DatabasePool,
        env_id: &Uuid,
    ) -> Result<Vec<McpServiceSummary>, McpToolError> {
        // We query service + project pairs with tool counts, then aggregate in Rust
        // to build the Vec<String> of project names per service.
        #[derive(FromRow)]
        struct ServiceProjectRow {
            service: String,
            project_name: String,
            tool_count: i64,
        }

        let rows: Vec<ServiceProjectRow> = match db {
            crate::db::DatabasePool::Postgres(pg_pool) => {
                sqlx::query_as::<_, ServiceProjectRow>(
                    r#"SELECT mt.service, p.name as project_name, COUNT(*) as tool_count
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = $1 AND p.active = true AND b.deployed = true AND b.runtime_status = 'ready'
                       GROUP BY mt.service, p.name
                       ORDER BY mt.service, p.name"#,
                )
                .bind(env_id)
                .fetch_all(pg_pool)
                .await?
            }
            crate::db::DatabasePool::Sqlite(sqlite_pool) => {
                sqlx::query_as::<_, ServiceProjectRow>(
                    r#"SELECT mt.service, p.name as project_name, COUNT(*) as tool_count
                       FROM mcp_tool mt
                       JOIN build b ON mt.build_id = b.build_id
                       JOIN project p ON b.project_id = p.project_id
                       WHERE p.env_id = ? AND p.active = 1 AND b.deployed = 1 AND b.runtime_status = 'ready'
                       GROUP BY mt.service, p.name
                       ORDER BY mt.service, p.name"#,
                )
                .bind(env_id)
                .fetch_all(sqlite_pool)
                .await?
            }
        };

        // Aggregate rows by service
        let mut summaries: Vec<McpServiceSummary> = Vec::new();
        for row in rows {
            if let Some(last) = summaries.last_mut()
                && last.service == row.service
            {
                last.tool_count += row.tool_count;
                last.projects.push(row.project_name);
                continue;
            }
            summaries.push(McpServiceSummary {
                service: row.service,
                tool_count: row.tool_count,
                projects: vec![row.project_name],
            });
        }

        Ok(summaries)
    }

    /// Insert a single MCP tool from a Val map, resolving meta references.
    /// Used by both the local batch path and the remote manifest path.
    pub async fn insert_mcp_tool_from_val(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        service: &str,
        tool_val: &crate::val::Val,
    ) -> Result<(), McpToolError> {
        use crate::val::Val;

        let tool_map = match tool_val {
            Val::Map(map) => map,
            _ => {
                return Err(McpToolError::SerializationError(
                    "MCP tool is not a map".to_string(),
                ));
            }
        };

        let fn_name = tool_map
            .get(&Val::from("fn"))
            .and_then(|v| match v {
                Val::Str(s) => Some((**s).to_owned()),
                _ => None,
            })
            .unwrap_or_default();

        let (ns, var) = fn_name
            .rsplit_once('/')
            .map(|(ns, var)| (ns.to_string(), var.to_string()))
            .unwrap_or_default();

        let name = tool_map
            .get(&Val::from("name"))
            .and_then(|v| match v {
                Val::Str(s) => Some((**s).to_owned()),
                _ => None,
            })
            .unwrap_or_else(|| var.clone());

        let description = tool_map
            .get(&Val::from("description"))
            .and_then(|v| match v {
                Val::Str(s) => Some((**s).to_owned()),
                _ => None,
            });

        let input_schema = tool_map
            .get(&Val::from("input_schema"))
            .and_then(|v| serde_json::to_value(v).ok());

        let output_schema = tool_map
            .get(&Val::from("output_schema"))
            .and_then(|v| serde_json::to_value(v).ok());

        let title = tool_map.get(&Val::from("title")).and_then(|v| match v {
            Val::Str(s) => Some((**s).to_owned()),
            _ => None,
        });

        let icons = tool_map
            .get(&Val::from("icons"))
            .and_then(|v| serde_json::to_value(v).ok());

        let annotations = tool_map
            .get(&Val::from("annotations"))
            .and_then(|v| serde_json::to_value(v).ok());

        let raw_meta = tool_map
            .get(&Val::from("meta"))
            .map(crate::db::resolve_meta_val)
            .and_then(|v| serde_json::to_value(&v).ok());

        let top_level_auth_mode = tool_map.get(&Val::from("auth_mode")).and_then(|v| match v {
            Val::Str(s) => Some(s.as_ref()),
            _ => None,
        });
        let auth = compiled_auth(top_level_auth_mode, raw_meta.as_ref());
        let meta = with_auth(raw_meta, &auth);
        let meta = with_param_order(
            meta,
            input_schema_param_order(tool_map.get(&Val::from("input_schema"))),
        );

        let file = tool_map.get(&Val::from("file")).and_then(|v| match v {
            Val::Str(s) => Some((**s).to_owned()),
            Val::Null => None,
            _ => None,
        });

        let line = tool_map.get(&Val::from("line")).and_then(|v| match v {
            Val::Int(i) => Some(*i as i32),
            Val::Null => None,
            _ => None,
        });

        let column = tool_map.get(&Val::from("column")).and_then(|v| match v {
            Val::Int(i) => Some(*i as i32),
            Val::Null => None,
            _ => None,
        });

        let position = tool_map.get(&Val::from("position")).and_then(|v| match v {
            Val::Int(i) => Some(*i as i32),
            Val::Null => None,
            _ => None,
        });

        let mcp_tool_id = Uuid::now_v7();
        Self::insert_mcp_tool(
            db,
            &mcp_tool_id,
            build_id,
            service,
            &ns,
            &var,
            &name,
            description.as_deref(),
            input_schema.as_ref(),
            output_schema.as_ref(),
            title.as_deref(),
            icons.as_ref(),
            annotations.as_ref(),
            meta.as_ref(),
            file.as_deref(),
            line,
            column,
            position,
        )
        .await
    }

    /// Insert multiple MCP tools for a build from compiler output
    pub async fn insert_mcp_tools_for_build(
        db: &crate::db::DatabasePool,
        build_id: &Uuid,
        mcp_tools: &crate::lang::compiler::McpTools,
    ) -> Result<(), McpToolError> {
        for (service, tools) in mcp_tools {
            for tool in tools {
                Self::insert_mcp_tool_from_val(db, build_id, service, &tool.mcp_tool).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_with_meta(meta: Option<JsonValue>) -> McpTool {
        McpTool {
            mcp_tool_id: Uuid::now_v7(),
            build_id: Uuid::now_v7(),
            service: "svc".to_string(),
            ns: "::test".to_string(),
            var: "tool".to_string(),
            name: "tool".to_string(),
            description: None,
            input_schema: None,
            output_schema: None,
            title: None,
            icons: None,
            annotations: None,
            meta,
            file: None,
            line: None,
            column: None,
            position: None,
        }
    }

    #[test]
    fn param_order_is_recorded_from_the_compiled_schema() {
        let schema = crate::val!({
            "type": "object",
            "properties": {"name": {"type": "string"}, "mood": {"type": "string"}},
        });
        let params = input_schema_param_order(Some(&schema));
        assert_eq!(params, ["name", "mood"]);

        let meta = with_param_order(
            Some(serde_json::json!({"mcp": {"service": "s", "auth": "required"}})),
            params.clone(),
        );
        let tool = tool_with_meta(meta.clone());
        assert_eq!(tool.param_order(), Some(params.clone()));
        assert_eq!(meta.unwrap()["mcp"]["service"], "s");
        assert_eq!(
            param_order_from_meta(with_param_order(None, params.clone()).as_ref()),
            Some(params)
        );

        // Nothing to record, or nowhere to record it.
        assert_eq!(with_param_order(None, Vec::new()), None);
        assert_eq!(
            with_param_order(Some(serde_json::json!("x")), vec!["a".to_string()]),
            Some(serde_json::json!("x"))
        );
        assert_eq!(tool_with_meta(None).param_order(), None);
    }

    #[test]
    fn only_exact_none_is_public() {
        let auth = |value: serde_json::Value| {
            tool_with_meta(Some(serde_json::json!({"mcp": {"auth": value}}))).auth()
        };
        assert_eq!(auth(serde_json::json!("none")), McpAuth::None);
        for value in [
            serde_json::json!("required"),
            serde_json::json!("optional"),
            serde_json::json!("Required"),
            serde_json::json!(""),
            serde_json::json!({"issuer": "http://auth.example.com"}),
        ] {
            assert_eq!(auth(value), McpAuth::Required);
        }
        let missing = tool_with_meta(None);
        assert_eq!(missing.auth(), McpAuth::Required);
        assert!(!missing.is_public());
    }

    #[test]
    fn stored_auth_is_what_the_compiler_accepted() {
        let store = |mode: Option<&str>, setting: serde_json::Value| {
            let meta = Some(serde_json::json!({"mcp": {"auth": setting}, "other": true}));
            let auth = compiled_auth(mode, meta.as_ref());
            let meta = with_auth(meta, &auth).unwrap();
            assert_eq!(meta["other"], true);
            meta["mcp"]["auth"].clone()
        };
        assert_eq!(store(Some("required"), "optional".into()), "required");
        assert_eq!(store(None, "none".into()), "none");
        assert_eq!(store(Some("hot"), "hot".into()), "hot");
        let oauth = serde_json::json!({"issuer": "https://auth.example.com/", "scopes": ["a"]});
        assert_eq!(store(Some("oauth"), oauth.clone()), oauth);
        // Compiled by a version that did not know the form.
        assert_eq!(store(Some("required"), oauth), "required");
        assert_eq!(store(Some("oauth"), "none".into()), "required");
    }
}
