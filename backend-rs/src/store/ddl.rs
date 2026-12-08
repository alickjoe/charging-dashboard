//! Verbatim copy of DDL from app/sqlite_store.py.

pub const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS db_connections (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT NOT NULL UNIQUE,
    label         TEXT NOT NULL,
    host          TEXT NOT NULL,
    port          INTEGER NOT NULL DEFAULT 5432,
    database      TEXT NOT NULL,
    username      TEXT NOT NULL,
    password      TEXT NOT NULL,
    ssl_mode      TEXT NOT NULL DEFAULT 'prefer',
    pool_min      INTEGER NOT NULL DEFAULT 2,
    pool_max      INTEGER NOT NULL DEFAULT 10,
    pool_idle     INTEGER NOT NULL DEFAULT 300,
    query_timeout INTEGER NOT NULL DEFAULT 30,
    tunnel_mode            INTEGER NOT NULL DEFAULT 0,
    tunnel_path            TEXT NOT NULL DEFAULT '/pgwss',
    tunnel_port            INTEGER NOT NULL DEFAULT 443,
    tunnel_auth_user       TEXT,
    tunnel_auth_password   TEXT,
    created_at    TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at    TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS llm_configs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL UNIQUE,
    api_base    TEXT NOT NULL,
    api_key     TEXT NOT NULL,
    model       TEXT NOT NULL DEFAULT 'gpt-4o',
    temperature REAL NOT NULL DEFAULT 0.1,
    max_tokens  INTEGER NOT NULL DEFAULT 4096,
    is_default  INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS business_annotations (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    connection_name TEXT NOT NULL,
    table_name      TEXT NOT NULL,
    column_name     TEXT,
    annotation      TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_business_annotations_unique
ON business_annotations(connection_name, table_name, COALESCE(column_name, ''));

CREATE TABLE IF NOT EXISTS conversations (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    title           TEXT NOT NULL DEFAULT '',
    connection_name TEXT NOT NULL,
    llm_config_id   INTEGER NOT NULL,
    connection_schemas TEXT NOT NULL DEFAULT '[]',
    skill_ids       TEXT NOT NULL DEFAULT '[]',
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS conversation_messages (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    role            TEXT NOT NULL CHECK(role IN ('user', 'assistant')),
    question        TEXT NOT NULL DEFAULT '',
    answer_blocks   TEXT NOT NULL DEFAULT '[]',
    llm_time_ms     REAL,
    raw_messages    TEXT NOT NULL DEFAULT '[]',
    skill_ids       TEXT NOT NULL DEFAULT '[]',
    created_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS saved_queries (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    connection_name TEXT NOT NULL,
    name            TEXT NOT NULL,
    sql_text        TEXT NOT NULL,
    created_at      TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at      TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_saved_queries_unique
ON saved_queries(connection_name, name);

CREATE TABLE IF NOT EXISTS skills (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    name                TEXT NOT NULL UNIQUE,
    description         TEXT NOT NULL DEFAULT '',
    system_prompt       TEXT NOT NULL DEFAULT '',
    user_prompt_template TEXT NOT NULL DEFAULT '',
    source_questions    TEXT NOT NULL DEFAULT '[]',
    created_at          TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at          TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS app_settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS aad_token_cache (
    cache_key     TEXT PRIMARY KEY,
    refresh_token TEXT NOT NULL,
    account       TEXT NOT NULL DEFAULT '',
    updated_at    TEXT NOT NULL DEFAULT (datetime('now'))
);
"#;
