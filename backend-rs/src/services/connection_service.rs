//! Connection management services (port of app/services/connection_service.py).

use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::pg::Pools;
use crate::store::{self, Row};
use crate::util::pyval::py_truthy;

fn get_or(row: &Row, k: &str, default: Value) -> Value {
    row.get(k).cloned().unwrap_or(default)
}

fn or_default(row: &Row, k: &str, default: Value) -> Value {
    match row.get(k) {
        Some(v) if py_truthy(v) => v.clone(),
        _ => default,
    }
}

/// Connection summary dict (`get_connection_list` / `_row_to_brief`), in
/// `ConnectionResponse` field order.
pub fn brief(row: &Row, status: &str) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), get_or(row, "name", Value::Null));
    m.insert("label".into(), get_or(row, "label", Value::Null));
    m.insert("type".into(), json!("postgresql"));
    m.insert("host".into(), get_or(row, "host", Value::Null));
    m.insert("port".into(), get_or(row, "port", Value::Null));
    m.insert("database".into(), get_or(row, "database", Value::Null));
    m.insert("status".into(), json!(status));
    m.insert("last_checked".into(), Value::Null);
    m.insert("ssl_mode".into(), get_or(row, "ssl_mode", json!("prefer")));
    m.insert("pool_min".into(), get_or(row, "pool_min", json!(2)));
    m.insert("pool_max".into(), get_or(row, "pool_max", json!(10)));
    m.insert("pool_idle".into(), get_or(row, "pool_idle", json!(300)));
    m.insert("query_timeout".into(), get_or(row, "query_timeout", json!(30)));
    m.insert("tunnel_mode".into(), json!(store::truthy(row.get("tunnel_mode"))));
    m.insert("tunnel_path".into(), or_default(row, "tunnel_path", json!("/pgwss")));
    m.insert("tunnel_port".into(), or_default(row, "tunnel_port", json!(443)));
    m.insert("tunnel_auth_user".into(), get_or(row, "tunnel_auth_user", Value::Null));
    m.insert("has_tunnel_auth".into(), json!(store::truthy(row.get("tunnel_auth_password"))));
    Value::Object(m)
}

/// `get_connection_list`.
pub async fn get_connection_list() -> anyhow::Result<Vec<Value>> {
    Ok(store::connections::list_all().await?.iter().map(|r| brief(r, "unknown")).collect())
}

fn latency_since(start: Instant) -> Value {
    crate::json::float(crate::json::round2(start.elapsed().as_secs_f64() * 1000.0))
}

fn error_result(message: String) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("status".into(), json!("error"));
    m.insert("message".into(), json!(message));
    m.insert("latency_ms".into(), json!(0));
    m
}

/// `test_single_connection`: dict with `name`, `status`, `message`, `latency_ms`.
pub async fn test_single_connection(pools: &Pools, name: &str) -> anyhow::Result<Map<String, Value>> {
    if let Ok(pool) = pools.get(name).await {
        let start = Instant::now();
        let mut m = Map::new();
        m.insert("name".into(), json!(name));
        match pool.fetch("SELECT 1", &[]).await {
            Ok(_) => {
                m.insert("status".into(), json!("connected"));
                m.insert("message".into(), json!("连接成功"));
                m.insert("latency_ms".into(), latency_since(start));
            }
            Err(e) => {
                tracing::error!("Connection test failed for {}: {}", name, e);
                m.insert("status".into(), json!("error"));
                m.insert("message".into(), json!(format!("连接失败: {e}")));
                m.insert("latency_ms".into(), json!(0));
            }
        }
        return Ok(m);
    }
    if store::connections::get_by_name(name).await?.is_none() {
        let mut m = Map::new();
        m.insert("name".into(), json!(name));
        m.extend(error_result(format!("连接 '{name}' 不存在或未配置")));
        return Ok(m);
    }
    // No pool yet (e.g. startup failure): create and register it so a
    // successful test makes the connection usable right away.
    let start = Instant::now();
    let mut m = Map::new();
    m.insert("name".into(), json!(name));
    let res = match pools.connect_now(name).await {
        Ok(pool) => pool.fetch("SELECT 1", &[]).await.map_err(|e| crate::pg::describe_connect_error(&e, false)),
        Err(msg) => Err(msg),
    };
    match res {
        Ok(_) => {
            m.insert("status".into(), json!("connected"));
            m.insert("message".into(), json!("连接成功"));
            m.insert("latency_ms".into(), latency_since(start));
        }
        Err(msg) => m.extend(error_result(msg)),
    }
    Ok(m)
}

/// `test_temp_connection`: tunnelled params go through an ephemeral bridge.
pub async fn test_temp_connection(pools: &Pools, mut params: Row) -> Map<String, Value> {
    let start = Instant::now();
    let mut temp_key: Option<String> = None;
    let tunnel = crate::pg::is_tunnel_row(&params);
    let budget = crate::pg::connection_budget(&params);
    let work = async {
        if tunnel {
            let key = format!("temp-test-{}", uuid::Uuid::new_v4().simple());
            temp_key = Some(key.clone());
            let tport = match params.get("tunnel_port") {
                Some(v) if py_truthy(v) => store::i(&params, "tunnel_port"),
                _ => 443,
            };
            let tpath = match params.get("tunnel_path") {
                Some(v) if py_truthy(v) => store::s(&params, "tunnel_path"),
                _ => "/pgwss".to_string(),
            };
            let local = pools
                .tunnels()
                .ensure(
                    &key,
                    &store::s(&params, "host"),
                    tport.clamp(0, 65535) as u16,
                    &tpath,
                    store::opt_s(&params, "tunnel_auth_user"),
                    store::opt_s(&params, "tunnel_auth_password"),
                )
                .await
                .map_err(|e| crate::pg::PgError(e.to_string()))?;
            params.insert("host".into(), json!("127.0.0.1"));
            params.insert("port".into(), json!(local));
            params.insert("ssl_mode".into(), json!("disable"));
            params.insert("tunnel_mode".into(), json!(0));
        }
        let pool = if tunnel {
            pools.create_pool_via_local_tunnel(&params).await?
        } else {
            pools.create_pool_from_row(&params).await?
        };
        let r = pool.fetch("SELECT 1", &[]).await;
        pool.close().await;
        r.map(|_| ())
    };
    // Tunnelled tests time probe + pool creation as a whole; direct tests
    // keep the per-attempt timeout inside `create_pool_from_row`.
    let res: Result<(), crate::pg::PgError> = if tunnel {
        tokio::time::timeout(budget, work).await.unwrap_or_else(|_| Err(crate::pg::PgError(String::new())))
    } else {
        work.await
    };
    if let Some(k) = &temp_key {
        pools.tunnels().stop(k).await;
    }
    match res {
        Ok(()) => {
            let mut m = Map::new();
            m.insert("status".into(), json!("connected"));
            m.insert("message".into(), json!("连接成功"));
            m.insert("latency_ms".into(), latency_since(start));
            m
        }
        Err(e) => error_result(crate::pg::describe_connect_error(&e, tunnel)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_shape() {
        let row: Row = serde_json::from_value(json!({
            "id": 1, "name": "n", "label": "L", "host": "h", "port": 5432, "database": "d",
            "username": "u", "password": "x", "ssl_mode": "prefer", "pool_min": 2, "pool_max": 10,
            "pool_idle": 300, "query_timeout": 30, "tunnel_mode": 0, "tunnel_path": "",
            "tunnel_port": 0, "tunnel_auth_user": null, "tunnel_auth_password": "enc"
        }))
        .unwrap();
        let b = brief(&row, "unknown");
        assert_eq!(
            serde_json::to_string(&b).unwrap(),
            r#"{"name":"n","label":"L","type":"postgresql","host":"h","port":5432,"database":"d","status":"unknown","last_checked":null,"ssl_mode":"prefer","pool_min":2,"pool_max":10,"pool_idle":300,"query_timeout":30,"tunnel_mode":false,"tunnel_path":"/pgwss","tunnel_port":443,"tunnel_auth_user":null,"has_tunnel_auth":true}"#
        );
    }
}
