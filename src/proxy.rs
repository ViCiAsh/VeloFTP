use crate::models::ServerKind;
use crate::sources::ftp::FtpSource;
use crate::storage::Storage;
use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use reqwest::Client;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio_util::io::ReaderStream;
use tracing::{error, info};

#[derive(Clone)]
struct ProxyState {
    storage: Storage,
    http_client: Client,
}

pub async fn start_proxy(storage: Storage) -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let state = Arc::new(ProxyState {
        storage,
        http_client: Client::builder().build()?,
    });

    let app = Router::new()
        .route("/stream/{media_id}", get(stream_media))
        .route("/stream-direct/{server_id}", get(stream_direct))
        .route("/subtitle/{media_id}", get(stream_subtitle))
        .with_state(state);

    tokio::spawn(async move {
        info!("Local streaming proxy listening on http://127.0.0.1:{port}");
        if let Err(e) = axum::serve(listener, app).await {
            error!("Streaming proxy error: {e:#}");
        }
    });

    Ok(port)
}

async fn stream_media(
    State(state): State<Arc<ProxyState>>,
    Path(media_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Ok(Some(item)) = state.storage.get_media(&media_id) else {
        return (StatusCode::NOT_FOUND, "Media item not found").into_response();
    };

    let Ok(servers) = state.storage.list_servers() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Storage error").into_response();
    };
    let Some(server) = servers.into_iter().find(|s| s.id == item.server_id) else {
        return (StatusCode::NOT_FOUND, "Server not found").into_response();
    };

    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    match server.kind {
        ServerKind::HttpIndex => {
            stream_http(&state.http_client, &server, &item.remote_path, range_header).await
        }
        ServerKind::Ftp => {
            stream_ftp(&server, &item.remote_path, item.size_bytes, range_header).await
        }
    }
}

#[derive(Deserialize)]
struct DirectQuery {
    path: String,
}

async fn stream_direct(
    State(state): State<Arc<ProxyState>>,
    Path(server_id): Path<String>,
    Query(q): Query<DirectQuery>,
    headers: HeaderMap,
) -> Response {
    let Ok(servers) = state.storage.list_servers() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Storage error").into_response();
    };
    let Some(server) = servers.into_iter().find(|s| s.id == server_id) else {
        return (StatusCode::NOT_FOUND, "Server not found").into_response();
    };

    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    match server.kind {
        ServerKind::HttpIndex => {
            stream_http(&state.http_client, &server, &q.path, range_header).await
        }
        ServerKind::Ftp => stream_ftp(&server, &q.path, 0, range_header).await,
    }
}

async fn stream_subtitle(
    State(state): State<Arc<ProxyState>>,
    Path(media_id): Path<String>,
) -> Response {
    let Ok(Some(item)) = state.storage.get_media(&media_id) else {
        return (StatusCode::NOT_FOUND, "Media item not found").into_response();
    };
    let Some(sub_path) = item.sidecar_subtitle_path.as_deref() else {
        return (StatusCode::NOT_FOUND, "No sidecar subtitle").into_response();
    };
    let Ok(servers) = state.storage.list_servers() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Storage error").into_response();
    };
    let Some(server) = servers.into_iter().find(|s| s.id == item.server_id) else {
        return (StatusCode::NOT_FOUND, "Server not found").into_response();
    };

    match server.kind {
        ServerKind::HttpIndex => stream_http(&state.http_client, &server, sub_path, None).await,
        ServerKind::Ftp => stream_ftp(&server, sub_path, 0, None).await,
    }
}

async fn stream_http(
    client: &Client,
    server: &crate::models::ServerConfig,
    url: &str,
    range_header: Option<String>,
) -> Response {
    let mut req = client.get(url);
    if let Some(user) = server.username.as_deref().filter(|s| !s.is_empty()) {
        req = req.basic_auth(user, server.password.as_deref());
    }
    if let Some(range) = range_header {
        req = req.header(header::RANGE, range);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("Upstream error: {e}")).into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut builder = Response::builder().status(status);

    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(val) = resp.headers().get(&name) {
            builder = builder.header(name, val.clone());
        }
    }

    let stream = resp.bytes_stream();
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn stream_ftp(
    server: &crate::models::ServerConfig,
    remote_path: &str,
    known_size: u64,
    range_header: Option<String>,
) -> Response {
    let ftp_source = FtpSource::new(server.clone());
    let mut ftp = match ftp_source.connect().await {
        Ok(f) => f,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("FTP connect failed: {e}")).into_response();
        }
    };

    let total_size = match ftp.size(remote_path).await {
        Ok(sz) if sz > 0 => sz as u64,
        _ => known_size,
    };

    let parsed_range = range_header
        .as_deref()
        .and_then(|r| parse_byte_range(r, total_size));

    let (start, end, is_partial) = match parsed_range {
        Some((s, e)) => (s, e, true),
        None => (0, total_size.saturating_sub(1), false),
    };

    if start > 0 {
        if let Err(e) = ftp.resume_transfer(start as usize).await {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("FTP REST failed: {e}"),
            )
                .into_response();
        }
    }

    let data_stream = match ftp.retr_as_stream(remote_path).await {
        Ok(s) => s,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("FTP RETR failed: {e}")).into_response();
        }
    };

    let mut builder = Response::builder()
        .status(if is_partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );

    let body = if total_size > 0 && end >= start {
        let len = end - start + 1;
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
        if is_partial {
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total_size}"),
            );
        }
        Body::from_stream(ReaderStream::new(data_stream.take(len)))
    } else {
        Body::from_stream(ReaderStream::new(data_stream))
    };

    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_byte_range(header: &str, total_size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        return None;
    }
    let start: u64 = start_s.parse().ok()?;
    let end = if end_s.is_empty() {
        if total_size > 0 {
            total_size - 1
        } else {
            u64::MAX
        }
    } else {
        end_s.parse().ok()?
    };
    if total_size > 0 && start >= total_size {
        return None;
    }
    Some((start, end.min(if total_size > 0 { total_size - 1 } else { end })))
}
