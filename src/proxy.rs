use crate::models::ServerKind;
use crate::sources::ftp::FtpSource;
use crate::storage::Storage;
use crate::stremio::{StreamBehaviorHints, StreamSource};
use crate::torrent_engine::{content_type_for_filename, TorrentEngine};
use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio_util::io::ReaderStream;
use tracing::{error, info};

pub type TorrentSessions = Arc<RwLock<HashMap<String, TorrentProxySession>>>;

#[derive(Clone)]
struct ProxyState {
    storage: Storage,
    http_client: Client,
    torrent_sessions: TorrentSessions,
    torrent_engine: Arc<TorrentEngine>,
}

#[derive(Clone)]
#[allow(dead_code)]
pub struct TorrentProxySession {
    pub token: String,
    pub source: StreamSource,
    pub behavior_hints: Option<StreamBehaviorHints>,
    pub created_at: std::time::Instant,
}

pub async fn start_proxy(storage: Storage) -> Result<(u16, TorrentSessions, Arc<TorrentEngine>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let torrent_sessions: TorrentSessions = Arc::new(RwLock::new(HashMap::new()));
    let torrent_engine = Arc::new(TorrentEngine::new(TorrentEngine::default_cache_dir()));

    let state = Arc::new(ProxyState {
        storage,
        http_client: Client::builder()
            .danger_accept_invalid_certs(true)
            .connect_timeout(std::time::Duration::from_secs(15))
            .build()?,
        torrent_sessions: torrent_sessions.clone(),
        torrent_engine: torrent_engine.clone(),
    });

    let app = Router::new()
        .route("/stream/{media_id}", get(stream_media))
        .route("/stream-direct/{server_id}", get(stream_direct))
        .route("/subtitle/{media_id}", get(stream_subtitle))
        .route("/torrent-playback/{token}", get(torrent_playback).head(torrent_playback))
        .with_state(state);

    tokio::spawn(async move {
        info!("Local streaming proxy listening on http://127.0.0.1:{port}");
        if let Err(e) = axum::serve(listener, app).await {
            error!("Streaming proxy error: {e:#}");
        }
    });

    Ok((port, torrent_sessions, torrent_engine))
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
        ServerKind::LocalFolder => stream_local_file(&server, &item.remote_path, range_header).await,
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
        ServerKind::LocalFolder => stream_local_file(&server, &q.path, range_header).await,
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
        ServerKind::LocalFolder => stream_local_file(&server, sub_path, None).await,
    }
}

async fn stream_local_file(
    server: &crate::models::ServerConfig,
    rel_path: &str,
    range_header: Option<String>,
) -> Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let base = std::path::PathBuf::from(server.host_or_url.trim());
    let trimmed = rel_path.trim().trim_start_matches(['/', '\\']);
    let candidate = std::path::Path::new(trimmed);
    let full_path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(trimmed)
    };

    let Ok(mut file) = tokio::fs::File::open(&full_path).await else {
        return (StatusCode::NOT_FOUND, "Local file not found").into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to stat local file").into_response();
    };
    let total = meta.len();
    let content_type = crate::torrent_engine::content_type_for_filename(&full_path.to_string_lossy());

    let (start, end, is_partial) = if let Some(ref rh) = range_header {
        match parse_byte_range(rh, total) {
            RangeParse::Valid(start, end) => (start, end, true),
            RangeParse::Unsatisfiable => {
                return (StatusCode::RANGE_NOT_SATISFIABLE, "Range out of bounds").into_response();
            }
            RangeParse::Invalid => (0, total.saturating_sub(1), false),
        }
    } else {
        (0, total.saturating_sub(1), false)
    };

    if start >= total && total > 0 {
        return (StatusCode::RANGE_NOT_SATISFIABLE, "Range out of bounds").into_response();
    }
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Seek failed").into_response();
    }

    let len = if total == 0 {
        0
    } else {
        end.saturating_sub(start).saturating_add(1)
    };
    let limited = file.take(len);
    let stream = tokio_util::io::ReaderStream::with_capacity(limited, 128 * 1024);
    let body = Body::from_stream(stream);

    let mut builder = Response::builder()
        .status(if is_partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string());

    if is_partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }

    builder
        .body(body)
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Response error").into_response())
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

    let (start, end, is_partial) = match range_header.as_deref() {
        Some(hdr) => match parse_byte_range(hdr, total_size) {
            RangeParse::Valid(s, e) if total_size > 0 => (s, e, true),
            // Unknown total_size: ignore Range so we don't REST + reply 200 OK at an unexpected offset
            RangeParse::Valid(_, _) => (0, u64::MAX, false),
            RangeParse::Unsatisfiable => {
                let mut rb = Response::builder().status(StatusCode::RANGE_NOT_SATISFIABLE);
                if total_size > 0 {
                    rb = rb.header(header::CONTENT_RANGE, format!("bytes */{total_size}"));
                }
                return rb
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
            }
            RangeParse::Invalid => (0, total_size.saturating_sub(1), false),
        },
        None => (0, total_size.saturating_sub(1), false),
    };

    if start > 0 {
        if let Err(e) = ftp.resume_transfer(start as usize).await {
            let _ = ftp.quit().await;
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
            let _ = ftp.quit().await;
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

    let limit_len = if total_size > 0 && end >= start {
        let len = end - start + 1;
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
        if is_partial {
            builder = builder.header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total_size}"),
            );
        }
        Some(len)
    } else {
        None
    };

    // Keep the FTP control connection (`ftp`) alive for the entire duration of the data stream
    // so strict FTP servers (vsftpd, ProFTPD, FileZilla) do not RST the data transfer.
    let (mut writer, reader) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        let mut data_stream = data_stream;
        let _ = if let Some(len) = limit_len {
            let mut limited = (&mut data_stream).take(len);
            tokio::io::copy(&mut limited, &mut writer).await
        } else {
            tokio::io::copy(&mut data_stream, &mut writer).await
        };
        drop(writer);
        drop(data_stream);
        let _ = ftp.quit().await;
    });

    builder
        .body(Body::from_stream(ReaderStream::new(reader)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

enum RangeParse {
    Valid(u64, u64),
    Unsatisfiable,
    Invalid,
}

fn parse_byte_range(header: &str, total_size: u64) -> RangeParse {
    let Some(spec) = header
        .strip_prefix("bytes=")
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim())
    else {
        return RangeParse::Invalid;
    };
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeParse::Invalid;
    };
    if start_s.is_empty() {
        return RangeParse::Invalid;
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return RangeParse::Invalid;
    };
    let end = if end_s.is_empty() {
        if total_size > 0 {
            total_size - 1
        } else {
            u64::MAX
        }
    } else {
        let Ok(e) = end_s.parse::<u64>() else {
            return RangeParse::Invalid;
        };
        e
    };
    if total_size > 0 && start >= total_size {
        return RangeParse::Unsatisfiable;
    }
    if end < start {
        return RangeParse::Unsatisfiable;
    }
    let clamped_end = if total_size > 0 {
        end.min(total_size - 1)
    } else {
        end
    };
    RangeParse::Valid(start, clamped_end)
}

// T18: Torrent playback opaque proxy route (supports multi-request Range seeking & HEAD)

async fn torrent_playback(
    State(state): State<Arc<ProxyState>>,
    Path(token): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Look up session from token (keep alive across multiple Range/HEAD requests!)
    let session = {
        let sessions = state
            .torrent_sessions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        sessions.get(&token).cloned()
    };

    let Some(session) = session else {
        return (StatusCode::NOT_FOUND, "Invalid or expired playback token").into_response();
    };

    // Expire sessions older than 6 hours
    if session.created_at.elapsed() > std::time::Duration::from_secs(6 * 3600) {
        if let Ok(mut sessions) = state.torrent_sessions.write() {
            sessions.remove(&token);
        }
        return (StatusCode::GONE, "Playback token expired").into_response();
    }

    match &session.source {
        crate::stremio::StreamSource::DirectHttp { url } => {
            let mut req = if method == Method::HEAD {
                state.http_client.head(url.clone())
            } else {
                state.http_client.get(url.clone())
            };

            if let Some(ref rng) = range_header {
                req = req.header(header::RANGE, rng);
            }

            // Apply validated proxy headers if present
            if let Some(hints) = &session.behavior_hints {
                if let Some(proxy_h) = &hints.proxy_headers {
                    for (name, value) in &proxy_h.request {
                        req = req.header(name, value);
                    }
                }
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    return (StatusCode::BAD_GATEWAY, format!("Upstream error: {e}"))
                        .into_response();
                }
            };

            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder()
                .status(status)
                .header(header::CACHE_CONTROL, "no-store");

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

            if method == Method::HEAD {
                return builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }

            let stream = resp.bytes_stream();
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        crate::stremio::StreamSource::Magnet {
            info_hash,
            file_idx,
            trackers,
        }
        | crate::stremio::StreamSource::TorrentV1 {
            info_hash,
            file_idx,
            trackers,
        }
        | crate::stremio::StreamSource::TorrentV2 {
            info_hash,
            file_idx,
            trackers,
        } => {
            let prepared = match state
                .torrent_engine
                .prepare_torrent(info_hash, *file_idx, trackers)
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    error!("Torrent prepare error for {}: {e:#}", info_hash);
                    return (
                        StatusCode::BAD_GATEWAY,
                        format!("Torrent initialization failed: {e}"),
                    )
                        .into_response();
                }
            };

            let total_size = prepared.file_size;
            let content_type = content_type_for_filename(&prepared.file_name);

            if total_size == 0 {
                return (StatusCode::BAD_GATEWAY, "Selected torrent file is empty")
                    .into_response();
            }

            let (start, end, is_partial) = match range_header.as_deref() {
                Some(hdr) => match parse_byte_range(hdr, total_size) {
                    RangeParse::Valid(s, e) => (s, e, true),
                    RangeParse::Unsatisfiable => {
                        return Response::builder()
                            .status(StatusCode::RANGE_NOT_SATISFIABLE)
                            .header(header::CONTENT_RANGE, format!("bytes */{total_size}"))
                            .body(Body::empty())
                            .unwrap_or_else(|_| {
                                StatusCode::RANGE_NOT_SATISFIABLE.into_response()
                            });
                    }
                    RangeParse::Invalid => (0, total_size - 1, false),
                },
                None => (0, total_size - 1, false),
            };

            let content_length = end - start + 1;

            let mut builder = Response::builder()
                .status(if is_partial {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                })
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, content_length.to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CACHE_CONTROL, "no-store");

            if is_partial {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total_size}"),
                );
            }

            if method == Method::HEAD {
                return builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }

            let mut file_stream = match TorrentEngine::open_stream(&prepared).await {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to open torrent FileStream: {e:#}");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to stream torrent file: {e}"),
                    )
                        .into_response();
                }
            };

            if start > 0 {
                if let Err(e) = file_stream.seek(SeekFrom::Start(start)).await {
                    error!("Torrent stream seek to {start} failed: {e:#}");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Seek failed: {e}"),
                    )
                        .into_response();
                }
            }

            let limited = file_stream.take(content_length);
            let body_stream = ReaderStream::with_capacity(limited, 64 * 1024);

            builder
                .body(Body::from_stream(body_stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        crate::stremio::StreamSource::Unsupported { reason } => {
            (StatusCode::BAD_REQUEST, format!("Unsupported stream: {reason}")).into_response()
        }
    }
}

pub fn create_playback_token(
    sessions: &TorrentSessions,
    source: StreamSource,
    behavior_hints: Option<StreamBehaviorHints>,
) -> String {
    let token = uuid::Uuid::new_v4().to_string();
    let session = TorrentProxySession {
        token: token.clone(),
        source,
        behavior_hints,
        created_at: std::time::Instant::now(),
    };
    let mut map = sessions.write().unwrap_or_else(|e| e.into_inner());
    // Prune sessions older than 6 hours
    let cutoff = std::time::Duration::from_secs(6 * 3600);
    map.retain(|_, v| v.created_at.elapsed() <= cutoff);
    map.insert(token.clone(), session);
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_playback_token() {
        let sessions = Arc::new(RwLock::new(HashMap::new()));
        let token = create_playback_token(
            &sessions,
            crate::stremio::StreamSource::DirectHttp {
                url: "https://example.com/video.mp4".parse().unwrap(),
            },
            None,
        );
        assert!(!token.is_empty());
        assert_eq!(token.len(), 36); // UUID format
        assert!(sessions.read().unwrap().contains_key(&token));
    }
}
