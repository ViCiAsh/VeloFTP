#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod crawler;
mod models;
mod parser;
mod player;
mod proxy;
mod sources;
mod storage;
mod tmdb;

use crate::crawler::{crawl_server, now_unix_ts};
use crate::models::{
    format_bytes, AppSettings, MediaItem, MediaKind, ServerConfig, ServerKind, TmdbMetadata,
    WatchHistoryEntry,
};
use crate::storage::Storage;
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel, Weak};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use tracing::error;
use uuid::Uuid;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let storage = Storage::open_default()?;
    let rt = Arc::new(tokio::runtime::Runtime::new()?);

    let proxy_port = rt.block_on(proxy::start_proxy(storage.clone()))?;

    let ui = AppWindow::new()?;

    // Initial state load
    {
        let settings = storage.get_settings().unwrap_or_default();
        let state = ui.global::<AppState>();
        state.set_tmdb_api_key(settings.tmdb_api_key.clone().into());
        state.set_player_path(settings.player_path.clone().into());
        state.set_max_crawl_depth(settings.max_crawl_depth as i32);

        let detected = player::detect_player(&settings.player_path)
            .map(|p| format!("{} ({})", p.name, p.path.display()))
            .unwrap_or_else(|| "Not found (install MPV or VLC)".to_string());
        state.set_detected_player(detected.into());
    }

    refresh_ui_models(&ui, &storage);

    let actions = ui.global::<Actions>();

    // Search
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_search_changed(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            update_search_results(&ui, &storage_c, query.as_str());
        });
    }

    // Open Detail Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_open_detail(move |id, kind| {
            let Some(ui) = ui_weak.upgrade() else { return };
            open_detail_modal(&ui, &storage_c, id.as_str(), kind.as_str());
        });
    }

    // Close Detail Modal
    {
        let ui_weak = ui.as_weak();
        actions.on_close_detail(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut detail = ui.global::<AppState>().get_detail();
            detail.open = false;
            ui.global::<AppState>().set_detail(detail);
        });
    }

    // Play Media
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_play_media(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else {
                ui.global::<AppState>()
                    .set_status_banner("Media item not found".into());
                return;
            };

            let settings = storage_c.get_settings().unwrap_or_default();
            let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
            let display_title = match (item.season, item.episode) {
                (Some(s), Some(e)) => format!("{} S{:02}E{:02}", item.title, s, e),
                _ => item.title.clone(),
            };

            match player::launch_external_player(&settings.player_path, &stream_url, &display_title)
            {
                Ok(player_name) => {
                    let subtitle = match (item.season, item.episode) {
                        (Some(s), Some(e)) => format!("S{:02}E{:02}", s, e),
                        _ => item.year.map(|y| y.to_string()).unwrap_or_else(|| item.extension.clone()),
                    };
                    let _ = storage_c.record_watch(&WatchHistoryEntry {
                        media_id: item.id.clone(),
                        title: item.title.clone(),
                        subtitle,
                        watched_ts: now_unix_ts(),
                    });
                    refresh_history(&ui, &storage_c);
                    ui.global::<AppState>()
                        .set_status_banner(format!("Playing in {player_name}: {display_title}").into());
                }
                Err(e) => {
                    ui.global::<AppState>()
                        .set_status_banner(format!("Player error: {e}").into());
                }
            }
        });
    }

    // Add Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_add_server(move |name, kind_str, host, port_str, user, pass, root| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let host = host.trim().to_string();
            if host.is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("Host or URL is required".into());
                return;
            }
            let name = if name.trim().is_empty() {
                host.clone()
            } else {
                name.trim().to_string()
            };
            let kind = if kind_str.as_str() == "HTTP Index" {
                ServerKind::HttpIndex
            } else {
                ServerKind::Ftp
            };
            let port = port_str.trim().parse::<u16>().ok();
            let root_path = if root.trim().is_empty() {
                "/".to_string()
            } else {
                root.trim().to_string()
            };

            let server = ServerConfig {
                id: Uuid::new_v4().to_string(),
                name,
                kind,
                host_or_url: host,
                port,
                username: Some(user.trim().to_string()).filter(|s| !s.is_empty()),
                password: Some(pass.to_string()).filter(|s| !s.is_empty()),
                root_path,
                enabled: true,
                last_indexed_ts: None,
                item_count: 0,
            };

            if let Err(e) = storage_c.upsert_server(&server) {
                ui.global::<AppState>()
                    .set_status_banner(format!("Failed to save server: {e}").into());
                return;
            }
            refresh_ui_models(&ui, &storage_c);
            ui.global::<AppState>()
                .set_status_banner(format!("Added server '{}'", server.name).into());
        });
    }

    // Test Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_test_server(move |server_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == server_id.as_str()) else {
                return;
            };
            ui.global::<AppState>()
                .set_status_banner(format!("Testing '{}'...", server.name).into());

            let ui_w = ui_weak.clone();
            rt_c.spawn(async move {
                let res = match sources::create_source(&server) {
                    Ok(src) => src.test_connection().await,
                    Err(e) => Err(e),
                };
                let msg = match res {
                    Ok(()) => format!("Connection OK: '{}'", server.name),
                    Err(e) => format!("Connection failed for '{}': {e}", server.name),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<AppState>().set_status_banner(msg.into());
                    }
                });
            });
        });
    }

    // Index Single Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_index_server(move |server_id| {
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == server_id.as_str()) else {
                return;
            };
            spawn_crawl_task(ui_weak.clone(), storage_c.clone(), rt_c.clone(), vec![server]);
        });
    }

    // Index All Servers
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_index_all_servers(move || {
            let Ok(servers) = storage_c.list_servers() else { return };
            if servers.is_empty() {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.global::<AppState>()
                        .set_status_banner("Add a server first in the Servers tab".into());
                    ui.global::<AppState>().set_active_tab(4);
                }
                return;
            }
            spawn_crawl_task(ui_weak.clone(), storage_c.clone(), rt_c.clone(), servers);
        });
    }

    // Delete Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_delete_server(move |server_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Err(e) = storage_c.delete_server(server_id.as_str()) {
                ui.global::<AppState>()
                    .set_status_banner(format!("Delete failed: {e}").into());
                return;
            }
            refresh_ui_models(&ui, &storage_c);
            ui.global::<AppState>()
                .set_status_banner("Server removed".into());
        });
    }

    // Save Settings
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_save_settings(move |tmdb_key, player_path, max_depth| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let settings = AppSettings {
                tmdb_api_key: tmdb_key.trim().to_string(),
                player_path: player_path.trim().to_string(),
                max_crawl_depth: max_depth.clamp(1, 12) as usize,
            };
            if let Err(e) = storage_c.save_settings(&settings) {
                ui.global::<AppState>()
                    .set_status_banner(format!("Failed to save settings: {e}").into());
                return;
            }
            let detected = player::detect_player(&settings.player_path)
                .map(|p| format!("{} ({})", p.name, p.path.display()))
                .unwrap_or_else(|| "Not found (install MPV or VLC)".to_string());
            ui.global::<AppState>().set_detected_player(detected.into());
            ui.global::<AppState>()
                .set_status_banner("Settings saved".into());
        });
    }

    // Refresh TMDB metadata
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_refresh_tmdb(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let settings = storage_c.get_settings().unwrap_or_default();
            if settings.tmdb_api_key.trim().is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("Enter a TMDB API key first".into());
                return;
            }
            ui.global::<AppState>()
                .set_status_banner("Fetching TMDB posters & metadata...".into());

            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();
            rt_c.spawn(async move {
                let items = storage_bg.list_media().unwrap_or_default();
                let count = tmdb::enrich_missing_tmdb(&storage_bg, &settings.tmdb_api_key, &items).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        refresh_ui_models(&ui, &storage_bg);
                        ui.global::<AppState>()
                            .set_status_banner(format!("TMDB updated {count} titles").into());
                    }
                });
            });
        });
    }

    ui.run()?;
    Ok(())
}

fn spawn_crawl_task(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
    servers: Vec<ServerConfig>,
) {
    if let Some(ui) = ui_weak.upgrade() {
        ui.global::<AppState>().set_is_crawling(true);
        ui.global::<AppState>()
            .set_status_banner("Indexing servers...".into());
    }

    rt.spawn(async move {
        let settings = storage.get_settings().unwrap_or_default();
        let mut total_files = 0usize;

        for mut server in servers {
            let srv_name = server.name.clone();
            let ui_p = ui_weak.clone();
            match crawl_server(&server, settings.max_crawl_depth, move |prog| {
                let msg = format!(
                    "Indexing '{srv_name}': {} dirs, {} videos",
                    prog.dirs_scanned, prog.files_found
                );
                let ui_w = ui_p.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<AppState>().set_status_banner(msg.into());
                    }
                });
            })
            .await
            {
                Ok(items) => {
                    total_files += items.len();
                    server.item_count = items.len();
                    server.last_indexed_ts = Some(now_unix_ts());
                    if let Err(e) = storage.replace_server_media(&server.id, &items) {
                        error!("Failed saving indexed media: {e:#}");
                    }
                    if let Err(e) = storage.upsert_server(&server) {
                        error!("Failed updating server stats: {e:#}");
                    }
                    if !settings.tmdb_api_key.trim().is_empty() {
                        let _ = tmdb::enrich_missing_tmdb(&storage, &settings.tmdb_api_key, &items)
                            .await;
                    }
                }
                Err(e) => {
                    error!("Crawl failed for '{}': {e:#}", server.name);
                }
            }
        }

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>().set_is_crawling(false);
                refresh_ui_models(&ui, &storage);
                ui.global::<AppState>()
                    .set_status_banner(format!("Indexed {total_files} videos").into());
            }
        });
    });
}

fn build_tmdb_map(storage: &Storage) -> HashMap<String, TmdbMetadata> {
    storage
        .list_tmdb()
        .unwrap_or_default()
        .into_iter()
        .map(|m| (m.key.clone(), m))
        .collect()
}

fn load_poster(meta: Option<&TmdbMetadata>) -> (Image, bool) {
    if let Some(path_str) = meta.and_then(|m| m.poster_local_path.as_deref()) {
        let p = Path::new(path_str);
        if p.exists() {
            if let Ok(img) = Image::load_from_path(p) {
                return (img, true);
            }
        }
    }
    (Image::default(), false)
}

fn build_movie_card(item: &MediaItem, tmdb_map: &HashMap<String, TmdbMetadata>) -> MediaCardData {
    let meta = item.tmdb_key.as_deref().and_then(|k| tmdb_map.get(k));
    let (poster, has_poster) = load_poster(meta);

    let title = meta
        .map(|m| m.title.clone())
        .unwrap_or_else(|| item.title.clone());
    let year = meta
        .and_then(|m| m.release_year.clone())
        .or_else(|| item.year.map(|y| y.to_string()));
    let size = format_bytes(item.size_bytes);

    let subtitle = match year {
        Some(y) if item.size_bytes > 0 => format!("{y} • {size}"),
        Some(y) => format!("{y} • {}", item.server_name),
        None if item.size_bytes > 0 => format!("{size} • {}", item.server_name),
        None => item.server_name.clone(),
    };

    let rating = meta
        .and_then(|m| m.rating)
        .filter(|r| *r > 0.0)
        .map(|r| format!("{r:.1}"))
        .unwrap_or_default();

    MediaCardData {
        id: item.id.clone().into(),
        title: title.into(),
        subtitle: subtitle.into(),
        kind: "Movie".into(),
        quality: item.quality.clone().unwrap_or_default().into(),
        server_name: item.server_name.clone().into(),
        rating: rating.into(),
        poster,
        has_poster,
    }
}

fn group_shows(
    items: &[MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
) -> Vec<MediaCardData> {
    let mut groups: BTreeMap<String, Vec<&MediaItem>> = BTreeMap::new();
    for item in items.iter().filter(|i| i.kind == MediaKind::Episode) {
        let key = item
            .tmdb_key
            .clone()
            .unwrap_or_else(|| format!("tv:{}", item.title.to_lowercase()));
        groups.entry(key).or_default().push(item);
    }

    let mut cards = Vec::with_capacity(groups.len());
    for (key, eps) in groups {
        let first = eps[0];
        let meta = tmdb_map.get(&key);
        let (poster, has_poster) = load_poster(meta);

        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| first.title.clone());

        let seasons: BTreeSet<u16> = eps.iter().filter_map(|e| e.season).collect();
        let subtitle = if seasons.len() > 1 {
            format!("{} Seasons • {} Episodes", seasons.len(), eps.len())
        } else {
            format!("{} Episodes", eps.len())
        };

        let rating = meta
            .and_then(|m| m.rating)
            .filter(|r| *r > 0.0)
            .map(|r| format!("{r:.1}"))
            .unwrap_or_default();

        cards.push(MediaCardData {
            id: key.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            kind: "Show".into(),
            quality: first.quality.clone().unwrap_or_default().into(),
            server_name: first.server_name.clone().into(),
            rating: rating.into(),
            poster,
            has_poster,
        });
    }

    cards.sort_by(|a, b| a.title.cmp(&b.title));
    cards
}

fn refresh_ui_models(ui: &AppWindow, storage: &Storage) {
    let items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);

    let mut movies: Vec<MediaCardData> = items
        .iter()
        .filter(|i| i.kind != MediaKind::Episode)
        .map(|i| build_movie_card(i, &tmdb_map))
        .collect();
    movies.sort_by(|a, b| a.title.cmp(&b.title));

    let shows = group_shows(&items, &tmdb_map);

    // Recent items: combine movies + shows (newest movies first, then shows)
    let mut sorted_by_time = items.clone();
    sorted_by_time.sort_by(|a, b| b.added_ts.cmp(&a.added_ts));
    let mut recent: Vec<MediaCardData> = Vec::new();
    let mut seen_show_keys = BTreeSet::new();
    for item in &sorted_by_time {
        if recent.len() >= 24 {
            break;
        }
        if item.kind == MediaKind::Episode {
            let key = item
                .tmdb_key
                .clone()
                .unwrap_or_else(|| format!("tv:{}", item.title.to_lowercase()));
            if seen_show_keys.insert(key.clone()) {
                if let Some(card) = shows.iter().find(|s| s.id.as_str() == key) {
                    recent.push(card.clone());
                }
            }
        } else {
            recent.push(build_movie_card(item, &tmdb_map));
        }
    }

    let servers: Vec<ServerItemData> = storage
        .list_servers()
        .unwrap_or_default()
        .into_iter()
        .map(|s| ServerItemData {
            id: s.id.into(),
            name: s.name.into(),
            kind: s.kind.label().into(),
            host_or_url: s.host_or_url.into(),
            root_path: s.root_path.into(),
            item_count: s.item_count as i32,
        })
        .collect();

    let state = ui.global::<AppState>();
    state.set_recent_items(ModelRc::new(VecModel::from(recent)));
    state.set_movies_list(ModelRc::new(VecModel::from(movies)));
    state.set_shows_list(ModelRc::new(VecModel::from(shows)));
    state.set_servers_list(ModelRc::new(VecModel::from(servers)));

    refresh_history(ui, storage);

    let q = state.get_search_query().to_string();
    update_search_results(ui, storage, &q);
}

fn refresh_history(ui: &AppWindow, storage: &Storage) {
    let hist: Vec<HistoryItemData> = storage
        .list_history()
        .unwrap_or_default()
        .into_iter()
        .take(6)
        .map(|h| HistoryItemData {
            media_id: h.media_id.into(),
            title: h.title.into(),
            subtitle: h.subtitle.into(),
        })
        .collect();
    ui.global::<AppState>()
        .set_history_list(ModelRc::new(VecModel::from(hist)));
}

fn update_search_results(ui: &AppWindow, storage: &Storage, query: &str) {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        ui.global::<AppState>()
            .set_search_results(ModelRc::new(VecModel::from(Vec::<MediaCardData>::new())));
        return;
    }

    let items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);

    let mut results: Vec<MediaCardData> = items
        .iter()
        .filter(|i| i.kind != MediaKind::Episode)
        .filter(|i| {
            i.title.to_lowercase().contains(&q)
                || i.file_name.to_lowercase().contains(&q)
                || i.server_name.to_lowercase().contains(&q)
        })
        .map(|i| build_movie_card(i, &tmdb_map))
        .collect();

    let shows = group_shows(&items, &tmdb_map);
    for s in shows {
        if s.title.to_lowercase().contains(&q) || s.server_name.to_lowercase().contains(&q) {
            results.push(s);
        }
    }

    results.sort_by(|a, b| a.title.cmp(&b.title));
    ui.global::<AppState>()
        .set_search_results(ModelRc::new(VecModel::from(results)));
}

fn open_detail_modal(ui: &AppWindow, storage: &Storage, id: &str, kind: &str) {
    let tmdb_map = build_tmdb_map(storage);

    if kind == "Show" {
        let items = storage.list_media().unwrap_or_default();
        let mut eps: Vec<MediaItem> = items
            .into_iter()
            .filter(|i| {
                i.kind == MediaKind::Episode
                    && i.tmdb_key
                        .as_deref()
                        .unwrap_or(&format!("tv:{}", i.title.to_lowercase()))
                        == id
            })
            .collect();

        eps.sort_by_key(|e| (e.season.unwrap_or(0), e.episode.unwrap_or(0)));
        if eps.is_empty() {
            return;
        }

        let meta = tmdb_map.get(id);
        let (poster, has_poster) = load_poster(meta);
        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| eps[0].title.clone());

        let mut meta_parts = Vec::new();
        if let Some(y) = meta.and_then(|m| m.release_year.clone()) {
            meta_parts.push(y);
        }
        if let Some(r) = meta.and_then(|m| m.rating).filter(|r| *r > 0.0) {
            meta_parts.push(format!("★ {r:.1}"));
        }
        if let Some(g) = meta.map(|m| &m.genres).filter(|g| !g.is_empty()) {
            meta_parts.push(g.join(", "));
        }

        let ep_models: Vec<EpisodeItemData> = eps
            .iter()
            .map(|e| {
                let s = e.season.unwrap_or(0);
                let ep = e.episode.unwrap_or(0);
                let q = e.quality.clone().unwrap_or_default();
                let sz = format_bytes(e.size_bytes);
                let label = if q.is_empty() {
                    format!("S{s:02}E{ep:02} • {sz}")
                } else {
                    format!("S{s:02}E{ep:02} • {q} • {sz}")
                };
                EpisodeItemData {
                    media_id: e.id.clone().into(),
                    season: s as i32,
                    episode: ep as i32,
                    label: label.into(),
                    file_name: e.file_name.clone().into(),
                    server_name: e.server_name.clone().into(),
                }
            })
            .collect();

        let detail = DetailData {
            open: true,
            is_show: true,
            title: title.into(),
            meta_line: meta_parts.join(" • ").into(),
            overview: meta.map(|m| m.overview.clone()).unwrap_or_default().into(),
            server_name: eps[0].server_name.clone().into(),
            primary_media_id: SharedString::default(),
            poster,
            has_poster,
            episodes: ModelRc::new(VecModel::from(ep_models)),
        };
        ui.global::<AppState>().set_detail(detail);
    } else if let Ok(Some(item)) = storage.get_media(id) {
        let meta = item.tmdb_key.as_deref().and_then(|k| tmdb_map.get(k));
        let (poster, has_poster) = load_poster(meta);
        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| item.title.clone());

        let mut meta_parts = Vec::new();
        if let Some(y) = meta
            .and_then(|m| m.release_year.clone())
            .or_else(|| item.year.map(|y| y.to_string()))
        {
            meta_parts.push(y);
        }
        if let Some(q) = item.quality.as_deref() {
            meta_parts.push(q.to_string());
        }
        if item.size_bytes > 0 {
            meta_parts.push(format_bytes(item.size_bytes));
        }
        if let Some(r) = meta.and_then(|m| m.rating).filter(|r| *r > 0.0) {
            meta_parts.push(format!("★ {r:.1}"));
        }
        if let Some(g) = meta.map(|m| &m.genres).filter(|g| !g.is_empty()) {
            meta_parts.push(g.join(", "));
        }

        let detail = DetailData {
            open: true,
            is_show: false,
            title: title.into(),
            meta_line: meta_parts.join(" • ").into(),
            overview: meta.map(|m| m.overview.clone()).unwrap_or_default().into(),
            server_name: item.server_name.into(),
            primary_media_id: item.id.into(),
            poster,
            has_poster,
            episodes: ModelRc::new(VecModel::from(Vec::<EpisodeItemData>::new())),
        };
        ui.global::<AppState>().set_detail(detail);
    }
}
