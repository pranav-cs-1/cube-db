//! HTTP API compatible with Cube's REST endpoints, plus a browser playground.
//!
//! * `GET  /cubejs-api/v1/load?query=<json>` and `POST /cubejs-api/v1/load` (`{"query": ...}`)
//! * `GET  /cubejs-api/v1/meta`
//! * `GET|POST /cubejs-api/v1/explain` returns the execution plan for a query (cube-db extension)
//! * `GET  /readyz`, `GET /livez`
//! * `GET  /` serves the interactive playground

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query as QueryParams, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;

use crate::engine::Engine;
use crate::error::Error;

const PLAYGROUND: &str = include_str!("../web/playground.html");

pub fn router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(PLAYGROUND) }))
        .route("/cubejs-api/v1/load", get(load_get).post(load_post))
        .route("/cubejs-api/v1/meta", get(meta))
        .route("/cubejs-api/v1/explain", get(explain_get).post(explain_post))
        .route("/readyz", get(|| async { Json(json!({"health": "HEALTH"})) }))
        .route("/livez", get(|| async { Json(json!({"health": "HEALTH"})) }))
        .layer(CorsLayer::permissive())
        .with_state(engine)
}

pub async fn serve(engine: Arc<Engine>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(engine))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}

struct Json(Value);

impl IntoResponse for Json {
    fn into_response(self) -> Response {
        json_bytes(StatusCode::OK, serde_json::to_vec(&self.0).unwrap_or_default())
    }
}

fn json_bytes(status: StatusCode, body: Vec<u8>) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn error_response(err: &Error) -> Response {
    let status = if err.is_user_error() { StatusCode::BAD_REQUEST } else { StatusCode::INTERNAL_SERVER_ERROR };
    json_bytes(status, serde_json::to_vec(&json!({ "error": err.to_string() })).unwrap_or_default())
}

/// Extracts the query from a `?query=` parameter.
fn query_param(params: &HashMap<String, String>) -> Result<Value, Error> {
    let raw = params.get("query").ok_or_else(|| Error::query("Missing 'query' parameter"))?;
    serde_json::from_str(raw).map_err(|e| Error::query(format!("Invalid query JSON: {e}")))
}

/// Extracts the query from a POST body, either `{"query": ...}` or the bare query.
fn query_body(body: &Bytes) -> Result<Value, Error> {
    let v: Value = serde_json::from_slice(body).map_err(|e| Error::query(format!("Invalid JSON body: {e}")))?;
    Ok(match v {
        Value::Object(mut obj) if obj.contains_key("query") => obj.remove("query").unwrap(),
        other => other,
    })
}

/// Runs CPU-bound work off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(Error::data(format!("query task failed: {e}"))))
}

async fn run_load(engine: Arc<Engine>, query: Result<Value, Error>) -> Response {
    let start = std::time::Instant::now();
    let summary = query.as_ref().map(log_summary).unwrap_or_default();
    let result = match query {
        Ok(q) => blocking(move || engine.load(&q)).await,
        Err(e) => Err(e),
    };
    let ms = start.elapsed().as_secs_f64() * 1e3;
    match result {
        Ok(bytes) => {
            eprintln!("load 200 {ms:.1} ms {} B {summary}", bytes.len());
            json_bytes(StatusCode::OK, bytes)
        }
        Err(e) => {
            eprintln!("load error {ms:.1} ms {summary} ({e})");
            error_response(&e)
        }
    }
}

/// The query as one line for the request log, cut short when long.
fn log_summary(query: &Value) -> String {
    let mut s = query.to_string();
    if s.len() > 300 {
        let cut = (0..=300).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
        s.truncate(cut);
        s.push_str("...");
    }
    s
}

async fn load_get(State(engine): State<Arc<Engine>>, QueryParams(params): QueryParams<HashMap<String, String>>) -> Response {
    run_load(engine, query_param(&params)).await
}

async fn load_post(State(engine): State<Arc<Engine>>, body: Bytes) -> Response {
    run_load(engine, query_body(&body)).await
}

async fn run_explain(engine: Arc<Engine>, query: Result<Value, Error>) -> Response {
    let result = match query {
        Ok(q) => blocking(move || engine.explain(&q)).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(&e),
    }
}

async fn explain_get(State(engine): State<Arc<Engine>>, QueryParams(params): QueryParams<HashMap<String, String>>) -> Response {
    run_explain(engine, query_param(&params)).await
}

async fn explain_post(State(engine): State<Arc<Engine>>, body: Bytes) -> Response {
    run_explain(engine, query_body(&body)).await
}

async fn meta(State(engine): State<Arc<Engine>>) -> Response {
    Json(engine.meta()).into_response()
}
