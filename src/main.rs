#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod builtin_player;
mod crawler;
mod downloads;
mod models;
mod parser;
mod player;
mod proxy;
mod sources;
mod storage;
mod tmdb;

use crate::builtin_player::{BuiltinPlayer, PlaybackCallbacks};
use crate::crawler::{crawl_server, now_unix_ts};
use crate::downloads::{DownloadManager, DownloadStatus};
use crate::models::{
    format_bytes, AppSettings, CustomPlayer, MediaItem, MediaKind, ServerConfig, ServerKind,
    TmdbMetadata, WatchHistoryEntry,
};
use crate::storage::Storage;
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel, Weak};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

    let builtin_player = BuiltinPlayer::new();
    let builtin_available = BuiltinPlayer::is_available();
    let download_mgr = DownloadManager::new();
    let active_show_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let ui = AppWindow::new()?;

    // Initial settings & player state
    {
        let settings = storage.get_settings().unwrap_or_default();
        let state = ui.global::<AppState>();
        state.set_tmdb_api_key(settings.tmdb_api_key.clone().into());
        state.set_player_path(settings.player_path.clone().into());
        state.set_download_dir(settings.download_dir.clone().into());
        state.set_auto_launch_windows_default(settings.auto_launch_windows_default);
        state.set_max_crawl_depth(settings.max_crawl_depth as i32);
        state.set_builtin_player_available(builtin_available);

        let detected = player::detect_player(&settings.player_path)
            .map(|p| format!("{} ({})", p.name, p.path.display()))
            .unwrap_or_else(|| "Not found (install MPV or VLC)".to_string());
        state.set_detected_player(detected.into());

        let mut pstate = state.get_player();
        pstate.volume = 1.0;
        pstate.time_text = "00:00 / 00:00".into();
        state.set_player(pstate);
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

    // Filter / Sort changed
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_filter_changed(move |_server_filter, _sort_mode| {
            let Some(ui) = ui_weak.upgrade() else { return };
            refresh_ui_models(&ui, &storage_c);
        });
    }

    // Open Detail Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let show_id_ref = active_show_id.clone();
        actions.on_open_detail(move |id, kind| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if kind == "Show" {
                *show_id_ref.lock().unwrap() = Some(id.to_string());
            } else {
                *show_id_ref.lock().unwrap() = None;
            }
            open_detail_modal(&ui, &storage_c, id.as_str(), kind.as_str(), None);
        });
    }

    // Select Season in Detail Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let show_id_ref = active_show_id.clone();
        actions.on_select_season(move |season| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let maybe_id = show_id_ref.lock().unwrap().clone();
            if let Some(show_id) = maybe_id {
                open_detail_modal(&ui, &storage_c, &show_id, "Show", Some(season));
            }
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

    // Play Media (Built-in player is default if FFmpeg is available)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_play_media(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else {
                ui.global::<AppState>()
                    .set_status_banner("Media item not found".into());
                return;
            };

            let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
            let display_title = format_item_title(&item);
            record_item_watch(&ui, &storage_c, &item);

            if builtin_available {
                start_builtin_playback(&ui, &ui_weak, &storage_c, &bp, &item, &stream_url, &display_title);
            } else {
                open_external_picker_modal(&ui, &storage_c, &item);
            }
        });
    }

    // Request External Play: auto-open Windows default if enabled & supported, else open picker
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_request_external_play(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else { return };
            let settings = storage_c.get_settings().unwrap_or_default();

            if settings.auto_launch_windows_default {
                if let Some(def_app) = player::find_supported_windows_default(&settings.custom_players) {
                    bp.stop();
                    close_builtin_player_ui(&ui);
                    let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
                    let title = format_item_title(&item);
                    record_item_watch(&ui, &storage_c, &item);
                    match player::launch_with_path(&def_app.path, &stream_url, &title) {
                        Ok(name) => {
                            ui.global::<AppState>()
                                .set_status_banner(format!("Playing in {name} (Windows Default)").into());
                            return;
                        }
                        Err(e) => {
                            ui.global::<AppState>()
                                .set_status_banner(format!("Default player error: {e}").into());
                        }
                    }
                }
            }

            open_external_picker_modal(&ui, &storage_c, &item);
        });
    }

    // Always Open External Player Picker Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_open_external_picker(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            if let Ok(Some(item)) = storage_c.get_media(&id) {
                open_external_picker_modal(&ui, &storage_c, &item);
            }
        });
    }

    // Launch Selected External App from Picker Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_launch_external_app(move |exe_path, media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(Some(item)) = storage_c.get_media(media_id.as_str()) else { return };

            bp.stop();
            close_builtin_player_ui(&ui);
            let mut picker = ui.global::<AppState>().get_external_picker();
            picker.open = false;
            ui.global::<AppState>().set_external_picker(picker);

            let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
            let title = format_item_title(&item);
            record_item_watch(&ui, &storage_c, &item);

            match player::launch_with_path(exe_path.as_str(), &stream_url, &title) {
                Ok(name) => {
                    ui.global::<AppState>()
                        .set_status_banner(format!("Playing in {name}: {title}").into());
                }
                Err(e) => {
                    ui.global::<AppState>()
                        .set_status_banner(format!("Player error: {e}").into());
                }
            }
        });
    }

    // Add Custom Player from Picker Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_add_custom_player(move |name, path| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let clean_path = path.trim().trim_matches('"').to_string();
            if clean_path.is_empty() || !Path::new(&clean_path).is_file() {
                ui.global::<AppState>()
                    .set_status_banner("Valid player .exe path is required".into());
                return;
            }
            let clean_name = if name.trim().is_empty() {
                Path::new(&clean_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Custom Player")
                    .to_string()
            } else {
                name.trim().to_string()
            };

            let mut settings = storage_c.get_settings().unwrap_or_default();
            settings.custom_players.push(CustomPlayer {
                name: clean_name.clone(),
                path: clean_path,
            });
            let _ = storage_c.save_settings(&settings);

            let media_id = ui.global::<AppState>().get_external_picker().media_id.to_string();
            if let Ok(Some(item)) = storage_c.get_media(&media_id) {
                open_external_picker_modal(&ui, &storage_c, &item);
            }
            ui.global::<AppState>()
                .set_status_banner(format!("Added custom player '{clean_name}'").into());
        });
    }

    // Close External Picker Modal
    {
        let ui_weak = ui.as_weak();
        actions.on_close_external_picker(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut picker = ui.global::<AppState>().get_external_picker();
            picker.open = false;
            ui.global::<AppState>().set_external_picker(picker);
        });
    }

    // Toggle Auto-launch Windows Default
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_set_auto_launch_default(move |enabled| {
            let mut settings = storage_c.get_settings().unwrap_or_default();
            settings.auto_launch_windows_default = enabled;
            let _ = storage_c.save_settings(&settings);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>().set_auto_launch_windows_default(enabled);
            }
        });
    }

    // Play Local Downloaded File
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_play_local_file(move |path_str| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let p = PathBuf::from(path_str.as_str());
            let title = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Local Video")
                .to_string();

            if builtin_available {
                let mut detail = ui.global::<AppState>().get_detail();
                detail.open = false;
                ui.global::<AppState>().set_detail(detail);

                let mut pstate = ui.global::<AppState>().get_player();
                pstate.open = true;
                pstate.media_id = SharedString::default();
                pstate.title = title.clone().into();
                pstate.subtitle = "Offline Download".into();
                pstate.paused = false;
                pstate.position_secs = 0.0;
                pstate.duration_secs = 0.0;
                pstate.time_text = "00:00 / 00:00".into();
                pstate.has_next_episode = false;
                pstate.status_text = "Loading...".into();
                ui.global::<AppState>().set_player(pstate);

                let cbs = make_playback_callbacks(ui_weak.clone());
                bp.open(path_str.to_string(), title, cbs);
            } else {
                launch_external_for_item(&ui, &storage_c, path_str.as_str(), &title);
            }
        });
    }

    // Built-in Player Controls
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_toggle_pause(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let paused = bp.toggle_pause();
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.paused = paused;
            pstate.status_text = if paused { "Paused" } else { "Playing" }.into();
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_seek(move |target| {
            let Some(_ui) = ui_weak.upgrade() else { return };
            let cbs = make_playback_callbacks(ui_weak.clone());
            bp.seek(target as f64, cbs);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_skip(move |delta| {
            let Some(_ui) = ui_weak.upgrade() else { return };
            let cur = bp.current_position_secs();
            let cbs = make_playback_callbacks(ui_weak.clone());
            bp.seek((cur + delta as f64).max(0.0), cbs);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_set_volume(move |vol| {
            bp.set_volume(vol);
            if let Some(ui) = ui_weak.upgrade() {
                let mut pstate = ui.global::<AppState>().get_player();
                pstate.volume = vol;
                ui.global::<AppState>().set_player(pstate);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_toggle_fullscreen(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.fullscreen = !pstate.fullscreen;
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_close(move || {
            bp.stop();
            if let Some(ui) = ui_weak.upgrade() {
                close_builtin_player_ui(&ui);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_player_next_episode(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur_id = ui.global::<AppState>().get_player().media_id.to_string();
            if let Some(next_ep) = find_next_episode(&storage_c, &cur_id) {
                let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", next_ep.id);
                let display_title = format_item_title(&next_ep);
                record_item_watch(&ui, &storage_c, &next_ep);
                start_builtin_playback(
                    &ui,
                    &ui_weak,
                    &storage_c,
                    &bp,
                    &next_ep,
                    &stream_url,
                    &display_title,
                );
            }
        });
    }

    // Download Media
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_mgr = download_mgr.clone();
        let rt_c = rt.clone();
        actions.on_download_media(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else {
                return;
            };
            let Ok(servers) = storage_c.list_servers() else {
                return;
            };
            let Some(server) = servers.into_iter().find(|s| s.id == item.server_id) else {
                return;
            };
            let settings = storage_c.get_settings().unwrap_or_default();
            let dl_dir = PathBuf::from(&settings.download_dir);

            ui.global::<AppState>()
                .set_status_banner(format!("Downloading '{}'...", item.file_name).into());

            let ui_w = ui_weak.clone();
            let mgr_c = dl_mgr.clone();
            let _guard = rt_c.enter();
            dl_mgr.start_download(item, server, dl_dir, move || {
                let ui_inner = ui_w.clone();
                let mgr_inner = mgr_c.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_inner.upgrade() {
                        refresh_downloads(&ui, &mgr_inner);
                    }
                });
            });
        });
    }

    // Cancel Download
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        actions.on_cancel_download(move |id| {
            dl_mgr.cancel(id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr);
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
        actions.on_save_settings(
            move |tmdb_key, player_path, download_dir, max_depth, auto_launch| {
                let Some(ui) = ui_weak.upgrade() else { return };
                let existing = storage_c.get_settings().unwrap_or_default();
                let settings = AppSettings {
                    tmdb_api_key: tmdb_key.trim().to_string(),
                    player_path: player_path.trim().to_string(),
                    download_dir: if download_dir.trim().is_empty() {
                        AppSettings::default().download_dir
                    } else {
                        download_dir.trim().to_string()
                    },
                    max_crawl_depth: max_depth.clamp(1, 12) as usize,
                    auto_launch_windows_default: auto_launch,
                    custom_players: existing.custom_players,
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
            },
        );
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
                let count =
                    tmdb::enrich_missing_tmdb(&storage_bg, &settings.tmdb_api_key, &items).await;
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
    builtin_player.stop();
    Ok(())
}

fn close_builtin_player_ui(ui: &AppWindow) {
    let mut pstate = ui.global::<AppState>().get_player();
    pstate.open = false;
    pstate.fullscreen = false;
    ui.global::<AppState>().set_player(pstate);
}

fn open_external_picker_modal(ui: &AppWindow, storage: &Storage, item: &MediaItem) {
    let settings = storage.get_settings().unwrap_or_default();
    let apps: Vec<VideoAppItem> = player::discover_video_apps(&settings.custom_players)
        .into_iter()
        .map(|a| VideoAppItem {
            name: a.name.into(),
            path: a.path.into(),
            is_windows_default: a.is_windows_default,
            supports_stream: a.supports_http_stream,
            is_custom: a.is_custom,
        })
        .collect();

    let picker = ExternalPickerState {
        open: true,
        media_id: item.id.clone().into(),
        media_title: format_item_title(item).into(),
        apps: ModelRc::new(VecModel::from(apps)),
    };
    ui.global::<AppState>().set_external_picker(picker);
}

fn format_item_title(item: &MediaItem) -> String {
    match (item.season, item.episode) {
        (Some(s), Some(e)) => format!("{} S{:02}E{:02}", item.title, s, e),
        _ => item.title.clone(),
    }
}

fn record_item_watch(ui: &AppWindow, storage: &Storage, item: &MediaItem) {
    let subtitle = match (item.season, item.episode) {
        (Some(s), Some(e)) => format!("S{:02}E{:02}", s, e),
        _ => item
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| item.extension.clone()),
    };
    let _ = storage.record_watch(&WatchHistoryEntry {
        media_id: item.id.clone(),
        title: item.title.clone(),
        subtitle,
        watched_ts: now_unix_ts(),
    });
    refresh_history(ui, storage);
}

fn launch_external_for_item(ui: &AppWindow, storage: &Storage, url: &str, title: &str) {
    let settings = storage.get_settings().unwrap_or_default();
    match player::launch_external_player(&settings.player_path, url, title) {
        Ok(player_name) => {
            ui.global::<AppState>()
                .set_status_banner(format!("Playing in {player_name}: {title}").into());
        }
        Err(e) => {
            ui.global::<AppState>()
                .set_status_banner(format!("Player error: {e}").into());
        }
    }
}

fn start_builtin_playback(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    storage: &Storage,
    bp: &BuiltinPlayer,
    item: &MediaItem,
    stream_url: &str,
    display_title: &str,
) {
    let mut detail = ui.global::<AppState>().get_detail();
    detail.open = false;
    ui.global::<AppState>().set_detail(detail);

    let has_next = find_next_episode(storage, &item.id).is_some();
    let mut pstate = ui.global::<AppState>().get_player();
    pstate.open = true;
    pstate.media_id = item.id.clone().into();
    pstate.title = display_title.into();
    pstate.subtitle = item.server_name.clone().into();
    pstate.paused = false;
    pstate.position_secs = 0.0;
    pstate.duration_secs = 0.0;
    pstate.time_text = "00:00 / 00:00".into();
    pstate.has_next_episode = has_next;
    pstate.status_text = "Buffering...".into();
    ui.global::<AppState>().set_player(pstate);

    let cbs = make_playback_callbacks(ui_weak.clone());
    bp.open(stream_url.to_string(), display_title.to_string(), cbs);
}

fn make_playback_callbacks(ui_weak: Weak<AppWindow>) -> PlaybackCallbacks {
    let ui_frame = ui_weak.clone();
    let ui_prog = ui_weak.clone();
    let ui_state = ui_weak.clone();
    let ui_end = ui_weak;

    PlaybackCallbacks {
        on_frame: Arc::new(move |pixel_buf| {
            let ui_w = ui_frame.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.frame = Image::from_rgb8(pixel_buf);
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
        on_progress: Arc::new(move |pos, dur| {
            let ui_w = ui_prog.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.position_secs = pos as f32;
                    p.duration_secs = dur as f32;
                    p.time_text = format!("{} / {}", format_duration(pos), format_duration(dur)).into();
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
        on_state: Arc::new(move |_playing, msg| {
            let ui_w = ui_state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.status_text = msg.into();
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
        on_ended: Arc::new(move || {
            let ui_w = ui_end.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.paused = true;
                    p.status_text = "Ended".into();
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
    }
}

fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn find_next_episode(storage: &Storage, current_media_id: &str) -> Option<MediaItem> {
    let current = storage.get_media(current_media_id).ok()??;
    if current.kind != MediaKind::Episode {
        return None;
    }
    let key = current
        .tmdb_key
        .clone()
        .unwrap_or_else(|| format!("tv:{}", current.title.to_lowercase()));

    let mut eps: Vec<MediaItem> = storage
        .list_media()
        .ok()?
        .into_iter()
        .filter(|i| {
            i.kind == MediaKind::Episode
                && i.tmdb_key
                    .as_deref()
                    .unwrap_or(&format!("tv:{}", i.title.to_lowercase()))
                    == key
        })
        .collect();
    eps.sort_by_key(|e| (e.season.unwrap_or(0), e.episode.unwrap_or(0)));

    let idx = eps.iter().position(|e| e.id == current_media_id)?;
    eps.get(idx + 1).cloned()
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

fn load_image(path_opt: Option<&str>) -> (Image, bool) {
    if let Some(path_str) = path_opt {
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
    let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));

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
) -> Vec<(MediaCardData, i64, String)> {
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
        let latest_ts = eps.iter().map(|e| e.added_ts).max().unwrap_or(0);
        let meta = tmdb_map.get(&key);
        let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));

        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| first.title.clone());
        let year = meta
            .and_then(|m| m.release_year.clone())
            .unwrap_or_default();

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

        cards.push((
            MediaCardData {
                id: key.into(),
                title: title.into(),
                subtitle: subtitle.into(),
                kind: "Show".into(),
                quality: first.quality.clone().unwrap_or_default().into(),
                server_name: first.server_name.clone().into(),
                rating: rating.into(),
                poster,
                has_poster,
            },
            latest_ts,
            year,
        ));
    }

    cards
}

fn sort_cards(cards: &mut Vec<(MediaCardData, i64, String)>, sort_mode: &str) {
    match sort_mode {
        "Newest" => cards.sort_by(|a, b| b.1.cmp(&a.1)),
        "Year" => cards.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.title.cmp(&b.0.title))),
        "Rating" => cards.sort_by(|a, b| {
            let ra: f32 = a.0.rating.parse().unwrap_or(0.0);
            let rb: f32 = b.0.rating.parse().unwrap_or(0.0);
            rb.partial_cmp(&ra)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.title.cmp(&b.0.title))
        }),
        _ => cards.sort_by(|a, b| a.0.title.cmp(&b.0.title)),
    }
}

fn refresh_ui_models(ui: &AppWindow, storage: &Storage) {
    let items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);
    let server_list = storage.list_servers().unwrap_or_default();

    let state = ui.global::<AppState>();
    let server_filter = state.get_selected_server_filter().to_string();
    let sort_mode = state.get_sort_mode().to_string();

    let mut filter_opts: Vec<SharedString> = vec!["All Servers".into()];
    for s in &server_list {
        filter_opts.push(s.name.clone().into());
    }
    state.set_server_filter_options(ModelRc::new(VecModel::from(filter_opts)));

    let filtered_items: Vec<&MediaItem> = items
        .iter()
        .filter(|i| server_filter == "All Servers" || i.server_name == server_filter)
        .collect();

    let mut movie_tuples: Vec<(MediaCardData, i64, String)> = filtered_items
        .iter()
        .filter(|i| i.kind != MediaKind::Episode)
        .map(|i| {
            let card = build_movie_card(i, &tmdb_map);
            let y = i.year.map(|y| y.to_string()).unwrap_or_default();
            (card, i.added_ts, y)
        })
        .collect();
    sort_cards(&mut movie_tuples, &sort_mode);
    let movies: Vec<MediaCardData> = movie_tuples.into_iter().map(|t| t.0).collect();

    let filtered_owned: Vec<MediaItem> = filtered_items.into_iter().cloned().collect();
    let mut show_tuples = group_shows(&filtered_owned, &tmdb_map);
    sort_cards(&mut show_tuples, &sort_mode);
    let shows: Vec<MediaCardData> = show_tuples.into_iter().map(|t| t.0).collect();

    // Recent items across all servers
    let all_shows = group_shows(&items, &tmdb_map);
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
                if let Some((card, _, _)) = all_shows.iter().find(|s| s.0.id.as_str() == key) {
                    recent.push(card.clone());
                }
            }
        } else {
            recent.push(build_movie_card(item, &tmdb_map));
        }
    }

    // Build Hero Banner from top movie or show
    let hero = build_hero_data(&sorted_by_time, &tmdb_map);
    state.set_hero(hero);

    let servers: Vec<ServerItemData> = server_list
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

    state.set_recent_items(ModelRc::new(VecModel::from(recent)));
    state.set_movies_list(ModelRc::new(VecModel::from(movies)));
    state.set_shows_list(ModelRc::new(VecModel::from(shows)));
    state.set_servers_list(ModelRc::new(VecModel::from(servers)));

    refresh_history(ui, storage);

    let q = state.get_search_query().to_string();
    update_search_results(ui, storage, &q);
}

fn build_hero_data(
    sorted_items: &[MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
) -> HeroData {
    // Prefer an item that has TMDB backdrop art, else the first item
    let featured = sorted_items
        .iter()
        .find(|i| {
            i.tmdb_key
                .as_deref()
                .and_then(|k| tmdb_map.get(k))
                .and_then(|m| m.backdrop_local_path.as_ref())
                .is_some()
        })
        .or_else(|| sorted_items.first());

    let Some(item) = featured else {
        return HeroData::default();
    };

    let meta = item.tmdb_key.as_deref().and_then(|k| tmdb_map.get(k));
    let (backdrop, has_backdrop) = load_image(
        meta.and_then(|m| {
            m.backdrop_local_path
                .as_deref()
                .or(m.poster_local_path.as_deref())
        }),
    );

    let title = meta
        .map(|m| m.title.clone())
        .unwrap_or_else(|| item.title.clone());

    let mut parts = Vec::new();
    if let Some(y) = meta
        .and_then(|m| m.release_year.clone())
        .or_else(|| item.year.map(|y| y.to_string()))
    {
        parts.push(y);
    }
    if let Some(q) = item.quality.as_deref() {
        parts.push(q.to_string());
    }
    if let Some(r) = meta.and_then(|m| m.rating).filter(|r| *r > 0.0) {
        parts.push(format!("★ {r:.1}"));
    }
    parts.push(item.server_name.clone());

    let is_show = item.kind == MediaKind::Episode;
    let id = if is_show {
        item.tmdb_key
            .clone()
            .unwrap_or_else(|| format!("tv:{}", item.title.to_lowercase()))
    } else {
        item.id.clone()
    };

    HeroData {
        visible: true,
        id: id.into(),
        kind: if is_show { "Show" } else { "Movie" }.into(),
        title: title.into(),
        meta_line: parts.join("  •  ").into(),
        overview: meta.map(|m| m.overview.clone()).unwrap_or_default().into(),
        primary_media_id: item.id.clone().into(),
        backdrop,
        has_backdrop,
    }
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

fn refresh_downloads(ui: &AppWindow, mgr: &DownloadManager) {
    let list: Vec<DownloadItemData> = mgr
        .list_tasks()
        .into_iter()
        .map(|t| {
            let progress = if t.total_bytes > 0 {
                t.downloaded_bytes as f32 / t.total_bytes as f32
            } else {
                0.0
            };
            let size_text = if t.total_bytes > 0 {
                format!(
                    "{} / {}",
                    format_bytes(t.downloaded_bytes),
                    format_bytes(t.total_bytes)
                )
            } else {
                format_bytes(t.downloaded_bytes)
            };
            let (status, is_downloading, is_completed) = match t.status {
                DownloadStatus::Downloading => {
                    (format!("{:.0}%", progress * 100.0), true, false)
                }
                DownloadStatus::Completed => ("Completed".to_string(), false, true),
                DownloadStatus::Cancelled => ("Cancelled".to_string(), false, false),
                DownloadStatus::Failed(e) => (format!("Failed: {e}"), false, false),
            };
            DownloadItemData {
                id: t.id.into(),
                title: t.title.into(),
                file_name: t.file_name.into(),
                progress,
                size_text: size_text.into(),
                status: status.into(),
                is_downloading,
                is_completed,
                dest_path: t.dest_path.to_string_lossy().to_string().into(),
            }
        })
        .collect();

    ui.global::<AppState>()
        .set_downloads_list(ModelRc::new(VecModel::from(list)));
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
    for (s, _, _) in shows {
        if s.title.to_lowercase().contains(&q) || s.server_name.to_lowercase().contains(&q) {
            results.push(s);
        }
    }

    results.sort_by(|a, b| a.title.cmp(&b.title));
    ui.global::<AppState>()
        .set_search_results(ModelRc::new(VecModel::from(results)));
}

fn open_detail_modal(
    ui: &AppWindow,
    storage: &Storage,
    id: &str,
    kind: &str,
    season_override: Option<i32>,
) {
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

        let seasons_set: BTreeSet<i32> = eps.iter().map(|e| e.season.unwrap_or(0) as i32).collect();
        let seasons: Vec<i32> = seasons_set.into_iter().collect();
        let selected_season = season_override
            .filter(|s| seasons.contains(s))
            .unwrap_or_else(|| *seasons.first().unwrap_or(&0));

        let meta = tmdb_map.get(id);
        let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));
        let (backdrop, has_backdrop) =
            load_image(meta.and_then(|m| m.backdrop_local_path.as_deref()));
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
            .filter(|e| e.season.unwrap_or(0) as i32 == selected_season)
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
            backdrop,
            has_backdrop,
            seasons: ModelRc::new(VecModel::from(seasons)),
            selected_season,
            episodes: ModelRc::new(VecModel::from(ep_models)),
        };
        ui.global::<AppState>().set_detail(detail);
    } else if let Ok(Some(item)) = storage.get_media(id) {
        let meta = item.tmdb_key.as_deref().and_then(|k| tmdb_map.get(k));
        let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));
        let (backdrop, has_backdrop) =
            load_image(meta.and_then(|m| m.backdrop_local_path.as_deref()));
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
            backdrop,
            has_backdrop,
            seasons: ModelRc::new(VecModel::from(Vec::<i32>::new())),
            selected_season: 0,
            episodes: ModelRc::new(VecModel::from(Vec::<EpisodeItemData>::new())),
        };
        ui.global::<AppState>().set_detail(detail);
    }
}
