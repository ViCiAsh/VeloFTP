#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod builtin_player;
mod crawler;
mod discord_rpc;
mod downloads;
mod models;
mod parser;
mod player;
mod proxy;
mod sources;
mod storage;
mod stremio;
mod subtitles;
mod tmdb;
mod torrent_addons;
mod torrent_engine;
mod trakt;
mod tray_startup;

use crate::builtin_player::{BuiltinPlayer, MediaTechInfo, PlaybackCallbacks};
use crate::crawler::{crawl_server, now_unix_ts};
use crate::downloads::{DownloadManager, DownloadStatus};
use crate::models::{
    format_bytes, AppSettings, CustomPlayer, CustomPlaylist, MediaCategory, MediaItem, MediaKind,
    ServerConfig, ServerKind, TmdbMetadata, TorrentEpisodeSnapshot, TorrentLibraryEntry,
    TorrentSeasonSnapshot, WatchHistoryEntry,
};
use crate::parser::is_video_file;
use crate::storage::Storage;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::error;
use uuid::Uuid;

slint::include_modules!();

thread_local! {
    static IMAGE_CACHE: RefCell<HashMap<String, Image>> = RefCell::new(HashMap::new());
    static PENDING_POSTER_SLOTS: RefCell<HashMap<String, Vec<(PosterModelSlot, usize)>>> =
        RefCell::new(HashMap::new());
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
enum PosterModelSlot {
    Recent,
    TopRated,
    AnimeSpotlight,
    Watchlist,
    Movies,
    Shows,
    Anime,
    Others,
    PlaylistItems,
}

type ServerHealthMap = Arc<Mutex<HashMap<String, (String, bool)>>>;

fn init_logging_and_crash_hook() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let logs_dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("VeloFTP")
        .join("logs");
    let _ = std::fs::create_dir_all(&logs_dir);

    let crash_dir = logs_dir.clone();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Unknown panic payload".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let bt = std::backtrace::Backtrace::force_capture();
        let ts = now_unix_ts();
        let report = format!(
            "=== VeloFTP Crash Report (ts={ts}) ===\nLocation: {loc}\nMessage: {payload}\nBacktrace:\n{bt}\n\n"
        );
        error!("PANIC at {loc}: {payload}");
        let crash_file = crash_dir.join("crash.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&crash_file)
        {
            use std::io::Write;
            let _ = f.write_all(report.as_bytes());
        }
    }));

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let file_appender = tracing_appender::rolling::daily(&logs_dir, "veloftp.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_writer(non_blocking)
        .try_init();
    Some(guard)
}

fn main() -> Result<(), Box<dyn Error>> {
    let _log_guard = init_logging_and_crash_hook();

    let storage = Storage::open_default()?;
    let rt = Arc::new(tokio::runtime::Runtime::new()?);
    let _ = APP_RT.set(rt.clone());
    let (proxy_port, torrent_sessions, torrent_engine) =
        rt.block_on(proxy::start_proxy(storage.clone()))?;
    let resolved_streams: Arc<Mutex<Vec<crate::stremio::ParsedStream>>> =
        Arc::new(Mutex::new(Vec::new()));
    let pending_stream_play: Arc<Mutex<Option<(usize, bool)>>> = Arc::new(Mutex::new(None));
    let active_torrent_hash: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let builtin_player = BuiltinPlayer::new();
    let builtin_available = BuiltinPlayer::is_available();
    let download_mgr = DownloadManager::new();
    let active_show_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let server_health: ServerHealthMap = Arc::new(Mutex::new(HashMap::new()));
    let browser_stack: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let last_hud_activity = Arc::new(Mutex::new(Instant::now()));
    let completed_dl_toasts: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let toast_epoch = Arc::new(AtomicI64::new(0));
    let sleep_deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let sleep_end_of_ep = Arc::new(AtomicBool::new(false));
    let up_next_cancelled = Arc::new(AtomicBool::new(false));
    let last_auto_sync = Arc::new(Mutex::new(Instant::now()));

    let ui = AppWindow::new()?;
    let _ = APP_UI_WEAK.set(Mutex::new(Some(ui.as_weak())));

    // Initial settings, theme & player state
    {
        let settings = storage.get_settings().unwrap_or_default();
        let theme = ui.global::<Theme>();
        theme.set_preset(settings.theme_preset.clone().into());
        theme.set_accent_override(settings.accent_override.clone().into());
        theme.set_card_density(settings.card_density.clone().into());
        theme.set_corner_style(settings.corner_style.clone().into());
        theme.set_reduced_motion(
            settings
                .reduced_motion
                .unwrap_or_else(detect_os_reduced_motion),
        );

        let state = ui.global::<AppState>();
        state.set_app_version(env!("CARGO_PKG_VERSION").into());
        state.set_app_icon(tray_startup::load_embedded_slint_icon());
        state.set_app_fullscreen(false);
        state.set_tmdb_api_key(settings.tmdb_api_key.clone().into());
        state.set_opensubtitles_api_key(settings.opensubtitles_api_key.clone().into());
        state.set_trakt_client_id(settings.trakt_client_id.clone().into());
        state.set_trakt_client_secret(settings.trakt_client_secret.clone().into());
        state.set_trakt_connected(!settings.trakt_access_token.trim().is_empty());
        state.set_trakt_username(settings.trakt_username.clone().into());
        state.set_trakt_scrobble_enabled(settings.trakt_scrobble_enabled);
        state.set_trakt_auto_sync_startup(settings.trakt_auto_sync_startup);
        state.set_player_path(settings.player_path.clone().into());
        state.set_download_dir(settings.download_dir.clone().into());
        state.set_auto_launch_windows_default(settings.auto_launch_windows_default);
        state.set_max_crawl_depth(settings.max_crawl_depth as i32);
        state.set_builtin_player_available(builtin_available);
        state.set_sub_font_size(settings.sub_font_size);
        let sub_pct = settings.sub_size_pct.clamp(50, 250);
        state.set_sub_size_pct(sub_pct);
        state.set_sub_size_pct_text(sub_pct.to_string().into());
        state.set_sub_bottom_offset(settings.sub_bottom_offset.clamp(12, 240));
        state.set_sub_color(settings.sub_color.clone().into());
        state.set_sub_bg_style(settings.sub_bg_style.clone().into());
        state.set_sub_bold(settings.sub_bold);
        state.set_sub_italic(settings.sub_italic);
        state.set_skip_seconds(settings.skip_seconds);
        state.set_show_skip_intro(settings.show_skip_intro);
        let intro_secs = settings.skip_intro_seconds.clamp(5, 600);
        state.set_skip_intro_seconds(intro_secs);
        state.set_skip_intro_secs_text(intro_secs.to_string().into());
        state.set_show_chapter_markers(settings.show_chapter_markers);
        state.set_autoplay_next(settings.autoplay_next);
        state.set_hw_accel(settings.hw_accel);
        state.set_auto_sync_hours(settings.auto_sync_hours);
        state.set_download_speed_limit(settings.download_speed_limit_mbps);
        state.set_max_concurrent_downloads(settings.max_concurrent_downloads.clamp(1, 6));
        state.set_smart_autoplay_best_stream(settings.smart_autoplay_best_stream);
        state.set_preferred_stream_quality(settings.preferred_stream_quality.clone().into());
        state.set_pref_content_language(settings.pref_content_language.clone().into());
        state.set_pref_favorite_genres(settings.pref_favorite_genres.clone().into());
        state.set_pref_language_chips(build_pref_language_chips(&settings.pref_content_language));
        state.set_pref_genre_chips(build_pref_genre_chips(&settings.pref_favorite_genres));
        state.set_pref_discovery_sort(settings.pref_discovery_sort.clone().into());
        state.set_catalog_sort_mode(settings.pref_discovery_sort.clone().into());
        state.set_cache_size_limit_mb(settings.cache_size_limit_mb);
        let _ = storage.enforce_cache_limit_mb(settings.cache_size_limit_mb);
        state.set_cache_usage_text(format_cache_usage_label(&storage, settings.cache_size_limit_mb).into());
        download_mgr.set_max_concurrent(settings.max_concurrent_downloads.clamp(1, 6) as usize);
        state.set_start_at_startup(settings.start_at_startup);
        state.set_start_minimized(settings.start_minimized);
        state.set_close_to_tray(settings.close_to_tray);
        state.set_last_used_source(settings.last_used_source_label.clone().into());
        state.set_discord_rpc(settings.discord_rpc);
        state.set_preferred_audio_lang(settings.preferred_audio_lang.clone().into());
        state.set_preferred_sub_lang(settings.preferred_sub_lang.clone().into());
        let has_servers = storage
            .list_servers()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        state.set_onboarding_open(!settings.onboarding_completed && !has_servers);
        builtin_player.set_hw_accel(settings.hw_accel);
        download_mgr.set_speed_limit_mbps(settings.download_speed_limit_mbps.max(0) as u64);
        state.set_detected_player("Detecting...".into());

        // Populate the dedicated Downloaded offline library from the Settings download folder
        refresh_offline_videos_async(ui.as_weak(), storage.clone(), rt.clone());
        // Populate Torrent Library grid (with cached local posters + background fetch for missing)
        {
            let cards = build_torrent_library_cards(&storage);
            state.set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
            refresh_library_views(&ui, &storage);
            cache_torrent_library_posters_async(ui.as_weak(), storage.clone(), rt.clone());
        }
        // Populate Addon list
        {
            let addon_items = build_addon_items(&storage);
            state.set_addon_list(ModelRc::new(VecModel::from(addon_items)));
        }
        // Fetch fresh TMDB-first catalogs on every startup using user's Content Preferences
        TMDB_CATALOG_PAGE.store(1, Ordering::Relaxed);
        refresh_tmdb_catalogs_async(ui.as_weak(), storage.clone(), rt.clone(), 1, true);
        // Quietly check GitHub Releases for a newer version in the background
        spawn_update_check(ui.as_weak(), rt.clone(), false);
        // Check Currently Watching shows for newly aired episodes (Windows + in-app notification)
        spawn_currently_watching_release_checker(ui.as_weak(), storage.clone(), rt.clone());
        if !settings.trakt_access_token.trim().is_empty() && settings.trakt_auto_sync_startup {
            let ui_trakt_boot = ui.as_weak();
            rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_trakt_boot.upgrade() {
                        if ui.global::<AppState>().get_trakt_connected()
                            && !ui.global::<AppState>().get_trakt_syncing()
                        {
                            ui.global::<Actions>().invoke_trakt_pull_watched();
                        }
                    }
                });
            });
        }

        let ui_w_init = ui.as_weak();
        let configured_p = settings.player_path.clone();
        rt.spawn_blocking(move || {
            let detected = player::detect_player(&configured_p)
                .map(|p| format!("{} ({})", p.name, p.path.display()))
                .unwrap_or_else(|| "None detected".to_string());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w_init.upgrade() {
                    ui.global::<AppState>().set_detected_player(detected.into());
                }
            });
        });

        let mut pstate = state.get_player();
        pstate.volume = 1.0;
        pstate.brightness = 1.0;
        pstate.speed = 1.0;
        pstate.speed_label = "1.00x".into();
        pstate.aspect_mode = 0;
        pstate.aspect_label = "Fit".into();
        pstate.stereo_mode = 0;
        pstate.stereo_label = "2D".into();
        pstate.hud_visible = true;
        pstate.show_remaining = true;
        pstate.elapsed_text = "00:00".into();
        pstate.remaining_text = "-00:00".into();
        pstate.total_text = "00:00".into();
        pstate.sub_delay_text = "+0.0s".into();
        pstate.ab_label = "Off".into();
        pstate.sleep_timer_label = "Off".into();
        pstate.audio_preset = settings.audio_preset.clone().into();
        state.set_player(pstate);
    }

    ui.global::<AppState>()
        .set_status_banner("Loading library...".into());
    refresh_ui_models_async(
        ui.as_weak(),
        storage.clone(),
        server_health.clone(),
        rt.clone(),
    );
    fetch_unified_discover_catalog_async(
        ui.as_weak(),
        storage.clone(),
        server_health.clone(),
        rt.clone(),
    );

    // Auto-hide Player HUD + Sleep Timer + Up-Next Countdown (500ms tick)
    let hud_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let activity = last_hud_activity.clone();
        let bp_c = builtin_player.clone();
        let storage_c = storage.clone();
        let deadline_c = sleep_deadline.clone();
        let rt_hud = rt.clone();
        hud_timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let mut p = state.get_player();
            if !p.open {
                return;
            }

            // 1. Sleep timer check
            let sleep_hit = {
                let mut dl = deadline_c.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = *dl {
                    if Instant::now() >= t {
                        *dl = None;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if sleep_hit {
                if !p.paused {
                    let paused = bp_c.toggle_pause();
                    p.paused = paused;
                    p.hud_visible = true;
                    p.status_text = "Sleep timer paused playback".into();
                }
                p.sleep_timer_label = "Off".into();
                state.set_player(p);
                return;
            }

            // 2. Up-Next Auto-Play Countdown (final 15s of TV/Anime episodes only)
            let remaining = (p.duration_secs - p.position_secs).max(0.0);
            if p.has_next_episode
                && !p.media_id.is_empty()
                && state.get_autoplay_next()
                && !SLEEP_END_OF_EP.load(Ordering::Relaxed)
                && !UP_NEXT_CANCELLED.load(Ordering::Relaxed)
                && p.duration_secs > 60.0
                && remaining <= 15.0
                && remaining > 0.4
            {
                if !p.up_next_visible {
                    let next_title = find_next_episode(&storage_c, p.media_id.as_str())
                        .map(|next_ep| format_item_title(&next_ep))
                        .or_else(|| {
                            let next_idx = (p.current_episode_index + 1).max(0) as usize;
                            p.season_episodes
                                .row_data(next_idx)
                                .map(|ep| {
                                    if ep.file_name.is_empty() {
                                        ep.label.to_string()
                                    } else {
                                        format!("{} · {}", ep.label, ep.file_name)
                                    }
                                })
                        });
                    if let Some(title) = next_title {
                        p.up_next_title = title.into();
                        p.up_next_visible = true;
                        p.up_next_countdown = remaining.ceil() as i32;
                        state.set_player(p.clone());
                    }
                } else {
                    p.up_next_countdown = remaining.ceil() as i32;
                    state.set_player(p.clone());
                }
            } else if p.up_next_visible
                && (remaining > 16.0 || UP_NEXT_CANCELLED.load(Ordering::Relaxed))
            {
                p.up_next_visible = false;
                state.set_player(p.clone());
            }

            // 2b. AniSkip Intro / Outro Detection (fetches OP/ED intervals once per episode)
            if state.get_show_skip_intro() && p.duration_secs > 60.0 {
                let seg_key = format!("{}|{}", p.title, p.subtitle);
                ensure_aniskip_fetched_async(&seg_key, &p.title, &p.subtitle, &rt_hud);
                let active_seg = lookup_active_aniskip_segment(&seg_key, p.position_secs as f64);
                match active_seg {
                    Some((lbl, end_secs)) => {
                        if !p.skip_segment_visible || p.skip_segment_label.as_str() != lbl.as_str() {
                            p.skip_segment_visible = true;
                            p.skip_segment_label = lbl.into();
                            p.skip_segment_end_secs = end_secs as f32;
                            state.set_player(p.clone());
                        }
                    }
                    None => {
                        if p.skip_segment_visible {
                            p.skip_segment_visible = false;
                            state.set_player(p.clone());
                        }
                    }
                }
            } else if p.skip_segment_visible {
                p.skip_segment_visible = false;
                state.set_player(p.clone());
            }

            // 3. Auto-hide HUD while playing (including Unlock pill in Locked Mode)
            if p.paused && !p.locked {
                if !p.hud_visible {
                    p.hud_visible = true;
                    state.set_player(p);
                }
                return;
            }
            if (p.locked || p.active_drawer == 0)
                && p.hud_visible
                && activity.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= Duration::from_secs(3)
            {
                p.hud_visible = false;
                state.set_player(p);
            }
        });
    }

    // Shared pause/cancel control for live indexing crawls
    let crawl_control = crawler::CrawlControl::default();

    // Scheduled Auto-Sync Timer (checks every 10 minutes)
    let auto_sync_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let last_sync_c = last_auto_sync.clone();
        let crawl_ctrl_c = crawl_control.clone();
        auto_sync_timer.start(TimerMode::Repeated, Duration::from_secs(600), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            let hours = st.get_auto_sync_hours();
            if hours <= 0 || st.get_is_crawling() {
                return;
            }
            let elapsed = last_sync_c.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
            if elapsed >= Duration::from_secs((hours as u64) * 3600) {
                *last_sync_c.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                if let Ok(servers) = storage_c.list_servers() {
                    if !servers.is_empty() {
                        spawn_crawl_task(
                            ui_weak.clone(),
                            storage_c.clone(),
                            health_c.clone(),
                            rt_c.clone(),
                            servers,
                            crawl_ctrl_c.clone(),
                        );
                    }
                }
            }
        });
    }

    let actions = ui.global::<Actions>();
    let discord_rpc = discord_rpc::DiscordRpc::new(ui.global::<AppState>().get_discord_rpc());
    let osd_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let pip_saved_rect: Arc<Mutex<Option<(slint::PhysicalPosition, slint::PhysicalSize, bool)>>> =
        Arc::new(Mutex::new(None));

    // Animated Tab Switching + Fullscreen & Window Controls + Toast Dismiss
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_switch_tab(move |target_tab| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur = ui.global::<AppState>().get_active_tab();
            if cur == target_tab {
                return;
            }
            ui.global::<AppState>().set_active_tab(target_tab);
            trigger_motion_entrance(&ui, true, true);
            if target_tab == 12 {
                refresh_offline_videos_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
            } else if target_tab == 14 {
                if ui.global::<AppState>().get_torrent_trending_items().row_count() == 0 {
                    fetch_torrent_trending_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_toggle_app_fullscreen(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur = ui.global::<AppState>().get_app_fullscreen();
            ui.global::<AppState>().set_app_fullscreen(!cur);
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_win_minimize(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_win_toggle_maximize(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.window().is_maximized();
                ui.window().set_maximized(next);
                ui.global::<AppState>().set_win_maximized(next);
            }
        });
    }
    let tray_available = Arc::new(AtomicBool::new(false));
    {
        let ui_weak = ui.as_weak();
        let bp_c = builtin_player.clone();
        let tray_ok = tray_available.clone();
        let pip_r = pip_saved_rect.clone();
        actions.on_win_close(move || {
            if let Some(ui) = ui_weak.upgrade() {
                bp_c.stop();
                close_builtin_player_ui(&ui, Some(&pip_r));
                if tray_ok.load(Ordering::Relaxed) && ui.global::<AppState>().get_close_to_tray() {
                    let _ = ui.hide();
                    return;
                }
            }
            let _ = slint::quit_event_loop();
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_win_drag(move |dx_logical, dy_logical| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let win = ui.window();
            if win.is_maximized() {
                win.set_maximized(false);
                ui.global::<AppState>().set_win_maximized(false);
                return;
            }
            let sf = win.scale_factor();
            let dx = (dx_logical * sf).round() as i32;
            let dy = (dy_logical * sf).round() as i32;
            if dx != 0 || dy != 0 {
                let pos = win.position();
                win.set_position(slint::PhysicalPosition::new(pos.x + dx, pos.y + dy));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_win_resize(move |dw_logical, dh_logical| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let win = ui.window();
            if win.is_maximized() {
                return;
            }
            let sf = win.scale_factor();
            let dw = (dw_logical * sf).round() as i32;
            let dh = (dh_logical * sf).round() as i32;
            if dw != 0 || dh != 0 {
                let cur = win.size();
                let is_pip = ui.global::<AppState>().get_player().pip_mode;
                let (min_w_log, min_h_log) = if is_pip { (360.0, 202.0) } else { (560.0, 480.0) };
                let min_w = (min_w_log * sf).round() as i32;
                let min_h = (min_h_log * sf).round() as i32;
                let new_w = (cur.width as i32 + dw).max(min_w) as u32;
                let new_h = (cur.height as i32 + dh).max(min_h) as u32;
                win.set_size(slint::PhysicalSize::new(new_w, new_h));
            }
        });
    }
    {
        actions.on_quit_app(move || {
            let _ = slint::quit_event_loop();
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let crawl_ctrl_c = crawl_control.clone();
        actions.on_complete_onboarding(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let theme = ui.global::<Theme>();
            state.set_onboarding_open(false);

            let theme_preset = theme.get_preset().to_string();
            let tmdb_key = state.get_tmdb_api_key().trim().to_string();
            let start_at_startup = state.get_start_at_startup();
            let start_minimized = state.get_start_minimized();
            let close_to_tray = state.get_close_to_tray();

            let storage_bg = storage_c.clone();
            let ui_w = ui_weak.clone();
            let health_bg = health_c.clone();
            let rt_bg = rt_c.clone();
            let crawl_ctrl_bg = crawl_ctrl_c.clone();
            rt_c.spawn_blocking(move || {
                let mut settings = storage_bg.get_settings().unwrap_or_default();
                settings.onboarding_completed = true;
                settings.theme_preset = theme_preset;
                settings.tmdb_api_key = tmdb_key;
                settings.start_at_startup = start_at_startup;
                settings.start_minimized = start_minimized;
                settings.close_to_tray = close_to_tray;
                if let Err(e) = storage_bg.save_settings(&settings) {
                    error!("Failed saving onboarding settings: {e:#}");
                }
                if let Err(e) =
                    tray_startup::set_windows_startup(start_at_startup, settings.start_minimized)
                {
                    error!("Failed updating Windows startup registry: {e:#}");
                }
                if let Ok(servers) = storage_bg.list_servers() {
                    let unindexed: Vec<_> = servers
                        .into_iter()
                        .filter(|s| s.enabled && s.item_count == 0)
                        .collect();
                    if !unindexed.is_empty() {
                        spawn_crawl_task(
                            ui_w,
                            storage_bg,
                            health_bg,
                            rt_bg,
                            unindexed,
                            crawl_ctrl_bg,
                        );
                    }
                }
            });
        });
    }
    {
        actions.on_open_external_url(move |url| {
            let trimmed = url.trim();
            if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
                return;
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let _ = std::process::Command::new("cmd")
                    .args(["/C", "start", "", trimmed])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
            #[cfg(target_os = "macos")]
            {
                let _ = std::process::Command::new("open").arg(trimmed).spawn();
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_dismiss_download_toast(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut t = ui.global::<AppState>().get_download_toast();
            t.open = false;
            ui.global::<AppState>().set_download_toast(t);
        });
    }

    // Search (debounced + off-thread + epoch-guarded so typing never freezes UI)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        let health_c = server_health.clone();
        actions.on_search_changed(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let active_tab = ui.global::<AppState>().get_active_tab();
            match active_tab {
                9 => {
                    // Filter Library (Saved + Currently Watching) in-place
                    refresh_library_views(&ui, &storage_c);
                }
                1 | 2 | 7 | 8 => {
                    // Filter Movies / TV Shows / Anime / Docs & Others in-place
                    refresh_ui_models_async(
                        ui_weak.clone(),
                        storage_c.clone(),
                        health_c.clone(),
                        rt_c.clone(),
                    );
                }
                _ => {
                    // Search tab = TMDB Internet Search
                    update_search_results_async(
                        ui_weak.clone(),
                        storage_c.clone(),
                        query.to_string(),
                        rt_c.clone(),
                    );
                }
            }
        });
    }

    // Torrent Search (debounced + off-thread + epoch-guarded)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_torrent_search_changed(move |query| {
            update_torrent_search_results_async(
                ui_weak.clone(),
                storage_c.clone(),
                query.to_string(),
                rt_c.clone(),
            );
        });
    }

    // Source Filter changed (All | FTP | Torrent) across Movies, TV Shows, Anime, Docs, and Search
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_source_filter_changed(move |_src| {
            let Some(ui) = ui_weak.upgrade() else { return };
            refresh_ui_models_async(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
            );
            if ui.global::<AppState>().get_active_tab() == 3 {
                let q = ui.global::<AppState>().get_search_query().to_string();
                if !q.trim().is_empty() {
                    update_search_results_async(
                        ui_weak.clone(),
                        storage_c.clone(),
                        q,
                        rt_c.clone(),
                    );
                }
            }
        });
    }

    // Filter / Sort / Genre / Unwatched changed (off-thread so 70k+ libraries stay 60fps)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_filter_changed(move |_server_filter, _sort_mode| {
            refresh_ui_models_async(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
            );
            if let Some(ui) = ui_weak.upgrade() {
                trigger_motion_entrance(&ui, false, true);
            }
        });
    }

    // Open Detail Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_c = download_mgr.clone();
        let show_id_ref = active_show_id.clone();
        let rt_c = rt.clone();
        actions.on_open_detail(move |id, kind| {
            let id_str = id.to_string();

            // Check if this is a torrent card (distinctly prefixed "torrent:movie:{id}" / "torrent:tv:{id}")
            if let Some(rest) = id_str.strip_prefix("torrent:") {
                let parts: Vec<&str> = rest.split(':').collect();
                if parts.len() == 2 {
                    if let Ok(tmdb_id) = parts[1].parse::<i32>() {
                        let media_type = parts[0].to_string();
                        let ui_weak_t = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_t.upgrade() {
                                ui.global::<Actions>()
                                    .invoke_open_torrent_detail(tmdb_id, media_type.into());
                            }
                        });
                        return;
                    }
                }
            }

            // Regular media server detail
            if kind == "Show" {
                *show_id_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(id_str.clone());
            } else {
                *show_id_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            open_detail_modal_async(
                ui_weak.clone(),
                storage_c.clone(),
                dl_c.clone(),
                id_str,
                kind.to_string(),
                None,
                rt_c.clone(),
            );
        });
    }

    // Toggle Watchlist ("My List")
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_toggle_watchlist(move |item_key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok(added) = storage_c.toggle_watchlist(item_key.as_str()) {
                let mut detail = ui.global::<AppState>().get_detail();
                if detail.item_key == item_key {
                    detail.in_watchlist = added;
                    ui.global::<AppState>().set_detail(detail);
                }
                refresh_ui_models_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    health_c.clone(),
                    rt_c.clone(),
                );
                ui.global::<AppState>().set_status_banner(
                    if added {
                        "Added to Library"
                    } else {
                        "Removed from Library"
                    }
                    .into(),
                );
            }
        });
    }

    // Library Source Sort Changed (All | FTP First | Torrent First)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_library_sort_changed(move |_sort_mode| {
            let Some(ui) = ui_weak.upgrade() else { return };
            refresh_library_views(&ui, &storage_c);
        });
    }

    // Toggle Currently Watching (FTP item_key or Torrent "torrent:movie:{id}" / "torrent:tv:{id}")
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_toggle_currently_watching(move |raw_key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key = raw_key.to_string();
            let cw_key = format!("cw:{key}");
            if let Ok(added) = storage_c.toggle_watched(&cw_key) {
                if added && key.starts_with("torrent:") {
                    let lib_key = key.trim_start_matches("torrent:").to_string();
                    if storage_c
                        .get_torrent_library_entry(&lib_key)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        let td = ui.global::<AppState>().get_torrent_detail();
                        let cur_key = format!(
                            "{}:{}",
                            if td.is_series { "tv" } else { "movie" },
                            td.tmdb_id
                        );
                        if cur_key == lib_key && td.tmdb_id > 0 {
                            let ts = now_unix_ts();
                            let _ = storage_c.upsert_torrent_library_entry(
                                &crate::models::TorrentLibraryEntry {
                                    key: lib_key.clone(),
                                    tmdb_id: td.tmdb_id as u64,
                                    imdb_id: if td.imdb_id.is_empty() {
                                        None
                                    } else {
                                        Some(td.imdb_id.to_string())
                                    },
                                    media_type: if td.is_series { "tv" } else { "movie" }
                                        .to_string(),
                                    title: td.title.to_string(),
                                    overview: td.overview.to_string(),
                                    poster_path: None,
                                    backdrop_path: None,
                                    release_year: None,
                                    rating: None,
                                    seasons: Vec::new(),
                                    added_ts: ts,
                                    refreshed_ts: 0,
                                },
                            );
                            backfill_trakt_library_metadata_async(
                                ui_weak.clone(),
                                storage_c.clone(),
                                rt_c.clone(),
                            );
                        }
                    }
                }

                if let Ok(mut s) = storage_c.get_settings() {
                    if added {
                        s.library_statuses.insert(key.clone(), "watching".to_string());
                    } else if s.library_statuses.get(&key).map(|v| v.as_str()) == Some("watching") {
                        s.library_statuses.remove(&key);
                    }
                    let _ = storage_c.save_settings(&s);
                }

                let mut detail = ui.global::<AppState>().get_detail();
                if detail.item_key.as_str() == key.as_str() {
                    detail.in_currently_watching = added;
                    if added {
                        detail.library_status = "watching".into();
                    } else if detail.library_status.as_str() == "watching" {
                        detail.library_status = "".into();
                    }
                    ui.global::<AppState>().set_detail(detail);
                }

                let mut td = ui.global::<AppState>().get_torrent_detail();
                let td_key = format!(
                    "torrent:{}:{}",
                    if td.is_series { "tv" } else { "movie" },
                    td.tmdb_id
                );
                if td_key == key {
                    td.in_currently_watching = added;
                    if added {
                        td.library_status = "watching".into();
                    } else if td.library_status.as_str() == "watching" {
                        td.library_status = "".into();
                    }
                    ui.global::<AppState>().set_torrent_detail(td);
                }

                refresh_library_views(&ui, &storage_c);
                ui.global::<AppState>().set_status_banner(
                    if added {
                        "Added to Currently Watching"
                    } else {
                        "Removed from Currently Watching"
                    }
                    .into(),
                );
            }
        });
    }

    // Set Full Watchlist Status (Currently Watching / Plan to Watch / Completed / On Hold / Dropped)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_set_library_status(move |item_key, status| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key = item_key.to_string();
            let st_str = status.to_string();
            if let Ok(mut s) = storage_c.get_settings() {
                if st_str.is_empty() {
                    s.library_statuses.remove(&key);
                } else {
                    s.library_statuses.insert(key.clone(), st_str.clone());
                }
                let _ = storage_c.save_settings(&s);
            }

            // Keep cw:{key} synced when status is "watching"
            let cw_key = format!("cw:{key}");
            let is_watching = st_str == "watching";
            let _ = storage_c.set_watched(&cw_key, is_watching);

            // Update active DetailData if open
            let mut detail = ui.global::<AppState>().get_detail();
            if detail.item_key.as_str() == key.as_str() {
                detail.library_status = st_str.clone().into();
                detail.in_currently_watching = is_watching;
                ui.global::<AppState>().set_detail(detail);
            }

            // Update active TorrentDetailData if open
            let mut td = ui.global::<AppState>().get_torrent_detail();
            let td_key = format!(
                "torrent:{}:{}",
                if td.is_series { "tv" } else { "movie" },
                td.tmdb_id
            );
            if td_key == key {
                td.library_status = st_str.clone().into();
                td.in_currently_watching = is_watching;
                ui.global::<AppState>().set_torrent_detail(td);
            }

            refresh_library_views(&ui, &storage_c);
            let label = match st_str.as_str() {
                "watching" => "Marked as Currently Watching",
                "plan" => "Marked as Plan to Watch",
                "completed" => "Marked as Completed",
                "on_hold" => "Marked as On Hold",
                "dropped" => "Marked as Dropped",
                _ => "Cleared list status",
            };
            ui.global::<AppState>().set_status_banner(label.into());
        });
    }

    // Rate a Movie or Series (1..=10 stars, 0 to clear) and sync to Trakt
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_rate_on_trakt(move |item_key, score| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key = item_key.to_string();
            let rating = score.clamp(0, 10) as u8;
            if let Ok(mut s) = storage_c.get_settings() {
                if rating == 0 {
                    s.user_ratings.remove(&key);
                } else {
                    s.user_ratings.insert(key.clone(), rating);
                }
                let _ = storage_c.save_settings(&s);
            }

            // Build Trakt target from active detail modal
            let mut target_opt: Option<trakt::TraktMediaTarget> = None;

            let mut detail = ui.global::<AppState>().get_detail();
            if detail.item_key.as_str() == key.as_str() {
                detail.user_rating = rating as i32;
                let title = detail.title.to_string();
                let tmdb_id = (detail.tmdb_id > 0).then_some(detail.tmdb_id as u64);
                let is_show = detail.is_show;
                ui.global::<AppState>().set_detail(detail);
                target_opt = Some(if is_show {
                    trakt::TraktMediaTarget::ShowAll {
                        show_tmdb_id: tmdb_id,
                        show_imdb_id: None,
                        show_title: title,
                        show_year: None,
                    }
                } else {
                    trakt::TraktMediaTarget::Movie {
                        tmdb_id,
                        imdb_id: None,
                        title,
                        year: None,
                    }
                });
            }

            let mut td = ui.global::<AppState>().get_torrent_detail();
            let td_key = format!(
                "torrent:{}:{}",
                if td.is_series { "tv" } else { "movie" },
                td.tmdb_id
            );
            if td_key == key {
                td.user_rating = rating as i32;
                let title = td.title.to_string();
                let tmdb_id = (td.tmdb_id > 0).then_some(td.tmdb_id as u64);
                let imdb_id = (!td.imdb_id.is_empty()).then(|| td.imdb_id.to_string());
                let is_series = td.is_series;
                ui.global::<AppState>().set_torrent_detail(td);
                target_opt = Some(if is_series {
                    trakt::TraktMediaTarget::ShowAll {
                        show_tmdb_id: tmdb_id,
                        show_imdb_id: imdb_id,
                        show_title: title,
                        show_year: None,
                    }
                } else {
                    trakt::TraktMediaTarget::Movie {
                        tmdb_id,
                        imdb_id,
                        title,
                        year: None,
                    }
                });
            }

            if rating > 0 {
                ui.global::<AppState>()
                    .set_status_banner(format!("★ Saved {rating}/10 rating").into());
            } else {
                ui.global::<AppState>()
                    .set_status_banner("Cleared rating".into());
            }

            if let Some(target) = target_opt {
                let st_bg = storage_c.clone();
                let ui_w = ui_weak.clone();
                rt_c.spawn(async move {
                    if let Ok(Some(msg)) = trakt::sync_rating(&st_bg, &target, rating).await {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.global::<AppState>().set_status_banner(msg.into());
                            }
                        });
                    }
                });
            }
        });
    }

    // Toggle Watched Badge
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_toggle_watched(move |item_key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok(watched) = storage_c.toggle_watched(item_key.as_str()) {
                let mut detail = ui.global::<AppState>().get_detail();
                let mut synced_via_detail = false;
                if detail.item_key == item_key {
                    detail.is_watched = watched;
                    let tmdb_id = if detail.tmdb_id > 0 {
                        Some(detail.tmdb_id as u64)
                    } else {
                        storage_c
                            .get_tmdb(item_key.as_str())
                            .ok()
                            .flatten()
                            .map(|t| t.tmdb_id)
                    };
                    let title = detail.title.to_string();
                    let is_show = detail.is_show;
                    ui.global::<AppState>().set_detail(detail);

                    let target = if is_show {
                        trakt::TraktMediaTarget::ShowAll {
                            show_tmdb_id: tmdb_id,
                            show_imdb_id: None,
                            show_title: title,
                            show_year: None,
                        }
                    } else {
                        trakt::TraktMediaTarget::Movie {
                            tmdb_id,
                            imdb_id: None,
                            title,
                            year: None,
                        }
                    };
                    spawn_trakt_sync_watched(storage_c.clone(), target, watched);
                    synced_via_detail = true;
                }
                if !synced_via_detail {
                    if let Ok(all_media) = storage_c.list_media() {
                        if let Some(sample) = all_media
                            .into_iter()
                            .find(|m| item_group_key(m) == item_key.as_str())
                        {
                            let tmdb_id = sample
                                .tmdb_key
                                .as_deref()
                                .and_then(|k| storage_c.get_tmdb(k).ok().flatten())
                                .map(|t| t.tmdb_id);
                            let target = if sample.kind == MediaKind::Episode {
                                trakt::TraktMediaTarget::ShowAll {
                                    show_tmdb_id: tmdb_id,
                                    show_imdb_id: None,
                                    show_title: sample.title,
                                    show_year: sample.year.map(|y| y as u32),
                                }
                            } else {
                                trakt::TraktMediaTarget::Movie {
                                    tmdb_id,
                                    imdb_id: None,
                                    title: sample.title,
                                    year: sample.year.map(|y| y as u32),
                                }
                            };
                            spawn_trakt_sync_watched(storage_c.clone(), target, watched);
                        }
                    }
                }
                refresh_ui_models_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    health_c.clone(),
                    rt_c.clone(),
                );
            }
        });
    }

    // Toggle individual FTP Episode Watched (Eye button)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_toggle_ftp_episode_watched(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let ep_key = format!("ep:{}", media_id.as_str());
            if let Ok(new_watched) = storage_c.toggle_watched(&ep_key) {
                if let Ok(Some(item)) = storage_c.get_media(media_id.as_str()) {
                    let target = build_trakt_target_for_ftp_item(&storage_c, &item);
                    spawn_trakt_sync_watched(storage_c.clone(), target, new_watched);
                }
                let mut detail = ui.global::<AppState>().get_detail();
                let eps = detail.episodes.clone();
                let mut updated = Vec::with_capacity(eps.row_count());
                for i in 0..eps.row_count() {
                    if let Some(mut e) = eps.row_data(i) {
                        if e.media_id == media_id {
                            e.watched = new_watched;
                        }
                        updated.push(e);
                    }
                }
                detail.episodes = ModelRc::new(VecModel::from(updated));
                sync_ftp_detail_episode_stats(&mut detail);
                ui.global::<AppState>().set_detail(detail);
            }
        });
    }

    // Mark All Episodes of an FTP Show as Watched / Unwatched
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_mark_ftp_show_all_watched(move |item_key, watched| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key_str = item_key.as_str();
            let _ = storage_c.set_watched(key_str, watched);
            if let Ok(all_media) = storage_c.list_media() {
                let mut first_ep: Option<MediaItem> = None;
                for m in all_media {
                    if item_group_key(&m) == key_str {
                        let _ = storage_c.set_watched(&format!("ep:{}", m.id), watched);
                        if first_ep.is_none() {
                            first_ep = Some(m);
                        }
                    }
                }
                if let Some(sample) = first_ep {
                    let tmdb_id = sample
                        .tmdb_key
                        .as_deref()
                        .and_then(|k| storage_c.get_tmdb(k).ok().flatten())
                        .map(|t| t.tmdb_id);
                    spawn_trakt_sync_watched(
                        storage_c.clone(),
                        trakt::TraktMediaTarget::ShowAll {
                            show_tmdb_id: tmdb_id,
                            show_imdb_id: None,
                            show_title: sample.title,
                            show_year: sample.year.map(|y| y as u32),
                        },
                        watched,
                    );
                }
            }
            let mut detail = ui.global::<AppState>().get_detail();
            if detail.item_key == item_key {
                detail.is_watched = watched;
                let eps = detail.episodes.clone();
                let mut updated = Vec::with_capacity(eps.row_count());
                for i in 0..eps.row_count() {
                    if let Some(mut e) = eps.row_data(i) {
                        e.watched = watched;
                        updated.push(e);
                    }
                }
                detail.episodes = ModelRc::new(VecModel::from(updated));
                sync_ftp_detail_episode_stats(&mut detail);
                ui.global::<AppState>().set_detail(detail);
            }
            ui.global::<AppState>().set_status_banner(
                if watched {
                    "Marked all episodes as watched"
                } else {
                    "Reset watched status for all episodes"
                }
                .into(),
            );
            refresh_ui_models_async(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
            );
        });
    }

    // Mark Range of Episodes in Active Season of an FTP Show as Watched
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_mark_ftp_episodes_range_watched(move |item_key, season, from_ep, to_ep| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (lo, hi) = if from_ep <= to_ep {
                (from_ep.max(0), to_ep.max(0))
            } else {
                (to_ep.max(0), from_ep.max(0))
            };
            let key_str = item_key.as_str();
            let mut count = 0usize;
            let mut ep_nums: Vec<u32> = Vec::new();
            let mut sample_item: Option<MediaItem> = None;
            if let Ok(all_media) = storage_c.list_media() {
                for m in all_media {
                    if item_group_key(&m) == key_str
                        && m.season.unwrap_or(1) as i32 == season
                    {
                        let ep_n = m.episode.unwrap_or(0) as i32;
                        if ep_n >= lo && ep_n <= hi {
                            let _ = storage_c.set_watched(&format!("ep:{}", m.id), true);
                            ep_nums.push(ep_n as u32);
                            if sample_item.is_none() {
                                sample_item = Some(m);
                            }
                            count += 1;
                        }
                    }
                }
            }
            if let Some(sample) = sample_item {
                let tmdb_id = sample
                    .tmdb_key
                    .as_deref()
                    .and_then(|k| storage_c.get_tmdb(k).ok().flatten())
                    .map(|t| t.tmdb_id);
                spawn_trakt_sync_watched(
                    storage_c.clone(),
                    trakt::TraktMediaTarget::ShowEpisodeRange {
                        show_tmdb_id: tmdb_id,
                        show_imdb_id: None,
                        show_title: sample.title,
                        show_year: sample.year.map(|y| y as u32),
                        season: season.max(0) as u32,
                        episodes: ep_nums,
                    },
                    true,
                );
            }
            let mut detail = ui.global::<AppState>().get_detail();
            if detail.item_key == item_key {
                let eps = detail.episodes.clone();
                let mut updated = Vec::with_capacity(eps.row_count());
                for i in 0..eps.row_count() {
                    if let Some(mut e) = eps.row_data(i) {
                        if e.season == season && e.episode >= lo && e.episode <= hi {
                            e.watched = true;
                        }
                        updated.push(e);
                    }
                }
                detail.episodes = ModelRc::new(VecModel::from(updated));
                sync_ftp_detail_episode_stats(&mut detail);
                ui.global::<AppState>().set_detail(detail);
            }
            ui.global::<AppState>().set_status_banner(
                format!("Marked {count} episode(s) (S{season} E{lo}–E{hi}) as watched").into(),
            );
        });
    }

    // Toggle Torrent Movie Watched
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_toggle_torrent_movie_watched(move |tmdb_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur_detail = ui.global::<AppState>().get_torrent_detail();
            if !cur_detail.is_series && cur_detail.tmdb_id == tmdb_id && cur_detail.is_unreleased {
                ui.global::<AppState>()
                    .set_status_banner("Cannot mark an unreleased movie as watched".into());
                return;
            }
            let key = format!("movie:{tmdb_id}");
            let cur = storage_c
                .get_torrent_progress(&key)
                .ok()
                .flatten()
                .map(|p| p.watched)
                .unwrap_or(false);
            let next = !cur;
            let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                key,
                position_secs: 0.0,
                duration_secs: 0.0,
                watched: next,
                updated_ts: now_unix_ts(),
            });
            let mut detail = ui.global::<AppState>().get_torrent_detail();
            if !detail.is_series && detail.tmdb_id == tmdb_id {
                detail.is_watched = next;
                let imdb = (!detail.imdb_id.is_empty()).then(|| detail.imdb_id.to_string());
                let title = detail.title.to_string();
                ui.global::<AppState>().set_torrent_detail(detail);
                spawn_trakt_sync_watched(
                    storage_c.clone(),
                    trakt::TraktMediaTarget::Movie {
                        tmdb_id: Some(tmdb_id as u64),
                        imdb_id: imdb,
                        title,
                        year: None,
                    },
                    next,
                );
            }
            let cards = build_torrent_library_cards(&storage_c);
            ui.global::<AppState>()
                .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
            refresh_library_views(&ui, &storage_c);
            refresh_history(&ui, &storage_c);
        });
    }

    // Toggle Individual Torrent Episode Watched (Eye button)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_toggle_torrent_episode_watched(move |tmdb_id, season, episode| {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Block marking unreleased episodes as watched
            {
                let d = ui.global::<AppState>().get_torrent_detail();
                if d.is_series && d.tmdb_id == tmdb_id {
                    let eps = d.episodes.clone();
                    for i in 0..eps.row_count() {
                        if let Some(e) = eps.row_data(i) {
                            if e.season == season && e.episode == episode && e.is_unreleased {
                                ui.global::<AppState>().set_status_banner(
                                    "Cannot mark an unreleased episode as watched".into(),
                                );
                                return;
                            }
                        }
                    }
                }
            }
            let pkey = format!("tv:{tmdb_id}:{season}:{episode}");
            let existing = storage_c.get_torrent_progress(&pkey).ok().flatten();
            let next = !existing.as_ref().map(|p| p.watched).unwrap_or(false);
            let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                key: pkey,
                position_secs: if next {
                    existing.as_ref().map(|p| p.position_secs).unwrap_or(0.0)
                } else {
                    0.0
                },
                duration_secs: existing.as_ref().map(|p| p.duration_secs).unwrap_or(0.0),
                watched: next,
                updated_ts: now_unix_ts(),
            });
            let mut detail = ui.global::<AppState>().get_torrent_detail();
            if detail.is_series && detail.tmdb_id == tmdb_id {
                let imdb = (!detail.imdb_id.is_empty()).then(|| detail.imdb_id.to_string());
                let show_title = detail.title.to_string();
                spawn_trakt_sync_watched(
                    storage_c.clone(),
                    trakt::TraktMediaTarget::Episode {
                        show_tmdb_id: Some(tmdb_id as u64),
                        show_imdb_id: imdb,
                        show_title,
                        show_year: None,
                        season: season.max(0) as u32,
                        episode: episode.max(0) as u32,
                    },
                    next,
                );
                let eps = current_torrent_all_episodes(&detail.episodes);
                let mut updated = Vec::with_capacity(eps.len());
                for mut e in eps {
                    if e.season == season && e.episode == episode {
                        e.watched = next;
                        if !next {
                            e.progress = 0.0;
                        }
                    }
                    updated.push(e);
                }
                set_torrent_detail_episodes(&ui, &mut detail, updated);
                let show_watched =
                    recompute_torrent_show_watched(&storage_c, tmdb_id as u64, None);
                detail.is_watched = show_watched;
                ui.global::<AppState>().set_torrent_detail(detail);
            } else {
                let _ = recompute_torrent_show_watched(&storage_c, tmdb_id as u64, None);
            }
            let cards = build_torrent_library_cards(&storage_c);
            ui.global::<AppState>()
                .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
            refresh_library_views(&ui, &storage_c);
            refresh_history(&ui, &storage_c);
        });
    }

    // Mark All Episodes of a Torrent Show as Watched / Unwatched
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_mark_torrent_show_all_watched(move |tmdb_id, watched| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let lib_key = format!("tv:{tmdb_id}");
            let ts = now_unix_ts();

            // Mark show-level watched status so Library cards immediately reflect it
            let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                key: lib_key.clone(),
                position_secs: 0.0,
                duration_secs: 0.0,
                watched,
                updated_ts: ts,
            });

            // Mark all released episodes in saved library snapshot (across all seasons)
            if let Ok(Some(entry)) = storage_c.get_torrent_library_entry(&lib_key) {
                for s in &entry.seasons {
                    for ep in &s.episodes {
                        if watched && is_date_unreleased(ep.air_date.as_deref()) {
                            continue;
                        }
                        let pkey = format!("tv:{tmdb_id}:{}:{}", ep.season_number, ep.episode_number);
                        let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                            key: pkey,
                            position_secs: 0.0,
                            duration_secs: 0.0,
                            watched,
                            updated_ts: ts,
                        });
                    }
                }
            }

            // Also mark all currently loaded episodes in the modal
            let mut detail = ui.global::<AppState>().get_torrent_detail();
            if detail.is_series && detail.tmdb_id == tmdb_id {
                let imdb = (!detail.imdb_id.is_empty()).then(|| detail.imdb_id.to_string());
                let show_title = detail.title.to_string();
                spawn_trakt_sync_watched(
                    storage_c.clone(),
                    trakt::TraktMediaTarget::ShowAll {
                        show_tmdb_id: Some(tmdb_id as u64),
                        show_imdb_id: imdb,
                        show_title,
                        show_year: None,
                    },
                    watched,
                );
                detail.is_watched = watched;
                let eps = current_torrent_all_episodes(&detail.episodes);
                let mut updated = Vec::with_capacity(eps.len());
                for mut e in eps {
                    if watched && e.is_unreleased {
                        updated.push(e);
                        continue;
                    }
                    let pkey = format!("tv:{tmdb_id}:{}:{}", e.season, e.episode);
                    let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                        key: pkey,
                        position_secs: 0.0,
                        duration_secs: 0.0,
                        watched,
                        updated_ts: ts,
                    });
                    e.watched = watched;
                    if !watched {
                        e.progress = 0.0;
                    }
                    updated.push(e);
                }
                set_torrent_detail_episodes(&ui, &mut detail, updated);
                ui.global::<AppState>().set_torrent_detail(detail);
            }

            let cards = build_torrent_library_cards(&storage_c);
            ui.global::<AppState>()
                .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
            refresh_library_views(&ui, &storage_c);
            refresh_history(&ui, &storage_c);
            ui.global::<AppState>().set_status_banner(
                if watched {
                    "Marked all episodes as watched"
                } else {
                    "Reset watched status for all episodes"
                }
                .into(),
            );
        });
    }

    // Mark Range of Episodes in Active Season of a Torrent Show as Watched
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_mark_torrent_episodes_range_watched(move |tmdb_id, season, from_ep, to_ep| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let (lo, hi) = if from_ep <= to_ep {
                (from_ep.max(0), to_ep.max(0))
            } else {
                (to_ep.max(0), from_ep.max(0))
            };
            let ts = now_unix_ts();
            let mut count = 0usize;

            let mut detail = ui.global::<AppState>().get_torrent_detail();
            if detail.is_series && detail.tmdb_id == tmdb_id {
                let imdb = (!detail.imdb_id.is_empty()).then(|| detail.imdb_id.to_string());
                let show_title = detail.title.to_string();
                let mut synced_eps: Vec<u32> = Vec::new();
                let eps = current_torrent_all_episodes(&detail.episodes);
                let mut updated = Vec::with_capacity(eps.len());
                for mut e in eps {
                    if !e.is_unreleased
                        && e.season == season
                        && e.episode >= lo
                        && e.episode <= hi
                    {
                        let pkey = format!("tv:{tmdb_id}:{}:{}", e.season, e.episode);
                        let _ = storage_c.upsert_torrent_progress(
                            &crate::models::TorrentProgress {
                                key: pkey,
                                position_secs: 0.0,
                                duration_secs: 0.0,
                                watched: true,
                                updated_ts: ts,
                            },
                        );
                        e.watched = true;
                        synced_eps.push(e.episode as u32);
                        count += 1;
                    }
                    updated.push(e);
                }
                set_torrent_detail_episodes(&ui, &mut detail, updated);
                ui.global::<AppState>().set_torrent_detail(detail);
                if !synced_eps.is_empty() {
                    spawn_trakt_sync_watched(
                        storage_c.clone(),
                        trakt::TraktMediaTarget::ShowEpisodeRange {
                            show_tmdb_id: Some(tmdb_id as u64),
                            show_imdb_id: imdb,
                            show_title,
                            show_year: None,
                            season: season.max(0) as u32,
                            episodes: synced_eps,
                        },
                        true,
                    );
                }
            }
            refresh_history(&ui, &storage_c);
            ui.global::<AppState>().set_status_banner(
                format!("Marked {count} episode(s) (S{season} E{lo}–E{hi}) as watched").into(),
            );
        });
    }

    // Select Season in Detail Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_c = download_mgr.clone();
        let show_id_ref = active_show_id.clone();
        let rt_c = rt.clone();
        actions.on_select_season(move |season| {
            let maybe_id = show_id_ref.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(show_id) = maybe_id {
                open_detail_modal_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    dl_c.clone(),
                    show_id,
                    "Show".to_string(),
                    Some(season),
                    rt_c.clone(),
                );
            }
        });
    }

    // Close Detail Modal
    {
        let ui_weak = ui.as_weak();
        actions.on_close_detail(move || {
            DETAIL_OPEN_EPOCH.fetch_add(1, Ordering::SeqCst);
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut detail = ui.global::<AppState>().get_detail();
            detail.open = false;
            ui.global::<AppState>().set_detail(detail);
        });
    }

    // Close Torrent Detail Modal
    {
        let ui_weak = ui.as_weak();
        actions.on_close_torrent_detail(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut detail = ui.global::<AppState>().get_torrent_detail();
            detail.open = false;
            ui.global::<AppState>().set_torrent_detail(detail);
        });
    }

    // Toggle Torrent Library (Add/Remove)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_toggle_torrent_library(move |tmdb_id, media_type, _title| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key = format!("{}:{}", media_type, tmdb_id);
            let mut tmdb_key = ui.global::<AppState>().get_tmdb_api_key().to_string();
            if tmdb_key.trim().is_empty() {
                tmdb_key = storage_c
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
            }
            if tmdb_key.trim().is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("Configure a TMDB API key in Settings first".into());
                return;
            }

            let ui_weak_bg = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let type_str = if media_type == "tv" { "tv" } else { "movie" }.to_string();

            rt_c.spawn(async move {
                if matches!(storage_bg.get_torrent_library_entry(&key), Ok(Some(_))) {
                    return;
                }

                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                else {
                    return;
                };

                let tmdb_api_base = "https://api.themoviedb.org/3";
                let url = format!(
                    "{}/{}/{}?append_to_response=external_ids",
                    tmdb_api_base, type_str, tmdb_id
                );

                let resp = match tmdb::send_tmdb_get(&client, &url, &tmdb_key).await {
                    Ok(r) if r.status().is_success() => r,
                    _ => return,
                };

                let posters_dir = storage_bg.posters_dir();

                if type_str == "movie" {
                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct MovieDetail {
                        id: u64,
                        title: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        release_date: Option<String>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<MovieDetail>().await else { return };
                    if let Some(ref p) = det.poster_path {
                        let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await;
                    }
                    if let Some(ref b) = det.backdrop_path {
                        let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w780", b).await;
                    }

                    let entry = TorrentLibraryEntry {
                        key: format!("movie:{}", det.id),
                        tmdb_id: det.id,
                        imdb_id: det.external_ids.and_then(|e| e.imdb_id),
                        media_type: "movie".to_string(),
                        title: det.title,
                        overview: det.overview,
                        poster_path: det.poster_path,
                        backdrop_path: det.backdrop_path,
                        release_year: det
                            .release_date
                            .and_then(|d| d.get(..4).map(|y| y.to_string())),
                        rating: det.vote_average,
                        seasons: vec![],
                        added_ts: chrono::Utc::now().timestamp(),
                        refreshed_ts: chrono::Utc::now().timestamp(),
                    };
                    let _ = storage_bg.upsert_torrent_library_entry(&entry);
                } else {
                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeasonBrief {
                        season_number: u32,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeriesDetail {
                        id: u64,
                        name: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        first_air_date: Option<String>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        seasons: Vec<SeasonBrief>,
                        #[serde(default)]
                        number_of_seasons: Option<u32>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<SeriesDetail>().await else { return };
                    if let Some(ref p) = det.poster_path {
                        let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await;
                    }
                    if let Some(ref b) = det.backdrop_path {
                        let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w780", b).await;
                    }

                    let season_nums: Vec<u32> = if !det.seasons.is_empty() {
                        det.seasons.iter().map(|s| s.season_number).collect()
                    } else {
                        (1..=det.number_of_seasons.unwrap_or(1)).collect()
                    };

                    let mut seasons = Vec::new();
                    for s in season_nums {
                        let season_url = format!("{}/tv/{}/season/{}", tmdb_api_base, det.id, s);
                        let Ok(season_resp) =
                            tmdb::send_tmdb_get(&client, &season_url, &tmdb_key).await
                        else {
                            continue;
                        };
                        if !season_resp.status().is_success() {
                            continue;
                        }
                        #[derive(serde::Deserialize)]
                        struct SeasonResp {
                            #[serde(default)]
                            episodes: Vec<EpisodeResp>,
                        }
                        #[derive(serde::Deserialize)]
                        struct EpisodeResp {
                            #[serde(default)]
                            name: String,
                            #[serde(default)]
                            overview: String,
                            #[serde(default)]
                            season_number: u32,
                            #[serde(default)]
                            episode_number: u32,
                            #[serde(default)]
                            air_date: Option<String>,
                        }
                        if let Ok(season) = season_resp.json::<SeasonResp>().await {
                            let episodes = season
                                .episodes
                                .into_iter()
                                .map(|ep| TorrentEpisodeSnapshot {
                                    season_number: ep.season_number,
                                    episode_number: ep.episode_number,
                                    name: ep.name,
                                    overview: ep.overview,
                                    air_date: ep.air_date,
                                })
                                .collect();
                            seasons.push(TorrentSeasonSnapshot {
                                season_number: s,
                                episodes,
                            });
                        }
                    }

                    let entry = TorrentLibraryEntry {
                        key: format!("tv:{}", det.id),
                        tmdb_id: det.id,
                        imdb_id: det.external_ids.and_then(|e| e.imdb_id),
                        media_type: "tv".to_string(),
                        title: det.name,
                        overview: det.overview,
                        poster_path: det.poster_path,
                        backdrop_path: det.backdrop_path,
                        release_year: det
                            .first_air_date
                            .and_then(|d| d.get(..4).map(|y| y.to_string())),
                        rating: det.vote_average,
                        seasons,
                        added_ts: chrono::Utc::now().timestamp(),
                        refreshed_ts: chrono::Utc::now().timestamp(),
                    };
                    let _ = storage_bg.upsert_torrent_library_entry(&entry);
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        let mut detail = ui.global::<AppState>().get_torrent_detail();
                        detail.in_library = true;
                        ui.global::<AppState>().set_torrent_detail(detail);
                        let cards = build_torrent_library_cards(&storage_bg);
                        ui.global::<AppState>()
                            .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                        refresh_library_views(&ui, &storage_bg);
                        ui.global::<AppState>()
                            .set_status_banner("Added to Library".into());
                    }
                });
            });
        });
    }

    // Remove Torrent Library Entry
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_remove_torrent_library_entry(move |key, remove_progress| {
            let ui_weak = ui_weak.clone();
            let storage_c = storage_c.clone();

            let _ = storage_c.delete_torrent_library_entry(&key);

            if remove_progress {
                let _ = storage_c.delete_torrent_progress_for_title(
                    key.split(':')
                        .nth(1)
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0),
                    key.split(':').next().unwrap_or("movie"),
                );
            }

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut detail = ui.global::<AppState>().get_torrent_detail();
                    let detail_key = format!(
                        "{}:{}",
                        if detail.is_series { "tv" } else { "movie" },
                        detail.tmdb_id
                    );
                    if detail_key == key.as_str() {
                        detail.in_library = false;
                        ui.global::<AppState>().set_torrent_detail(detail);
                    }
                    let cards = build_torrent_library_cards(&storage_c);
                    ui.global::<AppState>()
                        .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                    refresh_library_views(&ui, &storage_c);
                }
            });
        });
    }

    // Refresh Torrent Library Title (background refresh of opened title)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_refresh_torrent_library_title(move |key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key_str = key.to_string();
            let mut tmdb_key = ui.global::<AppState>().get_tmdb_api_key().to_string();
            if tmdb_key.trim().is_empty() {
                tmdb_key = storage_c
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
            }
            if tmdb_key.trim().is_empty() {
                return;
            }

            let storage_bg = storage_c.clone();
            rt_c.spawn(async move {
                let parts: Vec<&str> = key_str.split(':').collect();
                if parts.len() != 2 {
                    return;
                }
                let media_type = parts[0];
                let Ok(tmdb_id) = parts[1].parse::<u64>() else { return };

                let Ok(Some(existing)) = storage_bg.get_torrent_library_entry(&key_str) else {
                    return;
                };

                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                else {
                    return;
                };

                let tmdb_api_base = "https://api.themoviedb.org/3";
                let type_str = if media_type == "tv" { "tv" } else { "movie" };
                let url = format!(
                    "{}/{}/{}?append_to_response=external_ids",
                    tmdb_api_base, type_str, tmdb_id
                );

                let resp = match tmdb::send_tmdb_get(&client, &url, &tmdb_key).await {
                    Ok(r) if r.status().is_success() => r,
                    _ => return,
                };

                let mut new_seasons = Vec::new();
                let new_title;
                let new_overview;
                let new_imdb_id;
                let new_poster;
                let new_backdrop;
                let new_year;
                let new_rating;

                if type_str == "movie" {
                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct MovieDetail {
                        title: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        release_date: Option<String>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<MovieDetail>().await else { return };
                    new_title = det.title;
                    new_overview = det.overview;
                    new_imdb_id = det.external_ids.and_then(|e| e.imdb_id);
                    new_poster = det.poster_path;
                    new_backdrop = det.backdrop_path;
                    new_year = det
                        .release_date
                        .and_then(|d| d.get(..4).map(|y| y.to_string()));
                    new_rating = det.vote_average;
                } else {
                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeasonBrief {
                        season_number: u32,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeriesDetail {
                        name: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        first_air_date: Option<String>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        seasons: Vec<SeasonBrief>,
                        #[serde(default)]
                        number_of_seasons: Option<u32>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<SeriesDetail>().await else { return };
                    new_title = det.name;
                    new_overview = det.overview;
                    new_imdb_id = det.external_ids.and_then(|e| e.imdb_id);
                    new_poster = det.poster_path;
                    new_backdrop = det.backdrop_path;
                    new_year = det
                        .first_air_date
                        .and_then(|d| d.get(..4).map(|y| y.to_string()));
                    new_rating = det.vote_average;

                    let season_nums: Vec<u32> = if !det.seasons.is_empty() {
                        det.seasons.iter().map(|s| s.season_number).collect()
                    } else {
                        (1..=det.number_of_seasons.unwrap_or(1)).collect()
                    };
                    for s in season_nums {
                        let season_url = format!("{}/tv/{}/season/{}", tmdb_api_base, tmdb_id, s);
                        let Ok(season_resp) =
                            tmdb::send_tmdb_get(&client, &season_url, &tmdb_key).await
                        else {
                            continue;
                        };
                        if !season_resp.status().is_success() {
                            continue;
                        }
                        #[derive(serde::Deserialize)]
                        struct SeasonResp {
                            #[serde(default)]
                            episodes: Vec<EpisodeResp>,
                        }
                        #[derive(serde::Deserialize)]
                        struct EpisodeResp {
                            #[serde(default)]
                            name: String,
                            #[serde(default)]
                            overview: String,
                            #[serde(default)]
                            season_number: u32,
                            #[serde(default)]
                            episode_number: u32,
                            #[serde(default)]
                            air_date: Option<String>,
                        }
                        if let Ok(season) = season_resp.json::<SeasonResp>().await {
                            let episodes = season
                                .episodes
                                .into_iter()
                                .map(|ep| TorrentEpisodeSnapshot {
                                    season_number: ep.season_number,
                                    episode_number: ep.episode_number,
                                    name: ep.name,
                                    overview: ep.overview,
                                    air_date: ep.air_date,
                                })
                                .collect();
                            new_seasons.push(TorrentSeasonSnapshot {
                                season_number: s,
                                episodes,
                            });
                        }
                    }
                }

                let entry = TorrentLibraryEntry {
                    key: key_str.clone(),
                    tmdb_id,
                    imdb_id: new_imdb_id,
                    media_type: media_type.to_string(),
                    title: new_title,
                    overview: new_overview,
                    poster_path: new_poster,
                    backdrop_path: new_backdrop,
                    release_year: new_year,
                    rating: new_rating,
                    seasons: if type_str == "tv" && !new_seasons.is_empty() {
                        new_seasons
                    } else {
                        existing.seasons
                    },
                    added_ts: existing.added_ts,
                    refreshed_ts: chrono::Utc::now().timestamp(),
                };
                let _ = storage_bg.upsert_torrent_library_entry(&entry);
            });
        });
    }

    // Select Stream (built-in player or external player, with P2P warning gate)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp_c = builtin_player.clone();
        let rt_c = rt.clone();
        let sessions_c = torrent_sessions.clone();
        let engine_c = torrent_engine.clone();
        let resolved_c = resolved_streams.clone();
        let pending_c = pending_stream_play.clone();
        let active_hash_c = active_torrent_hash.clone();
        actions.on_select_stream(move |stream_index, external_player| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let idx = stream_index.max(0) as usize;

            let stream_opt = {
                let guard = resolved_c.lock().unwrap_or_else(|e| e.into_inner());
                guard.get(idx).cloned()
            };
            let Some(stream) = stream_opt else {
                ui.global::<AppState>()
                    .set_status_banner("Selected stream is no longer available".into());
                return;
            };
            if !stream.is_supported() {
                ui.global::<AppState>()
                    .set_status_banner("Unsupported stream source".into());
                return;
            }

            // Show P2P warning once before starting a P2P torrent stream
            if stream.is_p2p() {
                let acknowledged = storage_c
                    .get_torrent_settings()
                    .map(|s| s.p2p_warning_acknowledged)
                    .unwrap_or(false);
                if !acknowledged {
                    *pending_c.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((idx, external_player));
                    ui.global::<AppState>().set_p2p_warning_open(true);
                    return;
                }
            }

            let addon_lbl = stream
                .addon_name
                .as_deref()
                .or(stream.addon_id.as_deref())
                .unwrap_or("Addon");
            record_last_used_source(&ui, &storage_c, &format!("Torrent · {addon_lbl}"), 1);

            launch_torrent_stream(
                &ui,
                &ui_weak,
                &storage_c,
                &bp_c,
                &rt_c,
                &sessions_c,
                &engine_c,
                &active_hash_c,
                proxy_port,
                builtin_available,
                stream,
                external_player,
            );
        });
    }

    // Download Torrent Stream (Direct HTTP or P2P via local torrent proxy into Downloads tab)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        let sessions_c = torrent_sessions.clone();
        let resolved_c = resolved_streams.clone();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_download_torrent_stream(move |stream_index| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let idx = stream_index.max(0) as usize;
            let stream_opt = {
                let guard = resolved_c.lock().unwrap_or_else(|e| e.into_inner());
                guard.get(idx).cloned()
            };
            let Some(stream) = stream_opt else {
                ui.global::<AppState>()
                    .set_status_banner("Selected stream is no longer available".into());
                return;
            };
            if !stream.is_supported() {
                ui.global::<AppState>()
                    .set_status_banner("Cannot download unsupported stream".into());
                return;
            }

            let addon_lbl = stream
                .addon_name
                .as_deref()
                .or(stream.addon_id.as_deref())
                .unwrap_or("Torrent")
                .to_string();
            record_last_used_source(&ui, &storage_c, &format!("Torrent · {addon_lbl}"), 1);

            let token = crate::proxy::create_playback_token(
                &sessions_c,
                stream.source.clone(),
                stream.behavior_hints.clone(),
            );
            let media_url = format!("http://127.0.0.1:{proxy_port}/torrent-playback/{token}");

            let picker_title = ui.global::<AppState>().get_stream_picker_title().to_string();
            let clean_title = if !picker_title.trim().is_empty() {
                picker_title.trim().to_string()
            } else {
                "Torrent Video".to_string()
            };
            let file_name = format!("{clean_title}.mkv");
            let ext = "mkv".to_string();
            let q_tier = stream.quality_tier();

            let dl_id = format!("torrent-dl:{token}");
            let item = MediaItem {
                id: dl_id,
                server_id: "torrent".to_string(),
                server_name: addon_lbl.clone(),
                remote_path: media_url,
                file_name,
                extension: ext,
                size_bytes: 0,
                kind: MediaKind::Movie,
                category: MediaCategory::Movie,
                title: clean_title.clone(),
                year: None,
                season: None,
                episode: None,
                quality: if q_tier.is_empty() { None } else { Some(q_tier.to_string()) },
                tmdb_key: None,
                sidecar_subtitle_path: None,
                added_ts: now_unix_ts(),
            };
            let server = ServerConfig {
                id: "torrent".to_string(),
                name: addon_lbl,
                kind: ServerKind::HttpIndex,
                host_or_url: "127.0.0.1".to_string(),
                port: Some(proxy_port),
                root_path: "/".to_string(),
                username: None,
                password: None,
                exclude_folders: String::new(),
                enabled: true,
                last_indexed_ts: None,
                item_count: 0,
            };
            let settings = storage_c.get_settings().unwrap_or_default();
            let dl_dir = PathBuf::from(&settings.download_dir);

            let ui_w = ui_weak.clone();
            let mgr_c = dl_mgr.clone();
            let done_cb = done_set.clone();
            let epoch_cb = epoch_c.clone();
            let _guard = rt_c.enter();
            dl_mgr.start_download(item, server, dl_dir, move || {
                let ui_inner = ui_w.clone();
                let mgr_inner = mgr_c.clone();
                let done_inner = done_cb.clone();
                let epoch_inner = epoch_cb.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_inner.upgrade() {
                        refresh_downloads(&ui, &mgr_inner, &done_inner, &epoch_inner);
                    }
                });
            });
            ui.global::<AppState>().set_stream_picker_open(false);
            ui.global::<AppState>().set_status_banner(
                format!("Started torrent download: {clean_title} (check Downloads tab)").into(),
            );
            refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
        });
    }

    // Play Direct Magnet URI or Raw InfoHash
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp_c = builtin_player.clone();
        let rt_c = rt.clone();
        let sessions_c = torrent_sessions.clone();
        let engine_c = torrent_engine.clone();
        let resolved_c = resolved_streams.clone();
        let pending_c = pending_stream_play.clone();
        let active_hash_c = active_torrent_hash.clone();
        actions.on_play_magnet(move |raw_input, external_player| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let trimmed = raw_input.trim();
            if trimmed.is_empty() {
                ui.global::<AppState>()
                    .set_magnet_modal_error("Please enter a magnet link or infoHash.".into());
                return;
            }

            // Parse magnet URI or raw v1/v2 infoHash
            let (source, display_name) = if trimmed.starts_with("magnet:") {
                let Ok(url) = url::Url::parse(trimmed) else {
                    ui.global::<AppState>()
                        .set_magnet_modal_error("Invalid magnet URI format.".into());
                    return;
                };
                let mut hash: Option<String> = None;
                let mut trackers = Vec::new();
                let mut dn: Option<String> = None;
                for (k, v) in url.query_pairs() {
                    match k.as_ref() {
                        "xt" => {
                            if let Some(h) = v.strip_prefix("urn:btih:") {
                                hash = Some(h.to_string());
                            } else if let Some(h) = v.strip_prefix("urn:btmh:") {
                                hash = Some(h.to_string());
                            }
                        }
                        "tr" => trackers.push(v.to_string()),
                        "dn" if !v.trim().is_empty() => dn = Some(v.to_string()),
                        _ => {}
                    }
                }
                let Some(info_hash) = hash else {
                    ui.global::<AppState>()
                        .set_magnet_modal_error("Magnet link is missing xt=urn:btih:... hash.".into());
                    return;
                };
                if crate::torrent_engine::build_magnet_uri(&info_hash, &[]).is_err() {
                    ui.global::<AppState>()
                        .set_magnet_modal_error("Invalid BitTorrent infoHash inside magnet link.".into());
                    return;
                }
                (
                    crate::stremio::StreamSource::Magnet {
                        info_hash: info_hash.clone(),
                        file_idx: None,
                        trackers,
                    },
                    dn.unwrap_or_else(|| format!("Magnet {}", &info_hash[..info_hash.len().min(10)])),
                )
            } else {
                if crate::torrent_engine::build_magnet_uri(trimmed, &[]).is_err() {
                    ui.global::<AppState>().set_magnet_modal_error(
                        "Enter a valid magnet:? URI or 40/64-char hex infoHash.".into(),
                    );
                    return;
                }
                (
                    crate::stremio::StreamSource::TorrentV1 {
                        info_hash: trimmed.to_string(),
                        file_idx: None,
                        trackers: Vec::new(),
                    },
                    format!("Torrent {}", &trimmed[..trimmed.len().min(10)]),
                )
            };

            ui.global::<AppState>().set_magnet_modal_open(false);
            ui.global::<AppState>().set_stream_picker_title(display_name.clone().into());
            ui.global::<AppState>().set_stream_picker_key(format!("magnet:{}", display_name).into());
            ui.global::<AppState>().set_stream_picker_imdb_id("".into());

            let parsed = crate::stremio::ParsedStream {
                name: display_name.clone(),
                description: Some(display_name),
                source,
                behavior_hints: None,
                addon_id: Some("magnet".to_string()),
                addon_name: Some("Magnet".to_string()),
            };

            // Respect P2P warning acknowledgment
            let acknowledged = storage_c
                .get_torrent_settings()
                .map(|s| s.p2p_warning_acknowledged)
                .unwrap_or(false);
            if !acknowledged {
                let idx = {
                    let mut guard = resolved_c.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(parsed);
                    guard.len() - 1
                };
                *pending_c.lock().unwrap_or_else(|e| e.into_inner()) = Some((idx, external_player));
                ui.global::<AppState>().set_p2p_warning_open(true);
                return;
            }

            launch_torrent_stream(
                &ui,
                &ui_weak,
                &storage_c,
                &bp_c,
                &rt_c,
                &sessions_c,
                &engine_c,
                &active_hash_c,
                proxy_port,
                builtin_available,
                parsed,
                external_player,
            );
        });
    }

    // Confirm P2P Warning Modal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp_c = builtin_player.clone();
        let rt_c = rt.clone();
        let sessions_c = torrent_sessions.clone();
        let engine_c = torrent_engine.clone();
        let resolved_c = resolved_streams.clone();
        let pending_c = pending_stream_play.clone();
        let active_hash_c = active_torrent_hash.clone();
        actions.on_confirm_p2p_warning(move |dont_show_again| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.global::<AppState>().set_p2p_warning_open(false);

            if dont_show_again {
                let _ = storage_c.save_torrent_settings(&crate::models::TorrentSettings {
                    p2p_warning_acknowledged: true,
                });
            }

            let pending = pending_c.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((idx, external_player)) = pending {
                let stream_opt = {
                    let guard = resolved_c.lock().unwrap_or_else(|e| e.into_inner());
                    guard.get(idx).cloned()
                };
                if let Some(stream) = stream_opt {
                    launch_torrent_stream(
                        &ui,
                        &ui_weak,
                        &storage_c,
                        &bp_c,
                        &rt_c,
                        &sessions_c,
                        &engine_c,
                        &active_hash_c,
                        proxy_port,
                        builtin_available,
                        stream,
                        external_player,
                    );
                }
            }
        });
    }

    // Open Stream Picker (Unified FTP + concurrent addon stream resolution)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_c = download_mgr.clone();
        let rt_c = rt.clone();
        let resolved_c = resolved_streams.clone();
        actions.on_open_stream_picker(move |key, imdb_id, title, media_type| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key_str = key.to_string();
            let imdb_id_str = imdb_id.trim().to_string();
            let title_str = title.to_string();
            let media_type_str = media_type.to_string();

            // Parse tmdb_id from "movie:123" or "tv:456" and optional :season:episode from imdb_id
            let tmdb_id = key_str
                .split(':')
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let mut ep_season = 0i32;
            let mut ep_number = 0i32;
            let imdb_parts: Vec<&str> = imdb_id_str.split(':').collect();
            if imdb_parts.len() >= 3 {
                ep_season = imdb_parts[1].parse::<i32>().unwrap_or(0);
                ep_number = imdb_parts[2].parse::<i32>().unwrap_or(0);
            }
            let clean_title = title_str
                .split(" · S")
                .next()
                .unwrap_or(&title_str)
                .trim();

            let ftp_streams = find_matching_ftp_streams(
                &storage_c,
                &dl_c,
                tmdb_id,
                None,
                clean_title,
                ep_season,
                ep_number,
            );
            let has_imdb = imdb_id_str.starts_with("tt");
            let enabled_servers: Vec<ServerConfig> = storage_c
                .list_servers()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| s.enabled)
                .collect();
            if !has_imdb && ftp_streams.is_empty() && enabled_servers.is_empty() {
                ui.global::<AppState>().set_status_banner(
                    "No FTP servers or IMDb ID available for this title".into(),
                );
                return;
            }

            let indexed_server_names: HashSet<String> = ftp_streams
                .iter()
                .map(|s| s.server_name.to_string())
                .collect();
            // Skip servers that already returned indexed hits OR already have a full local path index
            let servers_to_probe: Vec<ServerConfig> = enabled_servers
                .into_iter()
                .filter(|s| {
                    !indexed_server_names.contains(&s.name)
                        && (s.last_indexed_ts.is_none() || s.item_count == 0)
                })
                .collect();

            let has_ftp_activity = !ftp_streams.is_empty() || !servers_to_probe.is_empty();
            let default_tab = if has_ftp_activity && has_imdb {
                storage_c
                    .get_settings()
                    .map(|s| s.last_used_source_tab.clamp(0, 1))
                    .unwrap_or(0)
            } else if has_ftp_activity {
                0
            } else {
                1
            };
            resolved_c.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let st = ui.global::<AppState>();
            st.set_stream_picker_open(true);
            st.set_stream_picker_source_tab(default_tab);
            st.set_stream_picker_ftp_streams(ModelRc::new(VecModel::from(ftp_streams)));
            st.set_stream_picker_ftp_loading(!servers_to_probe.is_empty());
            st.set_stream_picker_ftp_status(
                if !servers_to_probe.is_empty() {
                    format!(
                        "Searching {} FTP server{}...",
                        servers_to_probe.len(),
                        if servers_to_probe.len() == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                }
                .into(),
            );
            st.set_stream_picker_loading(has_imdb);
            st.set_stream_picker_filter("All".into());
            st.set_stream_picker_plugin("All Plugins".into());
            st.set_stream_picker_plugins(ModelRc::new(VecModel::from(vec![
                SharedString::from("All Plugins"),
            ])));
            st.set_stream_picker_sort("Quality".into());
            st.set_stream_picker_title(title_str.clone().into());
            st.set_stream_picker_key(key_str.clone().into());
            st.set_stream_picker_imdb_id(imdb_id_str.clone().into());
            st.set_stream_picker_media_type(media_type_str.clone().into());
            st.set_stream_picker_streams(ModelRc::new(VecModel::from(
                Vec::<StreamPickerData>::new(),
            )));

            // Hybrid On-Demand Live FTP Search (streams results incrementally as each server responds)
            if !servers_to_probe.is_empty() {
                spawn_live_ftp_probe(
                    &rt_c,
                    ui_weak.clone(),
                    servers_to_probe,
                    clean_title.to_string(),
                    key_str.clone(),
                    (ep_season > 0).then_some(ep_season as u16),
                    (ep_number > 0).then_some(ep_number as u16),
                );
            }

            if !has_imdb {
                return;
            }

            let ui_weak_bg = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let resolved_bg = resolved_c.clone();

            rt_c.spawn(async move {
                let addons = match storage_bg.list_torrent_addons() {
                    Ok(a) => a.into_iter().filter(|a| a.enabled).collect::<Vec<_>>(),
                    Err(_) => Vec::new(),
                };

                if addons.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            ui.global::<AppState>().set_stream_picker_loading(false);
                            let streams = vec![StreamPickerData {
                                stream_index: -1,
                                addon_id: "".into(),
                                addon_name: "No addons configured".into(),
                                title: "Install Stremio stream addons in the Plugins tab".into(),
                                quality: "".into(),
                                size: "".into(),
                                seeders: "".into(),
                                source_badge: "".into(),
                                is_p2p: false,
                                supported: false,
                                unsupported_reason: "Go to Plugins tab to add a Stremio addon (e.g. Torrentio, Comet, MediaFusion)".into(),
                            }];
                            ui.global::<AppState>()
                                .set_stream_picker_streams(ModelRc::new(VecModel::from(streams)));
                        }
                    });
                    return;
                }

                let streams = match crate::stremio::resolve_streams(
                    std::sync::Arc::new(storage_bg.clone()),
                    addons,
                    &media_type_str,
                    &imdb_id_str,
                )
                .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("Failed to resolve streams: {e}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_bg.upgrade() {
                                ui.global::<AppState>().set_stream_picker_loading(false);
                                let streams = vec![StreamPickerData {
                                    stream_index: -1,
                                    addon_id: "".into(),
                                    addon_name: "Error".into(),
                                    title: "Stream lookup failed".into(),
                                    quality: "".into(),
                                    size: "".into(),
                                    seeders: "".into(),
                                    source_badge: "".into(),
                                    is_p2p: false,
                                    supported: false,
                                    unsupported_reason: msg.into(),
                                }];
                                ui.global::<AppState>().set_stream_picker_streams(
                                    ModelRc::new(VecModel::from(streams)),
                                );
                            }
                        });
                        return;
                    }
                };

                // Build unique plugin list for dropdown
                let mut plugin_names: Vec<String> = Vec::new();
                for s in &streams {
                    let pname = s
                        .addon_name
                        .clone()
                        .unwrap_or_else(|| "Addon".to_string());
                    if !plugin_names.contains(&pname) {
                        plugin_names.push(pname);
                    }
                }
                plugin_names.sort();
                let mut plugin_options: Vec<SharedString> = vec!["All Plugins".into()];
                plugin_options.extend(plugin_names.into_iter().map(SharedString::from));

                let picker_streams =
                    build_filtered_stream_picker_items(&streams, "All", "All Plugins", "Quality");
                *resolved_bg.lock().unwrap_or_else(|e| e.into_inner()) = streams;

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        ui.global::<AppState>().set_stream_picker_loading(false);
                        ui.global::<AppState>()
                            .set_stream_picker_plugins(ModelRc::new(VecModel::from(plugin_options)));
                        ui.global::<AppState>()
                            .set_stream_picker_streams(ModelRc::new(VecModel::from(picker_streams)));
                    }
                });
            });
        });
    }

    // Filter & Sort Stream Picker
    {
        let ui_weak = ui.as_weak();
        let resolved_c = resolved_streams.clone();
        actions.on_filter_stream_picker(move |filter, plugin_filter, sort| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let guard = resolved_c.lock().unwrap_or_else(|e| e.into_inner());
            let items = build_filtered_stream_picker_items(
                &guard,
                filter.as_str(),
                plugin_filter.as_str(),
                sort.as_str(),
            );
            ui.global::<AppState>()
                .set_stream_picker_streams(ModelRc::new(VecModel::from(items)));
        });
    }

    // Open Unified FTP + Torrent Stream Picker from FTP DetailModal
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_c = download_mgr.clone();
        let rt_c = rt.clone();
        let resolved_c = resolved_streams.clone();
        actions.on_open_unified_ftp_streams(move |item_key, title, season, episode| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let key_str = item_key.to_string();
            let title_str = title.to_string();
            let clean_title = title_str
                .split(" · S")
                .next()
                .unwrap_or(&title_str)
                .trim()
                .to_string();
            let is_ep = season > 0 && episode > 0;

            let tmdb_id = storage_c
                .get_tmdb(&key_str)
                .ok()
                .flatten()
                .map(|m| m.tmdb_id)
                .unwrap_or_else(|| {
                    let d = ui.global::<AppState>().get_detail();
                    if d.tmdb_id > 0 {
                        d.tmdb_id as u64
                    } else {
                        0
                    }
                });

            let ftp_streams = find_matching_ftp_streams(
                &storage_c,
                &dl_c,
                tmdb_id,
                Some(&key_str),
                &clean_title,
                season,
                episode,
            );
            let indexed_server_names: HashSet<String> = ftp_streams
                .iter()
                .map(|s| s.server_name.to_string())
                .collect();
            let servers_to_probe: Vec<ServerConfig> = storage_c
                .list_servers()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| {
                    s.enabled
                        && !indexed_server_names.contains(&s.name)
                        && (s.last_indexed_ts.is_none() || s.item_count == 0)
                })
                .collect();

            let picker_key = if tmdb_id > 0 {
                format!("{}:{tmdb_id}", if is_ep { "tv" } else { "movie" })
            } else {
                key_str.clone()
            };

            resolved_c.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let st = ui.global::<AppState>();
            st.set_stream_picker_open(true);
            st.set_stream_picker_source_tab(0);
            st.set_stream_picker_ftp_streams(ModelRc::new(VecModel::from(ftp_streams)));
            st.set_stream_picker_ftp_loading(!servers_to_probe.is_empty());
            st.set_stream_picker_ftp_status(
                if !servers_to_probe.is_empty() {
                    format!(
                        "Searching {} FTP server{}...",
                        servers_to_probe.len(),
                        if servers_to_probe.len() == 1 { "" } else { "s" }
                    )
                } else {
                    String::new()
                }
                .into(),
            );
            st.set_stream_picker_filter("All".into());
            st.set_stream_picker_plugin("All Plugins".into());
            st.set_stream_picker_plugins(ModelRc::new(VecModel::from(vec![
                SharedString::from("All Plugins"),
            ])));
            st.set_stream_picker_sort("Quality".into());
            st.set_stream_picker_title(title_str.into());
            st.set_stream_picker_key(picker_key.clone().into());
            st.set_stream_picker_media_type(if is_ep { "series" } else { "movie" }.into());
            st.set_stream_picker_streams(ModelRc::new(VecModel::from(
                Vec::<StreamPickerData>::new(),
            )));

            if !servers_to_probe.is_empty() {
                spawn_live_ftp_probe(
                    &rt_c,
                    ui_weak.clone(),
                    servers_to_probe,
                    clean_title.clone(),
                    picker_key,
                    (season > 0).then_some(season as u16),
                    (episode > 0).then_some(episode as u16),
                );
            }

            let api_key = storage_c
                .get_settings()
                .ok()
                .map(|s| s.tmdb_api_key)
                .unwrap_or_default();
            if tmdb_id == 0 || api_key.trim().is_empty() {
                st.set_stream_picker_loading(false);
                st.set_stream_picker_imdb_id("".into());
                return;
            }

            st.set_stream_picker_loading(true);
            let ui_weak_bg = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let resolved_bg = resolved_c.clone();

            rt_c.spawn(async move {
                let imdb_opt = if is_ep {
                    tmdb::get_series_external_ids(&api_key, tmdb_id)
                        .await
                        .ok()
                        .and_then(|(imdb, _)| imdb)
                        .map(|id| format!("{id}:{season}:{episode}"))
                } else {
                    tmdb::get_movie_imdb_id(&api_key, tmdb_id)
                        .await
                        .ok()
                        .flatten()
                };
                let Some(imdb_id_str) = imdb_opt.filter(|s| s.starts_with("tt")) else {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            ui.global::<AppState>().set_stream_picker_loading(false);
                        }
                    });
                    return;
                };

                let addons = storage_bg
                    .list_torrent_addons()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                    .collect::<Vec<_>>();
                if addons.is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            ui.global::<AppState>().set_stream_picker_loading(false);
                        }
                    });
                    return;
                }

                let media_type_str = if is_ep { "series" } else { "movie" };
                let parsed_list = crate::stremio::resolve_streams(
                    std::sync::Arc::new(storage_bg.clone()),
                    addons,
                    media_type_str,
                    &imdb_id_str,
                )
                .await
                .unwrap_or_default();

                let mut plugin_names: Vec<SharedString> = vec![SharedString::from("All Plugins")];
                let mut seen_plugins: HashSet<String> = HashSet::new();
                for s in &parsed_list {
                    let pname = s
                        .addon_name
                        .as_deref()
                        .or(s.addon_id.as_deref())
                        .unwrap_or("")
                        .to_string();
                    if !pname.is_empty() && seen_plugins.insert(pname.clone()) {
                        plugin_names.push(pname.into());
                    }
                }
                let items = build_filtered_stream_picker_items(
                    &parsed_list,
                    "All",
                    "All Plugins",
                    "Quality",
                );
                *resolved_bg.lock().unwrap_or_else(|e| e.into_inner()) = parsed_list;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_stream_picker_loading(false);
                        st.set_stream_picker_imdb_id(imdb_id_str.into());
                        st.set_stream_picker_plugins(ModelRc::new(VecModel::from(plugin_names)));
                        let auto_best = if SMART_AUTOPLAY_PENDING.swap(false, Ordering::SeqCst) {
                            let pref_q = st.get_preferred_stream_quality().to_string().to_lowercase();
                            let last_src = st.get_last_used_source().to_string().to_lowercase();
                            items
                                .iter()
                                .filter(|it| it.supported)
                                .max_by_key(|it| {
                                    let q_low = it.quality.to_lowercase();
                                    let q_match = if pref_q == "any" {
                                        1
                                    } else if q_low.contains(&pref_q)
                                        || (pref_q == "4k" && (q_low.contains("2160") || q_low.contains("4k")))
                                    {
                                        4
                                    } else {
                                        0
                                    };
                                    let p_match = if !last_src.is_empty()
                                        && last_src.contains(&it.addon_name.to_lowercase())
                                    {
                                        2
                                    } else {
                                        0
                                    };
                                    q_match + p_match
                                })
                                .map(|it| it.stream_index)
                        } else {
                            None
                        };
                        st.set_stream_picker_streams(ModelRc::new(VecModel::from(items)));
                        if let Some(best_idx) = auto_best {
                            ui.global::<Actions>().invoke_select_stream(best_idx, false);
                        }
                    }
                });
            });
        });
    }

    // Addon Install
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_install_addon(move |url| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.global::<AppState>().set_addon_install_loading(true);
            ui.global::<AppState>().set_addon_install_status("Fetching manifest...".into());

            let url_str = url.to_string();
            let storage_bg = storage_c.clone();
            let ui_weak_bg = ui_weak.clone();

            rt_c.spawn(async move {
                let result = crate::torrent_addons::install_addon(
                    std::sync::Arc::new(storage_bg.clone()),
                    &url_str,
                    &reqwest::Client::builder().timeout(std::time::Duration::from_secs(12)).build().unwrap_or_else(|_| reqwest::Client::new()),
                ).await;

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        match result {
                            Ok((addon, _validation)) => {
                                set_addon_status(&addon.id, "online", "Installed & ready");
                                ui.global::<AppState>().set_addon_install_status(format!("Installed: {}", addon.id).into());
                                ui.global::<AppState>().set_addon_install_loading(false);
                                ui.global::<AppState>().set_status_banner(format!("✓ Plugin installed: {}", addon.id).into());
                                let addon_items = build_addon_items(&storage_bg);
                                ui.global::<AppState>().set_addon_list(ModelRc::new(VecModel::from(addon_items)));
                            }
                            Err(e) => {
                                ui.global::<AppState>().set_addon_install_status(format!("Error: {}", e).into());
                                ui.global::<AppState>().set_addon_install_loading(false);
                            }
                        }
                    }
                });
            });
        });
    }

    // Addon Remove
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_remove_addon(move |addon_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let _ = crate::torrent_addons::remove_addon(std::sync::Arc::new(storage_c.clone()), &addon_id);
            let addon_items = build_addon_items(&storage_c);
            ui.global::<AppState>().set_addon_list(ModelRc::new(VecModel::from(addon_items)));
        });
    }

    // Addon Toggle (Enable/Disable)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_toggle_addon(move |addon_id| {
            let Some(ui) = ui_weak.upgrade() else { return };

            if let Ok(Some(addon)) = storage_c.get_torrent_addon(&addon_id) {
                let new_enabled = !addon.enabled;
                let _ = crate::torrent_addons::set_addon_enabled(std::sync::Arc::new(storage_c.clone()), &addon_id, new_enabled);
            }

            let addon_items = build_addon_items(&storage_c);
            ui.global::<AppState>().set_addon_list(ModelRc::new(VecModel::from(addon_items)));
        });
    }

    // Addon Health Test (single)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_test_addon(move |addon_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = addon_id.to_string();
            set_addon_status(&id_str, "checking", "Checking connection...");
            ui.global::<AppState>()
                .set_addon_list(ModelRc::new(VecModel::from(build_addon_items(&storage_c))));
            ui.global::<AppState>()
                .set_status_banner("Testing plugin connection...".into());
            spawn_test_single_addon(ui_weak.clone(), storage_c.clone(), id_str, rt_c.clone());
        });
    }

    // Addon Health Test All
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_test_all_addons(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let addons = storage_c.list_torrent_addons().unwrap_or_default();
            let enabled_ids: Vec<String> = addons
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id)
                .collect();
            if enabled_ids.is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("No enabled plugins to test".into());
                return;
            }
            for id in &enabled_ids {
                set_addon_status(id, "checking", "Checking connection...");
            }
            ui.global::<AppState>()
                .set_addon_list(ModelRc::new(VecModel::from(build_addon_items(&storage_c))));
            ui.global::<AppState>()
                .set_status_banner(format!("Testing {} enabled plugins...", enabled_ids.len()).into());
            for id in enabled_ids {
                spawn_test_single_addon(ui_weak.clone(), storage_c.clone(), id, rt_c.clone());
            }
        });
    }

    // Addon Open Config (Opens /configure in browser + pre-fills Add Plugin modal for easy update)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_open_addon_config(move |addon_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok(Some(addon)) = storage_c.get_torrent_addon(&addon_id) {
                let config_url = crate::torrent_addons::get_addon_config_url(&addon.manifest_url)
                    .unwrap_or_else(|_| addon.manifest_url.clone());
                if !config_url.is_empty() {
                    let _ = open::that(&config_url);
                    let st = ui.global::<AppState>();
                    st.set_addon_install_url(addon.manifest_url.clone().into());
                    st.set_addon_install_status(
                        "Opened addon configurator in your browser. After configuring, paste the new manifest URL here and click Install.".into(),
                    );
                    st.set_addon_install_loading(false);
                    st.set_addon_install_open(true);
                    st.set_status_banner(format!("Opened configurator: {config_url}").into());
                }
            }
        });
    }

    // Browse Downloads Folder (native OS folder picker)
    {
        let ui_weak = ui.as_weak();
        let rt_c = rt.clone();
        actions.on_browse_download_dir(move || {
            let ui_w = ui_weak.clone();
            let current_dir = ui_weak
                .upgrade()
                .map(|ui| ui.global::<AppState>().get_download_dir().to_string())
                .unwrap_or_default();
            rt_c.spawn_blocking(move || {
                let mut dialog = rfd::FileDialog::new().set_title("Select Downloads Folder");
                if !current_dir.trim().is_empty() {
                    let p = PathBuf::from(&current_dir);
                    if p.exists() {
                        dialog = dialog.set_directory(p);
                    }
                }
                if let Some(folder) = dialog.pick_folder() {
                    let path_str = folder.to_string_lossy().to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            ui.global::<AppState>().set_download_dir(path_str.into());
                            ui.global::<Actions>().invoke_save_all_settings();
                        }
                    });
                }
            });
        });
    }

    // Dismiss / Open New Episode Release Notification Banner
    {
        let ui_weak = ui.as_weak();
        actions.on_dismiss_release_notif(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>().set_release_notif_open(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_open_release_notif(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                let action_key = st.get_release_notif_action_key();
                st.set_release_notif_open(false);
                if !action_key.is_empty() {
                    ui.global::<Actions>().invoke_play_media(action_key);
                }
            }
        });
    }

    // Open Torrent Detail Modal (from search result click or library)
    // Open Torrent Detail Modal (with library snapshot, cached posters, epoch guard, & season episodes)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_open_torrent_detail(move |tmdb_id, media_type| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let my_epoch = TORRENT_DETAIL_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
            let type_str = media_type.to_string();
            let key = format!("{}:{}", type_str, tmdb_id);
            let posters_dir = storage_c.posters_dir();

            let mut detail = ui.global::<AppState>().get_torrent_detail();
            detail.open = true;
            detail.tmdb_id = tmdb_id;
            detail.is_series = type_str == "tv";
            detail.title = "Loading...".into();
            detail.meta_line = "".into();
            detail.overview = "".into();
            detail.seasons = ModelRc::new(VecModel::from(Vec::<i32>::new()));
            ui.global::<AppState>().set_torrent_ep_search("".into());
            set_torrent_detail_episodes(&ui, &mut detail, Vec::new());
            detail.imdb_id = "".into();
            detail.in_library = false;
            detail.is_unreleased = false;
            detail.in_currently_watching = storage_c
                .list_watched()
                .map(|w| w.contains(&format!("cw:torrent:{key}")))
                .unwrap_or(false);
            if let Ok(s) = storage_c.get_settings() {
                let full_key = format!("torrent:{key}");
                let saved_st = s
                    .library_statuses
                    .get(&full_key)
                    .cloned()
                    .unwrap_or_else(|| {
                        if detail.in_currently_watching {
                            "watching".to_string()
                        } else {
                            String::new()
                        }
                    });
                detail.library_status = saved_st.into();
                detail.user_rating = s.user_ratings.get(&full_key).copied().unwrap_or(0) as i32;
            } else {
                detail.library_status = "".into();
                detail.user_rating = 0;
            }
            detail.is_watched = storage_c
                .get_torrent_progress(&key)
                .ok()
                .flatten()
                .map(|p| p.watched)
                .unwrap_or(false);
            detail.poster = Image::default();
            detail.has_poster = false;
            detail.backdrop = Image::default();
            detail.has_backdrop = false;
            detail.trailer_url = "".into();
            detail.recommendations = ModelRc::new(VecModel::from(Vec::<MediaCardData>::new()));

            // Check if in library and render snapshot immediately
            let library_snapshot = storage_c.get_torrent_library_entry(&key).ok().flatten();
            if let Some(ref entry) = library_snapshot {
                detail.title = entry.title.clone().into();
                detail.meta_line = format!(
                    "{}  {}",
                    entry.release_year.clone().unwrap_or_default(),
                    entry.rating.map(|r| format!("★ {r:.1}")).unwrap_or_default()
                )
                .trim()
                .into();
                detail.overview = entry.overview.clone().into();
                detail.imdb_id = entry.imdb_id.clone().unwrap_or_default().into();
                detail.in_library = true;

                if !entry.seasons.is_empty() {
                    let season_nums: Vec<i32> =
                        entry.seasons.iter().map(|s| s.season_number as i32).collect();
                    let default_season = if season_nums.contains(&1) {
                        1
                    } else {
                        *season_nums.first().unwrap_or(&1)
                    };
                    detail.seasons = ModelRc::new(VecModel::from(season_nums));
                    detail.selected_season = default_season;

                    let eps: Vec<TorrentEpisodeData> = entry
                        .seasons
                        .iter()
                        .find(|s| s.season_number as i32 == default_season)
                        .map(|s| {
                            s.episodes
                                .iter()
                                .map(|ep| {
                                    let pkey = format!(
                                        "tv:{}:{}:{}",
                                        entry.tmdb_id, ep.season_number, ep.episode_number
                                    );
                                    let (progress, watched) = storage_c
                                        .get_torrent_progress(&pkey)
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            let frac = if p.duration_secs > 1.0 {
                                                (p.position_secs / p.duration_secs).clamp(0.0, 1.0)
                                                    as f32
                                            } else {
                                                0.0
                                            };
                                            (frac, p.watched)
                                        })
                                        .unwrap_or((0.0, false));
                                    let is_unreleased =
                                        is_date_unreleased(ep.air_date.as_deref());
                                    TorrentEpisodeData {
                                        season: ep.season_number as i32,
                                        episode: ep.episode_number as i32,
                                        name: ep.name.clone().into(),
                                        overview: ep.overview.clone().into(),
                                        air_date: ep.air_date.clone().unwrap_or_default().into(),
                                        progress,
                                        watched: if is_unreleased { false } else { watched },
                                        is_unreleased,
                                        has_still: false,
                                        still: Image::default(),
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    set_torrent_detail_episodes(&ui, &mut detail, eps);
                }

                let poster_local = cached_tmdb_local_path(&posters_dir, "w342", entry.poster_path.as_deref());
                let backdrop_local = cached_tmdb_local_path(&posters_dir, "w780", entry.backdrop_path.as_deref());
                let (poster, has_poster) = load_image(poster_local.as_deref());
                let (backdrop, has_backdrop) = load_image(backdrop_local.as_deref());
                detail.poster = poster;
                detail.has_poster = has_poster;
                detail.backdrop = backdrop;
                detail.has_backdrop = has_backdrop;
            }

            ui.global::<AppState>().set_torrent_detail(detail);
            ui.global::<AppState>().set_torrent_detail_loading(true);

            // Read TMDB API key on UI thread (with storage fallback)
            let mut tmdb_key = ui.global::<AppState>().get_tmdb_api_key().to_string();
            if tmdb_key.trim().is_empty() {
                tmdb_key = storage_c
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
            }
            if !tmdb_key.trim().is_empty() {
                fetch_torrent_detail_extras_async(
                    ui_weak.clone(),
                    tmdb_key.clone(),
                    posters_dir.clone(),
                    tmdb_id as u64,
                    type_str == "tv",
                    my_epoch,
                    rt_c.clone(),
                );
            }
            if tmdb_key.trim().is_empty() {
                ui.global::<AppState>().set_torrent_detail_loading(false);
                return;
            }

            let ui_weak_bg = ui_weak.clone();
            let storage_bg = storage_c.clone();
            rt_c.spawn(async move {
                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                else {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            ui.global::<AppState>().set_torrent_detail_loading(false);
                        }
                    });
                    return;
                };

                let tmdb_api_base = "https://api.themoviedb.org/3";
                let posters_dir = storage_bg.posters_dir();

                if type_str == "movie" {
                    let url = format!(
                        "{}/movie/{}?append_to_response=external_ids",
                        tmdb_api_base, tmdb_id
                    );
                    let Ok(resp) = tmdb::send_tmdb_get(&client, &url, &tmdb_key).await else {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_bg.upgrade() {
                                ui.global::<AppState>().set_torrent_detail_loading(false);
                            }
                        });
                        return;
                    };
                    if !resp.status().is_success() {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_bg.upgrade() {
                                ui.global::<AppState>().set_torrent_detail_loading(false);
                            }
                        });
                        return;
                    }

                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct GenreItem {
                        name: String,
                    }
                    #[derive(serde::Deserialize)]
                    struct MovieDetail {
                        title: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        release_date: Option<String>,
                        #[serde(default)]
                        runtime: Option<u32>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        genres: Vec<GenreItem>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<MovieDetail>().await else { return };
                    if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }

                    let imdb_id = det.external_ids.and_then(|e| e.imdb_id).unwrap_or_default();
                    let mut meta_parts = Vec::new();
                    if let Some(y) = det.release_date.as_deref().and_then(|d| d.get(..4)) {
                        meta_parts.push(y.to_string());
                    }
                    if let Some(rt_min) = det.runtime.filter(|&r| r > 0) {
                        meta_parts.push(format!("{}h {}m", rt_min / 60, rt_min % 60));
                    }
                    if let Some(r) = det.vote_average.filter(|r| *r > 0.0) {
                        meta_parts.push(format!("★ {r:.1}"));
                    }
                    if !det.genres.is_empty() {
                        let g: Vec<&str> = det.genres.iter().take(3).map(|g| g.name.as_str()).collect();
                        meta_parts.push(g.join(", "));
                    }
                    let meta = meta_parts.join("  ·  ");

                    let poster_local = match det.poster_path.as_deref() {
                        Some(p) => tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await,
                        None => None,
                    };
                    let backdrop_local = match det.backdrop_path.as_deref() {
                        Some(b) => tmdb::cache_tmdb_image(&client, &posters_dir, "w780", b).await,
                        None => None,
                    };

                    if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }

                    let _ = slint::invoke_from_event_loop(move || {
                        if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                            return;
                        }
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            let (poster, has_poster) = load_image(poster_local.as_deref());
                            let (backdrop, has_backdrop) = load_image(backdrop_local.as_deref());

                            let mut detail = ui.global::<AppState>().get_torrent_detail();
                            detail.title = det.title.into();
                            detail.meta_line = meta.into();
                            detail.overview = det.overview.into();
                            detail.imdb_id = imdb_id.into();
                            detail.is_unreleased = is_date_unreleased(det.release_date.as_deref());
                            detail.poster = poster;
                            detail.has_poster = has_poster;
                            detail.backdrop = backdrop;
                            detail.has_backdrop = has_backdrop;
                            ui.global::<AppState>().set_torrent_detail(detail);
                            ui.global::<AppState>().set_torrent_detail_loading(false);
                        }
                    });
                } else {
                    // TV series
                    let url = format!(
                        "{}/tv/{}?append_to_response=external_ids",
                        tmdb_api_base, tmdb_id
                    );
                    let Ok(resp) = tmdb::send_tmdb_get(&client, &url, &tmdb_key).await else {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_bg.upgrade() {
                                ui.global::<AppState>().set_torrent_detail_loading(false);
                            }
                        });
                        return;
                    };
                    if !resp.status().is_success() {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak_bg.upgrade() {
                                ui.global::<AppState>().set_torrent_detail_loading(false);
                            }
                        });
                        return;
                    }

                    #[derive(serde::Deserialize)]
                    struct ExternalIds {
                        imdb_id: Option<String>,
                    }
                    #[derive(serde::Deserialize)]
                    struct GenreItem {
                        name: String,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeasonBrief {
                        season_number: u32,
                    }
                    #[derive(serde::Deserialize)]
                    struct SeriesDetail {
                        name: String,
                        #[serde(default)]
                        overview: String,
                        #[serde(default)]
                        first_air_date: Option<String>,
                        #[serde(default)]
                        vote_average: Option<f32>,
                        #[serde(default)]
                        genres: Vec<GenreItem>,
                        #[serde(default)]
                        poster_path: Option<String>,
                        #[serde(default)]
                        backdrop_path: Option<String>,
                        #[serde(default)]
                        seasons: Vec<SeasonBrief>,
                        #[serde(default)]
                        number_of_seasons: Option<u32>,
                        #[serde(default)]
                        external_ids: Option<ExternalIds>,
                    }

                    let Ok(det) = resp.json::<SeriesDetail>().await else { return };
                    if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }

                    let imdb_id = det.external_ids.and_then(|e| e.imdb_id).unwrap_or_default();
                    let seasons_vec: Vec<i32> = if !det.seasons.is_empty() {
                        det.seasons.iter().map(|s| s.season_number as i32).collect()
                    } else {
                        let count = det.number_of_seasons.unwrap_or(1).max(1);
                        (1..=(count as i32)).collect()
                    };
                    let default_season = if seasons_vec.contains(&1) {
                        1
                    } else {
                        *seasons_vec.first().unwrap_or(&1)
                    };

                    let mut meta_parts = Vec::new();
                    if let Some(y) = det.first_air_date.as_deref().and_then(|d| d.get(..4)) {
                        meta_parts.push(y.to_string());
                    }
                    if let Some(sc) = det.number_of_seasons.filter(|&s| s > 0) {
                        meta_parts.push(format!("{sc} Season{}", if sc == 1 { "" } else { "s" }));
                    }
                    if let Some(r) = det.vote_average.filter(|r| *r > 0.0) {
                        meta_parts.push(format!("★ {r:.1}"));
                    }
                    if !det.genres.is_empty() {
                        let g: Vec<&str> = det.genres.iter().take(3).map(|g| g.name.as_str()).collect();
                        meta_parts.push(g.join(", "));
                    }
                    let meta = meta_parts.join("  ·  ");

                    let poster_local = match det.poster_path.as_deref() {
                        Some(p) => tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await,
                        None => None,
                    };
                    let backdrop_local = match det.backdrop_path.as_deref() {
                        Some(b) => tmdb::cache_tmdb_image(&client, &posters_dir, "w780", b).await,
                        None => None,
                    };

                    // Fetch episodes for default_season immediately
                    let season_eps = fetch_season_episodes_from_tmdb(
                        &client,
                        &tmdb_key,
                        &storage_bg,
                        tmdb_id as u64,
                        default_season,
                    )
                    .await;

                    if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }

                    let _ = slint::invoke_from_event_loop(move || {
                        if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                            return;
                        }
                        if let Some(ui) = ui_weak_bg.upgrade() {
                            let (poster, has_poster) = load_image(poster_local.as_deref());
                            let (backdrop, has_backdrop) = load_image(backdrop_local.as_deref());

                            let mut detail = ui.global::<AppState>().get_torrent_detail();
                            detail.title = det.name.into();
                            detail.meta_line = meta.into();
                            detail.overview = det.overview.into();
                            detail.imdb_id = imdb_id.into();
                            detail.poster = poster;
                            detail.has_poster = has_poster;
                            detail.backdrop = backdrop;
                            detail.has_backdrop = has_backdrop;
                            detail.seasons = ModelRc::new(VecModel::from(seasons_vec));
                            detail.selected_season = default_season;
                            if !season_eps.is_empty() {
                                let ui_eps: Vec<TorrentEpisodeData> = season_eps
                                    .into_iter()
                                    .map(TorrentEpisodeBlueprint::into_slint)
                                    .collect();
                                set_torrent_detail_episodes(&ui, &mut detail, ui_eps);
                            }
                            ui.global::<AppState>().set_torrent_detail(detail);
                            ui.global::<AppState>().set_torrent_detail_loading(false);
                        }
                    });
                }
            });
        });
    }

    // Torrent Detail: Select Season (loads episodes from Library snapshot or TMDB)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_torrent_select_season(move |season_num| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut detail = ui.global::<AppState>().get_torrent_detail();
            let tmdb_id = detail.tmdb_id;
            detail.selected_season = season_num;

            // Check library snapshot first
            let key = format!("tv:{}", tmdb_id);
            if let Ok(Some(entry)) = storage_c.get_torrent_library_entry(&key) {
                if let Some(s) = entry.seasons.iter().find(|s| s.season_number as i32 == season_num) {
                    let eps: Vec<TorrentEpisodeData> = s
                        .episodes
                        .iter()
                        .map(|ep| {
                            let pkey = format!("tv:{}:{}:{}", tmdb_id, ep.season_number, ep.episode_number);
                            let (progress, watched) = storage_c
                                .get_torrent_progress(&pkey)
                                .ok()
                                .flatten()
                                .map(|p| {
                                    let frac = if p.duration_secs > 1.0 {
                                        (p.position_secs / p.duration_secs).clamp(0.0, 1.0) as f32
                                    } else {
                                        0.0
                                    };
                                    (frac, p.watched)
                                })
                                .unwrap_or((0.0, false));
                            let is_unreleased = is_date_unreleased(ep.air_date.as_deref());
                            TorrentEpisodeData {
                                season: ep.season_number as i32,
                                episode: ep.episode_number as i32,
                                name: ep.name.clone().into(),
                                overview: ep.overview.clone().into(),
                                air_date: ep.air_date.clone().unwrap_or_default().into(),
                                progress,
                                watched: if is_unreleased { false } else { watched },
                                is_unreleased,
                                has_still: false,
                                still: Image::default(),
                            }
                        })
                        .collect();
                    set_torrent_detail_episodes(&ui, &mut detail, eps);
                    ui.global::<AppState>().set_torrent_detail(detail);
                    return;
                }
            }

            ui.global::<AppState>().set_torrent_ep_search("".into());
            set_torrent_detail_episodes(&ui, &mut detail, Vec::new());
            ui.global::<AppState>().set_torrent_detail(detail);

            let mut tmdb_key = ui.global::<AppState>().get_tmdb_api_key().to_string();
            if tmdb_key.trim().is_empty() {
                tmdb_key = storage_c
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
            }
            if tmdb_key.trim().is_empty() {
                return;
            }

            let my_epoch = TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst);
            let ui_weak_bg = ui_weak.clone();
            let storage_bg = storage_c.clone();
            rt_c.spawn(async move {
                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                else {
                    return;
                };
                let eps = fetch_season_episodes_from_tmdb(
                    &client,
                    &tmdb_key,
                    &storage_bg,
                    tmdb_id as u64,
                    season_num,
                )
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }
                    if let Some(ui) = ui_weak_bg.upgrade() {
                        let mut detail = ui.global::<AppState>().get_torrent_detail();
                        if detail.tmdb_id == tmdb_id && detail.selected_season == season_num {
                            let ui_eps: Vec<TorrentEpisodeData> = eps
                                .into_iter()
                                .map(TorrentEpisodeBlueprint::into_slint)
                                .collect();
                            set_torrent_detail_episodes(&ui, &mut detail, ui_eps);
                            ui.global::<AppState>().set_torrent_detail(detail);
                        }
                    }
                });
            });
        });
    }

    // Library Card Hover Quick-Actions (Toggle Watched / Remove from Library)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_quick_card_toggle_watched(move |id, _kind| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = id.to_string();
            let ts = now_unix_ts();
            if let Some(tkey) = id_str.strip_prefix("torrent:") {
                let cur = storage_c
                    .get_torrent_progress(tkey)
                    .ok()
                    .flatten()
                    .map(|p| p.watched)
                    .unwrap_or(false);
                let next = !cur;
                let _ = storage_c.upsert_torrent_progress(&crate::models::TorrentProgress {
                    key: tkey.to_string(),
                    position_secs: 0.0,
                    duration_secs: 0.0,
                    watched: next,
                    updated_ts: ts,
                });
                let cards = build_torrent_library_cards(&storage_c);
                ui.global::<AppState>()
                    .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                refresh_library_views(&ui, &storage_c);
                ui.global::<AppState>().set_status_banner(
                    if next { "Marked as watched" } else { "Marked as unwatched" }.into(),
                );
            } else {
                let watched_set = storage_c.list_watched().unwrap_or_default();
                let next = !watched_set.contains(&id_str);
                let _ = storage_c.set_watched(&id_str, next);
                refresh_library_views(&ui, &storage_c);
                ui.global::<AppState>().set_status_banner(
                    if next { "Marked as watched" } else { "Marked as unwatched" }.into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_quick_card_remove_library(move |id, _kind, title| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id_str = id.to_string();
            if let Some(tkey) = id_str.strip_prefix("torrent:") {
                let st = ui.global::<AppState>();
                st.set_torrent_remove_key(tkey.into());
                st.set_torrent_remove_title(title);
                st.set_torrent_remove_confirm_open(true);
            } else {
                let _ = storage_c.set_watched(&format!("wl:{id_str}"), false);
                let _ = storage_c.set_watched(&format!("cw:{id_str}"), false);
                refresh_library_views(&ui, &storage_c);
                ui.global::<AppState>()
                    .set_status_banner(format!("Removed '{}' from Library", title).into());
            }
        });
    }

    // Filter / Sort episodes in Torrent Detail Modal
    {
        let ui_weak = ui.as_weak();
        actions.on_filter_torrent_episodes(move |query, hide_watched, newest_first| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            st.set_torrent_ep_search(query);
            st.set_torrent_ep_hide_watched(hide_watched);
            st.set_torrent_ep_newest_first(newest_first);
            let mut detail = st.get_torrent_detail();
            let all_eps = current_torrent_all_episodes(&detail.episodes);
            set_torrent_detail_episodes(&ui, &mut detail, all_eps);
            st.set_torrent_detail(detail);
        });
    }

    // Refresh Torrent Trending Discovery
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_refresh_torrent_trending(move || {
            fetch_torrent_trending_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
        });
    }

    // Play Media (Built-in Player)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        let rt_c = rt.clone();
        actions.on_play_media(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();

            // Play an on-demand live-searched FTP/HTTP/Local stream directly via /stream/direct/{server_id}
            if let Some(rest) = id.strip_prefix("live-ftp:") {
                if let Some((srv_id, remote_path)) = rest.split_once('|') {
                    let srv_name = storage_c
                        .list_servers()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|s| s.id == srv_id)
                        .map(|s| s.name)
                        .unwrap_or_else(|| "FTP".to_string());
                    let display_title = ui.global::<AppState>().get_stream_picker_title().to_string();
                    let label = format!("FTP · {srv_name}");
                    if let Ok(mut s) = storage_c.get_settings() {
                        s.last_used_source_label = label.clone();
                        s.last_used_source_tab = 0;
                        let _ = storage_c.save_settings(&s);
                    }
                    let st = ui.global::<AppState>();
                    st.set_last_used_source(label.into());
                    st.set_stream_picker_open(false);
                    let stream_url = reqwest::Url::parse_with_params(
                        &format!("http://127.0.0.1:{proxy_port}/stream/direct/{srv_id}"),
                        &[("path", remote_path)],
                    )
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| {
                        format!("http://127.0.0.1:{proxy_port}/stream/direct/{srv_id}?path={remote_path}")
                    });
                    let mut pstate = st.get_player();
                    pstate.open = true;
                    pstate.media_id = id.clone().into();
                    pstate.title = if display_title.is_empty() {
                        remote_path.rsplit('/').next().unwrap_or("Video").into()
                    } else {
                        display_title.clone().into()
                    };
                    pstate.subtitle = format!("Live FTP · {srv_name}").into();
                    pstate.tech_badge = "FTP".into();
                    pstate.paused = false;
                    pstate.hud_visible = true;
                    pstate.status_text = "Connecting to FTP stream...".into();
                    st.set_player(pstate);
                    let cbs = make_playback_callbacks(
                        ui_weak.clone(),
                        storage_c.clone(),
                        bp.clone(),
                        None,
                        proxy_port,
                    );
                    bp.open(stream_url, display_title, None, 0.0, 0, cbs);
                }
                return;
            }

            // Resume Torrent item from Continue Watching shelf -> directly open episode/movie Stream Picker
            if let Some(rest) = id.strip_prefix("torrent-cw:") {
                if ui.global::<AppState>().get_smart_autoplay_best_stream() {
                    SMART_AUTOPLAY_PENDING.store(true, Ordering::SeqCst);
                }
                let parts: Vec<&str> = rest.split(':').collect();
                if parts.len() >= 2 {
                    if let Ok(tmdb_id) = parts[1].parse::<u64>() {
                        let media_type = parts[0].to_string();
                        let is_series = media_type == "tv";
                        let season = parts.get(2).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                        let episode = parts.get(3).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                        let lib_key = format!("{media_type}:{tmdb_id}");
                        let stream_type = if is_series { "series" } else { "movie" };

                        let entry_opt = storage_c
                            .get_torrent_library_entry(&lib_key)
                            .ok()
                            .flatten();
                        // Also grab the display title from history_list as immediate fallback
                        let hist_title = {
                            let hlist = ui.global::<AppState>().get_history_list();
                            let mut found = String::new();
                            for i in 0..hlist.row_count() {
                                if let Some(h) = hlist.row_data(i) {
                                    if h.media_id.as_str() == id.as_str() {
                                        found = h.title.to_string();
                                        break;
                                    }
                                }
                            }
                            found
                        };

                        let base_title = entry_opt
                            .as_ref()
                            .map(|e| e.title.clone())
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| {
                                hist_title
                                    .split(" · S")
                                    .next()
                                    .unwrap_or(&hist_title)
                                    .trim()
                                    .to_string()
                            });
                        let display_title = if is_series && season > 0 && episode > 0 {
                            format!("{base_title} · S{season}E{episode}")
                        } else if !base_title.is_empty() {
                            base_title.clone()
                        } else {
                            hist_title.clone()
                        };

                        let known_imdb = entry_opt
                            .as_ref()
                            .and_then(|e| e.imdb_id.clone())
                            .filter(|s| s.starts_with("tt"));

                        if let Some(imdb) = known_imdb {
                            let imdb_for_picker = if is_series && season > 0 && episode > 0 {
                                format!("{imdb}:{season}:{episode}")
                            } else {
                                imdb.clone()
                            };
                            // Silently seed torrent_detail metadata (closed) so in-player episode drawer works
                            let mut td = ui.global::<AppState>().get_torrent_detail();
                            td.tmdb_id = tmdb_id as i32;
                            td.is_series = is_series;
                            td.imdb_id = imdb.into();
                            td.title = base_title.into();
                            if season > 0 {
                                td.selected_season = season;
                            }
                            ui.global::<AppState>().set_torrent_detail(td);

                            ui.global::<Actions>().invoke_open_stream_picker(
                                lib_key.into(),
                                imdb_for_picker.into(),
                                display_title.into(),
                                stream_type.into(),
                            );
                            return;
                        }

                        // IMDb ID not cached locally yet: resolve from TMDB and open Stream Picker directly
                        ui.global::<AppState>()
                            .set_status_banner("Loading episode streams...".into());
                        let ui_w = ui_weak.clone();
                        let storage_bg = storage_c.clone();
                        rt_c.spawn(async move {
                            let api_key = storage_bg
                                .get_settings()
                                .ok()
                                .map(|s| s.tmdb_api_key)
                                .unwrap_or_default();
                            let imdb_opt = if api_key.trim().is_empty() {
                                None
                            } else if is_series {
                                tmdb::get_series_external_ids(&api_key, tmdb_id)
                                    .await
                                    .ok()
                                    .and_then(|(imdb, _)| imdb)
                            } else {
                                tmdb::get_movie_imdb_id(&api_key, tmdb_id)
                                    .await
                                    .ok()
                                    .flatten()
                            };
                            let imdb_for_picker = match imdb_opt.clone().filter(|s| s.starts_with("tt")) {
                                Some(imdb) if is_series && season > 0 && episode > 0 => {
                                    format!("{imdb}:{season}:{episode}")
                                }
                                Some(imdb) => imdb,
                                None if is_series && season > 0 && episode > 0 => {
                                    format!(":{season}:{episode}")
                                }
                                None => String::new(),
                            };
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    let mut td = ui.global::<AppState>().get_torrent_detail();
                                    td.tmdb_id = tmdb_id as i32;
                                    td.is_series = is_series;
                                    if let Some(imdb) = imdb_opt {
                                        td.imdb_id = imdb.into();
                                    }
                                    td.title = base_title.into();
                                    if season > 0 {
                                        td.selected_season = season;
                                    }
                                    ui.global::<AppState>().set_torrent_detail(td);

                                    ui.global::<Actions>().invoke_open_stream_picker(
                                        lib_key.into(),
                                        imdb_for_picker.into(),
                                        display_title.into(),
                                        stream_type.into(),
                                    );
                                }
                            });
                        });
                        return;
                    }
                }
            }

            let Ok(Some(item)) = storage_c.get_media(&id) else {
                ui.global::<AppState>()
                    .set_status_banner("Media item not found".into());
                return;
            };
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            record_last_used_source(&ui, &storage_c, &format!("FTP · {}", item.server_name), 0);

            if builtin_available {
                start_builtin_playback(&ui, &ui_weak, &storage_c, &bp, &item, proxy_port);
            } else {
                open_external_picker_modal(&ui, &storage_c, &item);
            }
        });
    }

    // Request External Play
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let pip_r = pip_saved_rect.clone();
        actions.on_request_external_play(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else { return };
            let settings = storage_c.get_settings().unwrap_or_default();

            let auto_launch_default = ui.global::<AppState>().get_auto_launch_windows_default();
            if auto_launch_default {
                if let Some(def_app) =
                    player::find_supported_windows_default(&settings.custom_players)
                {
                    bp.stop();
                    close_builtin_player_ui(&ui, Some(&pip_r));
                    let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
                    let title = format_item_title(&item);
                    record_item_watch(&ui, &storage_c, &item, 0.0, 0.0);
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

    // Open External Picker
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

    // Launch External App
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let pip_r = pip_saved_rect.clone();
        actions.on_launch_external_app(move |exe_path, media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(Some(item)) = storage_c.get_media(media_id.as_str()) else { return };

            bp.stop();
            close_builtin_player_ui(&ui, Some(&pip_r));
            let mut picker = ui.global::<AppState>().get_external_picker();
            picker.open = false;
            ui.global::<AppState>().set_external_picker(picker);

            let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
            let title = format_item_title(&item);
            record_item_watch(&ui, &storage_c, &item, 0.0, 0.0);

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

    // Add Custom Player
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

    // Close External Picker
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
        let act = last_hud_activity.clone();
        actions.on_play_local_file(move |path_str| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let p = PathBuf::from(path_str.as_str());
            let title = clean_local_video_title(&p);
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();

            if builtin_available {
                let sidecar = find_local_sidecar_subtitle(&p);
                open_direct_in_builtin(
                    &ui,
                    &ui_weak,
                    &storage_c,
                    &bp,
                    path_str.to_string(),
                    title,
                    "Offline Download".to_string(),
                    proxy_port,
                );
                if let Some(sub_path) = sidecar {
                    load_local_subtitle_into_ui(&ui, &bp, &sub_path);
                }
            } else {
                launch_external_for_item(&ui, &storage_c, path_str.as_str(), &title);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_play_local_external(move |path_str| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let p = PathBuf::from(path_str.as_str());
            let title = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Local Video")
                .to_string();
            launch_external_for_item(&ui, &storage_c, path_str.as_str(), &title);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_refresh_offline_videos(move || {
            refresh_offline_videos_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_filter_offline_videos(move |_q, _sort| {
            refresh_offline_videos_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let rt_c = rt.clone();
        actions.on_delete_offline_file(move |path_str| {
            let p = PathBuf::from(path_str.as_str());
            let del_res = if p.exists() {
                std::fs::remove_file(&p)
            } else {
                Ok(())
            };
            // Also remove any matching entry from DownloadManager list
            for t in dl_mgr.list_tasks() {
                if t.dest_path == p {
                    dl_mgr.remove_entry(&t.id);
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                match del_res {
                    Ok(()) => ui
                        .global::<AppState>()
                        .set_status_banner("Deleted offline video".into()),
                    Err(e) => ui
                        .global::<AppState>()
                        .set_status_banner(format!("Delete failed: {e}").into()),
                }
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
            refresh_offline_videos_async(ui_weak.clone(), storage_c.clone(), rt_c.clone());
        });
    }

    // =========================================================
    // BUILT-IN PLAYER CONTROLS
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let act = last_hud_activity.clone();
        actions.on_player_mouse_moved(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            if let Some(ui) = ui_weak.upgrade() {
                let mut p = ui.global::<AppState>().get_player();
                if !p.hud_visible {
                    p.hud_visible = true;
                    ui.global::<AppState>().set_player(p);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        let osd = osd_epoch.clone();
        actions.on_player_toggle_pause(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let paused = bp.toggle_pause();
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.paused = paused;
            pstate.hud_visible = true;
            pstate.status_text = if paused { "Paused" } else { "Playing" }.into();
            ui.global::<AppState>().set_player(pstate);
            show_player_osd(&ui, &osd, if paused { "Paused" } else { "Playing" });
            send_active_trakt_scrobble(
                storage_c.clone(),
                if paused {
                    trakt::ScrobbleAction::Pause
                } else {
                    trakt::ScrobbleAction::Start
                },
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_seek(move |target| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur_id = ui.global::<AppState>().get_player().media_id.to_string();
            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            let pstate = ui.global::<AppState>().get_player();
            let dur = pstate.duration_secs as f64;
            let is_paused = pstate.paused;
            bp.seek(target as f64, cbs);
            send_trakt_seek_scrobble(storage_c.clone(), target as f64, dur, is_paused);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        let osd = osd_epoch.clone();
        actions.on_player_skip(move |delta| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur_id = ui.global::<AppState>().get_player().media_id.to_string();
            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cur = bp.current_position_secs();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            let new_pos = (cur + delta as f64).max(0.0);
            let pstate = ui.global::<AppState>().get_player();
            let dur = pstate.duration_secs as f64;
            let is_paused = pstate.paused;
            bp.seek(new_pos, cbs);
            send_trakt_seek_scrobble(storage_c.clone(), new_pos, dur, is_paused);
            let sign = if delta >= 0.0 { "+" } else { "" };
            show_player_osd(&ui, &osd, &format!("Seek {sign}{:.0}s", delta));
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        let osd = osd_epoch.clone();
        actions.on_player_skip_intro(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let cur_id = ui.global::<AppState>().get_player().media_id.to_string();
            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cur = bp.current_position_secs();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            let pstate = ui.global::<AppState>().get_player();
            let dur = pstate.duration_secs as f64;
            let is_paused = pstate.paused;
            let (new_pos, osd_msg) = if pstate.skip_segment_visible
                && (pstate.skip_segment_end_secs as f64) > cur + 0.5
            {
                let target = pstate.skip_segment_end_secs as f64;
                let lbl = if pstate.skip_segment_label.as_str() == "Skip Outro" {
                    "Skipped Outro".to_string()
                } else {
                    "Skipped Intro".to_string()
                };
                (target, lbl)
            } else {
                let intro_secs = ui
                    .global::<AppState>()
                    .get_skip_intro_seconds()
                    .clamp(5, 600) as f64;
                (cur + intro_secs, format!("Skipped Intro (+{:.0}s)", intro_secs))
            };
            bp.seek(new_pos, cbs);
            send_trakt_seek_scrobble(storage_c.clone(), new_pos, dur, is_paused);
            show_player_osd(&ui, &osd, &osd_msg);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_player_set_sub_size_pct(move |txt| {
            let digits: String = txt.chars().filter(|c| c.is_ascii_digit()).collect();
            let Ok(parsed) = digits.parse::<i32>() else {
                return;
            };
            let clamped = parsed.clamp(50, 250);
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_sub_size_pct(clamped);
                // Don't clobber partial typing like "1" or "20" on the way to "120" / "200";
                // only clamp the text input immediately when exceeding the upper bound.
                if parsed > 250 {
                    st.set_sub_size_pct_text(clamped.to_string().into());
                }
            }
            if parsed >= 50 {
                let storage_bg = storage_c.clone();
                rt_c.spawn_blocking(move || {
                    let mut s = storage_bg.get_settings().unwrap_or_default();
                    s.sub_size_pct = clamped;
                    let _ = storage_bg.save_settings(&s);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_player_set_skip_intro_secs(move |txt| {
            let digits: String = txt.chars().filter(|c| c.is_ascii_digit()).collect();
            let Ok(parsed) = digits.parse::<i32>() else {
                return;
            };
            let clamped = parsed.clamp(5, 600);
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_skip_intro_seconds(clamped);
                st.set_skip_intro_secs_text(clamped.to_string().into());
            }
            let storage_bg = storage_c.clone();
            rt_c.spawn_blocking(move || {
                let mut s = storage_bg.get_settings().unwrap_or_default();
                s.skip_intro_seconds = clamped;
                let _ = storage_bg.save_settings(&s);
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_next_chapter(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Some(target) = bp.next_chapter_secs() {
                let cur_id = ui.global::<AppState>().get_player().media_id.to_string();
                let item_opt = storage_c.get_media(&cur_id).ok().flatten();
                let cbs = make_playback_callbacks(
                    ui_weak.clone(),
                    storage_c.clone(),
                    bp.clone(),
                    item_opt,
                    proxy_port,
                );
                bp.seek(target, cbs);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        let osd = osd_epoch.clone();
        actions.on_player_set_volume(move |vol| {
            bp.set_volume(vol);
            if let Some(ui) = ui_weak.upgrade() {
                let mut pstate = ui.global::<AppState>().get_player();
                pstate.volume = vol;
                if vol > 0.0 && pstate.muted {
                    pstate.muted = false;
                    bp.set_muted(false);
                }
                ui.global::<AppState>().set_player(pstate);
                show_player_osd(&ui, &osd, &format!("Volume {:.0}%", (vol * 100.0).round()));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_toggle_mute(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.muted = !pstate.muted;
            bp.set_muted(pstate.muted);
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_set_brightness(move |b| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.brightness = b.clamp(0.3, 1.0);
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_set_speed(move |spd| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.speed = spd;
            pstate.speed_label = format!("{spd:.2}x").into();
            pstate.status_text = format!("Speed: {spd:.2}x").into();
            let cur_id = pstate.media_id.to_string();
            ui.global::<AppState>().set_player(pstate);

            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            bp.set_speed(spd as f64, cbs);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_step_speed(move |dir| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            const SPEEDS: [f32; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
            let mut pstate = ui.global::<AppState>().get_player();
            let next_spd = if dir == 0 {
                1.0
            } else {
                let cur_idx = SPEEDS
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        (*a - pstate.speed)
                            .abs()
                            .partial_cmp(&(*b - pstate.speed).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|(i, _)| i as i32)
                    .unwrap_or(2);
                let target_idx = (cur_idx + dir).clamp(0, (SPEEDS.len() - 1) as i32) as usize;
                SPEEDS[target_idx]
            };
            pstate.speed = next_spd;
            pstate.speed_label = format!("{next_spd:.2}x").into();
            pstate.status_text = format!("Speed: {next_spd:.2}x").into();
            let cur_id = pstate.media_id.to_string();
            ui.global::<AppState>().set_player(pstate);

            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            bp.set_speed(next_spd as f64, cbs);
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_cycle_aspect(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.aspect_mode = (pstate.aspect_mode + 1) % 3;
            pstate.aspect_label = match pstate.aspect_mode {
                1 => "Zoom",
                2 => "Stretch",
                _ => "Fit",
            }
            .into();
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        actions.on_player_cycle_stereo(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            let next_mode = ((pstate.stereo_mode + 1) % 3) as u8;
            pstate.stereo_mode = next_mode as i32;
            pstate.stereo_label = stereo_mode_label(next_mode).into();
            let cur_id = pstate.media_id.to_string();
            ui.global::<AppState>().set_player(pstate);

            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            bp.set_stereo_mode(next_mode, cbs);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_toggle_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.loop_enabled = !pstate.loop_enabled;
            bp.set_loop(pstate.loop_enabled);
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_toggle_always_on_top(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.always_on_top = !pstate.always_on_top;
            pstate.status_text = if pstate.always_on_top {
                "Pinned Always on Top"
            } else {
                "Unpinned"
            }
            .into();
            ui.global::<AppState>().set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        let rt_c = rt.clone();
        actions.on_player_snapshot(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let title = ui.global::<AppState>().get_player().title.to_string();
            let bp_c = bp.clone();
            let ui_w = ui_weak.clone();
            rt_c.spawn_blocking(move || {
                let msg = match bp_c.take_snapshot(&title) {
                    Ok(p) => format!("Snapshot saved: {}", p.file_name().unwrap_or_default().to_string_lossy()),
                    Err(e) => format!("Snapshot failed: {e}"),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let mut p = ui.global::<AppState>().get_player();
                        p.status_text = msg.into();
                        ui.global::<AppState>().set_player(p);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_select_audio(move |idx| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.selected_audio_idx = idx;
            let cur_id = pstate.media_id.to_string();
            let cur_title = pstate.title.to_string();
            let chosen_label = pstate
                .audio_tracks
                .row_data(idx.max(0) as usize)
                .map(|t| t.label.to_string())
                .unwrap_or_default();
            ui.global::<AppState>().set_player(pstate);

            if !chosen_label.is_empty() {
                let show_key = player_show_pref_key(&storage_c, &cur_id, &cur_title);
                if let Ok(mut s) = storage_c.get_settings() {
                    let entry = s.show_track_prefs.entry(show_key).or_default();
                    entry.0 = chosen_label;
                    let _ = storage_c.save_settings(&s);
                }
            }

            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            bp.select_audio_track(idx.max(0) as usize, cbs);
        });
    }
    // Switch Source directly from the Player HUD
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let act = last_hud_activity.clone();
        actions.on_player_switch_source(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let pstate = state.get_player();
            let cur_id = pstate.media_id.to_string();
            let sp_key = state.get_stream_picker_key().to_string();
            let sp_imdb = state.get_stream_picker_imdb_id().to_string();
            let sp_title = state.get_stream_picker_title().to_string();
            let sp_mtype = state.get_stream_picker_media_type().to_string();

            if !sp_key.is_empty() && (cur_id.is_empty() || cur_id.starts_with("torrent-ep:")) {
                ui.global::<Actions>().invoke_open_stream_picker(
                    sp_key.into(),
                    sp_imdb.into(),
                    if sp_title.is_empty() {
                        pstate.title.clone()
                    } else {
                        sp_title.into()
                    },
                    if sp_mtype.is_empty() {
                        "movie".into()
                    } else {
                        sp_mtype.into()
                    },
                );
                return;
            }
            if let Ok(Some(item)) = storage_c.get_media(&cur_id) {
                let gkey = item_group_key(&item);
                ui.global::<Actions>().invoke_open_unified_ftp_streams(
                    gkey.into(),
                    item.title.into(),
                    item.season.unwrap_or(0) as i32,
                    item.episode.unwrap_or(0) as i32,
                );
                return;
            }
            if !sp_key.is_empty() {
                ui.global::<Actions>().invoke_open_stream_picker(
                    sp_key.into(),
                    sp_imdb.into(),
                    pstate.title.clone(),
                    if sp_mtype.is_empty() {
                        "movie".into()
                    } else {
                        sp_mtype.into()
                    },
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_cycle_audio(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            let count = pstate.audio_tracks.row_count();
            if count <= 1 {
                pstate.status_text = "Only 1 audio track".into();
                ui.global::<AppState>().set_player(pstate);
                return;
            }
            let next_pos = ((pstate.selected_audio_idx.max(0) as usize) + 1) % count;
            if let Some(track) = pstate.audio_tracks.row_data(next_pos) {
                let next_idx = next_pos as i32;
                pstate.selected_audio_idx = next_idx;
                pstate.status_text = format!("Audio: {}", track.label).into();
                let cur_id = pstate.media_id.to_string();
                ui.global::<AppState>().set_player(pstate);

                let item_opt = storage_c.get_media(&cur_id).ok().flatten();
                let cbs = make_playback_callbacks(
                    ui_weak.clone(),
                    storage_c.clone(),
                    bp.clone(),
                    item_opt,
                    proxy_port,
                );
                bp.select_audio_track(next_pos, cbs);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_select_subtitle(move |sub_id| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            bp.select_subtitle_track(sub_id.as_str());
            let mut pstate = ui.global::<AppState>().get_player();
            let cur_id = pstate.media_id.to_string();
            let cur_title = pstate.title.to_string();
            let chosen_label = if sub_id.as_str() == "off" {
                "Off".to_string()
            } else {
                pstate
                    .subtitle_tracks
                    .iter()
                    .find(|t| t.id == sub_id)
                    .map(|t| t.label.to_string())
                    .unwrap_or_default()
            };
            pstate.selected_sub_id = sub_id;
            pstate.subtitle_text = SharedString::default();
            ui.global::<AppState>().set_player(pstate);

            if !chosen_label.is_empty() {
                let show_key = player_show_pref_key(&storage_c, &cur_id, &cur_title);
                if let Ok(mut s) = storage_c.get_settings() {
                    let entry = s.show_track_prefs.entry(show_key).or_default();
                    entry.1 = chosen_label;
                    let _ = storage_c.save_settings(&s);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_cycle_subtitle(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut pstate = ui.global::<AppState>().get_player();
            let count = pstate.subtitle_tracks.row_count();
            if count == 0 {
                pstate.status_text = "No subtitle tracks".into();
                ui.global::<AppState>().set_player(pstate);
                return;
            }
            let cur_pos = (0..count)
                .position(|i| {
                    pstate
                        .subtitle_tracks
                        .row_data(i)
                        .map(|t| t.id == pstate.selected_sub_id)
                        .unwrap_or(false)
                })
                .unwrap_or(0);
            let next_pos = (cur_pos + 1) % count;
            if let Some(track) = pstate.subtitle_tracks.row_data(next_pos) {
                let next_id = track.id.clone();
                bp.select_subtitle_track(next_id.as_str());
                pstate.selected_sub_id = next_id;
                pstate.subtitle_text = SharedString::default();
                pstate.status_text = format!("Subtitle: {}", track.label).into();
                ui.global::<AppState>().set_player(pstate);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_browse_subtitle(move || {
            let ui_w = ui_weak.clone();
            let bp_c = bp.clone();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("Select Subtitle File")
                    .add_filter("Subtitle Files", &["srt", "vtt", "ass", "ssa"])
                    .pick_file();
                if let Some(path) = picked {
                    let path_str = path.to_string_lossy().to_string();
                    let res = bp_c.load_external_subtitle_file(&path_str);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            apply_loaded_subtitle(&ui, &path_str, res);
                        }
                    });
                }
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_load_subtitle_file(move |file_path| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let res = bp.load_external_subtitle_file(file_path.as_str());
            apply_loaded_subtitle(&ui, file_path.as_str(), res);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_player_search_online_subs(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let api_key = storage_c.get_settings().unwrap_or_default().opensubtitles_api_key;
            let mut p = ui.global::<AppState>().get_player();
            p.online_sub_status = "Searching OpenSubtitles...".into();
            ui.global::<AppState>().set_player(p);

            let q = query.to_string();
            let ui_w = ui_weak.clone();
            rt_c.spawn(async move {
                let res = subtitles::search_online_subtitles(&q, &api_key).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let mut p = ui.global::<AppState>().get_player();
                        match res {
                            Ok(hits) => {
                                let count = hits.len();
                                let models: Vec<TrackOptionData> = hits
                                    .into_iter()
                                    .map(|h| TrackOptionData {
                                        id: h.file_id.into(),
                                        label: h.label.into(),
                                    })
                                    .collect();
                                p.online_sub_results = ModelRc::new(VecModel::from(models));
                                p.online_sub_status = if count == 0 {
                                    "No subtitles found".into()
                                } else {
                                    format!("Found {count} subtitles — click to load").into()
                                };
                            }
                            Err(e) => {
                                p.online_sub_status = e.to_string().into();
                            }
                        }
                        ui.global::<AppState>().set_player(p);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let rt_c = rt.clone();
        actions.on_player_download_online_sub(move |file_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let api_key = storage_c.get_settings().unwrap_or_default().opensubtitles_api_key;
            let cache_dir = storage_c.posters_dir().with_file_name("subtitles");
            let mut p = ui.global::<AppState>().get_player();
            p.online_sub_status = "Downloading subtitle...".into();
            ui.global::<AppState>().set_player(p);

            let fid = file_id.to_string();
            let ui_w = ui_weak.clone();
            let bp_c = bp.clone();
            rt_c.spawn(async move {
                let dl = subtitles::download_online_subtitle(&fid, &api_key, cache_dir).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        match dl {
                            Ok(path) => {
                                let path_str = path.to_string_lossy().to_string();
                                let load_res = bp_c.load_external_subtitle_file(&path_str);
                                apply_loaded_subtitle(&ui, &path_str, load_res);
                                let mut p = ui.global::<AppState>().get_player();
                                p.online_sub_status = "Subtitle downloaded & active".into();
                                ui.global::<AppState>().set_player(p);
                            }
                            Err(e) => {
                                let mut p = ui.global::<AppState>().get_player();
                                p.online_sub_status = format!("Download failed: {e}").into();
                                ui.global::<AppState>().set_player(p);
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        let osd = osd_epoch.clone();
        actions.on_player_adjust_sub_delay(move |delta| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let delay = bp.adjust_subtitle_delay(delta as f64);
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.sub_delay_text = format!("{delay:+.1}s").into();
            ui.global::<AppState>().set_player(pstate);
            show_player_osd(&ui, &osd, &format!("Sub Delay {delay:+.1}s"));
        });
    }
    {
        let ui_weak = ui.as_weak();
        let pip_rect = pip_saved_rect.clone();
        let osd = osd_epoch.clone();
        actions.on_player_toggle_pip(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let mut pstate = state.get_player();
            let win = ui.window();
            let next_pip = !pstate.pip_mode;
            if next_pip {
                let was_max = if pstate.fullscreen || win.is_fullscreen() {
                    apply_player_fullscreen(&ui, false);
                    pstate.fullscreen = false;
                    state.get_win_maximized() || win.is_maximized()
                } else {
                    win.is_maximized()
                };
                if was_max {
                    win.set_maximized(false);
                    state.set_win_maximized(false);
                }
                *pip_rect.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((win.position(), win.size(), was_max));
                let sf = win.scale_factor();
                let w = (480.0 * sf).round() as u32;
                let h = (270.0 * sf).round() as u32;
                win.set_size(slint::PhysicalSize::new(w, h));
                pstate.pip_mode = true;
                pstate.active_drawer = 0;
            } else {
                pstate.pip_mode = false;
                if let Some((pos, size, was_max)) =
                    pip_rect.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    win.set_size(size);
                    win.set_position(pos);
                    if was_max {
                        win.set_maximized(true);
                        state.set_win_maximized(true);
                    }
                }
            }
            state.set_player(pstate);
            show_player_osd(
                &ui,
                &osd,
                if next_pip {
                    "Mini Player (PiP)"
                } else {
                    "Standard Player"
                },
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_play_episode(move |ep_id| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let ep_str = ep_id.as_str();
            if let Some(rest) = ep_str.strip_prefix("torrent-ep:") {
                let parts: Vec<&str> = rest.split(':').collect();
                if parts.len() == 4 {
                    let tmdb_id = parts[0];
                    let imdb_id = parts[1];
                    let season = parts[2];
                    let episode = parts[3];
                    let show_title = ui.global::<AppState>().get_torrent_detail().title.to_string();
                    let title = if show_title.trim().is_empty() {
                        format!("S{season}E{episode}")
                    } else {
                        format!("{show_title} · S{season}E{episode}")
                    };
                    ui.global::<Actions>().invoke_open_stream_picker(
                        format!("tv:{tmdb_id}").into(),
                        format!("{imdb_id}:{season}:{episode}").into(),
                        title.into(),
                        "series".into(),
                    );
                }
                return;
            }
            if let Ok(Some(item)) = storage_c.get_media(ep_str) {
                start_builtin_playback(&ui, &ui_weak, &storage_c, &bp, &item, proxy_port);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let rt_c = rt.clone();
        actions.on_check_for_updates(move || {
            spawn_update_check(ui_weak.clone(), rt_c.clone(), true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_surprise_me(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let items = storage_c.list_media().unwrap_or_default();
            let watched = storage_c.list_watched().unwrap_or_default();
            let mut candidates: Vec<MediaItem> = items
                .iter()
                .filter(|m| !watched.contains(&item_group_key(m)))
                .cloned()
                .collect();
            if candidates.is_empty() {
                candidates = items;
            }
            if candidates.is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("Add & index a server first to use Surprise Me!".into());
                return;
            }
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(0);
            let chosen = &candidates[seed % candidates.len()];
            if chosen.kind == MediaKind::Episode {
                ui.global::<Actions>()
                    .invoke_open_detail(item_group_key(chosen).into(), "Show".into());
            } else {
                ui.global::<Actions>()
                    .invoke_open_detail(chosen.id.clone().into(), "Movie".into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_watch_trailer(move |item_key, title| {
            let api_key = ui_weak
                .upgrade()
                .map(|ui| ui.global::<AppState>().get_tmdb_api_key().trim().to_string())
                .unwrap_or_default();
            let key_s = item_key.to_string();
            let title_s = title.to_string();
            let storage_bg = storage_c.clone();
            let ui_w = ui_weak.clone();
            rt_c.spawn(async move {
                let mut trailer_url: Option<String> = None;
                if !api_key.is_empty() {
                    if let Ok(Some(meta)) = storage_bg.get_tmdb(&key_s) {
                        if meta.tmdb_id > 0 {
                            let media_type = if key_s.starts_with("tv:") { "tv" } else { "movie" };
                            let client = reqwest::Client::builder()
                                .timeout(Duration::from_secs(10))
                                .build()
                                .unwrap_or_else(|_| reqwest::Client::new());
                            let req = if api_key.len() > 40 {
                                let url = format!(
                                    "https://api.themoviedb.org/3/{media_type}/{}/videos",
                                    meta.tmdb_id
                                );
                                client.get(&url).bearer_auth(&api_key)
                            } else {
                                let url = format!(
                                    "https://api.themoviedb.org/3/{media_type}/{}/videos?api_key={api_key}",
                                    meta.tmdb_id
                                );
                                client.get(&url)
                            };
                            if let Ok(resp) = req.send().await {
                                if let Ok(v) = resp.json::<serde_json::Value>().await {
                                    if let Some(arr) = v.get("results").and_then(|r| r.as_array()) {
                                        let yt_key = arr
                                            .iter()
                                            .find(|x| {
                                                x.get("site").and_then(|s| s.as_str())
                                                    == Some("YouTube")
                                                    && x.get("type").and_then(|s| s.as_str())
                                                        == Some("Trailer")
                                            })
                                            .or_else(|| {
                                                arr.iter().find(|x| {
                                                    x.get("site").and_then(|s| s.as_str())
                                                        == Some("YouTube")
                                                })
                                            })
                                            .and_then(|x| x.get("key").and_then(|k| k.as_str()));
                                        if let Some(k) = yt_key {
                                            trailer_url =
                                                Some(format!("https://www.youtube.com/watch?v={k}"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let final_url = trailer_url.unwrap_or_else(|| {
                    let q = percent_encoding::utf8_percent_encode(
                        &format!("{title_s} official trailer"),
                        percent_encoding::NON_ALPHANUMERIC,
                    )
                    .to_string();
                    format!("https://www.youtube.com/results?search_query={q}")
                });
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<Actions>()
                            .invoke_open_external_url(final_url.into());
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_remove_history_item(move |media_id| {
            let _ = storage_c.remove_history(media_id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                refresh_history(&ui, &storage_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_clear_watch_history(move || {
            let _ = storage_c.clear_history();
            if let Some(ui) = ui_weak.upgrade() {
                refresh_history(&ui, &storage_c);
                ui.global::<AppState>()
                    .set_status_banner("Watch history cleared".into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_export_full_backup(move || {
            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();
            rt_c.spawn_blocking(move || {
                let Some(path) = rfd::FileDialog::new()
                    .set_file_name("VeloFTP-backup.json")
                    .add_filter("VeloFTP Backup", &["json"])
                    .save_file()
                else {
                    return;
                };
                let ui_start = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_start.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(true);
                        st.set_busy_task_cancellable(false);
                        st.set_busy_task_progress(0.35);
                        st.set_busy_task_text("Exporting full backup...".into());
                    }
                });
                let backup = FullBackup {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    servers: storage_bg.list_servers().unwrap_or_default(),
                    settings: storage_bg.get_settings().unwrap_or_default(),
                    watchlist: storage_bg
                        .list_watchlist()
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                    playlists: storage_bg.list_playlists().unwrap_or_default(),
                    history: storage_bg.list_history().unwrap_or_default(),
                    torrent_addons: storage_bg.list_torrent_addons().unwrap_or_default(),
                    torrent_library: storage_bg.list_torrent_library().unwrap_or_default(),
                    watched: storage_bg
                        .list_watched()
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                };
                let msg = match serde_json::to_string_pretty(&backup)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| std::fs::write(&path, json).map_err(anyhow::Error::from))
                {
                    Ok(()) => format!("Full backup saved to {}", path.display()),
                    Err(e) => format!("Backup export failed: {e}"),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        st.set_status_banner(msg.into());
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let discord_imp = discord_rpc.clone();
        let bp_imp = builtin_player.clone();
        let dl_imp = download_mgr.clone();
        let rt_c = rt.clone();
        actions.on_import_full_backup(move || {
            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let discord_bg = discord_imp.clone();
            let bp_bg = bp_imp.clone();
            let dl_bg = dl_imp.clone();
            let rt_imp = rt_c.clone();
            rt_c.spawn_blocking(move || {
                let Some(path) = rfd::FileDialog::new()
                    .add_filter("VeloFTP Backup", &["json"])
                    .pick_file()
                else {
                    return;
                };
                let ui_start = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_start.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(true);
                        st.set_busy_task_cancellable(false);
                        st.set_busy_task_progress(0.35);
                        st.set_busy_task_text("Restoring full backup...".into());
                    }
                });
                let res: anyhow::Result<(String, AppSettings)> = (|| {
                    let raw = std::fs::read_to_string(&path)?;
                    let backup: FullBackup = serde_json::from_str(&raw)?;
                    let mut srv_count = 0usize;
                    for srv in backup.servers {
                        if storage_bg.upsert_server(&srv).is_ok() {
                            srv_count += 1;
                        }
                    }
                    let _ = storage_bg.save_settings(&backup.settings);
                    let existing_wl = storage_bg.list_watchlist().unwrap_or_default();
                    for w in backup.watchlist {
                        if !existing_wl.contains(&w) {
                            let _ = storage_bg.toggle_watchlist(&w);
                        }
                    }
                    for pl in backup.playlists {
                        let _ = storage_bg.upsert_playlist(&pl);
                    }
                    for h in backup.history {
                        let _ = storage_bg.record_watch(&h);
                    }
                    let mut addon_count = 0usize;
                    for addon in backup.torrent_addons {
                        if storage_bg.upsert_torrent_addon(&addon).is_ok() {
                            addon_count += 1;
                        }
                    }
                    let mut lib_count = 0usize;
                    for entry in backup.torrent_library {
                        if storage_bg.upsert_torrent_library_entry(&entry).is_ok() {
                            lib_count += 1;
                        }
                    }
                    for w in backup.watched {
                        let _ = storage_bg.set_watched(&w, true);
                    }
                    Ok((
                        format!(
                            "Backup restored ({srv_count} servers, {addon_count} plugins, {lib_count} library items + settings)"
                        ),
                        backup.settings,
                    ))
                })();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        match res {
                            Ok((msg, restored)) => {
                                let th = ui.global::<Theme>();
                                th.set_preset(restored.theme_preset.into());
                                th.set_accent_override(restored.accent_override.into());
                                th.set_card_density(restored.card_density.into());
                                th.set_corner_style(restored.corner_style.into());
                                if let Some(rm) = restored.reduced_motion {
                                    th.set_reduced_motion(rm);
                                }
                                st.set_tmdb_api_key(restored.tmdb_api_key.into());
                                st.set_opensubtitles_api_key(restored.opensubtitles_api_key.into());
                                st.set_player_path(restored.player_path.into());
                                st.set_max_crawl_depth(restored.max_crawl_depth.clamp(1, 12) as i32);
                                st.set_auto_launch_windows_default(restored.auto_launch_windows_default);
                                st.set_download_dir(restored.download_dir.into());
                                st.set_sub_color(restored.sub_color.into());
                                st.set_sub_bg_style(restored.sub_bg_style.into());
                                st.set_sub_bold(restored.sub_bold);
                                st.set_sub_italic(restored.sub_italic);
                                st.set_skip_seconds(restored.skip_seconds);
                                st.set_show_skip_intro(restored.show_skip_intro);
                                st.set_skip_intro_seconds(restored.skip_intro_seconds.clamp(5, 600));
                                st.set_skip_intro_secs_text(
                                    restored.skip_intro_seconds.clamp(5, 600).to_string().into(),
                                );
                                st.set_show_chapter_markers(restored.show_chapter_markers);
                                st.set_autoplay_next(restored.autoplay_next);
                                st.set_hw_accel(restored.hw_accel);
                                st.set_auto_sync_hours(restored.auto_sync_hours);
                                st.set_download_speed_limit(restored.download_speed_limit_mbps);
                                st.set_sub_font_size(restored.sub_font_size);
                                st.set_sub_size_pct(restored.sub_size_pct.clamp(50, 250));
                                st.set_sub_size_pct_text(
                                    restored.sub_size_pct.clamp(50, 250).to_string().into(),
                                );
                                st.set_sub_bottom_offset(restored.sub_bottom_offset.clamp(12, 240));
                                st.set_start_at_startup(restored.start_at_startup);
                                st.set_start_minimized(restored.start_minimized);
                                st.set_close_to_tray(restored.close_to_tray);
                                st.set_discord_rpc(restored.discord_rpc);
                                st.set_preferred_audio_lang(restored.preferred_audio_lang.into());
                                st.set_preferred_sub_lang(restored.preferred_sub_lang.into());
                                st.set_trakt_auto_sync_startup(restored.trakt_auto_sync_startup);
                                st.set_max_concurrent_downloads(restored.max_concurrent_downloads.clamp(1, 6));
                                st.set_smart_autoplay_best_stream(restored.smart_autoplay_best_stream);
                                st.set_preferred_stream_quality(restored.preferred_stream_quality.into());
                                st.set_pref_content_language(restored.pref_content_language.clone().into());
                                st.set_pref_favorite_genres(restored.pref_favorite_genres.clone().into());
                                st.set_pref_language_chips(build_pref_language_chips(&restored.pref_content_language));
                                st.set_pref_genre_chips(build_pref_genre_chips(&restored.pref_favorite_genres));
                                st.set_pref_discovery_sort(restored.pref_discovery_sort.clone().into());
                                st.set_catalog_sort_mode(restored.pref_discovery_sort.into());
                                st.set_cache_size_limit_mb(restored.cache_size_limit_mb);
                                let _ = storage_bg.enforce_cache_limit_mb(restored.cache_size_limit_mb);
                                st.set_cache_usage_text(
                                    format_cache_usage_label(&storage_bg, restored.cache_size_limit_mb).into(),
                                );
                                dl_bg.set_max_concurrent(restored.max_concurrent_downloads.clamp(1, 6) as usize);
                                let addons = build_addon_items(&storage_bg);
                                st.set_addon_list(ModelRc::new(VecModel::from(addons)));
                                let mut pstate = st.get_player();
                                pstate.audio_preset = restored.audio_preset.into();
                                st.set_player(pstate);
                                bp_bg.set_hw_accel(restored.hw_accel);
                                dl_bg.set_speed_limit_mbps(restored.download_speed_limit_mbps.max(0) as u64);
                                discord_bg.set_enabled(restored.discord_rpc);
                                let _ = tray_startup::set_windows_startup(
                                    restored.start_at_startup,
                                    restored.start_minimized,
                                );
                                st.set_status_banner(msg.into());
                                refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_imp);
                                ui.global::<Actions>().invoke_refresh_offline_videos();
                            }
                            Err(e) => {
                                st.set_status_banner(format!("Restore failed: {e}").into());
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_toggle_fullscreen(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let mut pstate = state.get_player();
            let next_fs = !pstate.fullscreen;
            if next_fs {
                pstate.pip_mode = false;
            }
            apply_player_fullscreen(&ui, next_fs);
            pstate.fullscreen = next_fs;
            state.set_player(pstate);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let pip_r = pip_saved_rect.clone();
        let sleep_dl = sleep_deadline.clone();
        let sleep_ep = sleep_end_of_ep.clone();
        let cancel_un = up_next_cancelled.clone();
        let engine_c = torrent_engine.clone();
        let active_hash_c = active_torrent_hash.clone();
        let rt_c = rt.clone();
        actions.on_player_close(move || {
            bp.stop();
            stop_active_trakt_scrobble(storage_c.clone(), None);
            set_active_torrent_progress_key(None);
            if let Some(hash) = active_hash_c.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let eng = engine_c.clone();
                rt_c.spawn(async move {
                    eng.stop_torrent(&hash).await;
                });
            }
            *sleep_dl.lock().unwrap_or_else(|e| e.into_inner()) = None;
            sleep_ep.store(false, Ordering::Relaxed);
            SLEEP_END_OF_EP.store(false, Ordering::Relaxed);
            cancel_un.store(false, Ordering::Relaxed);
            UP_NEXT_CANCELLED.store(false, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                close_builtin_player_ui(&ui, Some(&pip_r));
                refresh_history(&ui, &storage_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let osd = osd_epoch.clone();
        actions.on_player_prev_episode(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pstate = ui.global::<AppState>().get_player();
            let cur_id = pstate.media_id.to_string();
            let local_path = pstate.local_path.to_string();
            if cur_id.starts_with("torrent-ep:") {
                let eps = pstate.season_episodes;
                if let Some(pos) = (0..eps.row_count()).find(|&i| {
                    eps.row_data(i)
                        .map(|e| e.media_id.as_str() == cur_id.as_str())
                        .unwrap_or(false)
                }) {
                    if pos > 0 {
                        if let Some(prev) = eps.row_data(pos - 1) {
                            ui.global::<Actions>().invoke_player_play_episode(prev.media_id);
                        }
                    }
                }
            } else if !cur_id.is_empty() {
                if let Some(prev_item) = find_adjacent_media(&storage_c, &cur_id, -1) {
                    let t = format_item_title(&prev_item);
                    start_builtin_playback(&ui, &ui_weak, &storage_c, &bp, &prev_item, proxy_port);
                    show_player_osd(&ui, &osd, &format!("Previous: {t}"));
                }
            } else if !local_path.is_empty() {
                if let Some(prev_path) = find_adjacent_offline(&ui, &local_path, -1) {
                    let p = PathBuf::from(&prev_path);
                    let title = clean_local_video_title(&p);
                    let sidecar = find_local_sidecar_subtitle(&p);
                    open_direct_in_builtin(
                        &ui,
                        &ui_weak,
                        &storage_c,
                        &bp,
                        prev_path,
                        title.clone(),
                        "Offline Download".to_string(),
                        proxy_port,
                    );
                    if let Some(sub_path) = sidecar {
                        load_local_subtitle_into_ui(&ui, &bp, &sub_path);
                    }
                    show_player_osd(&ui, &osd, &format!("Previous: {title}"));
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let osd = osd_epoch.clone();
        actions.on_player_next_episode(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let pstate = ui.global::<AppState>().get_player();
            let cur_id = pstate.media_id.to_string();
            let local_path = pstate.local_path.to_string();
            if cur_id.starts_with("torrent-ep:") {
                let eps = pstate.season_episodes;
                if let Some(pos) = (0..eps.row_count()).find(|&i| {
                    eps.row_data(i)
                        .map(|e| e.media_id.as_str() == cur_id.as_str())
                        .unwrap_or(false)
                }) {
                    if pos + 1 < eps.row_count() {
                        if let Some(next) = eps.row_data(pos + 1) {
                            ui.global::<Actions>().invoke_player_play_episode(next.media_id);
                        }
                    }
                }
            } else if !cur_id.is_empty() {
                if let Some(next_item) = find_adjacent_media(&storage_c, &cur_id, 1) {
                    let t = format_item_title(&next_item);
                    start_builtin_playback(&ui, &ui_weak, &storage_c, &bp, &next_item, proxy_port);
                    show_player_osd(&ui, &osd, &format!("Next: {t}"));
                }
            } else if !local_path.is_empty() {
                if let Some(next_path) = find_adjacent_offline(&ui, &local_path, 1) {
                    let p = PathBuf::from(&next_path);
                    let title = clean_local_video_title(&p);
                    let sidecar = find_local_sidecar_subtitle(&p);
                    open_direct_in_builtin(
                        &ui,
                        &ui_weak,
                        &storage_c,
                        &bp,
                        next_path,
                        title.clone(),
                        "Offline Download".to_string(),
                        proxy_port,
                    );
                    if let Some(sub_path) = sidecar {
                        load_local_subtitle_into_ui(&ui, &bp, &sub_path);
                    }
                    show_player_osd(&ui, &osd, &format!("Next: {title}"));
                }
            }
        });
    }

    // Global Command Palette Search & Execute (Ctrl+K)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_command_palette_search(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let q = query.trim().to_lowercase();
            let mut results: Vec<CommandItemData> = Vec::new();

            let nav_and_actions: &[(&str, &str, &str, &str, &str)] = &[
                ("Go to Home", "Dashboard & Continue Watching", "Tab", "tab", "0"),
                ("Go to Library", "Saved titles, statuses & airing schedule", "Tab", "tab", "9"),
                ("Go to Movies", "Unified FTP + Torrent movies", "Tab", "tab", "1"),
                ("Go to TV Shows", "Unified FTP + Torrent series", "Tab", "tab", "2"),
                ("Go to Anime", "Unified FTP + Torrent anime", "Tab", "tab", "7"),
                ("Go to Discover", "Trending TMDB catalog", "Tab", "tab", "11"),
                ("Go to Search (TMDB)", "Search TMDB movies, shows & anime", "Tab", "tab", "3"),
                ("Go to Servers", "Manage FTP, HTTP & Local Folder sources", "Tab", "tab", "4"),
                ("Go to Plugins", "Manage Stremio addons & live status", "Tab", "tab", "13"),
                ("Go to Downloads", "Active & queued downloads", "Tab", "tab", "6"),
                ("Go to Settings", "Appearance, Playback, Trakt & Storage", "Tab", "tab", "5"),
                ("Sync Trakt", "Pull latest watched history from Trakt", "Action", "action", "sync_trakt"),
                ("Sync Library / Index All Servers", "Re-scan all configured servers & local folders", "Action", "action", "index_all"),
                ("Fetch Missing Posters", "Enrich missing TMDB posters & metadata", "Action", "action", "refresh_tmdb"),
                ("Add Local Folder", "Add a local movie/anime folder as a media source", "Action", "action", "add_local_folder"),
                ("Test All Plugins", "Check live status of all enabled Stremio addons", "Action", "action", "test_addons"),
                ("Export Full Backup (JSON)", "Back up servers, plugins, library & settings", "Action", "action", "export_backup"),
                ("Import Full Backup (JSON)", "Restore from a saved JSON backup", "Action", "action", "import_backup"),
                ("Surprise Me", "Open a random unwatched title from your library", "Action", "action", "surprise_me"),
                ("Keyboard Shortcuts (?)", "View all keyboard shortcuts", "Help", "action", "shortcuts"),
            ];

            for &(title, sub, badge, kind, arg) in nav_and_actions {
                if q.is_empty()
                    || title.to_lowercase().contains(&q)
                    || sub.to_lowercase().contains(&q)
                {
                    results.push(CommandItemData {
                        title: title.into(),
                        subtitle: sub.into(),
                        badge: badge.into(),
                        action_kind: kind.into(),
                        action_arg: arg.into(),
                    });
                }
            }

            // Also search Library titles when user types a query
            if !q.is_empty() {
                let mut seen = HashSet::new();
                for entry in storage_c.list_torrent_library().unwrap_or_default() {
                    if entry.title.to_lowercase().contains(&q) && seen.insert(entry.key.clone()) {
                        let kind = if entry.media_type == "tv" {
                            "torrent_series"
                        } else {
                            "torrent_movie"
                        };
                        results.push(CommandItemData {
                            title: entry.title.into(),
                            subtitle: entry.release_year.unwrap_or_default().into(),
                            badge: "Library".into(),
                            action_kind: "open_detail".into(),
                            action_arg: format!("torrent:{}|{kind}", entry.key).into(),
                        });
                    }
                    if results.len() >= 18 {
                        break;
                    }
                }
                let st = ui.global::<AppState>();
                for model in [st.get_library_combined_items(), st.get_movies_list(), st.get_shows_list(), st.get_anime_list()] {
                    for i in 0..model.row_count() {
                        if results.len() >= 20 {
                            break;
                        }
                        if let Some(c) = model.row_data(i) {
                            let id_s = c.id.to_string();
                            if c.title.to_lowercase().contains(&q) && seen.insert(id_s.clone()) {
                                results.push(CommandItemData {
                                    title: c.title,
                                    subtitle: c.subtitle,
                                    badge: c.server_name,
                                    action_kind: "open_detail".into(),
                                    action_arg: format!("{id_s}|{}", c.kind).into(),
                                });
                            }
                        }
                    }
                }
            }

            results.truncate(16);
            ui.global::<AppState>()
                .set_command_palette_results(ModelRc::new(VecModel::from(results)));
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_command_palette_execute(move |kind, arg| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let acts = ui.global::<Actions>();
            match kind.as_str() {
                "tab" => {
                    if let Ok(tab_idx) = arg.parse::<i32>() {
                        acts.invoke_switch_tab(tab_idx);
                    }
                }
                "open_detail" => {
                    if let Some((id, k)) = arg.split_once('|') {
                        acts.invoke_open_detail(id.into(), k.into());
                    }
                }
                "action" => match arg.as_str() {
                    "sync_trakt" => acts.invoke_trakt_pull_watched(),
                    "index_all" => acts.invoke_index_all_servers(),
                    "refresh_tmdb" => acts.invoke_refresh_tmdb(),
                    "add_local_folder" => acts.invoke_add_local_folder(),
                    "test_addons" => acts.invoke_test_all_addons(),
                    "export_backup" => acts.invoke_export_full_backup(),
                    "import_backup" => acts.invoke_import_full_backup(),
                    "surprise_me" => acts.invoke_surprise_me(),
                    "shortcuts" => ui.global::<AppState>().set_shortcuts_modal_open(true),
                    _ => {}
                },
                _ => {}
            }
        });
    }

    // Clear Non-Library Temporary Cache (keeps Library & Currently Watching artwork intact)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_clear_non_library_cache(move || {
            let ui_w = ui_weak.clone();
            let st_bg = storage_c.clone();
            rt_c.spawn_blocking(move || {
                let limit_mb = st_bg
                    .get_settings()
                    .map(|s| s.cache_size_limit_mb)
                    .unwrap_or(500);
                let res = st_bg.clear_non_library_cache();
                let usage_lbl = format_cache_usage_label(&st_bg, limit_mb);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_cache_usage_text(usage_lbl.into());
                        match res {
                            Ok((count, freed)) => {
                                st.set_status_banner(
                                    format!(
                                        "Cleared {count} cached file(s) ({}) — Library posters preserved",
                                        format_bytes(freed)
                                    )
                                    .into(),
                                );
                            }
                            Err(e) => {
                                st.set_status_banner(format!("Cache clear warning: {e}").into());
                            }
                        }
                    }
                });
            });
        });
    }

    // Refresh TMDB-First Discovery Catalogs (Movies, TV Shows, Anime, Docs & Home)
    // Clicking Refresh on a TMDB tab (Movies/TV/Anime/Docs) advances to the next page for fresh content.
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_refresh_tmdb_catalogs(move || {
            let active_tab = ui_weak
                .upgrade()
                .map(|u| u.global::<AppState>().get_active_tab())
                .unwrap_or(0);
            let is_category_tab = matches!(active_tab, 1 | 2 | 7 | 8);
            let (page, update_home) = if is_category_tab {
                let prev = TMDB_CATALOG_PAGE.load(Ordering::Relaxed);
                let next = (prev % 10) + 1;
                TMDB_CATALOG_PAGE.store(next, Ordering::Relaxed);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.global::<AppState>().set_status_banner(
                        format!("Loading fresh TMDB titles (page {next})...").into(),
                    );
                }
                (next, false)
            } else {
                TMDB_CATALOG_PAGE.store(1, Ordering::Relaxed);
                (1, true)
            };
            refresh_tmdb_catalogs_async(ui_weak.clone(), storage_c.clone(), rt_c.clone(), page, update_home);
        });
    }

    // Multi-Select TMDB Content Language Toggle
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_toggle_pref_language(move |lang| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            let updated = toggle_pref_csv(st.get_pref_content_language().as_str(), lang.as_str(), true);
            st.set_pref_content_language(updated.clone().into());
            st.set_pref_language_chips(build_pref_language_chips(&updated));
            if let Ok(mut s) = storage_c.get_settings() {
                s.pref_content_language = updated;
                let _ = storage_c.save_settings(&s);
            }
            TMDB_CATALOG_PAGE.store(1, Ordering::Relaxed);
            refresh_tmdb_catalogs_async(ui_weak.clone(), storage_c.clone(), rt_c.clone(), 1, true);
        });
    }

    // Multi-Select TMDB Favorite Genre Toggle
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_toggle_pref_genre(move |genre| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            let updated = toggle_pref_csv(st.get_pref_favorite_genres().as_str(), genre.as_str(), false);
            st.set_pref_favorite_genres(updated.clone().into());
            st.set_pref_genre_chips(build_pref_genre_chips(&updated));
            if let Ok(mut s) = storage_c.get_settings() {
                s.pref_favorite_genres = updated;
                let _ = storage_c.save_settings(&s);
            }
            TMDB_CATALOG_PAGE.store(1, Ordering::Relaxed);
            refresh_tmdb_catalogs_async(ui_weak.clone(), storage_c.clone(), rt_c.clone(), 1, true);
        });
    }

    // =========================================================
    // LOCAL FOLDER SOURCE
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_add_local_folder(move || {
            let ui_w = ui_weak.clone();
            let st_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let rt_inner = rt_c.clone();
            rt_c.spawn_blocking(move || {
                let Some(folder) = rfd::FileDialog::new()
                    .set_title("Select Local Media Folder")
                    .pick_folder()
                else {
                    return;
                };
                let folder_path = folder.to_string_lossy().to_string();
                let folder_name = folder
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "Local Media".to_string());
                let server_id = format!("local-{}", now_unix_ts());
                let cfg = ServerConfig {
                    id: server_id.clone(),
                    name: folder_name.clone(),
                    kind: ServerKind::LocalFolder,
                    host_or_url: folder_path,
                    port: None,
                    username: None,
                    password: None,
                    root_path: "/".to_string(),
                    exclude_folders: String::new(),
                    enabled: true,
                    last_indexed_ts: None,
                    item_count: 0,
                };
                let _ = st_bg.upsert_server(&cfg);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<AppState>().set_status_banner(
                            format!("Added local folder '{folder_name}' — indexing...").into(),
                        );
                        refresh_ui_models_async(ui_w.clone(), st_bg, health_bg, rt_inner);
                        ui.global::<Actions>().invoke_index_server(server_id.into());
                    }
                });
            });
        });
    }

    // =========================================================
    // RESUMABLE DOWNLOADS & OPEN FOLDER
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let rt_c = rt.clone();
        actions.on_download_media(move |media_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id = media_id.to_string();
            let Ok(Some(item)) = storage_c.get_media(&id) else { return };
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == item.server_id) else { return };
            let settings = storage_c.get_settings().unwrap_or_default();
            let dl_dir = PathBuf::from(&settings.download_dir);

            let display_title = format_item_title(&item);
            done_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            ui.global::<AppState>()
                .set_status_banner(format!("Queued download: '{}'", item.file_name).into());
            show_download_toast(&ui, &epoch_c, "Download Started", &display_title, false);

            let ui_w = ui_weak.clone();
            let mgr_c = dl_mgr.clone();
            let done_cb = done_set.clone();
            let epoch_cb = epoch_c.clone();
            let _guard = rt_c.enter();
            dl_mgr.start_download(item, server, dl_dir, move || {
                let ui_inner = ui_w.clone();
                let mgr_inner = mgr_c.clone();
                let done_inner = done_cb.clone();
                let epoch_inner = epoch_cb.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_inner.upgrade() {
                        refresh_downloads(&ui, &mgr_inner, &done_inner, &epoch_inner);
                    }
                });
            });
            refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_pause_download(move |id| {
            dl_mgr.pause(id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let rt_c = rt.clone();
        actions.on_resume_download(move |id| {
            let ui_w = ui_weak.clone();
            let mgr_c = dl_mgr.clone();
            let done_cb = done_set.clone();
            let epoch_cb = epoch_c.clone();
            let _guard = rt_c.enter();
            dl_mgr.resume(id.as_str(), move || {
                let ui_inner = ui_w.clone();
                let mgr_inner = mgr_c.clone();
                let done_inner = done_cb.clone();
                let epoch_inner = epoch_cb.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_inner.upgrade() {
                        refresh_downloads(&ui, &mgr_inner, &done_inner, &epoch_inner);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_cancel_download(move |id| {
            dl_mgr.cancel(id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_remove_download(move |id| {
            dl_mgr.remove_entry(id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let storage_c_del = storage.clone();
        let rt_c_del = rt.clone();
        actions.on_delete_download_file(move |id| {
            done_set
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id.as_str());
            let res = dl_mgr.delete_file_and_remove(id.as_str());
            if let Some(ui) = ui_weak.upgrade() {
                match res {
                    Ok(()) => ui
                        .global::<AppState>()
                        .set_status_banner("Deleted downloaded file".into()),
                    Err(e) => ui
                        .global::<AppState>()
                        .set_status_banner(format!("Delete failed: {e}").into()),
                }
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
            refresh_offline_videos_async(ui_weak.clone(), storage_c_del.clone(), rt_c_del.clone());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_clear_finished_downloads(move || {
            dl_mgr.clear_finished();
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_pause_all_downloads(move || {
            dl_mgr.pause_all();
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let rt_c = rt.clone();
        actions.on_resume_all_downloads(move || {
            let ui_w = ui_weak.clone();
            let mgr_c = dl_mgr.clone();
            let done_cb = done_set.clone();
            let epoch_cb = epoch_c.clone();
            let _guard = rt_c.enter();
            dl_mgr.resume_all(move || {
                let ui_w2 = ui_w.clone();
                let mgr_c2 = mgr_c.clone();
                let done_c2 = done_cb.clone();
                let ep2 = epoch_cb.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w2.upgrade() {
                        refresh_downloads(&ui, &mgr_c2, &done_c2, &ep2);
                    }
                });
            });
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        actions.on_set_download_filter(move |_filter| {
            if let Some(ui) = ui_weak.upgrade() {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_open_download_folder(move |dest_path| {
            let trimmed_dest = dest_path.trim();
            if !trimmed_dest.is_empty() {
                downloads::open_in_file_manager(Path::new(trimmed_dest));
                return;
            }
            let configured_dir = ui_weak
                .upgrade()
                .map(|ui| ui.global::<AppState>().get_download_dir().trim().to_string())
                .unwrap_or_default();
            if !configured_dir.is_empty() {
                downloads::open_in_file_manager(Path::new(&configured_dir));
            }
        });
    }

    // =========================================================
    // SERVERS: ADD/EDIT, PING, IMPORT/EXPORT, LIVE BROWSER
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_save_server(
            move |edit_id, name, kind_str, host, port_str, user, pass, root, excludes| {
                let Some(ui) = ui_weak.upgrade() else { return };
                let mut host = host.trim().to_string();
                if host.is_empty() {
                    ui.global::<AppState>()
                        .set_status_banner("Host or URL is required".into());
                    return;
                }
                // Auto-detect HTTP Index when someone pastes an http:// or https:// URL
                let host_low = host.to_ascii_lowercase();
                let kind = if host_low.starts_with("http://") || host_low.starts_with("https://") {
                    ServerKind::HttpIndex
                } else if kind_str.as_str() == "HTTP Index" {
                    ServerKind::HttpIndex
                } else {
                    if host_low.starts_with("ftp://") {
                        host = host[6..].trim_start_matches('/').to_string();
                    }
                    ServerKind::Ftp
                };
                let name = if name.trim().is_empty() {
                    host.clone()
                } else {
                    name.trim().to_string()
                };
                let port = port_str.trim().parse::<u16>().ok();
                let root_path = if root.trim().is_empty() {
                    "/".to_string()
                } else {
                    root.trim().to_string()
                };

                let is_edit = !edit_id.trim().is_empty();
                let existing = if is_edit {
                    storage_c
                        .list_servers()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|s| s.id == edit_id.as_str())
                } else {
                    None
                };

                let server = ServerConfig {
                    id: existing
                        .as_ref()
                        .map(|s| s.id.clone())
                        .unwrap_or_else(|| Uuid::new_v4().to_string()),
                    name,
                    kind,
                    host_or_url: host,
                    port,
                    username: Some(user.trim().to_string()).filter(|s| !s.is_empty()),
                    password: Some(pass.to_string()).filter(|s| !s.is_empty()),
                    root_path,
                    exclude_folders: excludes.trim().to_string(),
                    enabled: true,
                    last_indexed_ts: existing.as_ref().and_then(|s| s.last_indexed_ts),
                    item_count: existing.as_ref().map(|s| s.item_count).unwrap_or(0),
                };

                if let Err(e) = storage_c.upsert_server(&server) {
                    ui.global::<AppState>()
                        .set_status_banner(format!("Failed to save server: {e}").into());
                    return;
                }
                refresh_ui_models_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    health_c.clone(),
                    rt_c.clone(),
                );
                ui.global::<AppState>().set_status_banner(
                    if is_edit {
                        format!("Updated server '{}'", server.name)
                    } else {
                        format!("Added server '{}'", server.name)
                    }
                    .into(),
                );
            },
        );
    }

    // Test Single Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_test_server(move |server_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == server_id.as_str()) else { return };
            ui.global::<AppState>()
                .set_status_banner(format!("Testing '{}'...", server.name).into());

            let ui_w = ui_weak.clone();
            rt_c.spawn(async move {
                let start = Instant::now();
                let res = match sources::create_source(&server) {
                    Ok(src) => src.test_connection().await,
                    Err(e) => Err(e),
                };
                let ms = start.elapsed().as_millis();
                let msg = match res {
                    Ok(()) => format!("Online: '{}' ({ms} ms)", server.name),
                    Err(e) => format!("Offline: '{}' ({e})", server.name),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<AppState>().set_status_banner(msg.into());
                    }
                });
            });
        });
    }

    // Ping All Servers (Live Health & Latency)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_ping_all_servers(move || {
            let Ok(servers) = storage_c.list_servers() else { return };
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>()
                    .set_status_banner("Pinging all servers...".into());
            }
            for server in servers {
                let ui_w = ui_weak.clone();
                let storage_bg = storage_c.clone();
                let h_map = health_c.clone();
                rt_c.spawn(async move {
                    let start = Instant::now();
                    let ok = match sources::create_source(&server) {
                        Ok(src) => src.test_connection().await.is_ok(),
                        Err(_) => false,
                    };
                    let ms = start.elapsed().as_millis();
                    let text = if ok {
                        let speed_suffix = if server.kind == ServerKind::HttpIndex {
                            let probe_start = Instant::now();
                            match reqwest::Client::builder()
                                .timeout(Duration::from_secs(3))
                                .build()
                                .ok()
                            {
                                Some(c) => match c.get(&server.host_or_url).send().await {
                                    Ok(r) => match r.bytes().await {
                                        Ok(b) if b.len() >= 1024 => {
                                            let secs = probe_start.elapsed().as_secs_f64().max(0.001);
                                            let kbps = (b.len() as f64 / 1024.0) / secs;
                                            if kbps >= 1024.0 {
                                                format!(" · {:.1} MB/s", kbps / 1024.0)
                                            } else {
                                                format!(" · {:.0} KB/s", kbps)
                                            }
                                        }
                                        _ => String::new(),
                                    },
                                    Err(_) => String::new(),
                                },
                                None => String::new(),
                            }
                        } else {
                            String::new()
                        };
                        format!("Online · {ms} ms{speed_suffix}")
                    } else {
                        "Offline".to_string()
                    };
                    h_map.lock().unwrap_or_else(|e| e.into_inner()).insert(server.id.clone(), (text, ok));
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            refresh_servers_only(&ui, &storage_bg, &h_map);
                            ui.global::<AppState>()
                                .set_status_banner("Server health updated".into());
                        }
                    });
                });
            }
        });
    }

    // Export Servers JSON
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_export_servers(move || {
            let ui_w = ui_weak.clone();
            let servers = storage_c.list_servers().unwrap_or_default();
            std::thread::spawn(move || {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Export Server Presets")
                    .set_file_name("veloftp_servers.json")
                    .add_filter("JSON", &["json"])
                    .save_file()
                {
                    let msg = match serde_json::to_string_pretty(&servers)
                        .map_err(anyhow::Error::from)
                        .and_then(|json| Ok(std::fs::write(&path, json)?))
                    {
                        Ok(()) => format!("Exported {} servers", servers.len()),
                        Err(e) => format!("Export failed: {e}"),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            ui.global::<AppState>().set_status_banner(msg.into());
                        }
                    });
                }
            });
        });
    }

    // Import Servers JSON
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_import_servers(move || {
            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let h_c = health_c.clone();
            let rt_bg = rt_c.clone();
            std::thread::spawn(move || {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Import Server Presets")
                    .add_filter("JSON", &["json"])
                    .pick_file()
                {
                    let res = std::fs::read_to_string(&path)
                        .map_err(anyhow::Error::from)
                        .and_then(|s| Ok(serde_json::from_str::<Vec<ServerConfig>>(&s)?));
                    let msg = match res {
                        Ok(list) => {
                            let mut added = 0usize;
                            for mut srv in list {
                                if srv.id.is_empty() {
                                    srv.id = Uuid::new_v4().to_string();
                                }
                                if storage_bg.upsert_server(&srv).is_ok() {
                                    added += 1;
                                }
                            }
                            format!("Imported {added} servers")
                        }
                        Err(e) => format!("Import failed: {e}"),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_w.upgrade() {
                            refresh_ui_models_async(
                                ui_w.clone(),
                                storage_bg,
                                h_c,
                                rt_bg,
                            );
                            ui.global::<AppState>().set_status_banner(msg.into());
                        }
                    });
                }
            });
        });
    }

    // Live Directory Browser
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let stack_c = browser_stack.clone();
        let rt_c = rt.clone();
        actions.on_open_server_browser(move |server_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == server_id.as_str()) else { return };
            let root = if server.root_path.trim().is_empty() {
                "/".to_string()
            } else {
                server.root_path.clone()
            };
            {
                let mut st = stack_c.lock().unwrap_or_else(|e| e.into_inner());
                st.clear();
                st.push(root.clone());
            }
            ui.global::<AppState>().set_active_tab(10);
            trigger_motion_entrance(&ui, true, false);
            load_live_browser_dir(ui_weak.clone(), rt_c.clone(), server, root, false);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let stack_c = browser_stack.clone();
        let rt_c = rt.clone();
        actions.on_browser_enter_dir(move |path| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let sid = ui.global::<AppState>().get_browser().server_id.to_string();
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == sid) else { return };
            let next_path = path.to_string();
            let can_up = {
                let mut st = stack_c.lock().unwrap_or_else(|e| e.into_inner());
                st.push(next_path.clone());
                st.len() > 1
            };
            load_live_browser_dir(ui_weak.clone(), rt_c.clone(), server, next_path, can_up);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let stack_c = browser_stack.clone();
        let rt_c = rt.clone();
        actions.on_browser_go_up(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let sid = ui.global::<AppState>().get_browser().server_id.to_string();
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == sid) else { return };
            let (prev_path, can_up) = {
                let mut st = stack_c.lock().unwrap_or_else(|e| e.into_inner());
                if st.len() > 1 {
                    st.pop();
                }
                let p = st.last().cloned().unwrap_or_else(|| "/".to_string());
                (p, st.len() > 1)
            };
            load_live_browser_dir(ui_weak.clone(), rt_c.clone(), server, prev_path, can_up);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_browser_stream_file(move |remote_path, file_name| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let br = ui.global::<AppState>().get_browser();
            let sid = br.server_id.to_string();
            let sname = br.server_name.to_string();
            let encoded = percent_encode_query(remote_path.as_str());
            let stream_url =
                format!("http://127.0.0.1:{proxy_port}/stream-direct/{sid}?path={encoded}");
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            record_last_used_source(&ui, &storage_c, &format!("FTP · {sname}"), 0);

            if builtin_available {
                open_direct_in_builtin(
                    &ui,
                    &ui_weak,
                    &storage_c,
                    &bp,
                    stream_url,
                    file_name.to_string(),
                    sname,
                    proxy_port,
                );
            } else {
                launch_external_for_item(&ui, &storage_c, &stream_url, file_name.as_str());
            }
        });
    }

    // Index Single Server
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let crawl_ctrl_c = crawl_control.clone();
        actions.on_index_server(move |server_id| {
            let Ok(servers) = storage_c.list_servers() else { return };
            let Some(server) = servers.into_iter().find(|s| s.id == server_id.as_str()) else { return };
            spawn_crawl_task(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
                vec![server],
                crawl_ctrl_c.clone(),
            );
        });
    }

    // Index All Servers
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let crawl_ctrl_c = crawl_control.clone();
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
            spawn_crawl_task(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
                servers,
                crawl_ctrl_c.clone(),
            );
        });
    }

    // Delete Server (off-thread so removing a server with 70k items never freezes UI)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_delete_server(move |server_id| {
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_busy_task(true);
                st.set_busy_task_cancellable(false);
                st.set_busy_task_progress(0.4);
                st.set_busy_task_text("Removing server & indexed entries...".into());
            }
            let sid = server_id.to_string();
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let ui_w = ui_weak.clone();
            let rt_bg = rt_c.clone();
            rt_c.spawn_blocking(move || {
                let res = storage_bg.delete_server(&sid);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        match res {
                            Ok(()) => {
                                refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_bg);
                                st.set_status_banner("Server removed".into());
                            }
                            Err(e) => {
                                st.set_status_banner(format!("Delete failed: {e}").into());
                            }
                        }
                    }
                });
            });
        });
    }

    // Trakt OAuth2 Connect (PKCE browser callback when Client Secret is blank, or Device Code if provided)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_trakt_connect(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let client_id = ui.global::<AppState>().get_trakt_client_id().trim().to_string();
            let client_secret = ui
                .global::<AppState>()
                .get_trakt_client_secret()
                .trim()
                .to_string();
            if client_id.is_empty() {
                ui.global::<AppState>()
                    .set_trakt_status_text("Please enter your Trakt Client ID first.".into());
                return;
            }

            // Persist client ID & optional secret immediately
            if let Ok(mut settings) = storage_c.get_settings() {
                settings.trakt_client_id = client_id.clone();
                settings.trakt_client_secret = client_secret.clone();
                let _ = storage_c.save_settings(&settings);
            }

            let my_epoch = TRAKT_AUTH_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
            ui.global::<AppState>().set_trakt_auth_pending(true);
            ui.global::<AppState>().set_trakt_user_code("".into());

            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();

            // PKCE flow (recommended by Trakt — no Client Secret needed!)
            if client_secret.is_empty() {
                ui.global::<AppState>().set_trakt_status_text(
                    "Opening Trakt in your browser — click Authorize to finish connecting...".into(),
                );
                rt_c.spawn(async move {
                    let (verifier, challenge) = trakt::generate_pkce_pair();
                    let auth_url = trakt::build_pkce_authorize_url(&client_id, &challenge);

                    let listener = match tokio::net::TcpListener::bind(trakt::TRAKT_PKCE_BIND_ADDR).await {
                        Ok(l) => l,
                        Err(e) => {
                            let msg = format!(
                                "✗ Could not start local callback server on {}: {e}",
                                trakt::TRAKT_PKCE_BIND_ADDR
                            );
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_status_text(msg.into());
                                }
                            });
                            return;
                        }
                    };

                    let _ = open::that(&auth_url);

                    #[derive(serde::Deserialize)]
                    struct CallbackQuery {
                        #[serde(default)]
                        code: Option<String>,
                        #[serde(default)]
                        error: Option<String>,
                    }

                    let (tx, mut rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
                    let tx_arc = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
                    let tx_route = tx_arc.clone();

                    let app = axum::Router::new().route(
                        "/callback",
                        axum::routing::get(move |axum::extract::Query(q): axum::extract::Query<CallbackQuery>| async move {
                            if let Some(sender) = tx_route.lock().unwrap_or_else(|e| e.into_inner()).take() {
                                if let Some(code) = q.code {
                                    let _ = sender.send(Ok(code));
                                } else {
                                    let _ = sender.send(Err(q.error.unwrap_or_else(|| "Authorization cancelled".to_string())));
                                }
                            }
                            axum::response::Html(
                                "<html><body style='background:#0d0d12;color:#f5f5f7;font-family:system-ui;display:flex;align-items:center;justify-content:center;height:100vh;margin:0'><div style='text-align:center'><h2>VeloFTP connected to Trakt</h2><p style='color:#a1a1aa'>You can close this tab and return to VeloFTP.</p></div></body></html>"
                            )
                        }),
                    );

                    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
                    tokio::spawn(async move {
                        let _ = axum::serve(listener, app)
                            .with_graceful_shutdown(async {
                                let _ = shutdown_rx.await;
                            })
                            .await;
                    });

                    // Wait up to 3 minutes for callback or user cancellation
                    let deadline = Instant::now() + Duration::from_secs(180);
                    let code_result: Option<Result<String, String>> = loop {
                        if TRAKT_AUTH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                            break None;
                        }
                        if Instant::now() >= deadline {
                            break Some(Err("Timed out waiting for Trakt authorization.".to_string()));
                        }
                        match rx.try_recv() {
                            Ok(res) => break Some(res),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                            }
                            Err(_) => break Some(Err("Callback channel closed.".to_string())),
                        }
                    };
                    let _ = shutdown_tx.send(());

                    let Some(res) = code_result else {
                        return; // Cancelled by user
                    };

                    let code = match res {
                        Ok(c) => c,
                        Err(e) => {
                            let msg = format!("✗ {e}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_status_text(msg.into());
                                }
                            });
                            return;
                        }
                    };

                    let Ok(client) = trakt::build_http_client() else { return };
                    match trakt::exchange_pkce_code(&client, &client_id, &code, &verifier).await {
                        Ok(tok) => {
                            let username = trakt::fetch_username(&client, &client_id, &tok.access_token)
                                .await
                                .unwrap_or_default();
                            let now = chrono::Utc::now().timestamp();
                            let base = if tok.created_at > 0 { tok.created_at } else { now };
                            let mut settings = storage_bg.get_settings().unwrap_or_default();
                            settings.trakt_client_id = client_id.clone();
                            settings.trakt_client_secret.clear();
                            settings.trakt_access_token = tok.access_token;
                            settings.trakt_refresh_token = tok.refresh_token;
                            settings.trakt_token_expires_at = base + tok.expires_in;
                            settings.trakt_username = username.clone();
                            settings.trakt_scrobble_enabled = true;
                            let _ = storage_bg.save_settings(&settings);

                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_connected(true);
                                    ui.global::<AppState>().set_trakt_scrobble_enabled(true);
                                    ui.global::<AppState>()
                                        .set_trakt_username(username.clone().into());
                                    ui.global::<AppState>().set_trakt_status_text(
                                        format!(
                                            "✓ Connected to Trakt{}",
                                            if username.is_empty() {
                                                String::new()
                                            } else {
                                                format!(" as @{username}")
                                            }
                                        )
                                        .into(),
                                    );
                                }
                            });
                        }
                        Err(e) => {
                            let msg = format!("✗ {e}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_status_text(msg.into());
                                }
                            });
                        }
                    }
                });
                return;
            }

            // Legacy Device Code flow (when Client Secret is provided)
            ui.global::<AppState>()
                .set_trakt_status_text("Requesting Trakt activation code...".into());
            rt_c.spawn(async move {
                let Ok(client) = trakt::build_http_client() else { return };
                let dev = match trakt::request_device_code(&client, &client_id).await {
                    Ok(d) => d,
                    Err(e) => {
                        let msg = format!("✗ {e}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.global::<AppState>().set_trakt_auth_pending(false);
                                ui.global::<AppState>().set_trakt_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                let _ = open::that(&dev.verification_url);
                let user_code = dev.user_code.clone();
                let verify_url = dev.verification_url.clone();
                let ui_show = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if TRAKT_AUTH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }
                    if let Some(ui) = ui_show.upgrade() {
                        ui.global::<AppState>().set_trakt_user_code(user_code.into());
                        ui.global::<AppState>()
                            .set_trakt_verification_url(verify_url.into());
                        ui.global::<AppState>().set_trakt_status_text(
                            "Waiting for you to authorize in your browser...".into(),
                        );
                    }
                });

                let mut interval_secs = dev.interval.max(5);
                let deadline = Instant::now() + Duration::from_secs(dev.expires_in);
                while Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_secs(interval_secs)).await;
                    if TRAKT_AUTH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }

                    match trakt::poll_device_token(
                        &client,
                        &client_id,
                        &client_secret,
                        &dev.device_code,
                    )
                    .await
                    {
                        Ok(trakt::DevicePollStatus::Pending) => {}
                        Ok(trakt::DevicePollStatus::SlowDown) => {
                            interval_secs += 5;
                        }
                        Ok(trakt::DevicePollStatus::Authorized(tok)) => {
                            let username = trakt::fetch_username(&client, &client_id, &tok.access_token)
                                .await
                                .unwrap_or_default();
                            let now = chrono::Utc::now().timestamp();
                            let base = if tok.created_at > 0 { tok.created_at } else { now };
                            let mut settings = storage_bg.get_settings().unwrap_or_default();
                            settings.trakt_client_id = client_id.clone();
                            settings.trakt_client_secret = client_secret.clone();
                            settings.trakt_access_token = tok.access_token;
                            settings.trakt_refresh_token = tok.refresh_token;
                            settings.trakt_token_expires_at = base + tok.expires_in;
                            settings.trakt_username = username.clone();
                            settings.trakt_scrobble_enabled = true;
                            let _ = storage_bg.save_settings(&settings);

                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_user_code("".into());
                                    ui.global::<AppState>().set_trakt_connected(true);
                                    ui.global::<AppState>().set_trakt_scrobble_enabled(true);
                                    ui.global::<AppState>()
                                        .set_trakt_username(username.clone().into());
                                    ui.global::<AppState>().set_trakt_status_text(
                                        format!(
                                            "✓ Connected to Trakt{}",
                                            if username.is_empty() {
                                                String::new()
                                            } else {
                                                format!(" as @{username}")
                                            }
                                        )
                                        .into(),
                                    );
                                }
                            });
                            return;
                        }
                        Ok(trakt::DevicePollStatus::Denied) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_user_code("".into());
                                    ui.global::<AppState>()
                                        .set_trakt_status_text("✗ Authorization denied on Trakt.".into());
                                }
                            });
                            return;
                        }
                        Ok(trakt::DevicePollStatus::Expired) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_user_code("".into());
                                    ui.global::<AppState>()
                                        .set_trakt_status_text("✗ Activation code expired. Try again.".into());
                                }
                            });
                            return;
                        }
                        Err(e) => {
                            let msg = format!("✗ Trakt poll error: {e}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_w.upgrade() {
                                    ui.global::<AppState>().set_trakt_auth_pending(false);
                                    ui.global::<AppState>().set_trakt_user_code("".into());
                                    ui.global::<AppState>().set_trakt_status_text(msg.into());
                                }
                            });
                            return;
                        }
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if TRAKT_AUTH_EPOCH.load(Ordering::SeqCst) == my_epoch {
                        if let Some(ui) = ui_w.upgrade() {
                            ui.global::<AppState>().set_trakt_auth_pending(false);
                            ui.global::<AppState>().set_trakt_user_code("".into());
                            ui.global::<AppState>()
                                .set_trakt_status_text("✗ Activation code expired.".into());
                        }
                    }
                });
            });
        });
    }

    // Trakt Cancel Pending Device Auth
    {
        let ui_weak = ui.as_weak();
        actions.on_trakt_cancel_auth(move || {
            TRAKT_AUTH_EPOCH.fetch_add(1, Ordering::SeqCst);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>().set_trakt_auth_pending(false);
                ui.global::<AppState>().set_trakt_user_code("".into());
                ui.global::<AppState>()
                    .set_trakt_status_text("Trakt sign-in cancelled.".into());
            }
        });
    }

    // Trakt Disconnect
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        actions.on_trakt_disconnect(move || {
            TRAKT_AUTH_EPOCH.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut settings) = storage_c.get_settings() {
                settings.trakt_access_token.clear();
                settings.trakt_refresh_token.clear();
                settings.trakt_token_expires_at = 0;
                settings.trakt_username.clear();
                let _ = storage_c.save_settings(&settings);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>().set_trakt_connected(false);
                ui.global::<AppState>().set_trakt_username("".into());
                ui.global::<AppState>().set_trakt_auth_pending(false);
                ui.global::<AppState>()
                    .set_trakt_status_text("Disconnected from Trakt.".into());
            }
        });
    }

    // Pull Watched History from Trakt (syncs into both FTP and Torrent watched state)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_trakt_pull_watched(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.global::<AppState>().set_trakt_syncing(true);
            ui.global::<AppState>()
                .set_trakt_status_text("Pulling watched history from Trakt...".into());

            let ui_w = ui_weak.clone();
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let rt_bg = rt_c.clone();
            rt_c.spawn(async move {
                let pull = match trakt::pull_watched_history(&storage_bg).await {
                    Ok(p) => p,
                    Err(e) => {
                        let msg = format!("✗ Trakt pull failed: {e}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                ui.global::<AppState>().set_trakt_syncing(false);
                                ui.global::<AppState>().set_trakt_status_text(msg.into());
                            }
                        });
                        return;
                    }
                };

                let ts = now_unix_ts();
                let mut movies_marked = 0usize;
                let mut episodes_marked = 0usize;

                // 1. Apply to Torrent progress (movies & episodes by TMDB ID)
                for &tmdb_id in &pull.movie_tmdb_ids {
                    let _ = storage_bg.upsert_torrent_progress(&crate::models::TorrentProgress {
                        key: format!("movie:{tmdb_id}"),
                        position_secs: 0.0,
                        duration_secs: 0.0,
                        watched: true,
                        updated_ts: ts,
                    });
                    movies_marked += 1;
                }
                for &(tmdb_id, s, e) in &pull.episode_tmdb_keys {
                    let _ = storage_bg.upsert_torrent_progress(&crate::models::TorrentProgress {
                        key: format!("tv:{tmdb_id}:{s}:{e}"),
                        position_secs: 0.0,
                        duration_secs: 0.0,
                        watched: true,
                        updated_ts: ts,
                    });
                    episodes_marked += 1;
                }
                for &tmdb_id in &pull.show_watched_tmdb_ids {
                    let _ = storage_bg.upsert_torrent_progress(&crate::models::TorrentProgress {
                        key: format!("tv:{tmdb_id}"),
                        position_secs: 0.0,
                        duration_secs: 0.0,
                        watched: true,
                        updated_ts: ts,
                    });
                }

                // 2. Apply to FTP media items (matched by enriched TMDB ID)
                let tmdb_map = build_tmdb_map(&storage_bg);
                if let Ok(all_media) = storage_bg.list_media() {
                    for m in all_media {
                        let Some(tmdb_id) = m
                            .tmdb_key
                            .as_deref()
                            .and_then(|k| tmdb_map.get(k))
                            .map(|t| t.tmdb_id)
                        else {
                            continue;
                        };
                        if let (Some(s), Some(e)) = (m.season, m.episode) {
                            if pull.episode_tmdb_keys.contains(&(tmdb_id, s as u32, e as u32)) {
                                let _ = storage_bg.set_watched(&format!("ep:{}", m.id), true);
                            }
                            if pull.show_watched_tmdb_ids.contains(&tmdb_id) {
                                let _ = storage_bg.set_watched(&item_group_key(&m), true);
                            }
                        } else if pull.movie_tmdb_ids.contains(&tmdb_id) {
                            let _ = storage_bg.set_watched(&item_group_key(&m), true);
                            let _ = storage_bg.set_watched(&format!("ep:{}", m.id), true);
                        }
                    }
                }

                // 3. Save pulled Trakt watched movies & shows into Library (if not already saved)
                let mut library_added = 0usize;
                for m in &pull.movies {
                    let Some(tmdb_id) = m.tmdb_id else { continue };
                    let key = format!("movie:{tmdb_id}");
                    if storage_bg
                        .get_torrent_library_entry(&key)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        let _ = storage_bg.upsert_torrent_library_entry(
                            &crate::models::TorrentLibraryEntry {
                                key,
                                tmdb_id,
                                imdb_id: m.imdb_id.clone(),
                                media_type: "movie".to_string(),
                                title: m.title.clone(),
                                overview: String::new(),
                                poster_path: None,
                                backdrop_path: None,
                                release_year: m.year.map(|y| y.to_string()),
                                rating: None,
                                seasons: Vec::new(),
                                added_ts: ts,
                                refreshed_ts: 0,
                            },
                        );
                        library_added += 1;
                    }
                }
                for sh in &pull.shows {
                    let Some(tmdb_id) = sh.tmdb_id else { continue };
                    let key = format!("tv:{tmdb_id}");
                    if storage_bg
                        .get_torrent_library_entry(&key)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        let _ = storage_bg.upsert_torrent_library_entry(
                            &crate::models::TorrentLibraryEntry {
                                key,
                                tmdb_id,
                                imdb_id: sh.imdb_id.clone(),
                                media_type: "tv".to_string(),
                                title: sh.title.clone(),
                                overview: String::new(),
                                poster_path: None,
                                backdrop_path: None,
                                release_year: sh.year.map(|y| y.to_string()),
                                rating: None,
                                seasons: Vec::new(),
                                added_ts: ts,
                                refreshed_ts: 0,
                            },
                        );
                        library_added += 1;
                    }
                    let _ = recompute_torrent_show_watched(&storage_bg, tmdb_id, None);
                }

                let summary = if library_added > 0 {
                    format!(
                        "✓ Synced from Trakt: {movies_marked} movies & {episodes_marked} episodes watched ({library_added} saved to Library)"
                    )
                } else {
                    format!(
                        "✓ Synced from Trakt: {movies_marked} movies & {episodes_marked} episodes watched"
                    )
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.global::<AppState>().set_trakt_syncing(false);
                        ui.global::<AppState>().set_trakt_status_text(summary.clone().into());
                        ui.global::<AppState>().set_status_banner(summary.into());
                        let cards = build_torrent_library_cards(&storage_bg);
                        ui.global::<AppState>()
                            .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                        refresh_library_views(&ui, &storage_bg);
                        refresh_history(&ui, &storage_bg);
                        backfill_trakt_library_metadata_async(
                            ui_w.clone(),
                            storage_bg.clone(),
                            rt_bg.clone(),
                        );
                        refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_bg);
                    }
                });
            });
        });
    }

    // Save All Settings & Theme Tokens (Non-blocking)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp_c = builtin_player.clone();
        let dl_c = download_mgr.clone();
        let rt_c = rt.clone();
        let discord_rpc_save = discord_rpc.clone();
        actions.on_save_all_settings(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let state = ui.global::<AppState>();
            let theme = ui.global::<Theme>();

            let dl_str = state.get_download_dir().trim().to_string();
            let tmdb_key = state.get_tmdb_api_key().trim().to_string();
            let os_key = state.get_opensubtitles_api_key().trim().to_string();
            let trakt_client_id = state.get_trakt_client_id().trim().to_string();
            let trakt_client_secret = state.get_trakt_client_secret().trim().to_string();
            let trakt_scrobble_enabled = state.get_trakt_scrobble_enabled();
            let player_path = state.get_player_path().trim().to_string();
            let max_depth = state.get_max_crawl_depth().clamp(1, 12) as usize;
            let auto_launch = state.get_auto_launch_windows_default();
            let theme_preset = theme.get_preset().to_string();
            let accent_override = theme.get_accent_override().to_string();
            let card_density = theme.get_card_density().to_string();
            let corner_style = theme.get_corner_style().to_string();
            let reduced_motion = Some(theme.get_reduced_motion());
            let sub_font_size = state.get_sub_font_size();
            let sub_size_pct = state.get_sub_size_pct().clamp(50, 250);
            let sub_bottom_offset = state.get_sub_bottom_offset().clamp(12, 240);
            let sub_color = state.get_sub_color().to_string();
            let sub_bg_style = state.get_sub_bg_style().to_string();
            let sub_bold = state.get_sub_bold();
            let sub_italic = state.get_sub_italic();
            let skip_seconds = state.get_skip_seconds();
            let show_skip_intro = state.get_show_skip_intro();
            let skip_intro_seconds = state.get_skip_intro_seconds().clamp(5, 600);
            let show_chapter_markers = state.get_show_chapter_markers();
            let autoplay_next = state.get_autoplay_next();
            let hw_accel = state.get_hw_accel();
            let audio_preset = state.get_player().audio_preset.to_string();
            let auto_sync_hours = state.get_auto_sync_hours();
            let download_speed_limit_mbps = state.get_download_speed_limit();
            let max_concurrent_downloads = state.get_max_concurrent_downloads().clamp(1, 6);
            let smart_autoplay_best_stream = state.get_smart_autoplay_best_stream();
            let preferred_stream_quality = state.get_preferred_stream_quality().to_string();
            let pref_content_language = state.get_pref_content_language().to_string();
            let pref_favorite_genres = state.get_pref_favorite_genres().to_string();
            let pref_discovery_sort = state.get_pref_discovery_sort().to_string();
            let cache_size_limit_mb = state.get_cache_size_limit_mb();
            dl_c.set_max_concurrent(max_concurrent_downloads as usize);
            let start_at_startup = state.get_start_at_startup();
            let start_minimized = state.get_start_minimized();
            let close_to_tray = state.get_close_to_tray();
            let discord_rpc_enabled = state.get_discord_rpc();
            let preferred_audio_lang = state.get_preferred_audio_lang().to_string();
            let preferred_sub_lang = state.get_preferred_sub_lang().to_string();
            let trakt_auto_sync_startup = state.get_trakt_auto_sync_startup();
            discord_rpc_save.set_enabled(discord_rpc_enabled);
            if state.get_player().open {
                let cbs = make_playback_callbacks(
                    ui_weak.clone(),
                    storage_c.clone(),
                    bp_c.clone(),
                    None,
                    proxy_port,
                );
                if bp_c.set_hw_accel_live(hw_accel, cbs) {
                    let mut p = state.get_player();
                    let old_lbl = if hw_accel { "HW Decode: Software" } else { "HW Decode: Auto" };
                    let new_lbl = if hw_accel { "HW Decode: Auto" } else { "HW Decode: Software" };
                    let stats = p.stats_text.to_string().replace(old_lbl, new_lbl);
                    p.stats_text = stats.into();
                    p.status_text = if hw_accel {
                        "Hardware decoding enabled".into()
                    } else {
                        "Software decoding enabled".into()
                    };
                    state.set_player(p);
                }
            } else {
                bp_c.set_hw_accel(hw_accel);
            }
            dl_c.set_speed_limit_mbps(download_speed_limit_mbps.max(0) as u64);

            state.set_status_banner("Saving settings...".into());

            let storage_bg = storage_c.clone();
            let ui_w = ui_weak.clone();
            rt_c.spawn_blocking(move || {
                let existing = storage_bg.get_settings().unwrap_or_default();
                let settings = AppSettings {
                    tmdb_api_key: tmdb_key,
                    opensubtitles_api_key: os_key,
                    player_path: player_path.clone(),
                    download_dir: if dl_str.is_empty() {
                        AppSettings::default().download_dir
                    } else {
                        dl_str
                    },
                    max_crawl_depth: max_depth,
                    auto_launch_windows_default: auto_launch,
                    custom_players: existing.custom_players,
                    theme_preset,
                    accent_override,
                    card_density,
                    corner_style,
                    reduced_motion,
                    sub_font_size,
                    sub_size_pct,
                    sub_bottom_offset,
                    sub_color,
                    sub_bg_style,
                    sub_bold,
                    sub_italic,
                    skip_seconds,
                    show_skip_intro,
                    skip_intro_seconds,
                    show_chapter_markers,
                    autoplay_next,
                    hw_accel,
                    audio_preset: if audio_preset.is_empty() {
                        "Normal".to_string()
                    } else {
                        audio_preset
                    },
                    auto_sync_hours,
                    download_speed_limit_mbps,
                    start_at_startup,
                    start_minimized,
                    close_to_tray,
                    onboarding_completed: existing.onboarding_completed,
                    discord_rpc: discord_rpc_enabled,
                    preferred_audio_lang,
                    preferred_sub_lang,
                    trakt_client_id,
                    trakt_client_secret,
                    trakt_access_token: existing.trakt_access_token,
                    trakt_refresh_token: existing.trakt_refresh_token,
                    trakt_token_expires_at: existing.trakt_token_expires_at,
                    trakt_username: existing.trakt_username,
                    trakt_scrobble_enabled,
                    last_used_source_label: existing.last_used_source_label,
                    last_used_source_tab: existing.last_used_source_tab,
                    show_track_prefs: existing.show_track_prefs,
                    trakt_auto_sync_startup,
                    library_statuses: existing.library_statuses,
                    user_ratings: existing.user_ratings,
                    max_concurrent_downloads,
                    smart_autoplay_best_stream,
                    preferred_stream_quality,
                    pref_content_language,
                    pref_favorite_genres,
                    pref_discovery_sort,
                    cache_size_limit_mb,
                };
                let _ = storage_bg.enforce_cache_limit_mb(cache_size_limit_mb);

                let startup_changed = start_at_startup != existing.start_at_startup
                    || start_minimized != existing.start_minimized;
                let player_changed = player_path != existing.player_path;
                let dl_dir_changed = settings.download_dir != existing.download_dir;

                let save_res = storage_bg.save_settings(&settings);
                if startup_changed {
                    if let Err(e) =
                        tray_startup::set_windows_startup(start_at_startup, start_minimized)
                    {
                        error!("Failed updating Windows startup registry: {e:#}");
                    }
                }
                let detected = if player_changed {
                    Some(
                        player::detect_player(&player_path)
                            .map(|p| format!("{} ({})", p.name, p.path.display()))
                            .unwrap_or_else(|| "None detected".to_string()),
                    )
                } else {
                    None
                };

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        if let Some(det) = detected {
                            st.set_detected_player(det.into());
                        }
                        match save_res {
                            Ok(()) => {
                                st.set_status_banner("Settings saved".into());
                                if dl_dir_changed {
                                    ui.global::<Actions>().invoke_refresh_offline_videos();
                                }
                            }
                            Err(e) => st.set_status_banner(format!("Save failed: {e}").into()),
                        }
                    }
                });
            });
        });
    }

    // Refresh TMDB metadata (with live progress & cancellation)
    let tmdb_cancel = Arc::new(AtomicBool::new(false));
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let tmdb_cancel_c = tmdb_cancel.clone();
        actions.on_refresh_tmdb(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let settings = storage_c.get_settings().unwrap_or_default();
            let api_key = settings.tmdb_api_key.trim().to_string();
            if api_key.is_empty() {
                ui.global::<AppState>()
                    .set_status_banner("Enter & save a TMDB API key first".into());
                return;
            }
            spawn_tmdb_enrichment_task(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
                api_key,
                tmdb_cancel_c.clone(),
            );
        });
    }
    {
        let ui_weak = ui.as_weak();
        let tmdb_cancel_c = tmdb_cancel.clone();
        actions.on_stop_tmdb_fetch(move || {
            tmdb_cancel_c.store(true, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>()
                    .set_tmdb_progress_text("Stopping TMDB poster fetch...".into());
            }
        });
    }

    // =========================================================
    // NEW PLAYER FEATURES: HOVER SEEK, UP-NEXT, A-B, SLEEP, EQ
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        actions.on_player_hover_seek(move |target| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut p = ui.global::<AppState>().get_player();
            p.hover_time_text = format_duration(target as f64).into();
            p.hover_chapter_text = bp.chapter_title_at(target as f64).into();
            ui.global::<AppState>().set_player(p);
        });
    }
    {
        let ui_weak = ui.as_weak();
        actions.on_player_cancel_up_next(move || {
            UP_NEXT_CANCELLED.store(true, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                let mut p = ui.global::<AppState>().get_player();
                p.up_next_visible = false;
                ui.global::<AppState>().set_player(p);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_cycle_ab_repeat(move || {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let label = bp.cycle_ab_repeat();
            let mut p = ui.global::<AppState>().get_player();
            p.ab_label = label.clone().into();
            p.status_text = format!("A–B Repeat: {label}").into();
            ui.global::<AppState>().set_player(p);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let dl_ref = sleep_deadline.clone();
        actions.on_player_set_sleep_timer(move |mins| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let label = if mins == 0 {
                *dl_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
                SLEEP_END_OF_EP.store(false, Ordering::Relaxed);
                "Off".to_string()
            } else if mins < 0 {
                *dl_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
                SLEEP_END_OF_EP.store(true, Ordering::Relaxed);
                "End of Ep".to_string()
            } else {
                *dl_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_secs((mins as u64) * 60));
                SLEEP_END_OF_EP.store(false, Ordering::Relaxed);
                format!("{mins}m")
            };
            let mut p = ui.global::<AppState>().get_player();
            p.sleep_timer_label = label.clone().into();
            p.status_text = format!("Sleep Timer: {label}").into();
            ui.global::<AppState>().set_player(p);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let bp = builtin_player.clone();
        let act = last_hud_activity.clone();
        actions.on_player_set_audio_preset(move |preset| {
            *act.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut p = ui.global::<AppState>().get_player();
            p.audio_preset = preset.clone();
            p.status_text = format!("Audio EQ: {preset}").into();
            let cur_id = p.media_id.to_string();
            ui.global::<AppState>().set_player(p);

            let item_opt = storage_c.get_media(&cur_id).ok().flatten();
            let cbs = make_playback_callbacks(
                ui_weak.clone(),
                storage_c.clone(),
                bp.clone(),
                item_opt,
                proxy_port,
            );
            bp.set_audio_preset(preset.as_str(), cbs);
        });
    }

    // =========================================================
    // CUSTOM PLAYLISTS, FIX MATCH, BATCH SEASON DL, CMD PALETTE, DIAGNOSTICS
    // =========================================================
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_create_playlist(move |name| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let Some(ui) = ui_weak.upgrade() else { return };
            let pl = CustomPlaylist {
                id: Uuid::new_v4().to_string(),
                name: trimmed.to_string(),
                item_keys: Vec::new(),
            };
            if storage_c.upsert_playlist(&pl).is_ok() {
                ui.global::<AppState>().set_selected_playlist_id(pl.id.into());
                refresh_ui_models_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    health_c.clone(),
                    rt_c.clone(),
                );
                ui.global::<AppState>()
                    .set_status_banner(format!("Created playlist '{trimmed}'").into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_delete_playlist(move |pl_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let _ = storage_c.delete_playlist(pl_id.as_str());
            ui.global::<AppState>().set_selected_playlist_id(SharedString::default());
            refresh_ui_models_async(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
            );
            ui.global::<AppState>().set_status_banner("Playlist deleted".into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_select_playlist(move |pl_id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.global::<AppState>().set_selected_playlist_id(pl_id);
            refresh_ui_models_async(
                ui_weak.clone(),
                storage_c.clone(),
                health_c.clone(),
                rt_c.clone(),
            );
            trigger_motion_entrance(&ui, false, true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_toggle_playlist_item(move |pl_id, item_key| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if let Ok(added) = storage_c.toggle_playlist_item(pl_id.as_str(), item_key.as_str()) {
                refresh_ui_models_async(
                    ui_weak.clone(),
                    storage_c.clone(),
                    health_c.clone(),
                    rt_c.clone(),
                );
                ui.global::<AppState>().set_status_banner(
                    if added { "Added to playlist" } else { "Removed from playlist" }.into(),
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let rt_c = rt.clone();
        actions.on_fix_match_search(move |query| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let api_key = storage_c.get_settings().unwrap_or_default().tmdb_api_key;
            let mut det = ui.global::<AppState>().get_detail();
            let target_key = det.item_key.to_string();
            let is_show = det.is_show;
            det.fix_match_status = "Searching TMDB...".into();
            ui.global::<AppState>().set_detail(det);

            let q = query.to_string();
            let ui_w = ui_weak.clone();
            rt_c.spawn(async move {
                let res = tmdb::search_tmdb_candidates(&api_key, &q, is_show).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let mut d = ui.global::<AppState>().get_detail();
                        if !d.open || d.item_key.as_str() != target_key.as_str() {
                            return;
                        }
                        match res {
                            Ok(hits) => {
                                d.fix_match_status = format!("Found {} matches — click one to apply", hits.len()).into();
                                let models: Vec<TmdbMatchOption> = hits
                                    .into_iter()
                                    .map(|h| TmdbMatchOption {
                                        tmdb_id: h.tmdb_id as i32,
                                        media_type: h.media_type.into(),
                                        title: h.title.into(),
                                        year: h.year.into(),
                                        rating: h.rating.into(),
                                    })
                                    .collect();
                                d.fix_match_results = ModelRc::new(VecModel::from(models));
                            }
                            Err(e) => {
                                d.fix_match_status = format!("{e}").into();
                                d.fix_match_results = ModelRc::new(VecModel::from(Vec::<TmdbMatchOption>::new()));
                            }
                        }
                        ui.global::<AppState>().set_detail(d);
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_c = download_mgr.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_fix_match_apply(move |tmdb_id, media_type| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let api_key = storage_c.get_settings().unwrap_or_default().tmdb_api_key;
            let mut det = ui.global::<AppState>().get_detail();
            let item_key = det.item_key.to_string();
            let is_show = det.is_show;
            let open_id = if is_show {
                item_key.clone()
            } else {
                det.primary_media_id.to_string()
            };
            let sel_season = det.selected_season;
            let apply_epoch = DETAIL_OPEN_EPOCH.load(Ordering::SeqCst);
            det.fix_match_status = "Applying match...".into();
            ui.global::<AppState>().set_detail(det);

            let ui_w = ui_weak.clone();
            let st_bg = storage_c.clone();
            let dl_bg = dl_c.clone();
            let h_bg = health_c.clone();
            let rt_bg = rt_c.clone();
            let mtype = media_type.to_string();
            rt_c.spawn(async move {
                let prev_meta = st_bg.get_tmdb(&item_key).ok().flatten();
                let res = tmdb::apply_manual_tmdb_match(
                    &st_bg,
                    &api_key,
                    &item_key,
                    tmdb_id.max(0) as u64,
                    &mtype,
                )
                .await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        match res {
                            Ok(meta) => {
                                if let Some(prev) = prev_meta {
                                    evict_image_cache_path(prev.poster_local_path.as_deref());
                                    evict_image_cache_path(prev.backdrop_local_path.as_deref());
                                }
                                evict_image_cache_path(meta.poster_local_path.as_deref());
                                evict_image_cache_path(meta.backdrop_local_path.as_deref());
                                refresh_ui_models_async(
                                    ui_w.clone(),
                                    st_bg.clone(),
                                    h_bg,
                                    rt_bg.clone(),
                                );
                                let cur_det = ui.global::<AppState>().get_detail();
                                if cur_det.open
                                    && cur_det.item_key.as_str() == item_key.as_str()
                                    && DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) == apply_epoch
                                {
                                    open_detail_modal_async(
                                        ui_w.clone(),
                                        st_bg,
                                        dl_bg,
                                        open_id,
                                        if is_show { "Show" } else { "Movie" }.to_string(),
                                        if is_show { Some(sel_season) } else { None },
                                        rt_bg,
                                    );
                                }
                                ui.global::<AppState>().set_status_banner(
                                    format!("Updated match to '{}'", meta.title).into(),
                                );
                            }
                            Err(e) => {
                                let mut d = ui.global::<AppState>().get_detail();
                                if d.open && d.item_key.as_str() == item_key.as_str() {
                                    d.fix_match_status = format!("Apply failed: {e}").into();
                                    ui.global::<AppState>().set_detail(d);
                                }
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let dl_mgr = download_mgr.clone();
        let done_set = completed_dl_toasts.clone();
        let epoch_c = toast_epoch.clone();
        let rt_c = rt.clone();
        actions.on_download_season(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let det = ui.global::<AppState>().get_detail();
            let Ok(servers) = storage_c.list_servers() else { return };
            let settings = storage_c.get_settings().unwrap_or_default();
            let dl_dir = PathBuf::from(&settings.download_dir);
            let mut queued = 0usize;

            let _guard = rt_c.enter();
            for i in 0..det.episodes.row_count() {
                let Some(ep) = det.episodes.row_data(i) else { continue };
                let Ok(Some(item)) = storage_c.get_media(ep.media_id.as_str()) else { continue };
                let Some(server) = servers.iter().find(|s| s.id == item.server_id).cloned() else { continue };
                done_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&item.id);
                let ui_w = ui_weak.clone();
                let mgr_c = dl_mgr.clone();
                let done_cb = done_set.clone();
                let epoch_cb = epoch_c.clone();
                dl_mgr.start_download(item, server, dl_dir.clone(), move || {
                    let ui_inner = ui_w.clone();
                    let mgr_inner = mgr_c.clone();
                    let done_inner = done_cb.clone();
                    let epoch_inner = epoch_cb.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_inner.upgrade() {
                            refresh_downloads(&ui, &mgr_inner, &done_inner, &epoch_inner);
                        }
                    });
                });
                queued += 1;
            }
            if queued > 0 {
                refresh_downloads(&ui, &dl_mgr, &done_set, &epoch_c);
                show_download_toast(
                    &ui,
                    &epoch_c,
                    "Batch Season Queued",
                    &format!("{} episodes added to Downloads", queued),
                    false,
                );
            }
        });
    }
    let busy_cancel = Arc::new(AtomicBool::new(false));
    {
        let ui_weak = ui.as_weak();
        let busy_cancel_c = busy_cancel.clone();
        actions.on_stop_busy_task(move || {
            busy_cancel_c.store(true, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>()
                    .set_busy_task_text("Stopping task...".into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_prune_orphan_media(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_busy_task(true);
                st.set_busy_task_cancellable(false);
                st.set_busy_task_progress(0.3);
                st.set_busy_task_text("Pruning orphaned library entries...".into());
            }
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let ui_w = ui_weak.clone();
            let rt_bg = rt_c.clone();
            rt_c.spawn_blocking(move || {
                let res = storage_bg.prune_orphan_media();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        match res {
                            Ok(n) => {
                                refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_bg);
                                st.set_status_banner(format!("Pruned {n} orphaned entries").into());
                            }
                            Err(e) => {
                                st.set_status_banner(format!("Prune failed: {e}").into());
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        actions.on_clear_poster_cache(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_busy_task(true);
                st.set_busy_task_cancellable(false);
                st.set_busy_task_progress(0.3);
                st.set_busy_task_text("Clearing cached posters...".into());
            }
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let ui_w = ui_weak.clone();
            let rt_bg = rt_c.clone();
            rt_c.spawn_blocking(move || {
                let res = storage_bg.clear_poster_cache();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        match res {
                            Ok(n) => {
                                IMAGE_CACHE.with(|c| c.borrow_mut().clear());
                                refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_bg);
                                st.set_status_banner(format!("Cleared {n} cached posters").into());
                            }
                            Err(e) => {
                                st.set_status_banner(format!("Clear cache failed: {e}").into());
                            }
                        }
                    }
                });
            });
        });
    }

    // Pause / Resume Live Indexing
    {
        let ui_weak = ui.as_weak();
        let crawl_ctrl_c = crawl_control.clone();
        actions.on_toggle_pause_crawl(move || {
            let prev = crawl_ctrl_c.paused.fetch_xor(true, Ordering::Relaxed);
            let now_paused = !prev;
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_crawl_paused(now_paused);
                st.set_status_banner(
                    if now_paused {
                        "Indexing paused — click Resume to continue"
                    } else {
                        "Resuming indexing..."
                    }
                    .into(),
                );
            }
        });
    }

    // Stop Live Indexing (instantly aborts in-flight list_dir & live_worker, preserves discovered items)
    {
        let ui_weak = ui.as_weak();
        let crawl_ctrl_c = crawl_control.clone();
        actions.on_stop_crawl(move || {
            crawl_ctrl_c.cancel();
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_crawl_paused(false);
                st.set_status_banner("Stopping indexing...".into());
            }
        });
    }

    // Auto-detect protocol from pasted URL
    {
        actions.on_detect_url_protocol(move |raw| {
            let low = raw.trim().to_ascii_lowercase();
            if low.starts_with("http://") || low.starts_with("https://") {
                "HTTP Index".into()
            } else if low.starts_with("ftp://") {
                "FTP".into()
            } else {
                SharedString::default()
            }
        });
    }

    // Re-Parse All Existing Titles Offline (with real-time progress bar & Stop support)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let rt_c = rt.clone();
        let busy_cancel_c = busy_cancel.clone();
        actions.on_reparse_library(move || {
            busy_cancel_c.store(false, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_busy_task(true);
                st.set_busy_task_cancellable(true);
                st.set_busy_task_progress(0.0);
                st.set_busy_task_text("Re-parsing library: loading items...".into());
                st.set_status_banner("Re-parsing library titles & merging seasons...".into());
            }
            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let ui_w = ui_weak.clone();
            let rt_bg = rt_c.clone();
            let cancel_bg = busy_cancel_c.clone();
            rt_c.spawn_blocking(move || {
                let servers = storage_bg.list_servers().unwrap_or_default();
                let srv_map: HashMap<String, ServerConfig> =
                    servers.into_iter().map(|s| (s.id.clone(), s)).collect();
                let all_media = storage_bg.list_media().unwrap_or_default();
                let total = all_media.len();
                let mut processed = 0usize;
                let mut was_cancelled = false;
                let mut last_ui_push = Instant::now() - Duration::from_secs(1);

                let mut by_server: HashMap<String, Vec<MediaItem>> = HashMap::new();
                for mut item in all_media {
                    if cancel_bg.load(Ordering::Relaxed) {
                        was_cancelled = true;
                        break;
                    }
                    let mut parents: Vec<String> = Vec::new();
                    let remote_path_only = if let Ok(u) = url::Url::parse(&item.remote_path) {
                        u.path().to_string()
                    } else {
                        if let Some(srv) = srv_map.get(&item.server_id) {
                            if let Ok(parsed_url) = url::Url::parse(&srv.host_or_url) {
                                for seg in parsed_url.path().split('/').filter(|s| !s.is_empty()) {
                                    let dec = percent_encoding::percent_decode_str(seg)
                                        .decode_utf8_lossy()
                                        .to_string();
                                    if !dec.is_empty() {
                                        parents.push(dec);
                                    }
                                }
                            }
                        }
                        item.remote_path.clone()
                    };

                    let remote_segs: Vec<String> = remote_path_only
                        .split('/')
                        .filter(|s| !s.is_empty())
                        .map(|seg| {
                            percent_encoding::percent_decode_str(seg)
                                .decode_utf8_lossy()
                                .to_string()
                        })
                        .collect();
                    if remote_segs.len() > 1 {
                        for seg in &remote_segs[..remote_segs.len() - 1] {
                            if !seg.is_empty() && parents.last().map(|p| p != seg).unwrap_or(true) {
                                parents.push(seg.clone());
                            }
                        }
                    }

                    let parsed = parser::parse_media_filename(&item.file_name, &parents);
                    item.kind = parsed.kind;
                    item.category = parsed.category;
                    item.title = parsed.title;
                    item.year = parsed.year;
                    item.season = parsed.season;
                    item.episode = parsed.episode;
                    item.quality = parsed.quality;
                    item.tmdb_key = Some(parsed.tmdb_key);

                    by_server.entry(item.server_id.clone()).or_default().push(item);
                    processed += 1;

                    if last_ui_push.elapsed() >= Duration::from_millis(120) || processed == total {
                        last_ui_push = Instant::now();
                        let frac = if total > 0 {
                            (processed as f32 / total as f32) * 0.85
                        } else {
                            0.85
                        };
                        let pct = (frac * 100.0).round() as i32;
                        let txt = format!("Re-parsing titles: {processed} / {total} ({pct}%)");
                        let ui_p = ui_w.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_p.upgrade() {
                                let st = ui.global::<AppState>();
                                st.set_busy_task_progress(frac);
                                st.set_busy_task_text(txt.into());
                            }
                        });
                    }
                }

                if !was_cancelled {
                    let ui_save = ui_w.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_save.upgrade() {
                            let st = ui.global::<AppState>();
                            st.set_busy_task_progress(0.92);
                            st.set_busy_task_text("Saving re-parsed library to database...".into());
                        }
                    });
                    for (srv_id, items) in by_server {
                        if let Err(e) = storage_bg.replace_server_media(&srv_id, &items) {
                            error!("Re-parse save failed for server {srv_id}: {e:#}");
                        }
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_is_busy_task(false);
                        st.set_busy_task_cancellable(false);
                        st.set_busy_task_progress(0.0);
                        st.set_busy_task_text(SharedString::default());
                        if was_cancelled {
                            st.set_status_banner("Re-parse cancelled".into());
                        } else {
                            refresh_ui_models_async(ui_w.clone(), storage_bg, health_bg, rt_bg);
                            st.set_status_banner(
                                format!("Re-parsed {total} items — matching anime & series merged").into(),
                            );
                        }
                    }
                });
            });
        });
    }

    // Manual Fix Title / Season / Category Override (merges same-name anime & series)
    {
        let ui_weak = ui.as_weak();
        let storage_c = storage.clone();
        let health_c = server_health.clone();
        let dl_mgr_c = download_mgr.clone();
        let rt_c = rt.clone();
        let active_show_c = active_show_id.clone();
        actions.on_manual_fix_media(move |item_key, new_title, new_season_str, new_category_str| {
            let trimmed_title = new_title.trim().to_string();
            if trimmed_title.is_empty() {
                if let Some(ui) = ui_weak.upgrade() {
                    let mut d = ui.global::<AppState>().get_detail();
                    d.fix_match_status = "Enter a title to apply a manual fix.".into();
                    ui.global::<AppState>().set_detail(d);
                }
                return;
            }
            let target_key = item_key.to_string();
            let parsed_season = new_season_str.trim().parse::<u16>().ok();
            let cat_str = new_category_str.trim().to_string();

            if let Some(ui) = ui_weak.upgrade() {
                let mut d = ui.global::<AppState>().get_detail();
                d.fix_match_status = "Applying manual fix...".into();
                ui.global::<AppState>().set_detail(d);
            }

            let storage_bg = storage_c.clone();
            let health_bg = health_c.clone();
            let dl_bg = dl_mgr_c.clone();
            let active_show_bg = active_show_c.clone();
            let rt_bg = rt_c.clone();
            let ui_w = ui_weak.clone();
            rt_c.spawn_blocking(move || {
                let all_media = storage_bg.list_media().unwrap_or_default();
                let mut by_server: HashMap<String, Vec<MediaItem>> = HashMap::new();
                let mut touched_servers: HashSet<String> = HashSet::new();
                let mut updated_count = 0usize;
                let mut first_updated_id = String::new();
                let mut final_is_show = false;
                let mut final_group_key = String::new();

                let norm = parser::normalize_group_key(&trimmed_title);

                for mut item in all_media {
                    if item_group_key(&item) == target_key {
                        let new_cat = match cat_str.as_str() {
                            "Anime" => MediaCategory::Anime,
                            "Series" => MediaCategory::Series,
                            "Movie" => MediaCategory::Movie,
                            "Documentary" => MediaCategory::Documentary,
                            _ => item.category,
                        };
                        let is_episodic = match cat_str.as_str() {
                            "Movie" => parsed_season.is_some(),
                            "Series" => true,
                            _ => item.kind == MediaKind::Episode || parsed_season.is_some(),
                        };

                        item.title = trimmed_title.clone();
                        item.category = new_cat;
                        if is_episodic {
                            item.kind = MediaKind::Episode;
                            if let Some(sn) = parsed_season {
                                item.season = Some(sn);
                            } else if item.season.is_none() {
                                item.season = Some(1);
                            }
                            if item.episode.is_none() {
                                item.episode = Some((updated_count as u16) + 1);
                            }
                            let key = format!("tv:{norm}");
                            item.tmdb_key = Some(key.clone());
                            final_is_show = true;
                            final_group_key = key;
                        } else {
                            item.kind = MediaKind::Movie;
                            item.season = None;
                            item.episode = None;
                            let key = match item.year {
                                Some(y) => format!("movie:{norm}:{y}"),
                                None => format!("movie:{norm}"),
                            };
                            item.tmdb_key = Some(key.clone());
                            final_is_show = false;
                            final_group_key = key;
                        }

                        if first_updated_id.is_empty() {
                            first_updated_id = item.id.clone();
                        }
                        touched_servers.insert(item.server_id.clone());
                        updated_count += 1;
                    }
                    by_server.entry(item.server_id.clone()).or_default().push(item);
                }

                for srv_id in touched_servers {
                    if let Some(items) = by_server.get(&srv_id) {
                        if let Err(e) = storage_bg.replace_server_media(&srv_id, items) {
                            error!("Manual fix save failed for server {srv_id}: {e:#}");
                        }
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        refresh_ui_models_async(
                            ui_w.clone(),
                            storage_bg.clone(),
                            health_bg,
                            rt_bg.clone(),
                        );
                        if updated_count > 0 {
                            if final_is_show {
                                *active_show_bg.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(final_group_key.clone());
                                open_detail_modal_async(
                                    ui_w.clone(),
                                    storage_bg,
                                    dl_bg,
                                    final_group_key,
                                    "Show".to_string(),
                                    parsed_season.map(|s| s as i32),
                                    rt_bg,
                                );
                            } else if !first_updated_id.is_empty() {
                                *active_show_bg.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                open_detail_modal_async(
                                    ui_w.clone(),
                                    storage_bg,
                                    dl_bg,
                                    first_updated_id,
                                    "Movie".to_string(),
                                    None,
                                    rt_bg,
                                );
                            }
                            ui.global::<AppState>().set_status_banner(
                                format!(
                                    "Updated {updated_count} item(s) to '{trimmed_title}'"
                                )
                                .into(),
                            );
                        }
                    }
                });
            });
        });
    }

    // System Tray Icon & Close-to-Tray Window Lifecycle
    let _tray_ctrl = tray_startup::TrayController::new().ok();
    tray_available.store(_tray_ctrl.is_some(), Ordering::Relaxed);
    let media_keys_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let discord_mk = discord_rpc.clone();
        // Track (title, duration, speed, synced_pos, synced_at) so seeks/resumes/duration probes re-sync Discord's live progress bar
        let last_rpc_state: Arc<Mutex<Option<(String, f64, f64, f64, Instant)>>> =
            Arc::new(Mutex::new(None));
        media_keys_timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            let p = st.get_player();

            // Sync Discord Rich Presence cleanly with real video progression
            let mut last_s = last_rpc_state.lock().unwrap_or_else(|e| e.into_inner());
            if p.open && !p.paused {
                let cur_title = p.title.to_string();
                let cur_pos = p.position_secs as f64;
                let cur_dur = p.duration_secs as f64;
                let cur_spd = (p.speed as f64).clamp(0.25, 4.0);
                let needs_sync = match last_s.as_ref() {
                    None => true,
                    Some((lt, ld, ls, lpos, lat)) => {
                        let expected_pos = *lpos + lat.elapsed().as_secs_f64() * (*ls);
                        *lt != cur_title
                            || (*ld - cur_dur).abs() > 1.0
                            || (*ls - cur_spd).abs() > 0.01
                            || (cur_pos - expected_pos).abs() > 2.5
                    }
                };
                if needs_sync {
                    *last_s = Some((
                        cur_title.clone(),
                        cur_dur,
                        cur_spd,
                        cur_pos,
                        Instant::now(),
                    ));
                    let state_line = if p.tech_badge.is_empty() {
                        "VeloFTP".to_string()
                    } else {
                        p.tech_badge.to_string()
                    };
                    discord_mk.set_watching(
                        &cur_title,
                        &state_line,
                        cur_pos,
                        cur_dur,
                        cur_spd,
                    );
                }
            } else if last_s.is_some() {
                *last_s = None;
                discord_mk.clear_activity();
            }
            drop(last_s);

            // Hardware Windows Media Keys (only when built-in player is open)
            if p.open {
                if let Some(key) = tray_startup::poll_windows_media_key() {
                    let act = ui.global::<Actions>();
                    match key {
                        tray_startup::MediaKeyAction::PlayPause => act.invoke_player_toggle_pause(),
                        tray_startup::MediaKeyAction::Next => act.invoke_player_next_episode(),
                        tray_startup::MediaKeyAction::Prev => act.invoke_player_prev_episode(),
                        tray_startup::MediaKeyAction::Stop => act.invoke_player_close(),
                    }
                }
            }
        });
    }

    let tray_timer = Timer::default();
    if let Some(tray) = _tray_ctrl {
        let ui_weak = ui.as_weak();
        let bp_c = builtin_player.clone();
        tray_timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
            if let Some(action) = tray.poll_action() {
                match action {
                    tray_startup::TrayAction::Show => {
                        if let Some(ui) = ui_weak.upgrade() {
                            let _ = ui.show();
                        }
                    }
                    tray_startup::TrayAction::Quit => {
                        bp_c.stop();
                        let _ = slint::quit_event_loop();
                    }
                }
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let bp_c = builtin_player.clone();
        let tray_ok = tray_available.clone();
        let pip_r = pip_saved_rect.clone();
        ui.window().on_close_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if tray_ok.load(Ordering::Relaxed) && ui.global::<AppState>().get_close_to_tray() {
                    bp_c.stop();
                    close_builtin_player_ui(&ui, Some(&pip_r));
                    return slint::CloseRequestResponse::HideWindow;
                }
            }
            bp_c.stop();
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }

    let launched_minimized = std::env::args().any(|a| a == "--minimized");
    if !launched_minimized {
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;
    builtin_player.stop();
    Ok(())
}

fn load_live_browser_dir(
    ui_weak: Weak<AppWindow>,
    rt: Arc<tokio::runtime::Runtime>,
    server: ServerConfig,
    path: String,
    can_go_up: bool,
) {
    if let Some(ui) = ui_weak.upgrade() {
        let state = BrowserState {
            server_id: server.id.clone().into(),
            server_name: server.name.clone().into(),
            current_path: path.clone().into(),
            can_go_up,
            loading: true,
            entries: ModelRc::new(VecModel::from(Vec::<BrowserEntryData>::new())),
        };
        ui.global::<AppState>().set_browser(state);
    }

    rt.spawn(async move {
        let res = match sources::create_source(&server) {
            Ok(src) => src.list_dir(&path).await,
            Err(e) => Err(e),
        };

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut br = ui.global::<AppState>().get_browser();
                br.loading = false;
                match res {
                    Ok(mut entries) => {
                        entries.retain(|e| e.is_dir || is_video_file(&e.name));
                        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
                        let models: Vec<BrowserEntryData> = entries
                            .into_iter()
                            .map(|e| BrowserEntryData {
                                name: e.name.into(),
                                path: e.path.into(),
                                is_dir: e.is_dir,
                                size_text: if e.is_dir {
                                    String::new()
                                } else {
                                    format_bytes(e.size_bytes)
                                }
                                .into(),
                            })
                            .collect();
                        br.entries = ModelRc::new(VecModel::from(models));
                    }
                    Err(e) => {
                        ui.global::<AppState>()
                            .set_status_banner(format!("Browse failed: {e}").into());
                    }
                }
                ui.global::<AppState>().set_browser(br);
                trigger_motion_entrance(&ui, false, true);
            }
        });
    });
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn apply_loaded_subtitle(ui: &AppWindow, file_path: &str, res: anyhow::Result<String>) {
    match res {
        Ok(label) => {
            let mut pstate = ui.global::<AppState>().get_player();
            let id = format!("file:{}", file_path.trim().trim_matches('"'));
            let mut tracks: Vec<TrackOptionData> = (0..pstate.subtitle_tracks.row_count())
                .filter_map(|i| pstate.subtitle_tracks.row_data(i))
                .collect();
            if !tracks.iter().any(|t| t.id.as_str() == id) {
                tracks.push(TrackOptionData {
                    id: id.clone().into(),
                    label: format!("Local · {label}").into(),
                });
            }
            pstate.subtitle_tracks = ModelRc::new(VecModel::from(tracks));
            pstate.selected_sub_id = id.into();
            pstate.status_text = format!("Subtitle loaded: {label}").into();
            ui.global::<AppState>().set_player(pstate);
        }
        Err(e) => {
            let mut pstate = ui.global::<AppState>().get_player();
            pstate.status_text = format!("Subtitle error: {e}").into();
            ui.global::<AppState>().set_player(pstate);
        }
    }
}

fn category_badge_for(cat: MediaCategory) -> &'static str {
    match cat {
        MediaCategory::Anime => "ANIME",
        MediaCategory::Series => "SERIES",
        MediaCategory::Documentary => "DOCU",
        MediaCategory::Other => "OTHER",
        _ => "MOVIE",
    }
}

fn close_builtin_player_ui(
    ui: &AppWindow,
    pip_saved_rect: Option<&Arc<Mutex<Option<(slint::PhysicalPosition, slint::PhysicalSize, bool)>>>>,
) {
    let state = ui.global::<AppState>();
    let mut pstate = state.get_player();
    let was_fs = pstate.fullscreen || ui.window().is_fullscreen();
    let was_pip = pstate.pip_mode;
    pstate.open = false;
    pstate.fullscreen = false;
    pstate.pip_mode = false;
    pstate.always_on_top = false;
    pstate.locked = false;
    pstate.active_drawer = 0;
    pstate.up_next_visible = false;
    pstate.skip_segment_visible = false;
    pstate.sleep_timer_label = "Off".into();
    state.set_player(pstate);
    if was_fs {
        apply_player_fullscreen(ui, false);
    }
    if was_pip || pip_saved_rect.as_ref().map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).is_some()).unwrap_or(false) {
        let win = ui.window();
        if let Some((pos, size, was_max)) =
            pip_saved_rect.and_then(|r| r.lock().unwrap_or_else(|e| e.into_inner()).take())
        {
            win.set_size(size);
            win.set_position(pos);
            if was_max {
                win.set_maximized(true);
                state.set_win_maximized(true);
            }
        } else if was_pip {
            let sf = win.scale_factor();
            win.set_size(slint::PhysicalSize::new(
                (1280.0 * sf).round() as u32,
                (820.0 * sf).round() as u32,
            ));
        }
    }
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

fn item_group_key(item: &MediaItem) -> String {
    item.tmdb_key.clone().unwrap_or_else(|| {
        if item.kind == MediaKind::Episode {
            format!("tv:{}", item.title.to_lowercase())
        } else {
            format!("movie:{}", item.title.to_lowercase())
        }
    })
}

fn record_item_watch(
    ui: &AppWindow,
    storage: &Storage,
    item: &MediaItem,
    pos_secs: f64,
    dur_secs: f64,
) {
    let subtitle = match (item.season, item.episode) {
        (Some(s), Some(e)) => format!("S{:02}E{:02}", s, e),
        _ => item
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| item.extension.to_uppercase()),
    };
    let _ = storage.record_watch(&WatchHistoryEntry {
        media_id: item.id.clone(),
        title: item.title.clone(),
        subtitle,
        position_secs: pos_secs,
        duration_secs: dur_secs,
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

#[allow(clippy::too_many_arguments)]
fn open_direct_in_builtin(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    storage: &Storage,
    bp: &BuiltinPlayer,
    stream_url: String,
    title: String,
    subtitle: String,
    proxy_port: u16,
) {
    let mut detail = ui.global::<AppState>().get_detail();
    detail.open = false;
    ui.global::<AppState>().set_detail(detail);

    let stereo = detect_3d_mode(&format!("{title} {stream_url}"));
    let mut pstate = ui.global::<AppState>().get_player();
    pstate.open = true;
    pstate.media_id = SharedString::default();
    pstate.title = title.clone().into();
    pstate.subtitle = subtitle.into();
    pstate.tech_badge = SharedString::default();
    pstate.frame = Image::default();
    pstate.paused = false;
    pstate.locked = false;
    pstate.hud_visible = true;
    pstate.active_drawer = 0;
    pstate.position_secs = 0.0;
    pstate.duration_secs = 0.0;
    pstate.elapsed_text = "00:00".into();
    pstate.remaining_text = "-00:00".into();
    pstate.total_text = "00:00".into();
    pstate.speed = 1.0;
    pstate.speed_label = "1.00x".into();
    pstate.stereo_mode = stereo as i32;
    pstate.stereo_label = stereo_mode_label(stereo).into();
    pstate.selected_audio_idx = 0;
    UP_NEXT_CANCELLED.store(false, Ordering::Relaxed);
    pstate.subtitle_text = SharedString::default();
    pstate.sub_delay_text = "+0.0s".into();
    pstate.ab_label = "Off".into();
    pstate.up_next_visible = false;
    pstate.hover_time_text = SharedString::default();
    pstate.hover_chapter_text = SharedString::default();
    pstate.online_sub_status = SharedString::default();
    pstate.online_sub_results = ModelRc::new(VecModel::from(Vec::<TrackOptionData>::new()));
    let has_prev_off = find_adjacent_offline(ui, &stream_url, -1).is_some();
    let has_next_off = find_adjacent_offline(ui, &stream_url, 1).is_some();
    pstate.has_prev_episode = has_prev_off;
    pstate.has_next_episode = has_next_off;
    pstate.local_path = if Path::new(&stream_url).is_file() {
        stream_url.clone().into()
    } else {
        SharedString::default()
    };
    pstate.season_episodes = ModelRc::new(VecModel::from(Vec::<EpisodeItemData>::new()));
    pstate.has_chapters = false;
    pstate.chapter_ratios = ModelRc::new(VecModel::from(Vec::<f32>::new()));
    pstate.status_text = "Loading...".into();
    ui.global::<AppState>().set_player(pstate);

    let cbs = make_playback_callbacks(
        ui_weak.clone(),
        storage.clone(),
        bp.clone(),
        None,
        proxy_port,
    );
    bp.open(stream_url, title, None, 0.0, stereo, cbs);
}

fn start_builtin_playback(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    storage: &Storage,
    bp: &BuiltinPlayer,
    item: &MediaItem,
    proxy_port: u16,
) {
    let mut detail = ui.global::<AppState>().get_detail();
    detail.open = false;
    ui.global::<AppState>().set_detail(detail);

    let stream_url = format!("http://127.0.0.1:{proxy_port}/stream/{}", item.id);
    let sidecar_url = item
        .sidecar_subtitle_path
        .as_ref()
        .map(|_| format!("http://127.0.0.1:{proxy_port}/subtitle/{}", item.id));
    let display_title = format_item_title(item);

    let resume_pos = storage
        .list_history()
        .unwrap_or_default()
        .into_iter()
        .find(|h| h.media_id == item.id)
        .map(|h| h.position_secs)
        .unwrap_or(0.0);

    record_item_watch(ui, storage, item, resume_pos, 0.0);

    let stereo = detect_3d_mode(&format!("{} {}", item.file_name, item.remote_path));
    let has_prev = find_adjacent_media(storage, &item.id, -1).is_some();
    let has_next = find_adjacent_media(storage, &item.id, 1).is_some();
    let season_eps = build_season_episodes_for_player(storage, item);
    let mut pstate = ui.global::<AppState>().get_player();
    pstate.open = true;
    pstate.media_id = item.id.clone().into();
    pstate.title = display_title.clone().into();
    pstate.subtitle = item.server_name.clone().into();
    pstate.tech_badge = item.quality.clone().unwrap_or_default().into();
    pstate.frame = Image::default();
    pstate.paused = false;
    pstate.locked = false;
    pstate.hud_visible = true;
    pstate.active_drawer = 0;
    pstate.position_secs = resume_pos as f32;
    pstate.duration_secs = 0.0;
    pstate.elapsed_text = format_duration(resume_pos).into();
    pstate.remaining_text = "-00:00".into();
    pstate.total_text = "00:00".into();
    pstate.speed = 1.0;
    pstate.speed_label = "1.00x".into();
    pstate.stereo_mode = stereo as i32;
    pstate.stereo_label = stereo_mode_label(stereo).into();
    pstate.selected_audio_idx = 0;
    UP_NEXT_CANCELLED.store(false, Ordering::Relaxed);
    pstate.subtitle_text = SharedString::default();
    pstate.sub_delay_text = "+0.0s".into();
    pstate.ab_label = "Off".into();
    pstate.up_next_visible = false;
    pstate.hover_time_text = SharedString::default();
    pstate.hover_chapter_text = SharedString::default();
    let cur_ep_idx = season_eps
        .iter()
        .position(|e| e.media_id.as_str() == item.id.as_str())
        .unwrap_or(0) as i32;
    pstate.has_prev_episode = has_prev;
    pstate.has_next_episode = has_next;
    pstate.current_episode_index = cur_ep_idx;
    pstate.local_path = SharedString::default();
    pstate.season_episodes = ModelRc::new(VecModel::from(season_eps));
    pstate.has_chapters = false;
    pstate.chapter_ratios = ModelRc::new(VecModel::from(Vec::<f32>::new()));
    pstate.online_sub_status = SharedString::default();
    pstate.online_sub_results = ModelRc::new(VecModel::from(Vec::<TrackOptionData>::new()));
    pstate.status_text = if resume_pos > 5.0 {
        format!("Resuming at {}...", format_duration(resume_pos)).into()
    } else {
        "Buffering...".into()
    };
    ui.global::<AppState>().set_player(pstate);

    let cbs = make_playback_callbacks(
        ui_weak.clone(),
        storage.clone(),
        bp.clone(),
        Some(item.clone()),
        proxy_port,
    );
    let trakt_target = build_trakt_target_for_ftp_item(storage, item);
    start_trakt_scrobble(storage.clone(), trakt_target, 0.0);
    bp.open(stream_url, display_title, sidecar_url, resume_pos, stereo, cbs);
}

fn detect_3d_mode(hint: &str) -> u8 {
    let low = hint.to_ascii_lowercase();
    if low.contains("hsbs")
        || low.contains("h-sbs")
        || low.contains(".sbs.")
        || low.contains("_sbs_")
        || low.contains(" sbs ")
        || low.contains("side-by-side")
        || low.contains("side.by.side")
    {
        return 1;
    }
    if low.contains("hou")
        || low.contains("h-ou")
        || low.contains("over-under")
        || low.contains("top-bottom")
        || low.contains(".ou.")
    {
        return 2;
    }
    if low.contains("3d") && !low.contains("3d.") {
        return 1;
    }
    0
}

fn stereo_mode_label(mode: u8) -> &'static str {
    match mode {
        1 => "3D SBS → 2D",
        2 => "3D OU → 2D",
        _ => "2D",
    }
}

fn make_playback_callbacks(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    bp: BuiltinPlayer,
    item_opt: Option<MediaItem>,
    proxy_port: u16,
) -> PlaybackCallbacks {
    let ui_frame = ui_weak.clone();
    let ui_prog = ui_weak.clone();
    let ui_tracks = ui_weak.clone();
    let ui_state = ui_weak.clone();
    let ui_end = ui_weak;

    let storage_prog = storage.clone();
    let storage_tracks_outer = storage.clone();
    let item_prog = item_opt.clone();
    let last_saved_sec = Arc::new(AtomicI64::new(-1));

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
        on_progress: Arc::new(move |pos, dur, sub_line| {
            if dur > 1.0 {
                update_trakt_scrobble_progress(&storage_prog, (pos / dur) * 100.0);
            }
            if let Some(ref item) = item_prog {
                let sec_bucket = (pos as i64) / 5;
                if sec_bucket > 0 && last_saved_sec.swap(sec_bucket, Ordering::Relaxed) != sec_bucket
                {
                    let subtitle = match (item.season, item.episode) {
                        (Some(s), Some(e)) => format!("S{:02}E{:02}", s, e),
                        _ => item
                            .year
                            .map(|y| y.to_string())
                            .unwrap_or_else(|| item.extension.to_uppercase()),
                    };
                    let _ = storage_prog.record_watch(&WatchHistoryEntry {
                        media_id: item.id.clone(),
                        title: item.title.clone(),
                        subtitle,
                        position_secs: pos,
                        duration_secs: dur,
                        watched_ts: now_unix_ts(),
                    });
                    if dur > 60.0 && pos / dur >= 0.90 {
                        let _ = storage_prog.set_watched(&format!("ep:{}", item.id), true);
                        if item.season.is_none() && item.episode.is_none() {
                            let _ = storage_prog.set_watched(&item_group_key(item), true);
                        }
                    }
                }
            }

            // T26: Torrent-specific progress (keyed by canonical movie:{id} or tv:{id}:{s}:{e}, throttled every 5s)
            if item_prog.is_none() {
                if let Some(tkey) = get_active_torrent_progress_key() {
                    let sec_bucket = (pos as i64) / 5;
                    if sec_bucket > 0
                        && last_saved_sec.swap(sec_bucket, Ordering::Relaxed) != sec_bucket
                    {
                        let is_done = dur > 60.0 && pos / dur >= 0.90;
                        let _ = storage_prog.upsert_torrent_progress(
                            &crate::models::TorrentProgress {
                                key: tkey.clone(),
                                position_secs: pos,
                                duration_secs: dur,
                                watched: is_done,
                                updated_ts: now_unix_ts(),
                            },
                        );
                        let cw_id = format!("torrent-cw:{tkey}");
                        if is_done {
                            let _ = storage_prog.remove_history(&cw_id);
                        } else if let Ok(hist) = storage_prog.list_history() {
                            if let Some(mut entry) = hist.into_iter().find(|h| h.media_id == cw_id)
                            {
                                entry.position_secs = pos;
                                entry.duration_secs = dur;
                                entry.watched_ts = now_unix_ts();
                                let _ = storage_prog.record_watch(&entry);
                            }
                        }
                    }
                }
            }

            let ui_w = ui_prog.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.position_secs = pos as f32;
                    p.duration_secs = dur as f32;
                    p.elapsed_text = format_duration(pos).into();
                    p.total_text = format_duration(dur).into();
                    p.remaining_text = format!("-{}", format_duration((dur - pos).max(0.0))).into();
                    p.subtitle_text = sub_line.into();
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
        on_tracks: Arc::new(move |tech: MediaTechInfo| {
            let ui_w = ui_tracks.clone();
            let storage_tracks = storage_tracks_outer.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    p.tech_badge = tech.badge.into();
                    let atracks: Vec<TrackOptionData> = tech
                        .audio_tracks
                        .into_iter()
                        .map(|t| TrackOptionData {
                            id: t.id.into(),
                            label: t.label.into(),
                        })
                        .collect();
                    let mut stracks: Vec<TrackOptionData> = tech
                        .subtitle_tracks
                        .into_iter()
                        .map(|t| TrackOptionData {
                            id: t.id.into(),
                            label: t.label.into(),
                        })
                        .collect();
                    // Preserve any already-attached local/external `file:` subtitle track (e.g. offline sidecar .srt)
                    let prev_sel_sub = p.selected_sub_id.clone();
                    let had_local_file_sub = prev_sel_sub.as_str().starts_with("file:");
                    for existing in p.subtitle_tracks.iter() {
                        if existing.id.as_str().starts_with("file:")
                            && !stracks.iter().any(|t| t.id == existing.id)
                        {
                            stracks.push(existing);
                        }
                    }
                    let mut pref_sub = ui.global::<AppState>().get_preferred_sub_lang().to_string();
                    let mut pref_audio = ui.global::<AppState>().get_preferred_audio_lang().to_string();
                    let show_pref_key =
                        player_show_pref_key(&storage_tracks, p.media_id.as_str(), p.title.as_str());
                    if let Ok(s) = storage_tracks.get_settings() {
                        if let Some((saved_audio, saved_sub)) = s.show_track_prefs.get(&show_pref_key)
                        {
                            if !saved_audio.is_empty() {
                                pref_audio = saved_audio.clone();
                            }
                            if !saved_sub.is_empty() {
                                pref_sub = saved_sub.clone();
                            }
                        }
                    }

                    let default_sub = if had_local_file_sub {
                        prev_sel_sub
                    } else if pref_sub == "Off" {
                        "off".into()
                    } else {
                        let sub_match = if pref_sub != "Default" {
                            stracks.iter().find(|t| {
                                t.id.as_str() != "off"
                                    && lang_matches_label(&pref_sub, t.label.as_str())
                            })
                        } else {
                            None
                        };
                        sub_match
                            .or_else(|| {
                                stracks.iter().find(|t| {
                                    if t.id.as_str() == "off" {
                                        return false;
                                    }
                                    let low = t.label.as_str().to_lowercase();
                                    !low.contains("sign")
                                        && !low.contains("song")
                                        && !low.contains("forced")
                                })
                            })
                            .or_else(|| stracks.iter().find(|t| t.id.as_str() != "off"))
                            .map(|t| t.id.clone())
                            .unwrap_or_else(|| "off".into())
                    };

                    let auto_audio_idx: Option<i32> = if pref_audio != "Default" {
                        atracks
                            .iter()
                            .enumerate()
                            .find(|(_, t)| lang_matches_label(&pref_audio, t.label.as_str()))
                            .and_then(|(aidx, _)| {
                                if aidx != 0 && p.selected_audio_idx == 0 {
                                    Some(aidx as i32)
                                } else {
                                    None
                                }
                            })
                    } else {
                        None
                    };
                    let auto_sub_override: Option<SharedString> =
                        if !had_local_file_sub && pref_sub != "Default" {
                            Some(default_sub.clone())
                        } else {
                            None
                        };

                    let dur = if tech.duration_secs > 1.0 {
                        tech.duration_secs
                    } else {
                        p.duration_secs.max(1.0) as f64
                    };
                    let ratios: Vec<f32> = tech
                        .chapters
                        .iter()
                        .filter(|c| c.start_secs > 1.0 && c.start_secs < dur)
                        .map(|c| (c.start_secs / dur) as f32)
                        .collect();
                    p.has_chapters = !tech.chapters.is_empty();
                    p.chapter_ratios = ModelRc::new(VecModel::from(ratios));
                    let hw_lbl = if ui.global::<AppState>().get_hw_accel() {
                        "Auto"
                    } else {
                        "Software"
                    };
                    let audio_cnt = atracks.len();
                    let sub_cnt = stracks.len().saturating_sub(1);
                    p.stats_text = format!(
                        "Stream: {}\nHW Decode: {} · Output: 24 fps · Lanczos Full-Chroma\nAudio Tracks: {} · Subtitle Tracks: {} · Chapters: {}\nSource: {}",
                        p.tech_badge,
                        hw_lbl,
                        audio_cnt,
                        sub_cnt,
                        tech.chapters.len(),
                        p.subtitle
                    )
                    .into();
                    p.audio_tracks = ModelRc::new(VecModel::from(atracks));
                    p.subtitle_tracks = ModelRc::new(VecModel::from(stracks));
                    p.selected_sub_id = default_sub;
                    ui.global::<AppState>().set_player(p);

                    // Invoke preferred track switches AFTER set_player(p) so BuiltinPlayer actually applies them
                    if let Some(aidx) = auto_audio_idx {
                        ui.global::<Actions>().invoke_player_select_audio(aidx);
                    }
                    if let Some(sub_id) = auto_sub_override {
                        ui.global::<Actions>().invoke_player_select_subtitle(sub_id);
                    }
                }
            });
        }),
        on_state: Arc::new(move |playing, msg| {
            let ui_w = ui_state.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let mut p = ui.global::<AppState>().get_player();
                    if playing && p.paused {
                        p.paused = false;
                    }
                    p.status_text = msg.into();
                    ui.global::<AppState>().set_player(p);
                }
            });
        }),
        on_ended: Arc::new(move || {
            stop_active_trakt_scrobble(storage.clone(), Some(100.0));
            let ui_w = ui_end.clone();
            let storage_end = storage.clone();
            let bp_end = bp.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let st = ui.global::<AppState>();
                    let cur_p = st.get_player();
                    // Honor Sleep Timer "End of Ep" by halting auto-play cleanly
                    if cur_p.sleep_timer_label.as_str() == "End of Ep" {
                        SLEEP_END_OF_EP.store(false, Ordering::Relaxed);
                        let mut p = cur_p;
                        p.paused = true;
                        p.hud_visible = true;
                        p.up_next_visible = false;
                        p.sleep_timer_label = "Off".into();
                        p.status_text = "Sleep Timer: Stopped at end of episode".into();
                        st.set_player(p);
                        return;
                    }
                    let autoplay = st.get_autoplay_next();
                    let cur_id = cur_p.media_id.to_string();
                    if autoplay && !cur_id.is_empty() {
                        if let Some(next_ep) = find_next_episode(&storage_end, &cur_id) {
                            start_builtin_playback(
                                &ui,
                                &ui_w,
                                &storage_end,
                                &bp_end,
                                &next_ep,
                                proxy_port,
                            );
                            return;
                        }
                    }
                    let mut p = st.get_player();
                    p.paused = true;
                    p.hud_visible = true;
                    p.up_next_visible = false;
                    p.status_text = "Ended".into();
                    st.set_player(p);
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

fn find_adjacent_media(
    storage: &Storage,
    current_media_id: &str,
    delta: isize,
) -> Option<MediaItem> {
    let current = storage.get_media(current_media_id).ok()??;
    let all = storage.list_media().ok()?;

    let mut list: Vec<MediaItem> = if current.kind == MediaKind::Episode {
        let key = item_group_key(&current);
        let mut eps: Vec<MediaItem> = all
            .into_iter()
            .filter(|i| i.kind == MediaKind::Episode && item_group_key(i) == key)
            .collect();
        eps.sort_by_key(|e| (e.season.unwrap_or(0), e.episode.unwrap_or(0), e.file_name.clone()));
        eps
    } else {
        let mut vids: Vec<MediaItem> = all
            .into_iter()
            .filter(|i| i.kind != MediaKind::Episode && i.category == current.category)
            .collect();
        vids.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        vids
    };

    if list.len() < 2 {
        return None;
    }
    let idx = list.iter().position(|e| e.id == current_media_id)? as isize;
    let target = idx + delta;
    if target < 0 || (target as usize) >= list.len() {
        return None;
    }
    Some(list.swap_remove(target as usize))
}

fn find_adjacent_offline(ui: &AppWindow, current_path: &str, delta: isize) -> Option<String> {
    let model = ui.global::<AppState>().get_offline_videos();
    let len = model.row_count();
    if len < 2 {
        return None;
    }
    let mut found_idx: Option<isize> = None;
    for i in 0..len {
        if let Some(row) = model.row_data(i) {
            if row.path.as_str() == current_path {
                found_idx = Some(i as isize);
                break;
            }
        }
    }
    let target = found_idx? + delta;
    if target < 0 || (target as usize) >= len {
        return None;
    }
    model.row_data(target as usize).map(|r| r.path.to_string())
}

fn find_next_episode(storage: &Storage, current_media_id: &str) -> Option<MediaItem> {
    let current = storage.get_media(current_media_id).ok()??;
    if current.kind != MediaKind::Episode {
        return None;
    }
    let key = item_group_key(&current);

    let mut eps: Vec<MediaItem> = storage
        .list_media()
        .ok()?
        .into_iter()
        .filter(|i| i.kind == MediaKind::Episode && item_group_key(i) == key)
        .collect();
    eps.sort_by_key(|e| (e.season.unwrap_or(0), e.episode.unwrap_or(0)));

    let idx = eps.iter().position(|e| e.id == current_media_id)?;
    eps.get(idx + 1).cloned()
}

static CRAWL_ACTIVE: AtomicBool = AtomicBool::new(false);
static TMDB_ACTIVE: AtomicBool = AtomicBool::new(false);

fn spawn_tmdb_enrichment_task(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    health: ServerHealthMap,
    rt: Arc<tokio::runtime::Runtime>,
    api_key: String,
    cancel: Arc<AtomicBool>,
) {
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return;
    }
    if TMDB_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    cancel.store(false, Ordering::Relaxed);

    let ui_start = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_start.upgrade() {
            let st = ui.global::<AppState>();
            st.set_is_tmdb_fetching(true);
            st.set_tmdb_progress(0.0);
            st.set_tmdb_progress_text("TMDB Posters: Scanning library for missing posters...".into());
        }
    });

    let rt_bg = rt.clone();
    rt.spawn(async move {
        let storage_list = storage.clone();
        // Only enrich FTP media items that are explicitly in Library or Currently Watching
        let items = tokio::task::spawn_blocking(move || {
            let watchlist = storage_list.list_watchlist().unwrap_or_default();
            let watched = storage_list.list_watched().unwrap_or_default();
            storage_list
                .list_media()
                .unwrap_or_default()
                .into_iter()
                .filter(|item| {
                    let Some(key) = item.tmdb_key.as_deref() else {
                        return false;
                    };
                    watchlist.contains(key)
                        || watched.contains(&format!("cw:{key}"))
                        || watched.contains(&format!("status:{key}:watching"))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();

        let last_ui = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(2)));
        let last_refresh = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(5)));
        let ui_prog = ui_weak.clone();
        let st_prog = storage.clone();
        let h_prog = health.clone();
        let rt_prog = rt_bg.clone();

        let mut count = if items.is_empty() {
            0
        } else {
            tmdb::enrich_missing_tmdb_with_progress(
                &storage,
                &api_key,
                &items,
                &cancel,
                move |done, total, title, updated| {
                    let should_push_text = {
                        let mut g = last_ui.lock().unwrap_or_else(|e| e.into_inner());
                        if done == total || g.elapsed() >= Duration::from_millis(160) {
                            *g = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    let should_refresh = {
                        let mut g = last_refresh.lock().unwrap_or_else(|e| e.into_inner());
                        if updated > 0 && g.elapsed() >= Duration::from_millis(3500) {
                            *g = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if !should_push_text && !should_refresh {
                        return;
                    }
                    let frac = if total > 0 {
                        done as f32 / total as f32
                    } else {
                        1.0
                    };
                    let pct = (frac * 100.0).round() as i32;
                    let msg = format!(
                        "TMDB Posters: {done} / {total} ({pct}%) · {updated} matched · {title}"
                    );
                    let ui_w = ui_prog.clone();
                    if should_push_text {
                        let ui_t = ui_w.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_t.upgrade() {
                                let st = ui.global::<AppState>();
                                st.set_tmdb_progress(frac);
                                st.set_tmdb_progress_text(msg.into());
                            }
                        });
                    }
                    if should_refresh {
                        refresh_ui_models_async(ui_w, st_prog.clone(), h_prog.clone(), rt_prog.clone());
                    }
                },
            )
            .await
        };

        // Also fetch missing posters, metadata, and show-level watched status for Library items
        if !cancel.load(Ordering::Relaxed) {
            let posters_dir = storage.posters_dir();
            let lib_missing: Vec<crate::models::TorrentLibraryEntry> = storage
                .list_torrent_library()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| {
                    e.tmdb_id > 0
                        && ((e.poster_path.is_none() && e.refreshed_ts == 0)
                            || (e.poster_path.is_some()
                                && cached_tmdb_local_path(
                                    &posters_dir,
                                    "w342",
                                    e.poster_path.as_deref(),
                                )
                                .is_none()))
                })
                .collect();
            let total_lib = lib_missing.len();
            if total_lib > 0 {
                if let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                {
                    for (idx, mut entry) in lib_missing.into_iter().enumerate() {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut changed = false;
                        if entry.poster_path.is_none() || entry.media_type == "tv" {
                            if entry.media_type == "movie" {
                                if let Ok(det) =
                                    tmdb::get_movie_details(&api_key, entry.tmdb_id).await
                                {
                                    entry.poster_path = det.poster_path.clone();
                                    entry.backdrop_path = det.backdrop_path.clone();
                                    if entry.overview.is_empty() {
                                        entry.overview = det.overview;
                                    }
                                    if entry.rating.is_none() {
                                        entry.rating = det.vote_average;
                                    }
                                    if entry.imdb_id.is_none() {
                                        entry.imdb_id = det.imdb_id;
                                    }
                                    if entry.release_year.is_none() {
                                        entry.release_year = det
                                            .release_date
                                            .as_deref()
                                            .and_then(|d| d.get(0..4))
                                            .map(|y| y.to_string());
                                    }
                                    entry.refreshed_ts = now_unix_ts();
                                    let _ = storage.upsert_torrent_library_entry(&entry);
                                    changed = true;
                                }
                            } else if let Ok(det) =
                                tmdb::get_series_details(&api_key, entry.tmdb_id).await
                            {
                                if entry.poster_path.is_none() {
                                    entry.poster_path = det.poster_path.clone();
                                    entry.backdrop_path = det.backdrop_path.clone();
                                    if entry.overview.is_empty() {
                                        entry.overview = det.overview;
                                    }
                                    if entry.rating.is_none() {
                                        entry.rating = det.vote_average;
                                    }
                                    if entry.imdb_id.is_none() {
                                        entry.imdb_id = det.imdb_id;
                                    }
                                    if entry.release_year.is_none() {
                                        entry.release_year = det
                                            .first_air_date
                                            .as_deref()
                                            .and_then(|d| d.get(0..4))
                                            .map(|y| y.to_string());
                                    }
                                    entry.refreshed_ts = now_unix_ts();
                                    let _ = storage.upsert_torrent_library_entry(&entry);
                                    changed = true;
                                }
                                if recompute_torrent_show_watched(
                                    &storage,
                                    entry.tmdb_id,
                                    Some(det.number_of_episodes as usize),
                                ) {
                                    changed = true;
                                }
                            }
                        }
                        if let Some(ref p) = entry.poster_path {
                            if cached_tmdb_local_path(&posters_dir, "w342", Some(p)).is_none()
                                && tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p)
                                    .await
                                    .is_some()
                            {
                                changed = true;
                            }
                        }
                        if changed {
                            count += 1;
                        }
                        let done = idx + 1;
                        let frac = done as f32 / total_lib as f32;
                        let pct = (frac * 100.0).round() as i32;
                        let msg = format!(
                            "Library Posters: {done} / {total_lib} ({pct}%) · {}",
                            entry.title
                        );
                        let ui_t = ui_weak.clone();
                        let st_t = storage.clone();
                        let should_refresh_grid = changed && (done % 4 == 0 || done == total_lib);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_t.upgrade() {
                                let st = ui.global::<AppState>();
                                st.set_tmdb_progress(frac);
                                st.set_tmdb_progress_text(msg.into());
                                if should_refresh_grid {
                                    let cards = build_torrent_library_cards(&st_t);
                                    st.set_torrent_library_items(ModelRc::new(VecModel::from(
                                        cards,
                                    )));
                                    refresh_library_views(&ui, &st_t);
                                }
                            }
                        });
                    }
                }
            }
        }

        let was_cancelled = cancel.load(Ordering::Relaxed);
        TMDB_ACTIVE.store(false, Ordering::SeqCst);

        let ui_end = ui_weak.clone();
        let st_end = storage.clone();
        let h_end = health.clone();
        let rt_end = rt_bg.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_end.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_tmdb_fetching(false);
                st.set_tmdb_progress(0.0);
                st.set_tmdb_progress_text(SharedString::default());
                st.set_status_banner(
                    if was_cancelled {
                        format!("TMDB fetch stopped ({count} posters updated)")
                    } else {
                        format!("TMDB updated {count} titles")
                    }
                    .into(),
                );
                let lib_cards = build_torrent_library_cards(&st_end);
                st.set_torrent_library_items(ModelRc::new(VecModel::from(lib_cards)));
                refresh_library_views(&ui, &st_end);
                refresh_ui_models_async(ui_end.clone(), st_end, h_end, rt_end);
            }
        });
    });
}

/// Streams live on-demand FTP search hits into the Stream Picker as each server finishes,
/// updating the FTP loading spinner and status text incrementally so fast servers never wait on slow ones.
fn spawn_live_ftp_probe(
    rt: &Arc<tokio::runtime::Runtime>,
    ui_weak: Weak<AppWindow>,
    servers_to_probe: Vec<ServerConfig>,
    probe_title: String,
    probe_key: String,
    req_s: Option<u16>,
    req_e: Option<u16>,
) {
    let total = servers_to_probe.len();
    if total == 0 {
        return;
    }
    rt.spawn(async move {
        let mut set = tokio::task::JoinSet::new();
        for srv in servers_to_probe {
            let t = probe_title.clone();
            set.spawn(async move {
                let hits = sources::live_search_server_for_title(&srv, &t, req_s, req_e).await;
                (srv, hits)
            });
        }
        let mut remaining = total;
        while let Some(res) = set.join_next().await {
            remaining = remaining.saturating_sub(1);
            let mut batch_opts: Vec<(String, String, String, String, String)> = Vec::new();
            if let Ok((srv, hits)) = res {
                for h in hits {
                    let parsed = parser::parse_media_filename(&h.name, &[]);
                    let quality = parsed.quality.unwrap_or_else(|| "HD".to_string());
                    let size_text = if h.size_bytes > 0 {
                        format_bytes(h.size_bytes)
                    } else {
                        "Live FTP".to_string()
                    };
                    let mid = format!("live-ftp:{}|{}", srv.id, h.path);
                    batch_opts.push((mid, srv.name.clone(), quality, size_text, h.name));
                }
            }
            let ui_w = ui_weak.clone();
            let key_c = probe_key.clone();
            let rem_now = remaining;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    let st = ui.global::<AppState>();
                    if !st.get_stream_picker_open()
                        || st.get_stream_picker_key().as_str() != key_c.as_str()
                    {
                        return;
                    }
                    if !batch_opts.is_empty() {
                        let existing = st.get_stream_picker_ftp_streams();
                        let mut seen_ids: HashSet<String> = HashSet::with_capacity(existing.row_count());
                        let mut merged: Vec<FtpStreamOption> =
                            Vec::with_capacity(existing.row_count() + batch_opts.len());
                        for i in 0..existing.row_count() {
                            if let Some(row) = existing.row_data(i) {
                                seen_ids.insert(row.media_id.to_string());
                                merged.push(row);
                            }
                        }
                        for (mid, sname, qual, sz, fname) in batch_opts {
                            if seen_ids.insert(mid.clone()) {
                                let label = format!("{sname} · {qual} · {sz}");
                                merged.push(FtpStreamOption {
                                    media_id: mid.into(),
                                    server_name: sname.into(),
                                    quality: qual.into(),
                                    size_text: sz.into(),
                                    file_name: fname.into(),
                                    label: label.into(),
                                    download_state: 0,
                                    download_progress: 0.0,
                                });
                            }
                        }
                        st.set_stream_picker_ftp_streams(ModelRc::new(VecModel::from(merged)));
                    }
                    if rem_now > 0 {
                        st.set_stream_picker_ftp_loading(true);
                        st.set_stream_picker_ftp_status(
                            format!(
                                "Searching {rem_now} more FTP server{}...",
                                if rem_now == 1 { "" } else { "s" }
                            )
                            .into(),
                        );
                    } else {
                        st.set_stream_picker_ftp_loading(false);
                        st.set_stream_picker_ftp_status(SharedString::default());
                    }
                }
            });
        }
        // Final safety clear in case the loop ended without hitting rem_now == 0
        let ui_end = ui_weak.clone();
        let key_end = probe_key;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_end.upgrade() {
                let st = ui.global::<AppState>();
                if st.get_stream_picker_open()
                    && st.get_stream_picker_key().as_str() == key_end.as_str()
                {
                    st.set_stream_picker_ftp_loading(false);
                    st.set_stream_picker_ftp_status(SharedString::default());
                }
            }
        });
    });
}

fn spawn_crawl_task(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    health: ServerHealthMap,
    rt: Arc<tokio::runtime::Runtime>,
    servers: Vec<ServerConfig>,
    crawl_control: crawler::CrawlControl,
) {
    if CRAWL_ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    crawl_control.reset();
    let ui_start = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_start.upgrade() {
            let st = ui.global::<AppState>();
            st.set_is_crawling(true);
            st.set_crawl_paused(false);
            st.set_crawl_progress(0.0);
            st.set_status_banner("Path-indexing servers (lightweight, no TMDB bloat)...".into());
        }
    });

    let rt_crawl = rt.clone();
    rt.spawn(async move {
        let settings = storage.get_settings().unwrap_or_default();
        let mut total_files = 0usize;

        // Lightweight filename-only path indexing pipeline: persists only file paths & sizes
        // for instant (<5ms) Stream Picker matching, without triggering TMDB metadata/poster bloat.
        let (batch_tx, mut batch_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<MediaItem>>();
        let live_storage = storage.clone();
        let live_ctrl = crawl_control.clone();
        let live_worker = tokio::spawn(async move {
            loop {
                let notified = live_ctrl.cancel_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if live_ctrl.is_cancelled() {
                    break;
                }
                let maybe_batch = tokio::select! {
                    biased;
                    _ = &mut notified => break,
                    b = batch_rx.recv() => b,
                };
                let Some(mut batch) = maybe_batch else {
                    break;
                };
                // Coalesce any additional batches already queued
                while let Ok(more) = batch_rx.try_recv() {
                    batch.extend(more);
                }
                if batch.is_empty() || live_ctrl.is_cancelled() {
                    continue;
                }

                let st_save = live_storage.clone();
                let to_save = batch;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = st_save.upsert_media_batch(&to_save) {
                        error!("Failed live-saving batch: {e:#}");
                    }
                })
                .await;

                if live_ctrl.is_cancelled() {
                    break;
                }
            }
        });

        for server in servers {
            if crawl_control.is_cancelled() {
                break;
            }
            let srv_name = server.name.clone();
            let ui_p = ui_weak.clone();
            let tx_p = batch_tx.clone();
            let mut last_ui_push = Instant::now() - Duration::from_secs(1);
            match crawl_server(&server, settings.max_crawl_depth, &crawl_control, move |prog| {
                if !prog.new_items.is_empty() {
                    let _ = tx_p.send(prog.new_items);
                }
                if last_ui_push.elapsed() < Duration::from_millis(160) {
                    return;
                }
                last_ui_push = Instant::now();
                let frac = if prog.dirs_total > 0 {
                    prog.dirs_scanned as f32 / prog.dirs_total as f32
                } else {
                    0.0
                };
                let pct = (frac * 100.0).round() as i32;
                let msg = format!(
                    "Path-indexing '{srv_name}': {} / {} dirs ({pct}%) · {} files",
                    prog.dirs_scanned, prog.dirs_total, prog.files_found
                );
                let ui_w = ui_p.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        let st = ui.global::<AppState>();
                        st.set_crawl_progress(frac);
                        st.set_status_banner(msg.into());
                    }
                });
            })
            .await
            {
                Ok(items) => {
                    total_files += items.len();
                    let was_stopped = crawl_control.is_cancelled();
                    let storage_w = storage.clone();
                    let mut srv_save = server.clone();
                    let items_save = items.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if was_stopped {
                            // Keep previously indexed items intact when stopped mid-crawl
                            if let Err(e) = storage_w.upsert_media_batch(&items_save) {
                                error!("Failed saving partial indexed media: {e:#}");
                            }
                            let count = storage_w
                                .list_media()
                                .unwrap_or_default()
                                .iter()
                                .filter(|m| m.server_id == srv_save.id)
                                .count();
                            srv_save.item_count = count;
                            srv_save.last_indexed_ts = Some(now_unix_ts());
                        } else {
                            srv_save.item_count = items_save.len();
                            srv_save.last_indexed_ts = Some(now_unix_ts());
                            if let Err(e) = storage_w.replace_server_media(&srv_save.id, &items_save) {
                                error!("Failed saving indexed media: {e:#}");
                            }
                        }
                        if let Err(e) = storage_w.upsert_server(&srv_save) {
                            error!("Failed updating server stats: {e:#}");
                        }
                    })
                    .await;
                    if was_stopped {
                        break;
                    }
                }
                Err(e) => {
                    error!("Crawl failed for '{}': {e:#}", server.name);
                }
            }
        }

        let was_cancelled = crawl_control.is_cancelled();

        // Wait for live DB batch worker to finish saving (or exit immediately if cancelled)
        drop(batch_tx);
        let _ = live_worker.await;
        CRAWL_ACTIVE.store(false, Ordering::SeqCst);

        let ui_end = ui_weak.clone();
        let st_end = storage.clone();
        let h_end = health.clone();
        let rt_end = rt_crawl.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_end.upgrade() {
                let st = ui.global::<AppState>();
                st.set_is_crawling(false);
                st.set_crawl_paused(false);
                st.set_crawl_progress(0.0);
                st.set_status_banner(
                    if was_cancelled {
                        format!("Path indexing stopped — saved {total_files} file paths")
                    } else {
                        format!("Indexed {total_files} file paths (instant Stream Picker ready)")
                    }
                    .into(),
                );
                refresh_ui_models_async(ui_end.clone(), st_end, h_end, rt_end);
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

fn evict_image_cache_path(path_opt: Option<&str>) {
    if let Some(path_str) = path_opt {
        if !path_str.is_empty() {
            IMAGE_CACHE.with(|c| {
                c.borrow_mut().remove(path_str);
            });
        }
    }
}

fn resolve_poster_disk_path(path_str: &str) -> Option<PathBuf> {
    let p = Path::new(path_str);
    if p.exists() {
        Some(p.to_path_buf())
    } else {
        None
    }
}

fn decode_image_to_rgba_bg(path_str: &str) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let actual_path = resolve_poster_disk_path(path_str)?;
    let dyn_img = image::open(&actual_path).ok()?;
    let rgba = dyn_img.to_rgba8();
    Some(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    ))
}

fn load_image_cached_only(path_opt: Option<&str>) -> (Image, bool) {
    let Some(path_str) = path_opt else {
        return (Image::default(), false);
    };
    if let Some(cached) = IMAGE_CACHE.with(|c| c.borrow().get(path_str).cloned()) {
        return (cached, true);
    }
    (Image::default(), false)
}

fn load_image(path_opt: Option<&str>) -> (Image, bool) {
    let Some(path_str) = path_opt else {
        return (Image::default(), false);
    };

    if let Some(cached) = IMAGE_CACHE.with(|c| c.borrow().get(path_str).cloned()) {
        return (cached, true);
    }

    if let Some(actual_path) = resolve_poster_disk_path(path_str) {
        if let Ok(img) = Image::load_from_path(&actual_path) {
            IMAGE_CACHE.with(|c| {
                c.borrow_mut().insert(path_str.to_string(), img.clone());
            });
            return (img, true);
        }
    }
    (Image::default(), false)
}

#[allow(dead_code)]
fn build_merged_movie_card(
    versions: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
) -> (MediaCardData, i64, String) {
    // Pick highest quality / largest version as primary
    let primary = versions
        .iter()
        .max_by_key(|v| (quality_rank(v.quality.as_deref()), v.size_bytes))
        .copied()
        .unwrap_or(versions[0]);
    let latest_ts = versions.iter().map(|v| v.added_ts).max().unwrap_or(0);
    let key = item_group_key(primary);
    let meta = tmdb_map.get(&key);
    let cat = primary.effective_category(meta);
    let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));

    let title = meta
        .map(|m| m.title.clone())
        .unwrap_or_else(|| primary.title.clone());
    let year = meta
        .and_then(|m| m.release_year.clone())
        .or_else(|| primary.year.map(|y| y.to_string()));
    let size = format_bytes(primary.size_bytes);

    let subtitle = match &year {
        Some(y) if primary.size_bytes > 0 => format!("{y} · {size}"),
        Some(y) => format!("{y} · {}", primary.server_name),
        None if primary.size_bytes > 0 => format!("{size} · {}", primary.server_name),
        None => primary.server_name.clone(),
    };

    let rating = meta
        .and_then(|m| m.rating)
        .filter(|r| *r > 0.0)
        .map(|r| format!("{r:.1}"))
        .unwrap_or_default();

    (
        MediaCardData {
            id: primary.id.clone().into(),
            title: title.into(),
            subtitle: subtitle.into(),
            kind: "Movie".into(),
            category_badge: category_badge_for(cat).into(),
            quality: primary.quality.clone().unwrap_or_default().into(),
            server_name: primary.server_name.clone().into(),
            rating: rating.into(),
            poster,
            has_poster,
            is_watched: watched.contains(&key),
            version_count: versions.len() as i32,
        },
        latest_ts,
        year.unwrap_or_default(),
    )
}

fn quality_rank(q: Option<&str>) -> u8 {
    match q.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("2160p" | "4k" | "remux") => 5,
        Some("1080p" | "bluray") => 4,
        Some("720p" | "web-dl" | "webrip") => 3,
        Some("480p" | "hdrip") => 2,
        Some(_) => 1,
        None => 0,
    }
}

#[allow(dead_code)]
fn group_episodic_cards(
    items: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
) -> Vec<(MediaCardData, i64, String)> {
    let mut groups: BTreeMap<String, Vec<&MediaItem>> = BTreeMap::new();
    for item in items {
        groups.entry(item_group_key(item)).or_default().push(*item);
    }

    let mut cards = Vec::with_capacity(groups.len());
    for (key, eps) in groups {
        let first = eps[0];
        let latest_ts = eps.iter().map(|e| e.added_ts).max().unwrap_or(0);
        let meta = tmdb_map.get(&key);
        let cat = first.effective_category(meta);
        let (poster, has_poster) = load_image(meta.and_then(|m| m.poster_local_path.as_deref()));

        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| first.title.clone());
        let year = meta
            .and_then(|m| m.release_year.clone())
            .unwrap_or_default();

        let seasons: BTreeSet<u16> = eps.iter().filter_map(|e| e.season).collect();
        let subtitle = if seasons.len() > 1 {
            format!("{} Seasons · {} Episodes", seasons.len(), eps.len())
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
                id: key.clone().into(),
                title: title.into(),
                subtitle: subtitle.into(),
                kind: "Show".into(),
                category_badge: category_badge_for(cat).into(),
                quality: first.quality.clone().unwrap_or_default().into(),
                server_name: first.server_name.clone().into(),
                rating: rating.into(),
                poster,
                has_poster,
                is_watched: watched.contains(&key),
                version_count: 1,
            },
            latest_ts,
            year,
        ));
    }

    cards
}

#[allow(dead_code)]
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

#[allow(dead_code)]
fn build_category_cards(
    items: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
    sort_mode: &str,
) -> Vec<MediaCardData> {
    let mut movie_groups: BTreeMap<String, Vec<&MediaItem>> = BTreeMap::new();
    let mut episodes = Vec::new();

    for item in items {
        if item.kind == MediaKind::Episode {
            episodes.push(*item);
        } else {
            movie_groups
                .entry(item_group_key(item))
                .or_default()
                .push(*item);
        }
    }

    let mut combined: Vec<(MediaCardData, i64, String)> = movie_groups
        .values()
        .map(|vers| build_merged_movie_card(vers, tmdb_map, watched))
        .collect();

    combined.extend(group_episodic_cards(&episodes, tmdb_map, watched));
    sort_cards(&mut combined, sort_mode);
    combined.into_iter().map(|t| t.0).collect()
}

fn refresh_servers_only(ui: &AppWindow, storage: &Storage, health: &ServerHealthMap) {
    let server_list = storage.list_servers().unwrap_or_default();
    let h_guard = health.lock().unwrap_or_else(|e| e.into_inner());
    let servers: Vec<ServerItemData> = server_list
        .into_iter()
        .map(|s| {
            let (htext, honline) = h_guard
                .get(&s.id)
                .cloned()
                .unwrap_or_else(|| (String::new(), false));
            ServerItemData {
                id: s.id.into(),
                name: s.name.into(),
                kind: s.kind.label().into(),
                host_or_url: s.host_or_url.into(),
                port: s.port.map(|p| p.to_string()).unwrap_or_default().into(),
                username: s.username.unwrap_or_default().into(),
                password: s.password.unwrap_or_default().into(),
                root_path: s.root_path.into(),
                exclude_folders: s.exclude_folders.into(),
                item_count: s.item_count as i32,
                health_text: htext.into(),
                health_online: honline,
            }
        })
        .collect();
    ui.global::<AppState>()
        .set_servers_list(ModelRc::new(VecModel::from(servers)));
}

/// Pure `Send` blueprint for a media card — built completely off the Slint UI thread
/// so 70k+ item grouping/sorting never blocks the UI event loop.
#[derive(Clone)]
struct CardBlueprint {
    id: String,
    title: String,
    subtitle: String,
    kind: &'static str,
    category_badge: &'static str,
    quality: String,
    server_name: String,
    rating: String,
    poster_path: Option<String>,
    is_watched: bool,
    version_count: i32,
    latest_ts: i64,
    year: String,
}

impl CardBlueprint {
    fn into_media_card(self) -> MediaCardData {
        let (poster, has_poster) = load_image(self.poster_path.as_deref());
        MediaCardData {
            id: self.id.into(),
            title: self.title.into(),
            subtitle: self.subtitle.into(),
            kind: self.kind.into(),
            category_badge: self.category_badge.into(),
            quality: self.quality.into(),
            server_name: self.server_name.into(),
            rating: self.rating.into(),
            poster,
            has_poster,
            is_watched: self.is_watched,
            version_count: self.version_count,
        }
    }

    fn into_media_card_nonblocking(self) -> (MediaCardData, Option<String>) {
        let (poster, has_poster) = load_image_cached_only(self.poster_path.as_deref());
        let missing = if !has_poster {
            self.poster_path.filter(|p| !p.is_empty())
        } else {
            None
        };
        let card = MediaCardData {
            id: self.id.into(),
            title: self.title.into(),
            subtitle: self.subtitle.into(),
            kind: self.kind.into(),
            category_badge: self.category_badge.into(),
            quality: self.quality.into(),
            server_name: self.server_name.into(),
            rating: self.rating.into(),
            poster,
            has_poster,
            is_watched: self.is_watched,
            version_count: self.version_count,
        };
        (card, missing)
    }
}

fn build_merged_movie_blueprint(
    versions: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
) -> CardBlueprint {
    let primary = versions
        .iter()
        .max_by_key(|v| (quality_rank(v.quality.as_deref()), v.size_bytes))
        .copied()
        .unwrap_or(versions[0]);
    let latest_ts = versions.iter().map(|v| v.added_ts).max().unwrap_or(0);
    let key = item_group_key(primary);
    let meta = tmdb_map.get(&key);
    let cat = primary.effective_category(meta);

    let title = meta
        .map(|m| m.title.clone())
        .unwrap_or_else(|| primary.title.clone());
    let year = meta
        .and_then(|m| m.release_year.clone())
        .or_else(|| primary.year.map(|y| y.to_string()));
    let size = format_bytes(primary.size_bytes);

    let subtitle = match &year {
        Some(y) if primary.size_bytes > 0 => format!("{y} · {size}"),
        Some(y) => format!("{y} · {}", primary.server_name),
        None if primary.size_bytes > 0 => format!("{size} · {}", primary.server_name),
        None => primary.server_name.clone(),
    };
    let rating = meta
        .and_then(|m| m.rating)
        .filter(|r| *r > 0.0)
        .map(|r| format!("{r:.1}"))
        .unwrap_or_default();

    CardBlueprint {
        id: primary.id.clone(),
        title,
        subtitle,
        kind: "Movie",
        category_badge: category_badge_for(cat),
        quality: primary.quality.clone().unwrap_or_default(),
        server_name: primary.server_name.clone(),
        rating,
        poster_path: meta.and_then(|m| m.poster_local_path.clone()),
        is_watched: watched.contains(&key),
        version_count: versions.len() as i32,
        latest_ts,
        year: year.unwrap_or_default(),
    }
}

fn group_episodic_blueprints(
    episodes: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
) -> Vec<CardBlueprint> {
    let mut groups: BTreeMap<String, Vec<&MediaItem>> = BTreeMap::new();
    for ep in episodes {
        groups.entry(item_group_key(ep)).or_default().push(*ep);
    }

    let mut cards = Vec::with_capacity(groups.len());
    for (key, eps) in groups {
        let first = eps[0];
        let latest_ts = eps.iter().map(|e| e.added_ts).max().unwrap_or(0);
        let meta = tmdb_map.get(&key);
        let cat = first.effective_category(meta);

        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| first.title.clone());
        let year = meta
            .and_then(|m| m.release_year.clone())
            .unwrap_or_default();

        let seasons: BTreeSet<u16> = eps.iter().filter_map(|e| e.season).collect();
        let subtitle = if seasons.len() > 1 {
            format!("{} Seasons · {} Episodes", seasons.len(), eps.len())
        } else {
            format!("{} Episodes", eps.len())
        };

        let rating = meta
            .and_then(|m| m.rating)
            .filter(|r| *r > 0.0)
            .map(|r| format!("{r:.1}"))
            .unwrap_or_default();

        cards.push(CardBlueprint {
            id: key.clone(),
            title,
            subtitle,
            kind: "Show",
            category_badge: category_badge_for(cat),
            quality: first.quality.clone().unwrap_or_default(),
            server_name: first.server_name.clone(),
            rating,
            poster_path: meta.and_then(|m| m.poster_local_path.clone()),
            is_watched: watched.contains(&key),
            version_count: 1,
            latest_ts,
            year,
        });
    }

    cards
}

fn sort_blueprints(cards: &mut [CardBlueprint], sort_mode: &str) {
    match sort_mode {
        "Newest" => cards.sort_by(|a, b| b.latest_ts.cmp(&a.latest_ts)),
        "Year" => cards.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| a.title.cmp(&b.title))),
        "Rating" => cards.sort_by(|a, b| {
            let ra: f32 = a.rating.parse().unwrap_or(0.0);
            let rb: f32 = b.rating.parse().unwrap_or(0.0);
            rb.partial_cmp(&ra)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.title.cmp(&b.title))
        }),
        _ => cards.sort_by(|a, b| a.title.cmp(&b.title)),
    }
}

fn build_category_blueprints(
    items: &[&MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
    sort_mode: &str,
) -> Vec<CardBlueprint> {
    let mut movie_groups: BTreeMap<String, Vec<&MediaItem>> = BTreeMap::new();
    let mut episodes = Vec::new();

    for item in items {
        if item.kind == MediaKind::Episode {
            episodes.push(*item);
        } else {
            movie_groups
                .entry(item_group_key(item))
                .or_default()
                .push(*item);
        }
    }

    let mut combined: Vec<CardBlueprint> = movie_groups
        .values()
        .map(|vers| build_merged_movie_blueprint(vers, tmdb_map, watched))
        .collect();

    combined.extend(group_episodic_blueprints(&episodes, tmdb_map, watched));
    sort_blueprints(&mut combined, sort_mode);
    combined
}

static UI_REFRESH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SEARCH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TORRENT_SEARCH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TORRENT_DETAIL_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TORRENT_TRENDING_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TRAKT_AUTH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static APP_RT: std::sync::OnceLock<Arc<tokio::runtime::Runtime>> = std::sync::OnceLock::new();
static APP_UI_WEAK: std::sync::OnceLock<Mutex<Option<slint::Weak<AppWindow>>>> =
    std::sync::OnceLock::new();

#[derive(Debug, Clone)]
struct ActiveTraktScrobble {
    target: trakt::TraktMediaTarget,
    progress_pct: f64,
    scrobbled_watched: bool,
    last_action: trakt::ScrobbleAction,
    last_sent_at: Instant,
}

static ACTIVE_TRAKT_SCROBBLE: std::sync::OnceLock<Mutex<Option<ActiveTraktScrobble>>> =
    std::sync::OnceLock::new();

fn set_trakt_status_ui(msg: String) {
    let ui_w = APP_UI_WEAK
        .get()
        .and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone());
    if let Some(ui_w) = ui_w {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_w.upgrade() {
                ui.global::<AppState>().set_trakt_status_text(msg.into());
            }
        });
    }
}

fn build_trakt_target_for_ftp_item(storage: &Storage, item: &MediaItem) -> trakt::TraktMediaTarget {
    let tmdb_id = item
        .tmdb_key
        .as_deref()
        .and_then(|k| storage.get_tmdb(k).ok().flatten())
        .map(|t| t.tmdb_id);
    if let (Some(s), Some(e)) = (item.season, item.episode) {
        trakt::TraktMediaTarget::Episode {
            show_tmdb_id: tmdb_id,
            show_imdb_id: None,
            show_title: item.title.clone(),
            show_year: item.year.map(|y| y as u32),
            season: s as u32,
            episode: e as u32,
        }
    } else {
        trakt::TraktMediaTarget::Movie {
            tmdb_id,
            imdb_id: None,
            title: item.title.clone(),
            year: item.year.map(|y| y as u32),
        }
    }
}

fn start_trakt_scrobble(storage: Storage, target: trakt::TraktMediaTarget, progress_pct: f64) {
    let pct = progress_pct.clamp(0.0, 100.0);
    let lock = ACTIVE_TRAKT_SCROBBLE.get_or_init(|| Mutex::new(None));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveTraktScrobble {
        target: target.clone(),
        progress_pct: pct,
        scrobbled_watched: false,
        last_action: trakt::ScrobbleAction::Start,
        last_sent_at: Instant::now(),
    });
    if let Some(rt) = APP_RT.get() {
        rt.spawn(async move {
            match trakt::send_scrobble(&storage, trakt::ScrobbleAction::Start, &target, pct).await {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt scrobble start failed: {e}");
                }
            }
        });
    }
}

fn update_trakt_scrobble_progress(storage: &Storage, progress_pct: f64) {
    let pct = progress_pct.clamp(0.0, 100.0);
    let auto_stop_target = if let Some(lock) = ACTIVE_TRAKT_SCROBBLE.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut active) = *guard {
            active.progress_pct = pct;
            if !active.scrobbled_watched && pct >= 80.0 {
                active.scrobbled_watched = true;
                active.last_action = trakt::ScrobbleAction::Stop;
                active.last_sent_at = Instant::now();
                Some(active.target.clone())
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if let (Some(target), Some(rt)) = (auto_stop_target, APP_RT.get()) {
        let storage_c = storage.clone();
        rt.spawn(async move {
            match trakt::send_scrobble(&storage_c, trakt::ScrobbleAction::Stop, &target, pct).await
            {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt auto-scrobble at 80% failed: {e}");
                }
            }
        });
    }
}

fn send_active_trakt_scrobble(storage: Storage, action: trakt::ScrobbleAction) {
    let to_send = if let Some(lock) = ACTIVE_TRAKT_SCROBBLE.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut active) = *guard {
            if active.last_action == action && active.last_sent_at.elapsed() < Duration::from_secs(2)
            {
                None
            } else {
                active.last_action = action;
                active.last_sent_at = Instant::now();
                Some((active.target.clone(), active.progress_pct))
            }
        } else {
            None
        }
    } else {
        None
    };

    if let (Some((target, pct)), Some(rt)) = (to_send, APP_RT.get()) {
        rt.spawn(async move {
            match trakt::send_scrobble(&storage, action, &target, pct).await {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt scrobble ({action:?}) failed: {e}");
                }
            }
        });
    }
}

fn send_trakt_seek_scrobble(storage: Storage, pos_secs: f64, dur_secs: f64, is_paused: bool) {
    if dur_secs <= 1.0 {
        return;
    }
    let pct = ((pos_secs / dur_secs) * 100.0).clamp(0.0, 100.0);
    let action = if is_paused {
        trakt::ScrobbleAction::Pause
    } else {
        trakt::ScrobbleAction::Start
    };
    let to_send = if let Some(lock) = ACTIVE_TRAKT_SCROBBLE.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut active) = *guard {
            active.progress_pct = pct;
            if active.last_sent_at.elapsed() < Duration::from_secs(2) {
                None
            } else {
                active.last_action = action;
                active.last_sent_at = Instant::now();
                Some(active.target.clone())
            }
        } else {
            None
        }
    } else {
        None
    };

    if let (Some(target), Some(rt)) = (to_send, APP_RT.get()) {
        rt.spawn(async move {
            match trakt::send_scrobble(&storage, action, &target, pct).await {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt seek scrobble failed: {e}");
                }
            }
        });
    }
}

fn stop_active_trakt_scrobble(storage: Storage, override_pct: Option<f64>) {
    let current = ACTIVE_TRAKT_SCROBBLE
        .get()
        .and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).take());
    if let (Some(active), Some(rt)) = (current, APP_RT.get()) {
        let final_pct = override_pct.unwrap_or(active.progress_pct).clamp(0.0, 100.0);
        if active.scrobbled_watched && final_pct >= 80.0 {
            return;
        }
        if override_pct.is_none() && final_pct < 0.5 {
            return;
        }
        let target = active.target;
        rt.spawn(async move {
            match trakt::send_scrobble(&storage, trakt::ScrobbleAction::Stop, &target, final_pct)
                .await
            {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt scrobble stop failed: {e}");
                }
            }
        });
    }
}

fn spawn_trakt_sync_watched(storage: Storage, target: trakt::TraktMediaTarget, watched: bool) {
    if let Some(rt) = APP_RT.get() {
        rt.spawn(async move {
            match trakt::sync_watched(&storage, &target, watched).await {
                Ok(Some(status)) => set_trakt_status_ui(status),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Trakt sync_watched failed: {e}");
                }
            }
        });
    }
}
static ACTIVE_TORRENT_PROGRESS_KEY: std::sync::OnceLock<Mutex<Option<String>>> =
    std::sync::OnceLock::new();

fn set_active_torrent_progress_key(key: Option<String>) {
    let lock = ACTIVE_TORRENT_PROGRESS_KEY.get_or_init(|| Mutex::new(None));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = key;
}

fn get_active_torrent_progress_key() -> Option<String> {
    ACTIVE_TORRENT_PROGRESS_KEY
        .get()
        .and_then(|l| l.lock().unwrap_or_else(|e| e.into_inner()).clone())
}
static DETAIL_OPEN_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static POSTER_DECODE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UP_NEXT_CANCELLED: AtomicBool = AtomicBool::new(false);
static SMART_AUTOPLAY_PENDING: AtomicBool = AtomicBool::new(false);
static SLEEP_END_OF_EP: AtomicBool = AtomicBool::new(false);

struct UiFilterParams {
    server_filter: String,
    genre_filter: String,
    sort_mode: String,
    unwatched_only: bool,
    sel_pl_id: String,
    current_detail_key: String,
}

#[allow(dead_code)]
struct ComputedUiSnapshot {
    reset_server_filter: bool,
    filter_opts: Vec<String>,
    genre_opts: Vec<String>,
    total_videos_count: i32,
    tmdb_enriched_count: i32,
    hero_item: Option<(MediaItem, Option<TmdbMetadata>)>,
    recent: Vec<CardBlueprint>,
    top_rated: Vec<CardBlueprint>,
    anime_spotlight: Vec<CardBlueprint>,
    watchlist_cards: Vec<CardBlueprint>,
    movies: Vec<CardBlueprint>,
    shows: Vec<CardBlueprint>,
    anime: Vec<CardBlueprint>,
    others: Vec<CardBlueprint>,
    playlists_raw: Vec<CustomPlaylist>,
    current_detail_key: String,
    pl_cards: Vec<CardBlueprint>,
    server_list: Vec<ServerConfig>,
    history: Vec<WatchHistoryEntry>,
    watch_hours_text: String,
    watched_count: i32,
    total_movies: i32,
    total_episodes: i32,
    top_genres_text: String,
    srv_breakdown: String,
    cache_info_text: String,
}

fn compute_ui_snapshot_bg(storage: &Storage, params: UiFilterParams) -> ComputedUiSnapshot {
    let items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);
    let watchlist = storage.list_watchlist().unwrap_or_default();
    let watched = storage.list_watched().unwrap_or_default();
    let server_list = storage.list_servers().unwrap_or_default();
    let playlists_raw = storage.list_playlists().unwrap_or_default();
    let history = storage.list_history().unwrap_or_default();
    let (cache_count, cache_bytes) = storage.poster_cache_stats();

    let mut filter_opts: Vec<String> = vec!["All Servers".to_string()];
    for s in &server_list {
        filter_opts.push(s.name.clone());
    }
    let mut server_filter = params.server_filter;
    let mut reset_server_filter = false;
    if server_filter != "All Servers" && !filter_opts.iter().any(|opt| opt == &server_filter) {
        server_filter = "All Servers".to_string();
        reset_server_filter = true;
    }

    let mut genre_counts: HashMap<String, usize> = HashMap::new();
    for m in tmdb_map.values() {
        for g in &m.genres {
            *genre_counts.entry(g.clone()).or_insert(0) += 1;
        }
    }
    let mut top_genres: Vec<(String, usize)> = genre_counts.into_iter().collect();
    top_genres.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_genres_text = top_genres
        .iter()
        .take(4)
        .map(|(g, _)| g.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut genre_opts: Vec<String> = vec!["All Genres".to_string()];
    for (g, _) in top_genres.into_iter().take(12) {
        genre_opts.push(g);
    }
    if params.genre_filter != "All Genres"
        && !genre_opts.iter().any(|g| g == &params.genre_filter)
    {
        genre_opts.push(params.genre_filter.clone());
    }

    let filtered_items: Vec<&MediaItem> = items
        .iter()
        .filter(|i| server_filter == "All Servers" || i.server_name == server_filter)
        .filter(|i| {
            if params.genre_filter == "All Genres" {
                return true;
            }
            tmdb_map
                .get(&item_group_key(i))
                .map(|m| m.genres.iter().any(|g| g == &params.genre_filter))
                .unwrap_or(false)
        })
        .filter(|i| !params.unwatched_only || !watched.contains(&item_group_key(i)))
        .collect();

    let mut movie_bucket = Vec::new();
    let mut series_bucket = Vec::new();
    let mut anime_bucket = Vec::new();
    let mut others_bucket = Vec::new();
    for item in &filtered_items {
        let meta = tmdb_map.get(&item_group_key(item));
        match item.effective_category(meta) {
            MediaCategory::Anime => anime_bucket.push(*item),
            MediaCategory::Series => series_bucket.push(*item),
            MediaCategory::Documentary | MediaCategory::Other => others_bucket.push(*item),
            _ => movie_bucket.push(*item),
        }
    }

    let movies = build_category_blueprints(&movie_bucket, &tmdb_map, &watched, &params.sort_mode);
    let shows = build_category_blueprints(&series_bucket, &tmdb_map, &watched, &params.sort_mode);
    let anime = build_category_blueprints(&anime_bucket, &tmdb_map, &watched, &params.sort_mode);
    let others = build_category_blueprints(&others_bucket, &tmdb_map, &watched, &params.sort_mode);

    // Derive Home shelves from already-grouped cards (10x faster than re-grouping 70k raw episodes!)
    let mut all_grouped: Vec<CardBlueprint> =
        Vec::with_capacity(movies.len() + shows.len() + anime.len() + others.len());
    all_grouped.extend(movies.iter().cloned());
    all_grouped.extend(shows.iter().cloned());
    all_grouped.extend(anime.iter().cloned());
    all_grouped.extend(others.iter().cloned());

    let mut by_rating = all_grouped.clone();
    sort_blueprints(&mut by_rating, "Rating");
    let top_rated: Vec<CardBlueprint> = by_rating
        .into_iter()
        .filter(|c| c.rating.parse::<f32>().unwrap_or(0.0) >= 7.0)
        .take(12)
        .collect();

    let mut anime_spot = anime.clone();
    sort_blueprints(&mut anime_spot, "Newest");
    anime_spot.truncate(12);

    sort_blueprints(&mut all_grouped, "Newest");
    all_grouped.truncate(24);
    let recent = all_grouped;

    let wl_refs: Vec<&MediaItem> = items
        .iter()
        .filter(|i| watchlist.contains(&item_group_key(i)))
        .collect();
    let watchlist_cards = build_category_blueprints(&wl_refs, &tmdb_map, &watched, "Title A-Z");

    let pl_cards: Vec<CardBlueprint> = if let Some(active_pl) =
        playlists_raw.iter().find(|p| p.id == params.sel_pl_id)
    {
        let key_set: HashSet<&str> = active_pl.item_keys.iter().map(|s| s.as_str()).collect();
        let matching: Vec<&MediaItem> = items
            .iter()
            .filter(|i| key_set.contains(item_group_key(i).as_str()))
            .collect();
        build_category_blueprints(&matching, &tmdb_map, &watched, "Title A-Z")
    } else {
        Vec::new()
    };

    // Pick newest item with a backdrop (or newest overall) without cloning all 70k items
    let hero_item = items
        .iter()
        .filter(|i| {
            tmdb_map
                .get(&item_group_key(i))
                .and_then(|m| m.backdrop_local_path.as_ref())
                .is_some()
        })
        .max_by_key(|i| i.added_ts)
        .or_else(|| items.iter().max_by_key(|i| i.added_ts))
        .map(|i| {
            let meta = tmdb_map.get(&item_group_key(i)).cloned();
            (i.clone(), meta)
        });

    let total_secs: f64 = history.iter().map(|h| h.position_secs.max(0.0)).sum();
    let watch_hours_text = if total_secs >= 3600.0 {
        format!("{:.1} hrs", total_secs / 3600.0)
    } else {
        format!("{:.0} mins", total_secs / 60.0)
    };
    let total_movies = items.iter().filter(|i| i.kind != MediaKind::Episode).count() as i32;
    let total_episodes = items.iter().filter(|i| i.kind == MediaKind::Episode).count() as i32;
    let srv_breakdown = server_list
        .iter()
        .map(|s| format!("{}: {} videos", s.name, s.item_count))
        .collect::<Vec<_>>()
        .join("  ·  ");
    let cache_info_text = format!("{cache_count} files · {}", format_bytes(cache_bytes));

    ComputedUiSnapshot {
        reset_server_filter,
        filter_opts,
        genre_opts,
        total_videos_count: items.len() as i32,
        tmdb_enriched_count: tmdb_map.len() as i32,
        hero_item,
        recent,
        top_rated,
        anime_spotlight: anime_spot,
        watchlist_cards,
        movies,
        shows,
        anime,
        others,
        playlists_raw,
        current_detail_key: params.current_detail_key,
        pl_cards,
        server_list,
        history,
        watch_hours_text,
        watched_count: watched.len() as i32,
        total_movies,
        total_episodes,
        top_genres_text,
        srv_breakdown,
        cache_info_text,
    }
}

fn read_filter_params(ui: &AppWindow) -> UiFilterParams {
    let state = ui.global::<AppState>();
    UiFilterParams {
        server_filter: state.get_selected_server_filter().to_string(),
        genre_filter: state.get_selected_genre_filter().to_string(),
        sort_mode: state.get_sort_mode().to_string(),
        unwatched_only: state.get_unwatched_only(),
        sel_pl_id: state.get_selected_playlist_id().to_string(),
        current_detail_key: state.get_detail().item_key.to_string(),
    }
}

fn refresh_ui_models_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    health: ServerHealthMap,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = UI_REFRESH_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    let ui_read = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if UI_REFRESH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let Some(ui) = ui_read.upgrade() else { return };
        let params = read_filter_params(&ui);
        let ui_apply = ui_read.clone();
        let rt_bg = rt.clone();
        rt.spawn_blocking(move || {
            if UI_REFRESH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            let snap = compute_ui_snapshot_bg(&storage, params);
            if UI_REFRESH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if UI_REFRESH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                    return;
                }
                if let Some(ui) = ui_apply.upgrade() {
                    apply_computed_ui_snapshot(&ui, &storage, snap, &health, &rt_bg);
                }
            });
        });
    });
}

fn patch_card_poster_in_model(model: &ModelRc<MediaCardData>, idx: usize, img: &Image) {
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MediaCardData>>() {
        if let Some(mut card) = vec_model.row_data(idx) {
            if !card.has_poster {
                card.poster = img.clone();
                card.has_poster = true;
                vec_model.set_row_data(idx, card);
            }
        }
    }
}

fn spawn_background_poster_loader(
    ui_weak: Weak<AppWindow>,
    pending_paths: Vec<String>,
    rt: &Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = POSTER_DECODE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    if pending_paths.is_empty() {
        return;
    }
    rt.spawn_blocking(move || {
        const CHUNK_SIZE: usize = 24;
        for chunk in pending_paths.chunks(CHUNK_SIZE) {
            if POSTER_DECODE_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            let mut decoded: Vec<(String, slint::SharedPixelBuffer<slint::Rgba8Pixel>)> =
                Vec::with_capacity(chunk.len());
            for path in chunk {
                if POSTER_DECODE_EPOCH.load(Ordering::SeqCst) != my_epoch {
                    return;
                }
                if let Some(buf) = decode_image_to_rgba_bg(path) {
                    decoded.push((path.clone(), buf));
                }
            }
            if decoded.is_empty() {
                continue;
            }
            let ui_w = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if POSTER_DECODE_EPOCH.load(Ordering::SeqCst) != my_epoch {
                    return;
                }
                let Some(ui) = ui_w.upgrade() else { return };
                let state = ui.global::<AppState>();
                let m_recent = state.get_recent_items();
                let m_top = state.get_top_rated_items();
                let m_spot = state.get_anime_spotlight_items();
                let m_watch = state.get_watchlist_items();
                let m_movies = state.get_movies_list();
                let m_shows = state.get_shows_list();
                let m_anime = state.get_anime_list();
                let m_others = state.get_others_list();
                let m_pl = state.get_playlist_items();
                let m_lib = state.get_library_combined_items();
                let m_cw = state.get_currently_watching_items();

                for (path, buf) in decoded {
                    let img = Image::from_rgba8(buf);
                    IMAGE_CACHE.with(|c| {
                        c.borrow_mut().insert(path.clone(), img.clone());
                    });
                    let slots = PENDING_POSTER_SLOTS.with(|m| m.borrow_mut().remove(&path));
                    if let Some(slots) = slots {
                        for (slot, idx) in slots {
                            let target = match slot {
                                PosterModelSlot::Recent => &m_recent,
                                PosterModelSlot::TopRated => &m_top,
                                PosterModelSlot::AnimeSpotlight => &m_spot,
                                PosterModelSlot::Watchlist => &m_watch,
                                PosterModelSlot::Movies => &m_movies,
                                PosterModelSlot::Shows => &m_shows,
                                PosterModelSlot::Anime => &m_anime,
                                PosterModelSlot::Others => &m_others,
                                PosterModelSlot::PlaylistItems => &m_pl,
                            };
                            patch_card_poster_in_model(target, idx, &img);
                            if let Some(card_id) = target.row_data(idx).map(|c| c.id) {
                                patch_card_poster_by_id(&m_lib, card_id.as_str(), &img);
                                patch_card_poster_by_id(&m_cw, card_id.as_str(), &img);
                            }
                        }
                    }
                }
            });
        }
    });
}

fn patch_card_poster_by_id(model: &ModelRc<MediaCardData>, id: &str, img: &Image) {
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MediaCardData>>() {
        for idx in 0..vec_model.row_count() {
            if let Some(mut card) = vec_model.row_data(idx) {
                if !card.has_poster && card.id.as_str() == id {
                    card.poster = img.clone();
                    card.has_poster = true;
                    vec_model.set_row_data(idx, card);
                }
            }
        }
    }
}

fn apply_computed_ui_snapshot(
    ui: &AppWindow,
    storage: &Storage,
    snap: ComputedUiSnapshot,
    health: &ServerHealthMap,
    rt: &Arc<tokio::runtime::Runtime>,
) {
    let state = ui.global::<AppState>();
    if state.get_status_banner().as_str() == "Loading library..." {
        state.set_status_banner("Ready".into());
    }
    if snap.reset_server_filter {
        state.set_selected_server_filter("All Servers".into());
    }
    state.set_server_filter_options(ModelRc::new(VecModel::from(
        snap.filter_opts.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    )));
    state.set_genre_filter_options(ModelRc::new(VecModel::from(
        snap.genre_opts.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    )));

    let mut pending_order: Vec<String> = Vec::new();
    let mut pending_seen: HashSet<String> = HashSet::new();
    let mut slot_map: HashMap<String, Vec<(PosterModelSlot, usize)>> = HashMap::new();

    let mut to_model = |slot: PosterModelSlot, bps: Vec<CardBlueprint>| {
        let mut cards = Vec::with_capacity(bps.len());
        for (idx, b) in bps.into_iter().enumerate() {
            let (card, missing) = b.into_media_card_nonblocking();
            if let Some(path) = missing {
                if pending_seen.insert(path.clone()) {
                    pending_order.push(path.clone());
                }
                slot_map.entry(path).or_default().push((slot, idx));
            }
            cards.push(card);
        }
        ModelRc::new(VecModel::from(cards))
    };

    state.set_total_videos_count(snap.total_videos_count);
    state.set_tmdb_enriched_count(snap.tmdb_enriched_count);
    state.set_watchlist_items(to_model(PosterModelSlot::Watchlist, snap.watchlist_cards));

    // All discovery tabs (Home, Movies, TV Shows, Anime, Docs & Others) are strictly TMDB-only —
    // indexed FTP files are used solely for instant Stream Picker matching and never shown in tabs.
    let unwatched_only = state.get_unwatched_only();
    let active_tab = state.get_active_tab();
    let tab_query = state.get_search_query().trim().to_lowercase();
    let discover_snap = DISCOVER_CACHE
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();

    let watched_keys: HashSet<String> = storage
        .list_torrent_progress()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.watched)
        .map(|p| p.key)
        .collect();
    let posters_dir = storage.posters_dir();

    let tmdb_only_model = |list: &[tmdb::TmdbSearchResult], is_anime: bool| -> ModelRc<MediaCardData> {
        let cards: Vec<MediaCardData> = list
            .iter()
            .map(|r| tmdb_search_result_to_card(r, &posters_dir, &watched_keys, is_anime))
            .filter(|c| !unwatched_only || !c.is_watched)
            .collect();
        ModelRc::new(VecModel::from(cards))
    };

    let merged_movies = tmdb_only_model(&discover_snap.movies, false);
    let merged_shows = tmdb_only_model(&discover_snap.shows, false);
    let merged_anime = tmdb_only_model(&discover_snap.anime, true);
    let merged_others = tmdb_only_model(&discover_snap.docs, false);

    state.set_movies_list(if active_tab == 1 && !tab_query.is_empty() {
        filter_card_model_by_query(merged_movies, &tab_query)
    } else {
        merged_movies
    });
    state.set_shows_list(if active_tab == 2 && !tab_query.is_empty() {
        filter_card_model_by_query(merged_shows, &tab_query)
    } else {
        merged_shows
    });
    state.set_anime_list(if active_tab == 7 && !tab_query.is_empty() {
        filter_card_model_by_query(merged_anime, &tab_query)
    } else {
        merged_anime
    });
    state.set_others_list(if active_tab == 8 && !tab_query.is_empty() {
        filter_card_model_by_query(merged_others, &tab_query)
    } else {
        merged_others
    });
    refresh_library_views(ui, storage);

    let pl_models: Vec<PlaylistItemData> = snap
        .playlists_raw
        .iter()
        .map(|p| PlaylistItemData {
            id: p.id.clone().into(),
            name: p.name.clone().into(),
            count: p.item_keys.len() as i32,
            contains_current: !snap.current_detail_key.is_empty()
                && p.item_keys.iter().any(|k| k == &snap.current_detail_key),
        })
        .collect();
    state.set_playlists(ModelRc::new(VecModel::from(pl_models)));
    state.set_playlist_items(to_model(PosterModelSlot::PlaylistItems, snap.pl_cards));

    PENDING_POSTER_SLOTS.with(|m| {
        *m.borrow_mut() = slot_map;
    });
    spawn_background_poster_loader(ui.as_weak(), pending_order, rt);

    state.set_stats(StatsData {
        watch_hours_text: snap.watch_hours_text.into(),
        watched_count: snap.watched_count,
        total_movies: snap.total_movies,
        total_episodes: snap.total_episodes,
        top_genres_text: snap.top_genres_text.into(),
        server_breakdown: snap.srv_breakdown.into(),
        cache_info_text: snap.cache_info_text.into(),
    });

    {
        let h_guard = health.lock().unwrap_or_else(|e| e.into_inner());
        let servers_ui: Vec<ServerItemData> = snap
            .server_list
            .into_iter()
            .map(|s| {
                let (htext, honline) = h_guard
                    .get(&s.id)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), false));
                ServerItemData {
                    id: s.id.into(),
                    name: s.name.into(),
                    kind: s.kind.label().into(),
                    host_or_url: s.host_or_url.into(),
                    port: s.port.map(|p| p.to_string()).unwrap_or_default().into(),
                    username: s.username.unwrap_or_default().into(),
                    password: s.password.unwrap_or_default().into(),
                    root_path: s.root_path.into(),
                    exclude_folders: s.exclude_folders.into(),
                    item_count: s.item_count as i32,
                    health_text: htext.into(),
                    health_online: honline,
                }
            })
            .collect();
        state.set_servers_list(ModelRc::new(VecModel::from(servers_ui)));
    }

    {
        let hist_ui: Vec<HistoryItemData> = snap
            .history
            .into_iter()
            .take(24)
            .map(|h| {
                let progress = if h.duration_secs > 1.0 {
                    (h.position_secs / h.duration_secs).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let thumb_path = resolve_history_thumbnail(storage, &h.media_id);
                let (thumbnail, has_thumbnail) = load_image(thumb_path.as_deref());
                HistoryItemData {
                    media_id: h.media_id.into(),
                    title: h.title.into(),
                    subtitle: h.subtitle.into(),
                    progress,
                    has_thumbnail,
                    thumbnail,
                }
            })
            .collect();
        state.set_history_list(ModelRc::new(VecModel::from(hist_ui)));
    }
}

#[derive(Default, Clone)]
struct DiscoverCatalogCache {
    movies: Vec<tmdb::TmdbSearchResult>,
    shows: Vec<tmdb::TmdbSearchResult>,
    anime: Vec<tmdb::TmdbSearchResult>,
    docs: Vec<tmdb::TmdbSearchResult>,
}

static DISCOVER_CACHE: std::sync::OnceLock<Mutex<DiscoverCatalogCache>> =
    std::sync::OnceLock::new();

static TMDB_CATALOG_PAGE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

const PREF_LANGUAGES: &[&str] = &[
    "All", "English", "Japanese", "Korean", "Hindi", "Bengali", "Spanish", "French", "Chinese",
];
const PREF_GENRES: &[&str] = &[
    "All",
    "Action",
    "Adventure",
    "Animation",
    "Comedy",
    "Crime",
    "Drama",
    "Fantasy",
    "Horror",
    "Mystery",
    "Romance",
    "Sci-Fi",
    "Thriller",
];

fn build_pref_chips(options: &[&str], current_csv: &str) -> ModelRc<PrefToggleChip> {
    let selected_set: HashSet<String> = current_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .collect();
    let chips: Vec<PrefToggleChip> = options
        .iter()
        .map(|opt| {
            let is_selected = if *opt == "All" {
                selected_set.is_empty()
            } else {
                selected_set.contains(*opt)
            };
            PrefToggleChip {
                label: (*opt).into(),
                selected: is_selected,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(chips))
}

fn build_pref_language_chips(current_csv: &str) -> ModelRc<PrefToggleChip> {
    build_pref_chips(PREF_LANGUAGES, current_csv)
}

fn build_pref_genre_chips(current_csv: &str) -> ModelRc<PrefToggleChip> {
    build_pref_chips(PREF_GENRES, current_csv)
}

fn toggle_pref_csv(current_csv: &str, clicked: &str, all_as_word: bool) -> String {
    let clicked = clicked.trim();
    if clicked.eq_ignore_ascii_case("all") {
        return if all_as_word {
            "All".to_string()
        } else {
            String::new()
        };
    }
    let mut items: Vec<String> = current_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .collect();
    if let Some(pos) = items.iter().position(|x| x.eq_ignore_ascii_case(clicked)) {
        items.remove(pos);
    } else {
        items.push(clicked.to_string());
    }
    if items.is_empty() {
        if all_as_word {
            "All".to_string()
        } else {
            String::new()
        }
    } else {
        items.join(",")
    }
}

fn tmdb_search_result_to_card(
    r: &tmdb::TmdbSearchResult,
    posters_dir: &Path,
    watched_keys: &HashSet<String>,
    is_anime: bool,
) -> MediaCardData {
    let local = cached_tmdb_local_path(posters_dir, "w342", r.poster_path.as_deref());
    let (poster, has_poster) = load_image(local.as_deref());
    let year = r
        .release_date
        .as_deref()
        .and_then(|d| d.get(0..4))
        .unwrap_or("")
        .to_string();
    let rating_str = r
        .vote_average
        .filter(|v| *v > 0.0)
        .map(|v| format!("{v:.1}"))
        .unwrap_or_default();
    let subtitle = match (year.is_empty(), rating_str.is_empty()) {
        (false, false) => format!("{year} · ★ {rating_str}"),
        (false, true) => year,
        (true, false) => format!("★ {rating_str}"),
        (true, true) => {
            if r.media_type == "movie" {
                "Movie".into()
            } else {
                "Series".into()
            }
        }
    };
    let prog_key = format!("{}:{}", r.media_type, r.tmdb_id);
    MediaCardData {
        id: format!("torrent:{prog_key}").into(),
        title: r.title.clone().into(),
        subtitle: subtitle.into(),
        kind: if r.media_type == "movie" {
            "Movie"
        } else {
            "Show"
        }
        .into(),
        category_badge: if is_anime {
            "ANIME"
        } else if r.media_type == "movie" {
            "MOVIE"
        } else {
            "SERIES"
        }
        .into(),
        quality: "".into(),
        server_name: "Torrent".into(),
        rating: rating_str.into(),
        poster,
        has_poster,
        is_watched: watched_keys.contains(&prog_key),
        version_count: 0,
    }
}

#[allow(dead_code)]
fn apply_unified_catalog_merge(
    ftp_model: ModelRc<MediaCardData>,
    tmdb_results: &[tmdb::TmdbSearchResult],
    storage: &Storage,
    source_filter: &str,
    unwatched_only: bool,
    is_anime: bool,
) -> ModelRc<MediaCardData> {
    if source_filter == "FTP" || tmdb_results.is_empty() {
        return if source_filter == "Torrent" {
            ModelRc::new(VecModel::from(Vec::<MediaCardData>::new()))
        } else {
            ftp_model
        };
    }

    let watched_keys: HashSet<String> = storage
        .list_torrent_progress()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.watched)
        .map(|p| p.key)
        .collect();
    let posters_dir = storage.posters_dir();

    if source_filter == "Torrent" {
        let cards: Vec<MediaCardData> = tmdb_results
            .iter()
            .map(|r| tmdb_search_result_to_card(r, &posters_dir, &watched_keys, is_anime))
            .filter(|c| !unwatched_only || !c.is_watched)
            .collect();
        return ModelRc::new(VecModel::from(cards));
    }

    // "All": keep FTP cards in place (preserving PosterModelSlot indices!) and append deduplicated Torrent cards
    if let Some(vec_model) = ftp_model.as_any().downcast_ref::<VecModel<MediaCardData>>() {
        let mut seen_titles: HashSet<String> = HashSet::new();
        for i in 0..vec_model.row_count() {
            if let Some(c) = vec_model.row_data(i) {
                seen_titles.insert(c.title.trim().to_lowercase());
            }
        }
        for r in tmdb_results {
            if seen_titles.contains(&r.title.trim().to_lowercase()) {
                continue;
            }
            let card = tmdb_search_result_to_card(r, &posters_dir, &watched_keys, is_anime);
            if unwatched_only && card.is_watched {
                continue;
            }
            seen_titles.insert(r.title.trim().to_lowercase());
            vec_model.push(card);
        }
    }
    ftp_model
}

fn fetch_unified_discover_catalog_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    health: ServerHealthMap,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let rt_bg = rt.clone();
    rt.spawn(async move {
        let api_key = storage
            .get_settings()
            .ok()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
        if api_key.trim().is_empty() {
            return;
        }
        let (movies_res, shows_res, anime_res) = tokio::join!(
            tmdb::fetch_tmdb_trending(&api_key, tmdb::TmdbSearchType::Movies),
            tmdb::fetch_tmdb_trending(&api_key, tmdb::TmdbSearchType::Series),
            tmdb::fetch_tmdb_trending(&api_key, tmdb::TmdbSearchType::Anime),
        );
        let movies = movies_res.unwrap_or_default();
        let shows = shows_res.unwrap_or_default();
        let anime = anime_res.unwrap_or_default();
        if movies.is_empty() && shows.is_empty() && anime.is_empty() {
            return;
        }

        // Cache missing w342 posters in parallel-safe batches
        if let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
        {
            let posters_dir = storage.posters_dir();
            let mut to_cache: Vec<String> = Vec::new();
            for r in movies.iter().chain(shows.iter()).chain(anime.iter()) {
                if let Some(ref p) = r.poster_path {
                    if cached_tmdb_local_path(&posters_dir, "w342", Some(p)).is_none() {
                        to_cache.push(p.clone());
                    }
                }
            }
            to_cache.sort();
            to_cache.dedup();
            for p in to_cache.into_iter().take(60) {
                let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", &p).await;
            }
        }

        let lock = DISCOVER_CACHE.get_or_init(|| Mutex::new(DiscoverCatalogCache::default()));
        {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.movies = movies;
            g.shows = shows;
            g.anime = anime;
        }
        refresh_ui_models_async(ui_weak, storage, health, rt_bg);
    });
}

fn filter_card_model_by_query(model: ModelRc<MediaCardData>, q: &str) -> ModelRc<MediaCardData> {
    let mut out = Vec::new();
    for i in 0..model.row_count() {
        if let Some(c) = model.row_data(i) {
            if c.title.to_lowercase().contains(q)
                || c.subtitle.to_lowercase().contains(q)
                || c.server_name.to_lowercase().contains(q)
            {
                out.push(c);
            }
        }
    }
    ModelRc::new(VecModel::from(out))
}

fn update_search_results_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    query: String,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = SEARCH_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    let q_raw = query.trim().to_string();
    let search_type_idx = ui_weak
        .upgrade()
        .map(|ui| ui.global::<AppState>().get_search_tmdb_type())
        .unwrap_or(0);

    if q_raw.is_empty() {
        if let Some(ui) = ui_weak.upgrade() {
            ui.global::<AppState>()
                .set_search_results(ModelRc::new(VecModel::from(Vec::<MediaCardData>::new())));
        }
        return;
    }

    let search_type = match search_type_idx {
        1 => tmdb::TmdbSearchType::Movies,
        2 => tmdb::TmdbSearchType::Series,
        3 => tmdb::TmdbSearchType::Anime,
        _ => tmdb::TmdbSearchType::All,
    };
    let is_anime = search_type_idx == 3;

    rt.spawn(async move {
        tokio::time::sleep(Duration::from_millis(180)).await;
        if SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let api_key = storage
            .get_settings()
            .ok()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
        if api_key.trim().is_empty() {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.global::<AppState>()
                        .set_status_banner("Configure a TMDB API key in Settings → Accounts & API to use Internet Search".into());
                }
            });
            return;
        }

        let page = tmdb::search_tmdb_paginated(&api_key, &q_raw, search_type, 1)
            .await
            .ok();
        if SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let tmdb_results = page.map(|p| p.results).unwrap_or_default();
        let posters_dir = storage.posters_dir();

        if !tmdb_results.is_empty() {
            if let Ok(client) = reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
            {
                for r in tmdb_results.iter().take(24) {
                    if SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        break;
                    }
                    if let Some(ref p) = r.poster_path {
                        if cached_tmdb_local_path(&posters_dir, "w342", Some(p)).is_none() {
                            let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await;
                        }
                    }
                }
            }
        }

        if SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let watched_keys: HashSet<String> = storage
            .list_torrent_progress()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.watched)
            .map(|p| p.key)
            .collect();

        let _ = slint::invoke_from_event_loop(move || {
            if SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let cards: Vec<MediaCardData> = tmdb_results
                    .iter()
                    .map(|r| tmdb_search_result_to_card(r, &posters_dir, &watched_keys, is_anime))
                    .collect();
                ui.global::<AppState>()
                    .set_search_results(ModelRc::new(VecModel::from(cards)));
            }
        });
    });
}

fn build_filtered_stream_picker_items(
    streams: &[crate::stremio::ParsedStream],
    filter: &str,
    plugin_filter: &str,
    sort: &str,
) -> Vec<StreamPickerData> {
    let mut indexed: Vec<(usize, &crate::stremio::ParsedStream)> = streams
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            if plugin_filter != "All Plugins" && !plugin_filter.is_empty() {
                let pname = s.addon_name.as_deref().unwrap_or("Addon");
                if pname != plugin_filter {
                    return false;
                }
            }
            match filter {
                "4K" => s.quality_tier() == "4K",
                "1080p" => s.quality_tier() == "1080p",
                "720p" => s.quality_tier() == "720p",
                "Direct" => s.is_direct_http(),
                "P2P" => s.is_p2p(),
                _ => true,
            }
        })
        .collect();

    indexed.sort_by(|(_, a), (_, b)| {
        b.is_supported().cmp(&a.is_supported()).then_with(|| match sort {
            "Seeders" => b
                .seeders()
                .cmp(&a.seeders())
                .then_with(|| b.quality_score().cmp(&a.quality_score())),
            "Size" => b
                .size_bytes_estimate()
                .cmp(&a.size_bytes_estimate())
                .then_with(|| b.seeders().cmp(&a.seeders())),
            "Plugin" => a
                .addon_name
                .as_deref()
                .unwrap_or("Addon")
                .to_ascii_lowercase()
                .cmp(&b.addon_name.as_deref().unwrap_or("Addon").to_ascii_lowercase())
                .then_with(|| b.quality_score().cmp(&a.quality_score()))
                .then_with(|| b.seeders().cmp(&a.seeders())),
            _ => b
                .quality_score()
                .cmp(&a.quality_score())
                .then_with(|| b.is_direct_http().cmp(&a.is_direct_http()))
                .then_with(|| b.seeders().cmp(&a.seeders())),
        })
    });

    indexed
        .into_iter()
        .map(|(orig_idx, s)| {
            let supported = s.is_supported();
            let seeders_count = s.seeders();
            let unsupported_reason = if supported {
                String::new()
            } else {
                match &s.source {
                    crate::stremio::StreamSource::Unsupported { reason } => reason.clone(),
                    _ => "Unsupported source".to_string(),
                }
            };

            StreamPickerData {
                stream_index: orig_idx as i32,
                addon_id: s.addon_id.clone().unwrap_or_default().into(),
                addon_name: s
                    .addon_name
                    .clone()
                    .unwrap_or_else(|| "Addon".to_string())
                    .into(),
                title: s.display_title().into(),
                quality: s.quality_badge().into(),
                size: s.size_text().into(),
                seeders: if seeders_count > 0 {
                    format!("{seeders_count}")
                } else {
                    String::new()
                }
                .into(),
                source_badge: s.source_badge().into(),
                is_p2p: s.is_p2p(),
                supported,
                unsupported_reason: unsupported_reason.into(),
            }
        })
        .collect()
}

fn cached_tmdb_local_path(
    posters_dir: &Path,
    size: &str,
    tmdb_path: Option<&str>,
) -> Option<String> {
    let raw = tmdb_path?.trim();
    if raw.is_empty() {
        return None;
    }
    let clean_name: String = raw
        .trim_start_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean_name.is_empty() {
        return None;
    }
    let dest = posters_dir.join(format!("tmdb_{size}_{clean_name}"));
    if dest.exists() {
        Some(dest.to_string_lossy().to_string())
    } else {
        None
    }
}

fn record_last_used_source(ui: &AppWindow, storage: &Storage, label: &str, tab: i32) {
    ui.global::<AppState>().set_last_used_source(label.into());
    if let Ok(mut settings) = storage.get_settings() {
        if settings.last_used_source_label != label || settings.last_used_source_tab != tab {
            settings.last_used_source_label = label.to_string();
            settings.last_used_source_tab = tab;
            let _ = storage.save_settings(&settings);
        }
    }
}

fn find_matching_ftp_streams(
    storage: &Storage,
    dl_mgr: &DownloadManager,
    tmdb_id: u64,
    item_key: Option<&str>,
    title_fallback: &str,
    season: i32,
    episode: i32,
) -> Vec<FtpStreamOption> {
    let all_items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);
    let norm_target = title_fallback.trim().to_lowercase();
    let want_ep = season > 0 && episode > 0;

    let mut matches: Vec<FtpStreamOption> = Vec::new();
    for m in all_items {
        if want_ep {
            if m.kind != MediaKind::Episode
                || m.season != Some(season as u16)
                || m.episode != Some(episode as u16)
            {
                continue;
            }
        } else if m.kind == MediaKind::Episode {
            continue;
        }

        let gkey = item_group_key(&m);
        let key_match = item_key.map(|k| k == gkey).unwrap_or(false);
        let tmdb_match = tmdb_id > 0
            && m.tmdb_key
                .as_deref()
                .and_then(|k| tmdb_map.get(k))
                .map(|t| t.tmdb_id == tmdb_id)
                .unwrap_or(false);
        let title_match = !norm_target.is_empty()
            && (m.title.trim().to_lowercase() == norm_target
                || m.tmdb_key
                    .as_deref()
                    .and_then(|k| tmdb_map.get(k))
                    .map(|t| t.title.trim().to_lowercase() == norm_target)
                    .unwrap_or(false));

        if !(key_match || tmdb_match || title_match) {
            continue;
        }

        let quality = m
            .quality
            .clone()
            .unwrap_or_else(|| m.extension.to_uppercase());
        let size_text = if m.size_bytes > 0 {
            format_bytes(m.size_bytes)
        } else {
            String::new()
        };
        let (dl_state, dl_prog) = media_download_state(dl_mgr, &m.id);
        let mut parts = vec![m.server_name.clone()];
        if !quality.is_empty() {
            parts.push(quality.clone());
        }
        if !size_text.is_empty() {
            parts.push(size_text.clone());
        }
        matches.push(FtpStreamOption {
            media_id: m.id.into(),
            server_name: m.server_name.into(),
            quality: quality.into(),
            size_text: size_text.into(),
            file_name: m.file_name.into(),
            label: parts.join(" · ").into(),
            download_state: dl_state,
            download_progress: dl_prog,
        });
    }
    matches
}

fn is_date_unreleased(date_opt: Option<&str>) -> bool {
    let Some(raw) = date_opt.map(|s| s.trim()).filter(|s| s.len() >= 10) else {
        return false;
    };
    let Ok(parsed) = chrono::NaiveDate::parse_from_str(&raw[..10], "%Y-%m-%d") else {
        return false;
    };
    parsed > chrono::Local::now().date_naive()
}

fn recompute_torrent_show_watched(
    storage: &Storage,
    tmdb_id: u64,
    total_aired_hint: Option<usize>,
) -> bool {
    let lib_key = format!("tv:{tmdb_id}");
    let prefix = format!("tv:{tmdb_id}:");
    let all_prog = storage.list_torrent_progress().unwrap_or_default();
    let watched_eps: HashSet<String> = all_prog
        .iter()
        .filter(|p| p.watched && p.key.starts_with(&prefix))
        .filter(|p| {
            // Exclude Season 0 specials from completion requirement
            p.key
                .strip_prefix(&prefix)
                .and_then(|rest| rest.split(':').next())
                .and_then(|s| s.parse::<u32>().ok())
                .map(|s| s > 0)
                .unwrap_or(false)
        })
        .map(|p| p.key.clone())
        .collect();

    let total_from_snapshot = storage
        .get_torrent_library_entry(&lib_key)
        .ok()
        .flatten()
        .map(|e| {
            e.seasons
                .iter()
                .filter(|s| s.season_number > 0)
                .map(|s| {
                    s.episodes
                        .iter()
                        .filter(|ep| !is_date_unreleased(ep.air_date.as_deref()))
                        .count()
                })
                .sum::<usize>()
        })
        .unwrap_or(0);

    let total_expected = if total_from_snapshot > 0 {
        total_from_snapshot
    } else {
        total_aired_hint.unwrap_or(0)
    };

    if total_expected == 0 {
        return storage
            .get_torrent_progress(&lib_key)
            .ok()
            .flatten()
            .map(|p| p.watched)
            .unwrap_or(false);
    }

    let is_all_watched = watched_eps.len() >= total_expected;
    let _ = storage.upsert_torrent_progress(&crate::models::TorrentProgress {
        key: lib_key,
        position_secs: 0.0,
        duration_secs: 0.0,
        watched: is_all_watched,
        updated_ts: now_unix_ts(),
    });
    is_all_watched
}

fn build_torrent_library_cards(storage: &Storage) -> Vec<MediaCardData> {
    let library = storage.list_torrent_library().unwrap_or_default();
    let all_prog = storage.list_torrent_progress().unwrap_or_default();
    let watched_keys: HashSet<String> = all_prog
        .into_iter()
        .filter(|p| p.watched)
        .map(|p| p.key)
        .collect();
    let posters_dir = storage.posters_dir();
    library
        .into_iter()
        .map(|e| {
            let local = cached_tmdb_local_path(&posters_dir, "w342", e.poster_path.as_deref());
            let (poster, has_poster) = load_image(local.as_deref());
            let year = e.release_year.clone().unwrap_or_default();
            let rating_str = e.rating.filter(|r| *r > 0.0).map(|r| format!("{r:.1}")).unwrap_or_default();
            let subtitle = match (year.is_empty(), rating_str.is_empty()) {
                (false, false) => format!("{year} · ★ {rating_str}"),
                (false, true) => year,
                (true, false) => format!("★ {rating_str}"),
                (true, true) => if e.media_type == "movie" { "Movie".into() } else { "Series".into() },
            };
            let is_watched = if watched_keys.contains(&e.key) {
                true
            } else if e.media_type == "tv" && !e.seasons.is_empty() {
                let mut total_non_special = 0usize;
                let mut watched_non_special = 0usize;
                for s in e.seasons.iter().filter(|s| s.season_number > 0) {
                    for ep in &s.episodes {
                        total_non_special += 1;
                        let ek = format!("tv:{}:{}:{}", e.tmdb_id, ep.season_number, ep.episode_number);
                        if watched_keys.contains(&ek) {
                            watched_non_special += 1;
                        }
                    }
                }
                total_non_special > 0 && watched_non_special >= total_non_special
            } else {
                false
            };
            MediaCardData {
                id: format!("torrent:{}", e.key).into(),
                title: e.title.into(),
                subtitle: subtitle.into(),
                kind: if e.media_type == "movie" { "Movie" } else { "Show" }.into(),
                category_badge: if e.media_type == "movie" { "Movie" } else { "Series" }.into(),
                quality: "".into(),
                server_name: "Torrent".into(),
                rating: rating_str.into(),
                poster,
                has_poster,
                is_watched,
                version_count: 0,
            }
        })
        .collect()
}

fn cache_torrent_library_posters_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
) {
    rt.spawn(async move {
        let library = storage.list_torrent_library().unwrap_or_default();
        let posters_dir = storage.posters_dir();
        let missing: Vec<String> = library
            .iter()
            .filter_map(|e| e.poster_path.as_deref())
            .filter(|p| cached_tmdb_local_path(&posters_dir, "w342", Some(p)).is_none())
            .map(|p| p.to_string())
            .collect();
        if missing.is_empty() {
            return;
        }
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
        else {
            return;
        };
        let mut downloaded_any = false;
        for p in missing {
            if tmdb::cache_tmdb_image(&client, &posters_dir, "w342", &p)
                .await
                .is_some()
            {
                downloaded_any = true;
            }
        }
        if downloaded_any {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let cards = build_torrent_library_cards(&storage);
                    ui.global::<AppState>()
                        .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                    refresh_library_views(&ui, &storage);
                }
            });
        }
    });
}

fn sort_library_cards(cards: &mut [MediaCardData], sort_mode: &str) {
    match sort_mode {
        "FTP First" => cards.sort_by(|a, b| {
            let a_tor = a.id.starts_with("torrent:");
            let b_tor = b.id.starts_with("torrent:");
            a_tor
                .cmp(&b_tor)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        }),
        "Torrent First" => cards.sort_by(|a, b| {
            let a_tor = a.id.starts_with("torrent:");
            let b_tor = b.id.starts_with("torrent:");
            b_tor
                .cmp(&a_tor)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        }),
        _ => cards.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
    }
}

fn matches_library_category(card: &MediaCardData, category: &str) -> bool {
    let badge = card.category_badge.to_uppercase();
    let kind = card.kind.to_uppercase();
    match category {
        "Movies" => kind == "MOVIE" || badge == "MOVIE",
        "TV Shows" => (kind == "SHOW" || badge == "SERIES") && badge != "ANIME",
        "Anime" => badge == "ANIME",
        _ => true,
    }
}

fn refresh_library_views(ui: &AppWindow, storage: &Storage) {
    let state = ui.global::<AppState>();
    let sort_mode = state.get_library_sort().to_string();
    let category = state.get_library_category().to_string();
    let status_filter = state.get_library_status_filter().to_string();
    let active_tab = state.get_active_tab();
    let lib_query = if active_tab == 9 {
        state.get_search_query().trim().to_lowercase()
    } else {
        String::new()
    };
    let settings = storage.get_settings().unwrap_or_default();
    let watched_set = storage.list_watched().unwrap_or_default();

    // 1. Unified Saved Library: FTP watchlist items + Torrent library items
    let mut ftp_cards: Vec<MediaCardData> = Vec::new();
    let watch_model = state.get_watchlist_items();
    for i in 0..watch_model.row_count() {
        if let Some(c) = watch_model.row_data(i) {
            ftp_cards.push(c);
        }
    }
    let torrent_cards = build_torrent_library_cards(storage);

    let target_status = match status_filter.as_str() {
        "Plan to Watch" => Some("plan"),
        "Completed" => Some("completed"),
        "On Hold" => Some("on_hold"),
        "Dropped" => Some("dropped"),
        _ => None,
    };

    let combined: Vec<MediaCardData> = ftp_cards
        .iter()
        .chain(torrent_cards.iter())
        .filter(|c| matches_library_category(c, &category))
        .filter(|c| {
            if let Some(want) = target_status {
                let id_str = c.id.to_string();
                let st = settings
                    .library_statuses
                    .get(&id_str)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if want == "completed" {
                    st == "completed" || c.is_watched
                } else {
                    st == want
                }
            } else {
                true
            }
        })
        .filter(|c| {
            lib_query.is_empty()
                || c.title.to_lowercase().contains(&lib_query)
                || c.subtitle.to_lowercase().contains(&lib_query)
                || c.server_name.to_lowercase().contains(&lib_query)
        })
        .cloned()
        .collect();
    let mut combined = deduplicate_unified_cards(combined);
    sort_library_cards(&mut combined, &sort_mode);
    state.set_library_combined_items(ModelRc::new(VecModel::from(combined)));

    // 2. Currently Watching section ("cw:{key}" stored in watched table)
    let cw_keys: Vec<String> = watched_set
        .iter()
        .filter_map(|k| k.strip_prefix("cw:").map(|s| s.to_string()))
        .collect();

    let mut cw_cards: Vec<MediaCardData> = Vec::new();
    if !cw_keys.is_empty() {
        let mut by_id: HashMap<String, MediaCardData> = HashMap::new();
        for c in &ftp_cards {
            by_id.insert(c.id.to_string(), c.clone());
        }
        for c in &torrent_cards {
            by_id.insert(c.id.to_string(), c.clone());
        }
        for model in [
            state.get_movies_list(),
            state.get_shows_list(),
            state.get_anime_list(),
            state.get_others_list(),
        ] {
            for i in 0..model.row_count() {
                if let Some(c) = model.row_data(i) {
                    by_id.entry(c.id.to_string()).or_insert(c);
                }
            }
        }
        for key in cw_keys {
            if let Some(card) = by_id.get(&key) {
                if matches_library_category(card, &category)
                    && (lib_query.is_empty()
                        || card.title.to_lowercase().contains(&lib_query)
                        || card.subtitle.to_lowercase().contains(&lib_query))
                {
                    cw_cards.push(card.clone());
                }
            }
        }
        cw_cards = deduplicate_unified_cards(cw_cards);
        sort_library_cards(&mut cw_cards, &sort_mode);
    }
    state.set_currently_watching_items(ModelRc::new(VecModel::from(cw_cards)));
}

/// Merge identical titles that appear in both FTP and Torrent/TMDB lists into one card
/// with a dual-source `FTP + Torrent` badge, keeping the richer poster & watched flag.
fn deduplicate_unified_cards(cards: Vec<MediaCardData>) -> Vec<MediaCardData> {
    let mut out: Vec<MediaCardData> = Vec::with_capacity(cards.len());
    let mut key_to_idx: HashMap<(String, bool), usize> = HashMap::new();
    for card in cards {
        let norm_title: String = card
            .title
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let is_series = matches!(
            card.kind.as_str(),
            "Show" | "torrent_series" | "tv" | "Series"
        );
        let dedup_key = (norm_title, is_series);
        if let Some(&existing_idx) = key_to_idx.get(&dedup_key) {
            let existing = &mut out[existing_idx];
            let existing_is_torrent = existing.id.starts_with("torrent:");
            let card_is_torrent = card.id.starts_with("torrent:");
            if existing_is_torrent != card_is_torrent {
                existing.server_name = "FTP + Torrent".into();
                existing.version_count = (existing.version_count + card.version_count).max(2);
            }
            if !existing.has_poster && card.has_poster {
                existing.poster = card.poster;
                existing.has_poster = true;
            }
            if existing.rating.is_empty() && !card.rating.is_empty() {
                existing.rating = card.rating;
            }
            if card.is_watched {
                existing.is_watched = true;
            }
        } else {
            key_to_idx.insert(dedup_key, out.len());
            out.push(card);
        }
    }
    out
}

static ADDON_STATUSES: std::sync::OnceLock<Mutex<HashMap<String, (String, String)>>> =
    std::sync::OnceLock::new();

fn set_addon_status(addon_id: &str, status: &str, text: &str) {
    let map = ADDON_STATUSES.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(addon_id.to_string(), (status.to_string(), text.to_string()));
}

fn build_addon_items(storage: &Storage) -> Vec<AddonItemData> {
    let statuses = ADDON_STATUSES
        .get()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default();
    let addons = storage.list_torrent_addons().unwrap_or_default();
    addons
        .into_iter()
        .map(|a| {
            let manifest = crate::stremio::Manifest::parse(&a.manifest_json).unwrap_or_default();
            let (status, status_text) = if !a.enabled {
                ("disabled".to_string(), "Disabled".to_string())
            } else if let Some((st, txt)) = statuses.get(&a.id) {
                (st.clone(), txt.clone())
            } else {
                ("unknown".to_string(), String::new())
            };
            AddonItemData {
                id: a.id.into(),
                name: manifest.name.into(),
                description: manifest.description.unwrap_or_default().into(),
                version: manifest.version.into(),
                url: a.manifest_url.into(),
                enabled: a.enabled,
                installed: chrono::DateTime::from_timestamp(a.installed_ts, 0)
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_default()
                    .into(),
                status: status.into(),
                status_text: status_text.into(),
            }
        })
        .collect()
}

fn spawn_test_single_addon(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    id_str: String,
    rt: Arc<tokio::runtime::Runtime>,
) {
    rt.spawn(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
        else {
            return;
        };
        let (status, detail_txt, banner) = match crate::torrent_addons::test_addon(
            std::sync::Arc::new(storage.clone()),
            &id_str,
            &client,
        )
        .await
        {
            Ok(res) if res.valid => {
                if let Some(m) = res.manifest {
                    (
                        "online".to_string(),
                        format!("Online · v{}", m.version),
                        format!("✓ {} v{} is online and ready", m.name, m.version),
                    )
                } else {
                    (
                        "online".to_string(),
                        "Online".to_string(),
                        "✓ Plugin is online".to_string(),
                    )
                }
            }
            Ok(res) => {
                let err = res.error.unwrap_or_else(|| "Invalid manifest".to_string());
                (
                    "offline".to_string(),
                    err.clone(),
                    format!("✗ Plugin error: {err}"),
                )
            }
            Err(e) => (
                "offline".to_string(),
                format!("Unreachable: {e}"),
                format!("✗ Plugin unreachable: {e}"),
            ),
        };
        set_addon_status(&id_str, &status, &detail_txt);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<AppState>()
                    .set_addon_list(ModelRc::new(VecModel::from(build_addon_items(&storage))));
                ui.global::<AppState>().set_status_banner(banner.into());
            }
        });
    });
}

#[cfg(target_os = "windows")]
fn send_windows_desktop_notification(title: &str, body: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "''")
    };
    let t = esc(title);
    let b = esc(body);
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
         $xml = New-Object Windows.Data.Xml.Dom.XmlDocument; \
         $xml.LoadXml('<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{t}</text><text id=\"2\">{b}</text></binding></visual></toast>'); \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('VeloFTP').Show($toast)"
    );
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(not(target_os = "windows"))]
fn send_windows_desktop_notification(_title: &str, _body: &str) {}

fn spawn_currently_watching_release_checker(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
) {
    rt.spawn(async move {
        // Initial delay so startup stays snappy, then check every 30 minutes
        tokio::time::sleep(Duration::from_secs(6)).await;
        loop {
            let api_key = storage
                .get_settings()
                .ok()
                .map(|s| s.tmdb_api_key)
                .unwrap_or_default();
            if !api_key.trim().is_empty() {
                let watched_set = storage.list_watched().unwrap_or_default();
                let mut cw_tv_ids: Vec<u64> = Vec::new();
                for k in &watched_set {
                    if let Some(rest) = k.strip_prefix("cw:torrent:tv:") {
                        if let Ok(id) = rest.parse::<u64>() {
                            cw_tv_ids.push(id);
                        }
                    } else if let Some(ftp_key) = k.strip_prefix("cw:") {
                        if let Ok(Some(meta)) = storage.get_tmdb(ftp_key) {
                            if meta.media_type == "tv" && meta.tmdb_id > 0 {
                                cw_tv_ids.push(meta.tmdb_id);
                            }
                        }
                    }
                }
                cw_tv_ids.sort();
                cw_tv_ids.dedup();

                let today = chrono::Local::now().date_naive();
                let posters_dir = storage.posters_dir();
                let img_client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .unwrap_or_default();
                let mut sent_banner = false;
                let mut upcoming: Vec<(i64, u64, String, String, String, String, String, Option<String>)> =
                    Vec::new();
                for tmdb_id in cw_tv_ids {
                    let Ok(det) = tmdb::get_series_details(&api_key, tmdb_id).await else {
                        continue;
                    };

                    // Collect upcoming airing schedule item if next_episode_to_air is known
                    if let Some(ref next_ep) = det.next_episode_to_air {
                        if let Some(next_air_str) =
                            next_ep.air_date.as_deref().filter(|s| s.len() >= 10)
                        {
                            if let Ok(next_date) =
                                chrono::NaiveDate::parse_from_str(&next_air_str[..10], "%Y-%m-%d")
                            {
                                let days_until = (next_date - today).num_days();
                                if (0..=60).contains(&days_until) {
                                    let countdown = match days_until {
                                        0 => "Airs Today".to_string(),
                                        1 => "Tomorrow".to_string(),
                                        d => format!("In {d}d"),
                                    };
                                    let ep_lbl = if next_ep.name.is_empty() {
                                        format!(
                                            "S{}E{}",
                                            next_ep.season_number, next_ep.episode_number
                                        )
                                    } else {
                                        format!(
                                            "S{}E{} · {}",
                                            next_ep.season_number,
                                            next_ep.episode_number,
                                            next_ep.name
                                        )
                                    };
                                    let tmdb_poster = det.poster_path.clone().or_else(|| {
                                        storage
                                            .get_torrent_library_entry(&format!("tv:{tmdb_id}"))
                                            .ok()
                                            .flatten()
                                            .and_then(|e| e.poster_path)
                                    });
                                    let poster_local = match tmdb_poster.as_deref() {
                                        Some(p) => {
                                            if let Some(cached) =
                                                cached_tmdb_local_path(&posters_dir, "w342", Some(p))
                                            {
                                                Some(cached)
                                            } else {
                                                tmdb::cache_tmdb_image(
                                                    &img_client,
                                                    &posters_dir,
                                                    "w342",
                                                    p,
                                                )
                                                .await
                                            }
                                        }
                                        None => None,
                                    };
                                    let weekday = next_date.format("%a").to_string();
                                    upcoming.push((
                                        days_until,
                                        tmdb_id,
                                        det.name.clone(),
                                        ep_lbl,
                                        next_air_str[..10].to_string(),
                                        weekday,
                                        countdown,
                                        poster_local,
                                    ));
                                }
                            }
                        }
                    }

                    let Some(ep) = det.last_episode_to_air else {
                        continue;
                    };
                    if ep.season_number == 0 || ep.episode_number == 0 {
                        continue;
                    }
                    let Some(air_str) = ep.air_date.as_deref().filter(|s| s.len() >= 10) else {
                        continue;
                    };
                    let Ok(air_date) = chrono::NaiveDate::parse_from_str(&air_str[..10], "%Y-%m-%d")
                    else {
                        continue;
                    };
                    let days_ago = (today - air_date).num_days();
                    if !(0..=14).contains(&days_ago) {
                        continue;
                    }

                    let prog_key = format!("tv:{tmdb_id}:{}:{}", ep.season_number, ep.episode_number);
                    let already_watched = storage
                        .get_torrent_progress(&prog_key)
                        .ok()
                        .flatten()
                        .map(|p| p.watched)
                        .unwrap_or(false);
                    let notif_key = format!(
                        "cw-notified:tv:{tmdb_id}:S{}E{}",
                        ep.season_number, ep.episode_number
                    );
                    if already_watched || watched_set.contains(&notif_key) {
                        continue;
                    }

                    let _ = storage.set_watched(&notif_key, true);
                    let show_title = det.name.clone();
                    let ep_sub = if ep.name.is_empty() {
                        format!("S{}E{} aired {}", ep.season_number, ep.episode_number, air_str)
                    } else {
                        format!("S{}E{} · {}", ep.season_number, ep.episode_number, ep.name)
                    };
                    let action_key = format!(
                        "torrent-cw:tv:{tmdb_id}:{}:{}",
                        ep.season_number, ep.episode_number
                    );

                    send_windows_desktop_notification(
                        &format!("New Episode: {show_title}"),
                        &ep_sub,
                    );

                    if !sent_banner {
                        sent_banner = true;
                        let ui_w = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                let st = ui.global::<AppState>();
                                st.set_release_notif_title(show_title.into());
                                st.set_release_notif_subtitle(ep_sub.into());
                                st.set_release_notif_action_key(action_key.into());
                                st.set_release_notif_open(true);
                            }
                        });
                    }
                }

                // Update Upcoming Airing Schedule strip in Library
                upcoming.sort_by_key(|u| u.0);
                let ui_w_air = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w_air.upgrade() {
                        let air_models: Vec<AiringItemData> = upcoming
                            .into_iter()
                            .map(|(days_until, tmdb_id, title, ep_lbl, air_date, weekday, countdown, poster_path)| {
                                let (poster, has_poster) = load_image(poster_path.as_deref());
                                AiringItemData {
                                    tmdb_id: tmdb_id as i32,
                                    title: title.into(),
                                    episode_label: ep_lbl.into(),
                                    air_date: air_date.into(),
                                    weekday: weekday.into(),
                                    countdown: countdown.into(),
                                    is_imminent: days_until <= 1,
                                    has_poster,
                                    poster,
                                }
                            })
                            .collect();
                        ui.global::<AppState>()
                            .set_airing_schedule_items(ModelRc::new(VecModel::from(air_models)));
                    }
                });
            }
            tokio::time::sleep(Duration::from_secs(1800)).await;
        }
    });
}

fn backfill_trakt_library_metadata_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
) {
    rt.spawn(async move {
        let api_key = storage
            .get_settings()
            .ok()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
        if api_key.trim().is_empty() {
            return;
        }
        let entries: Vec<crate::models::TorrentLibraryEntry> = storage
            .list_torrent_library()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.poster_path.is_none() && e.tmdb_id > 0)
            .take(40)
            .collect();
        if entries.is_empty() {
            return;
        }
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
        else {
            return;
        };
        let posters_dir = storage.posters_dir();
        let mut updated_any = false;
        for mut entry in entries {
            if entry.media_type == "movie" {
                if let Ok(det) = tmdb::get_movie_details(&api_key, entry.tmdb_id).await {
                    entry.poster_path = det.poster_path.clone();
                    entry.backdrop_path = det.backdrop_path.clone();
                    if entry.overview.is_empty() {
                        entry.overview = det.overview;
                    }
                    if entry.rating.is_none() {
                        entry.rating = det.vote_average;
                    }
                    if entry.imdb_id.is_none() {
                        entry.imdb_id = det.imdb_id;
                    }
                    if entry.release_year.is_none() {
                        entry.release_year = det
                            .release_date
                            .as_deref()
                            .and_then(|d| d.get(0..4))
                            .map(|y| y.to_string());
                    }
                    entry.refreshed_ts = now_unix_ts();
                    let _ = storage.upsert_torrent_library_entry(&entry);
                    if let Some(ref p) = entry.poster_path {
                        let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await;
                    }
                    updated_any = true;
                }
            } else if let Ok(det) = tmdb::get_series_details(&api_key, entry.tmdb_id).await {
                entry.poster_path = det.poster_path.clone();
                entry.backdrop_path = det.backdrop_path.clone();
                if entry.overview.is_empty() {
                    entry.overview = det.overview;
                }
                if entry.rating.is_none() {
                    entry.rating = det.vote_average;
                }
                if entry.imdb_id.is_none() {
                    entry.imdb_id = det.imdb_id;
                }
                if entry.release_year.is_none() {
                    entry.release_year = det
                        .first_air_date
                        .as_deref()
                        .and_then(|d| d.get(0..4))
                        .map(|y| y.to_string());
                }
                entry.refreshed_ts = now_unix_ts();
                let _ = storage.upsert_torrent_library_entry(&entry);
                let _ = recompute_torrent_show_watched(
                    &storage,
                    entry.tmdb_id,
                    Some(det.number_of_episodes as usize),
                );
                if let Some(ref p) = entry.poster_path {
                    let _ = tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await;
                }
                updated_any = true;
            }
        }
        if updated_any {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let cards = build_torrent_library_cards(&storage);
                    ui.global::<AppState>()
                        .set_torrent_library_items(ModelRc::new(VecModel::from(cards)));
                    refresh_library_views(&ui, &storage);
                }
            });
        }
    });
}

struct TorrentEpisodeBlueprint {
    season: i32,
    episode: i32,
    name: String,
    overview: String,
    air_date: String,
    progress: f32,
    watched: bool,
    is_unreleased: bool,
    still_local: Option<String>,
}

impl TorrentEpisodeBlueprint {
    fn into_slint(self) -> TorrentEpisodeData {
        let (still, has_still) = load_image(self.still_local.as_deref());
        TorrentEpisodeData {
            season: self.season,
            episode: self.episode,
            name: self.name.into(),
            overview: self.overview.into(),
            air_date: self.air_date.into(),
            progress: self.progress,
            watched: self.watched,
            is_unreleased: self.is_unreleased,
            has_still,
            still,
        }
    }
}

async fn fetch_season_episodes_from_tmdb(
    client: &reqwest::Client,
    tmdb_key: &str,
    storage: &Storage,
    tmdb_id: u64,
    season_num: i32,
) -> Vec<TorrentEpisodeBlueprint> {
    let url = format!(
        "https://api.themoviedb.org/3/tv/{}/season/{}",
        tmdb_id, season_num
    );
    let Ok(resp) = tmdb::send_tmdb_get(client, &url, tmdb_key).await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    #[derive(serde::Deserialize)]
    struct SeasonResp {
        #[serde(default)]
        episodes: Vec<EpisodeResp>,
    }
    #[derive(serde::Deserialize)]
    struct EpisodeResp {
        #[serde(default)]
        name: String,
        #[serde(default)]
        overview: String,
        #[serde(default)]
        season_number: u32,
        #[serde(default)]
        episode_number: u32,
        #[serde(default)]
        air_date: Option<String>,
        #[serde(default)]
        still_path: Option<String>,
    }
    let Ok(season) = resp.json::<SeasonResp>().await else {
        return Vec::new();
    };
    let posters_dir = storage.posters_dir();
    let mut results = Vec::with_capacity(season.episodes.len());
    for (idx, ep) in season.episodes.into_iter().enumerate() {
        let pkey = format!("tv:{}:{}:{}", tmdb_id, ep.season_number, ep.episode_number);
        let (progress, watched) = storage
            .get_torrent_progress(&pkey)
            .ok()
            .flatten()
            .map(|p| {
                let frac = if p.duration_secs > 1.0 {
                    (p.position_secs / p.duration_secs).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                (frac, p.watched)
            })
            .unwrap_or((0.0, false));
        let is_unreleased = is_date_unreleased(ep.air_date.as_deref());
        let still_local = if let Some(sp) = ep.still_path.as_deref() {
            let local = if let Some(cached) = cached_tmdb_local_path(&posters_dir, "w300", Some(sp))
            {
                Some(cached)
            } else if idx < 12 {
                tmdb::cache_tmdb_image(client, &posters_dir, "w300", sp).await
            } else {
                None
            };
            if let Some(ref lp) = local {
                let ep_alias = posters_dir.join(format!(
                    "ep_still_{}_s{}_e{}.jpg",
                    tmdb_id, ep.season_number, ep.episode_number
                ));
                if !ep_alias.exists() {
                    let _ = std::fs::copy(lp, &ep_alias);
                }
            }
            local
        } else {
            None
        };
        results.push(TorrentEpisodeBlueprint {
            season: ep.season_number as i32,
            episode: ep.episode_number as i32,
            name: ep.name,
            overview: ep.overview,
            air_date: ep.air_date.unwrap_or_default(),
            progress,
            watched: if is_unreleased { false } else { watched },
            is_unreleased,
            still_local,
        });
    }
    results
}

fn fetch_torrent_detail_extras_async(
    ui_weak: Weak<AppWindow>,
    tmdb_key: String,
    posters_dir: std::path::PathBuf,
    tmdb_id: u64,
    is_series: bool,
    my_epoch: u64,
    rt: Arc<tokio::runtime::Runtime>,
) {
    rt.spawn(async move {
        let (trailer_url, recs) = if is_series {
            match tmdb::get_series_details(&tmdb_key, tmdb_id).await {
                Ok(d) => (d.trailer_url, d.recommendations),
                Err(_) => return,
            }
        } else {
            match tmdb::get_movie_details(&tmdb_key, tmdb_id).await {
                Ok(d) => (d.trailer_url, d.recommendations),
                Err(_) => return,
            }
        };
        if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let mut rec_with_posters: Vec<(tmdb::TmdbRecommendation, Option<String>)> =
            Vec::with_capacity(recs.len());
        for rec in recs {
            let local = match rec.poster_path.as_deref() {
                Some(p) => tmdb::cache_tmdb_image(&client, &posters_dir, "w342", p).await,
                None => None,
            };
            rec_with_posters.push((rec, local));
        }
        if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if TORRENT_DETAIL_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let mut detail = ui.global::<AppState>().get_torrent_detail();
                if detail.tmdb_id != tmdb_id as i32 {
                    return;
                }
                if let Some(url) = trailer_url {
                    detail.trailer_url = url.into();
                }
                let rec_cards: Vec<MediaCardData> = rec_with_posters
                    .into_iter()
                    .map(|(r, local)| {
                        let (poster, has_poster) = load_image(local.as_deref());
                        MediaCardData {
                            id: format!("torrent:{}:{}", r.media_type, r.tmdb_id).into(),
                            kind: if r.media_type == "tv" { "torrent_series" } else { "torrent_movie" }.into(),
                            category_badge: if r.media_type == "tv" { "SERIES" } else { "MOVIE" }.into(),
                            title: r.title.into(),
                            subtitle: r.year.into(),
                            quality: "TMDB".into(),
                            rating: r.rating.into(),
                            server_name: "TMDB".into(),
                            has_poster,
                            poster,
                            is_watched: false,
                            version_count: 1,
                        }
                    })
                    .collect();
                detail.recommendations = ModelRc::new(VecModel::from(rec_cards));
                ui.global::<AppState>().set_torrent_detail(detail);
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn launch_torrent_stream(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    storage: &Storage,
    bp: &BuiltinPlayer,
    rt: &Arc<tokio::runtime::Runtime>,
    sessions: &crate::proxy::TorrentSessions,
    engine: &Arc<crate::torrent_engine::TorrentEngine>,
    active_hash: &Arc<Mutex<Option<String>>>,
    proxy_port: u16,
    builtin_available: bool,
    stream: crate::stremio::ParsedStream,
    external_player: bool,
) {
    ui.global::<AppState>().set_stream_picker_open(false);

    // Stop any previous torrent if switching to a different info_hash
    let new_hash = match &stream.source {
        crate::stremio::StreamSource::Magnet { info_hash, .. }
        | crate::stremio::StreamSource::TorrentV1 { info_hash, .. }
        | crate::stremio::StreamSource::TorrentV2 { info_hash, .. } => {
            Some(info_hash.to_ascii_lowercase())
        }
        _ => None,
    };
    {
        let mut guard = active_hash.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.take() {
            if new_hash.as_deref() != Some(prev.as_str()) {
                let eng = engine.clone();
                rt.spawn(async move {
                    eng.stop_torrent(&prev).await;
                });
            }
        }
        *guard = new_hash.clone();
    }

    let token = crate::proxy::create_playback_token(
        sessions,
        stream.source.clone(),
        stream.behavior_hints.clone(),
    );
    let media_url = format!("http://127.0.0.1:{}/torrent-playback/{}", proxy_port, token);

    let key = ui.global::<AppState>().get_stream_picker_key().to_string();
    let imdb_id = ui
        .global::<AppState>()
        .get_stream_picker_imdb_id()
        .to_string();
    let detail_title = ui.global::<AppState>().get_torrent_detail().title.to_string();
    let picker_title = ui.global::<AppState>().get_stream_picker_title().to_string();
    let title = if !picker_title.trim().is_empty() {
        picker_title
    } else if !detail_title.trim().is_empty() {
        detail_title
    } else {
        stream.display_title()
    };

    // Derive canonical progress key: "movie:{tmdb_id}" or "tv:{tmdb_id}:{season}:{episode}"
    let progress_key = if let Some((_, Some(s), Some(e))) = crate::stremio::parse_media_id(&imdb_id)
    {
        format!("{key}:{s}:{e}")
    } else {
        key.clone()
    };

    let subtitle_label = format!(
        "{} · {}",
        stream.addon_name.as_deref().unwrap_or("Torrent"),
        stream.quality_badge()
    );

    if external_player || !builtin_available {
        let settings = storage.get_settings().unwrap_or_default();
        let target_exe = player::find_supported_windows_default(&settings.custom_players)
            .map(|a| a.path)
            .or_else(|| player::detect_player(&settings.player_path).map(|p| p.path.to_string_lossy().to_string()));

        if let Some(exe) = target_exe {
            bp.stop();
            set_active_torrent_progress_key(None);
            match player::launch_with_path(&exe, &media_url, &title) {
                Ok(name) => {
                    ui.global::<AppState>()
                        .set_status_banner(format!("Streaming in {name}: {title}").into());
                }
                Err(e) => {
                    ui.global::<AppState>()
                        .set_status_banner(format!("External player error: {e}").into());
                }
            }
        } else {
            ui.global::<AppState>().set_status_banner(
                "No external video player (VLC/mpv) found. Configure one in Settings.".into(),
            );
        }
        return;
    }

    start_torrent_builtin_playback(
        ui,
        ui_weak,
        storage,
        bp,
        rt,
        engine,
        active_hash,
        new_hash,
        proxy_port,
        media_url,
        title,
        subtitle_label,
        stream.quality_badge(),
        progress_key,
        stream.is_p2p(),
    );
}

#[allow(clippy::too_many_arguments)]
fn start_torrent_builtin_playback(
    ui: &AppWindow,
    ui_weak: &Weak<AppWindow>,
    storage: &Storage,
    bp: &BuiltinPlayer,
    rt: &Arc<tokio::runtime::Runtime>,
    engine: &Arc<crate::torrent_engine::TorrentEngine>,
    active_hash: &Arc<Mutex<Option<String>>>,
    info_hash: Option<String>,
    proxy_port: u16,
    stream_url: String,
    display_title: String,
    subtitle_label: String,
    tech_badge: String,
    progress_key: String,
    is_p2p: bool,
) {
    let mut tdetail = ui.global::<AppState>().get_torrent_detail();
    tdetail.open = false;
    ui.global::<AppState>().set_torrent_detail(tdetail.clone());

    let resume_pos = storage
        .get_torrent_progress(&progress_key)
        .ok()
        .flatten()
        .filter(|p| !p.watched && p.position_secs > 5.0)
        .map(|p| p.position_secs)
        .unwrap_or(0.0);

    // Populate in-player Season Episodes selector & Prev/Next buttons for torrent series/anime
    let mut current_ep_media_id = String::new();
    let mut season_eps: Vec<EpisodeItemData> = Vec::new();
    let mut has_prev_ep = false;
    let mut has_next_ep = false;
    let mut cur_ep_idx: i32 = 0;

    let parts: Vec<&str> = progress_key.split(':').collect();
    let mut need_async_season_fetch: Option<(u64, String, i32, i32)> = None;
    if parts.len() == 4 && parts[0] == "tv" {
        let tid_u64 = parts[1].parse::<u64>().unwrap_or(0);
        let cur_s = parts[2].parse::<i32>().unwrap_or(-1);
        let cur_e = parts[3].parse::<i32>().unwrap_or(-1);
        let sp_imdb_raw = ui.global::<AppState>().get_stream_picker_imdb_id().to_string();
        let sp_imdb_base = sp_imdb_raw.split(':').next().unwrap_or("").to_string();
        let resolved_imdb = if !tdetail.imdb_id.is_empty() && tdetail.tmdb_id == tid_u64 as i32 {
            tdetail.imdb_id.to_string()
        } else if !sp_imdb_base.is_empty() {
            sp_imdb_base
        } else {
            storage
                .get_torrent_library_entry(&format!("tv:{tid_u64}"))
                .ok()
                .flatten()
                .and_then(|e| e.imdb_id)
                .unwrap_or_default()
        };

        current_ep_media_id = format!("torrent-ep:{tid_u64}:{resolved_imdb}:{cur_s}:{cur_e}");

        // 1. Fast path: TorrentDetailModal already has this show's season loaded
        if tdetail.is_series && tdetail.tmdb_id == tid_u64 as i32 && tdetail.episodes.row_count() > 0
        {
            let mut cur_idx: Option<usize> = None;
            for i in 0..tdetail.episodes.row_count() {
                if let Some(ep) = tdetail.episodes.row_data(i) {
                    let mid = format!(
                        "torrent-ep:{tid_u64}:{resolved_imdb}:{}:{}",
                        ep.season, ep.episode
                    );
                    if ep.season == cur_s && ep.episode == cur_e {
                        cur_idx = Some(season_eps.len());
                    }
                    let ep_label = if ep.name.trim().is_empty() {
                        format!("S{:02}E{:02}", ep.season, ep.episode)
                    } else {
                        format!("S{:02}E{:02} · {}", ep.season, ep.episode, ep.name)
                    };
                    season_eps.push(EpisodeItemData {
                        media_id: mid.into(),
                        season: ep.season,
                        episode: ep.episode,
                        label: ep_label.into(),
                        file_name: ep.air_date,
                        server_name: "Torrent".into(),
                        download_state: 0,
                        download_progress: 0.0,
                        watched: ep.watched,
                    });
                }
            }
            if let Some(idx) = cur_idx {
                cur_ep_idx = idx as i32;
                has_prev_ep = idx > 0;
                has_next_ep = idx + 1 < season_eps.len();
            }
        } else if tid_u64 > 0 && cur_s >= 0 {
            // 2. Fallback: load season episodes from saved Library snapshot (e.g. launched from Continue Watching)
            if let Ok(Some(entry)) = storage.get_torrent_library_entry(&format!("tv:{tid_u64}")) {
                if let Some(season_snap) = entry
                    .seasons
                    .iter()
                    .find(|s| s.season_number as i32 == cur_s)
                {
                    let mut cur_idx: Option<usize> = None;
                    for ep in &season_snap.episodes {
                        let mid = format!(
                            "torrent-ep:{tid_u64}:{resolved_imdb}:{}:{}",
                            ep.season_number, ep.episode_number
                        );
                        if ep.season_number as i32 == cur_s && ep.episode_number as i32 == cur_e {
                            cur_idx = Some(season_eps.len());
                        }
                        let ep_label = if ep.name.trim().is_empty() {
                            format!("S{:02}E{:02}", ep.season_number, ep.episode_number)
                        } else {
                            format!("S{:02}E{:02} · {}", ep.season_number, ep.episode_number, ep.name)
                        };
                        let pkey = format!("tv:{tid_u64}:{}:{}", ep.season_number, ep.episode_number);
                        let ep_watched = storage
                            .get_torrent_progress(&pkey)
                            .ok()
                            .flatten()
                            .map(|p| p.watched)
                            .unwrap_or(false);
                        season_eps.push(EpisodeItemData {
                            media_id: mid.into(),
                            season: ep.season_number as i32,
                            episode: ep.episode_number as i32,
                            label: ep_label.into(),
                            file_name: ep.air_date.clone().unwrap_or_default().into(),
                            server_name: "Torrent".into(),
                            download_state: 0,
                            download_progress: 0.0,
                            watched: ep_watched,
                        });
                    }
                    if let Some(idx) = cur_idx {
                        cur_ep_idx = idx as i32;
                        has_prev_ep = idx > 0;
                        has_next_ep = idx + 1 < season_eps.len();
                    }
                }
            }
            // 3. Final fallback: fetch season episodes from TMDB in the background so Episodes drawer populates live
            if season_eps.is_empty() {
                need_async_season_fetch = Some((tid_u64, resolved_imdb, cur_s, cur_e));
            }
        }
    }

    if let Some((tid_u64, resolved_imdb, cur_s, cur_e)) = need_async_season_fetch {
        let tmdb_key = storage
            .get_settings()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
        if !tmdb_key.trim().is_empty() {
            let ui_w_ep = ui_weak.clone();
            let st_ep = storage.clone();
            rt.spawn(async move {
                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(12))
                    .build()
                else {
                    return;
                };
                let eps = fetch_season_episodes_from_tmdb(&client, &tmdb_key, &st_ep, tid_u64, cur_s)
                    .await;
                if eps.is_empty() {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w_ep.upgrade() {
                        let mut p = ui.global::<AppState>().get_player();
                        if !p.open {
                            return;
                        }
                        let mut cur_idx: Option<usize> = None;
                        let mut built: Vec<EpisodeItemData> = Vec::with_capacity(eps.len());
                        for ep in eps {
                            let mid = format!(
                                "torrent-ep:{tid_u64}:{resolved_imdb}:{}:{}",
                                ep.season, ep.episode
                            );
                            if ep.season == cur_s && ep.episode == cur_e {
                                cur_idx = Some(built.len());
                            }
                            let ep_label = if ep.name.trim().is_empty() {
                                format!("S{:02}E{:02}", ep.season, ep.episode)
                            } else {
                                format!("S{:02}E{:02} · {}", ep.season, ep.episode, ep.name)
                            };
                            built.push(EpisodeItemData {
                                media_id: mid.into(),
                                season: ep.season,
                                episode: ep.episode,
                                label: ep_label.into(),
                                file_name: ep.air_date.into(),
                                server_name: "Torrent".into(),
                                download_state: 0,
                                download_progress: 0.0,
                                watched: ep.watched,
                            });
                        }
                        if let Some(idx) = cur_idx {
                            p.current_episode_index = idx as i32;
                            p.has_prev_episode = idx > 0;
                            p.has_next_episode = idx + 1 < built.len();
                        }
                        p.season_episodes = ModelRc::new(VecModel::from(built));
                        ui.global::<AppState>().set_player(p);
                    }
                });
            });
        }
    }

    // Record in Continue Watching history (Home shelf) for non-magnet TMDB titles
    if progress_key.starts_with("movie:") || progress_key.starts_with("tv:") {
        let cw_sub = if parts.len() == 4 {
            format!(
                "Torrent · S{:02}E{:02}",
                parts[2].parse::<u32>().unwrap_or(1),
                parts[3].parse::<u32>().unwrap_or(1)
            )
        } else {
            "Torrent".to_string()
        };
        let _ = storage.record_watch(&WatchHistoryEntry {
            media_id: format!("torrent-cw:{progress_key}"),
            title: display_title.clone(),
            subtitle: cw_sub,
            position_secs: resume_pos,
            duration_secs: 0.0,
            watched_ts: now_unix_ts(),
        });
        refresh_history(ui, storage);

        // Ensure the exact episode still is cached for Continue Watching (even for episodes > 12 like S1E151)
        if parts.len() == 4 && parts[0] == "tv" {
            let tid_s = parts[1].to_string();
            let s_s = parts[2].to_string();
            let e_s = parts[3].to_string();
            let ep_alias = storage
                .posters_dir()
                .join(format!("ep_still_{tid_s}_s{s_s}_e{e_s}.jpg"));
            if !ep_alias.exists() {
                let tmdb_key = storage
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
                if !tmdb_key.trim().is_empty() {
                    let st_bg = storage.clone();
                    let ui_w_still = ui_weak.clone();
                    rt.spawn(async move {
                        let Ok(client) = reqwest::Client::builder()
                            .timeout(Duration::from_secs(10))
                            .build()
                        else {
                            return;
                        };
                        let url = format!(
                            "https://api.themoviedb.org/3/tv/{tid_s}/season/{s_s}/episode/{e_s}"
                        );
                        let Ok(resp) = tmdb::send_tmdb_get(&client, &url, &tmdb_key).await else {
                            return;
                        };
                        if !resp.status().is_success() {
                            return;
                        }
                        #[derive(serde::Deserialize)]
                        struct EpStillResp {
                            #[serde(default)]
                            still_path: Option<String>,
                        }
                        let Ok(ep_resp) = resp.json::<EpStillResp>().await else {
                            return;
                        };
                        if let Some(sp) = ep_resp.still_path.as_deref() {
                            let posters_dir = st_bg.posters_dir();
                            if let Some(local) =
                                tmdb::cache_tmdb_image(&client, &posters_dir, "w300", sp).await
                            {
                                let _ = std::fs::copy(&local, &ep_alias);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_w_still.upgrade() {
                                        refresh_history(&ui, &st_bg);
                                    }
                                });
                            }
                        }
                    });
                }
            }
        }
    }

    // Start Trakt scrobble for Torrent movie or episode
    if progress_key.starts_with("movie:") || progress_key.starts_with("tv:") {
        let imdb_opt = (!tdetail.imdb_id.is_empty()).then(|| tdetail.imdb_id.to_string());
        let target_opt = if parts.len() == 4 && parts[0] == "tv" {
            parts[1].parse::<u64>().ok().map(|tid| trakt::TraktMediaTarget::Episode {
                show_tmdb_id: Some(tid),
                show_imdb_id: imdb_opt,
                show_title: tdetail.title.to_string(),
                show_year: None,
                season: parts[2].parse::<u32>().unwrap_or(1),
                episode: parts[3].parse::<u32>().unwrap_or(1),
            })
        } else if parts.len() == 2 && parts[0] == "movie" {
            parts[1].parse::<u64>().ok().map(|tid| trakt::TraktMediaTarget::Movie {
                tmdb_id: Some(tid),
                imdb_id: imdb_opt,
                title: display_title.clone(),
                year: None,
            })
        } else {
            None
        };
        if let Some(target) = target_opt {
            start_trakt_scrobble(storage.clone(), target, 0.0);
        }
    }

    set_active_torrent_progress_key(Some(progress_key));

    let mut pstate = ui.global::<AppState>().get_player();
    pstate.open = true;
    pstate.media_id = current_ep_media_id.into();
    pstate.title = display_title.clone().into();
    pstate.subtitle = subtitle_label.clone().into();
    pstate.tech_badge = tech_badge.into();
    pstate.frame = Image::default();
    pstate.paused = false;
    pstate.locked = false;
    pstate.hud_visible = true;
    pstate.active_drawer = 0;
    pstate.position_secs = resume_pos as f32;
    pstate.duration_secs = 0.0;
    pstate.elapsed_text = format_duration(resume_pos).into();
    pstate.remaining_text = "-00:00".into();
    pstate.total_text = "00:00".into();
    pstate.speed = 1.0;
    pstate.speed_label = "1.00x".into();
    pstate.stereo_mode = 0;
    pstate.stereo_label = "2D".into();
    pstate.selected_audio_idx = 0;
    UP_NEXT_CANCELLED.store(false, Ordering::Relaxed);
    pstate.subtitle_text = SharedString::default();
    pstate.sub_delay_text = "+0.0s".into();
    pstate.ab_label = "Off".into();
    pstate.up_next_visible = false;
    pstate.hover_time_text = SharedString::default();
    pstate.hover_chapter_text = SharedString::default();
    pstate.has_prev_episode = has_prev_ep;
    pstate.has_next_episode = has_next_ep;
    pstate.current_episode_index = cur_ep_idx;
    pstate.local_path = SharedString::default();
    pstate.season_episodes = ModelRc::new(VecModel::from(season_eps));
    pstate.has_chapters = false;
    pstate.chapter_ratios = ModelRc::new(VecModel::from(Vec::<f32>::new()));
    pstate.online_sub_status = SharedString::default();
    pstate.online_sub_results = ModelRc::new(VecModel::from(Vec::<TrackOptionData>::new()));
    pstate.status_text = if is_p2p {
        "Connecting to peers & buffering torrent...".into()
    } else if resume_pos > 5.0 {
        format!("Resuming at {}...", format_duration(resume_pos)).into()
    } else {
        "Buffering stream...".into()
    };
    ui.global::<AppState>().set_player(pstate);

    let cbs = make_playback_callbacks(
        ui_weak.clone(),
        storage.clone(),
        bp.clone(),
        None,
        proxy_port,
    );
    bp.open(stream_url, display_title, None, resume_pos, 0, cbs);

    // Spawn live torrent peer/speed/buffer telemetry poller for the player HUD
    if is_p2p {
        if let Some(hash) = info_hash {
            let ui_w = ui_weak.clone();
            let eng = engine.clone();
            let act_hash = active_hash.clone();
            let base_sub = subtitle_label;
            rt.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let still_active = act_hash
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_deref()
                        == Some(hash.as_str());
                    if !still_active {
                        break;
                    }
                    if let Some(stats) = eng.get_stats(&hash).await {
                        let mb_s = stats.download_mbps / 8.0;
                        let live_sub = format!(
                            "{}  ·  {} peers  ·  {:.1} MB/s  ·  {:.0}%",
                            base_sub, stats.peers_live, mb_s, stats.progress_pct
                        );
                        let live_buf = format!(
                            "Buffering torrent  ·  {} peers  ·  {:.1} MB/s ({:.0}%)",
                            stats.peers_live, mb_s, stats.progress_pct
                        );
                        let ui_c = ui_w.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_c.upgrade() {
                                let mut p = ui.global::<AppState>().get_player();
                                if !p.open {
                                    return;
                                }
                                p.subtitle = live_sub.into();
                                if p.duration_secs <= 0.0 {
                                    p.status_text = live_buf.into();
                                }
                                ui.global::<AppState>().set_player(p);
                            }
                        });
                    }
                }
            });
        }
    }
}

fn fetch_torrent_trending_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = TORRENT_TRENDING_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;

    // Read TMDB key and type filter on UI thread before spawning
    let (mut tmdb_key, search_type_int) = if let Some(ui) = ui_weak.upgrade() {
        (
            ui.global::<AppState>().get_tmdb_api_key().to_string(),
            ui.global::<AppState>().get_torrent_search_type(),
        )
    } else {
        return;
    };
    if tmdb_key.trim().is_empty() {
        tmdb_key = storage
            .get_settings()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
    }
    if tmdb_key.trim().is_empty() {
        if let Some(ui) = ui_weak.upgrade() {
            ui.global::<AppState>().set_torrent_search_status(
                "Add a TMDB API key in Settings to browse & search torrents.".into(),
            );
        }
        return;
    }

    let search_type = match search_type_int {
        1 => tmdb::TmdbSearchType::Movies,
        2 => tmdb::TmdbSearchType::Series,
        3 => tmdb::TmdbSearchType::Anime,
        _ => tmdb::TmdbSearchType::All,
    };

    rt.spawn(async move {
        let Ok(results) = tmdb::fetch_tmdb_trending(&tmdb_key, search_type).await else {
            return;
        };
        if TORRENT_TRENDING_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let posters_dir = storage.posters_dir();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .ok();

        let mut prepared = Vec::with_capacity(results.len());
        for hit in results.into_iter().take(24) {
            let local_poster = if let (Some(c), Some(p)) = (&client, &hit.poster_path) {
                tmdb::cache_tmdb_image(c, &posters_dir, "w342", p).await
            } else {
                None
            };
            let year = hit
                .release_date
                .or(hit.first_air_date)
                .and_then(|d| d.get(..4).map(|y| y.to_string()))
                .unwrap_or_default();
            let rating = hit
                .vote_average
                .filter(|r| *r > 0.0)
                .map(|r| format!("{r:.1}"))
                .unwrap_or_default();
            let subtitle = match (year.is_empty(), rating.is_empty()) {
                (false, false) => format!("{year} · ★ {rating}"),
                (false, true) => year,
                (true, false) => format!("★ {rating}"),
                (true, true) => String::new(),
            };
            prepared.push((
                format!("torrent:{}:{}", hit.media_type, hit.tmdb_id),
                hit.title,
                subtitle,
                hit.media_type,
                rating,
                local_poster,
            ));
        }

        if TORRENT_TRENDING_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let _ = slint::invoke_from_event_loop(move || {
            if TORRENT_TRENDING_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let cards: Vec<MediaCardData> = prepared
                    .into_iter()
                    .map(|(id, title, subtitle, media_type, rating, poster_path)| {
                        let (poster, has_poster) = load_image(poster_path.as_deref());
                        MediaCardData {
                            id: id.into(),
                            title: title.into(),
                            subtitle: subtitle.into(),
                            kind: if media_type == "movie" { "Movie" } else { "Show" }.into(),
                            category_badge: if search_type == tmdb::TmdbSearchType::Anime {
                                "Anime"
                            } else if media_type == "movie" {
                                "Movie"
                            } else {
                                "Series"
                            }
                            .into(),
                            quality: "".into(),
                            server_name: "Trending".into(),
                            rating: rating.into(),
                            poster,
                            has_poster,
                            is_watched: false,
                            version_count: 0,
                        }
                    })
                    .collect();
                ui.global::<AppState>()
                    .set_torrent_trending_items(ModelRc::new(VecModel::from(cards)));
                ui.global::<AppState>().set_torrent_search_status("".into());
            }
        });
    });
}

fn update_torrent_search_results_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    query: String,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = TORRENT_SEARCH_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    let q = query.trim().to_string();

    // Read UI state on the UI thread BEFORE spawning onto Tokio!
    let (mut tmdb_key, search_type_int) = if let Some(ui) = ui_weak.upgrade() {
        if q.is_empty() {
            ui.global::<AppState>().set_torrent_search_loading(false);
            ui.global::<AppState>().set_torrent_search_status("".into());
            ui.global::<AppState>()
                .set_torrent_search_results(ModelRc::new(VecModel::from(Vec::<MediaCardData>::new())));
            return;
        }
        (
            ui.global::<AppState>().get_tmdb_api_key().to_string(),
            ui.global::<AppState>().get_torrent_search_type(),
        )
    } else {
        return;
    };

    if tmdb_key.trim().is_empty() {
        tmdb_key = storage
            .get_settings()
            .map(|s| s.tmdb_api_key)
            .unwrap_or_default();
    }

    if tmdb_key.trim().is_empty() {
        if let Some(ui) = ui_weak.upgrade() {
            ui.global::<AppState>().set_torrent_search_loading(false);
            ui.global::<AppState>().set_torrent_search_status(
                "TMDB API key required — add yours in Settings to search movies & series.".into(),
            );
        }
        return;
    }

    if let Some(ui) = ui_weak.upgrade() {
        ui.global::<AppState>().set_torrent_search_loading(true);
        ui.global::<AppState>().set_torrent_search_status("Searching TMDB...".into());
    }

    let search_type = match search_type_int {
        1 => tmdb::TmdbSearchType::Movies,
        2 => tmdb::TmdbSearchType::Series,
        3 => tmdb::TmdbSearchType::Anime,
        _ => tmdb::TmdbSearchType::All,
    };

    rt.spawn(async move {
        tokio::time::sleep(Duration::from_millis(220)).await;
        if TORRENT_SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let page = match tmdb::search_tmdb_paginated(&tmdb_key, &q, search_type, 1).await {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("Search failed: {e}");
                let _ = slint::invoke_from_event_loop(move || {
                    if TORRENT_SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.global::<AppState>().set_torrent_search_loading(false);
                        ui.global::<AppState>().set_torrent_search_status(msg.into());
                    }
                });
                return;
            }
        };

        if TORRENT_SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let posters_dir = storage.posters_dir();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .ok();

        let mut card_data = Vec::with_capacity(page.results.len());
        for hit in page.results.into_iter().take(36) {
            let local_poster = if let (Some(c), Some(p)) = (&client, &hit.poster_path) {
                tmdb::cache_tmdb_image(c, &posters_dir, "w342", p).await
            } else {
                None
            };
            let year = hit
                .release_date
                .or(hit.first_air_date)
                .and_then(|d| d.get(..4).map(|y| y.to_string()))
                .unwrap_or_default();
            let rating = hit
                .vote_average
                .filter(|r| *r > 0.0)
                .map(|r| format!("{r:.1}"))
                .unwrap_or_default();
            let subtitle = match (year.is_empty(), rating.is_empty()) {
                (false, false) => format!("{year} · ★ {rating}"),
                (false, true) => year,
                (true, false) => format!("★ {rating}"),
                (true, true) => String::new(),
            };
            let media_id = format!("torrent:{}:{}", hit.media_type, hit.tmdb_id);
            card_data.push((
                media_id,
                hit.title,
                subtitle,
                hit.media_type,
                rating,
                local_poster,
            ));
        }

        if TORRENT_SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }

        let _ = slint::invoke_from_event_loop(move || {
            if TORRENT_SEARCH_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let count = card_data.len();
                let cards: Vec<MediaCardData> = card_data
                    .into_iter()
                    .map(|(id, title, subtitle, media_type, rating, poster_path)| {
                        let (poster, has_poster) = load_image(poster_path.as_deref());
                        MediaCardData {
                            id: id.into(),
                            title: title.into(),
                            subtitle: subtitle.into(),
                            kind: if media_type == "movie" { "Movie" } else { "Show" }.into(),
                            category_badge: if search_type == tmdb::TmdbSearchType::Anime {
                                "Anime"
                            } else if media_type == "movie" {
                                "Movie"
                            } else {
                                "Series"
                            }
                            .into(),
                            quality: "".into(),
                            server_name: "TMDB".into(),
                            rating: rating.into(),
                            poster,
                            has_poster,
                            is_watched: false,
                            version_count: 0,
                        }
                    })
                    .collect();

                ui.global::<AppState>().set_torrent_search_loading(false);
                ui.global::<AppState>().set_torrent_search_status(
                    if count == 0 {
                        "No titles matched your search.".into()
                    } else {
                        format!("{count} results").into()
                    },
                );
                ui.global::<AppState>()
                    .set_torrent_search_results(ModelRc::new(VecModel::from(cards)));
            }
        });
    });
}

#[allow(dead_code)]
fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[allow(dead_code)]
fn build_hero_data(
    sorted_items: &[MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
) -> HeroData {
    let featured = sorted_items
        .iter()
        .find(|i| {
            tmdb_map
                .get(&item_group_key(i))
                .and_then(|m| m.backdrop_local_path.as_ref())
                .is_some()
        })
        .or_else(|| sorted_items.first());

    let Some(item) = featured else {
        return HeroData::default();
    };

    let meta = tmdb_map.get(&item_group_key(item));
    let cat = item.effective_category(meta);
    let (backdrop, has_backdrop) = load_image(meta.and_then(|m| {
        m.backdrop_local_path
            .as_deref()
            .or(m.poster_local_path.as_deref())
    }));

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
        parts.push(format!("{r:.1} ★"));
    }
    parts.push(item.server_name.clone());

    let is_show = item.kind == MediaKind::Episode;
    let id = if is_show {
        item_group_key(item)
    } else {
        item.id.clone()
    };

    HeroData {
        visible: true,
        id: id.into(),
        kind: if is_show { "Show" } else { "Movie" }.into(),
        category_badge: category_badge_for(cat).into(),
        title: title.into(),
        meta_line: parts.join("  ·  ").into(),
        overview: meta.map(|m| m.overview.clone()).unwrap_or_default().into(),
        primary_media_id: item.id.clone().into(),
        backdrop,
        has_backdrop,
    }
}

fn refresh_history(ui: &AppWindow, storage: &Storage) {
    let watched_set = storage.list_watched().unwrap_or_default();
    let hist: Vec<HistoryItemData> = storage
        .list_history()
        .unwrap_or_default()
        .into_iter()
        .filter(|h| {
            // Drop completed items (>= 90% watched) or manually marked watched
            if h.duration_secs > 60.0 && h.position_secs / h.duration_secs >= 0.90 {
                return false;
            }
            if let Some(tkey) = h.media_id.strip_prefix("torrent-cw:") {
                if storage
                    .get_torrent_progress(tkey)
                    .ok()
                    .flatten()
                    .map(|p| p.watched)
                    .unwrap_or(false)
                {
                    return false;
                }
            } else if watched_set.contains(&format!("ep:{}", h.media_id)) {
                return false;
            }
            true
        })
        .take(8)
        .map(|h| {
            let progress = if h.duration_secs > 1.0 {
                (h.position_secs / h.duration_secs) as f32
            } else {
                0.0
            };
            let sub = if h.position_secs > 5.0 {
                format!("{} · {}", h.subtitle, format_duration(h.position_secs))
            } else {
                h.subtitle
            };
            let thumb_path = resolve_history_thumbnail(storage, &h.media_id);
            let (thumbnail, has_thumbnail) = load_image(thumb_path.as_deref());
            HistoryItemData {
                media_id: h.media_id.into(),
                title: h.title.into(),
                subtitle: sub.into(),
                progress,
                has_thumbnail,
                thumbnail,
            }
        })
        .collect();
    ui.global::<AppState>()
        .set_history_list(ModelRc::new(VecModel::from(hist)));
}

fn resolve_history_thumbnail(storage: &Storage, media_id: &str) -> Option<String> {
    let posters_dir = storage.posters_dir();

    if let Some(tkey) = media_id.strip_prefix("torrent-cw:") {
        let parts: Vec<&str> = tkey.split(':').collect();
        if parts.len() == 4 && parts[0] == "tv" {
            let tid = parts[1];
            let s = parts[2];
            let e = parts[3];
            let ep_still = posters_dir.join(format!("ep_still_{tid}_s{s}_e{e}.jpg"));
            if ep_still.exists() {
                return Some(ep_still.to_string_lossy().to_string());
            }
            let lib_key = format!("tv:{tid}");
            if let Ok(Some(entry)) = storage.get_torrent_library_entry(&lib_key) {
                if let Some(p) = cached_tmdb_local_path(&posters_dir, "w780", entry.backdrop_path.as_deref()) {
                    return Some(p);
                }
                if let Some(p) = cached_tmdb_local_path(&posters_dir, "w342", entry.poster_path.as_deref()) {
                    return Some(p);
                }
            }
            if let Ok(tid_num) = tid.parse::<u64>() {
                if let Ok(all_tmdb) = storage.list_tmdb() {
                    if let Some(meta) = all_tmdb.into_iter().find(|m| m.tmdb_id == tid_num) {
                        if let Some(p) = meta.backdrop_local_path.filter(|p| std::path::Path::new(p).exists()) {
                            return Some(p);
                        }
                        if let Some(p) = meta.poster_local_path.filter(|p| std::path::Path::new(p).exists()) {
                            return Some(p);
                        }
                    }
                }
            }
        } else if parts.len() == 2 && parts[0] == "movie" {
            let tid = parts[1];
            let lib_key = format!("movie:{tid}");
            if let Ok(Some(entry)) = storage.get_torrent_library_entry(&lib_key) {
                if let Some(p) = cached_tmdb_local_path(&posters_dir, "w780", entry.backdrop_path.as_deref()) {
                    return Some(p);
                }
                if let Some(p) = cached_tmdb_local_path(&posters_dir, "w342", entry.poster_path.as_deref()) {
                    return Some(p);
                }
            }
            if let Ok(tid_num) = tid.parse::<u64>() {
                if let Ok(all_tmdb) = storage.list_tmdb() {
                    if let Some(meta) = all_tmdb.into_iter().find(|m| m.tmdb_id == tid_num) {
                        if let Some(p) = meta.backdrop_local_path.filter(|p| std::path::Path::new(p).exists()) {
                            return Some(p);
                        }
                        if let Some(p) = meta.poster_local_path.filter(|p| std::path::Path::new(p).exists()) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        return None;
    }

    // FTP / Local Folder item
    if let Ok(Some(item)) = storage.get_media(media_id) {
        if let Some(ref tk) = item.tmdb_key {
            if let Ok(Some(meta)) = storage.get_tmdb(tk) {
                if let (Some(s), Some(e)) = (item.season, item.episode) {
                    if meta.tmdb_id > 0 {
                        let ep_still =
                            posters_dir.join(format!("ep_still_{}_s{}_e{}.jpg", meta.tmdb_id, s, e));
                        if ep_still.exists() {
                            return Some(ep_still.to_string_lossy().to_string());
                        }
                    }
                }
                if let Some(p) = meta.backdrop_local_path.filter(|p| std::path::Path::new(p).exists()) {
                    return Some(p);
                }
                if let Some(p) = meta.poster_local_path.filter(|p| std::path::Path::new(p).exists()) {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct SavedFullscreenState {
    style: isize,
    rect: WinRect,
    work_rect: WinRect,
    was_maximized: bool,
}

#[cfg(target_os = "windows")]
static FULLSCREEN_SAVED_STATE: std::sync::OnceLock<Mutex<Option<SavedFullscreenState>>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
fn find_main_app_hwnd() -> isize {
    const GW_OWNER: u32 = 4;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetActiveWindow() -> isize;
        fn EnumThreadWindows(
            dw_thread_id: u32,
            lpfn: unsafe extern "system" fn(isize, isize) -> i32,
            l_param: isize,
        ) -> i32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn GetWindow(hwnd: isize, u_cmd: u32) -> isize;
    }

    unsafe extern "system" fn enum_proc(hwnd: isize, l_param: isize) -> i32 {
        unsafe {
            if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER) == 0 {
                let out = l_param as *mut isize;
                *out = hwnd;
                return 0; // stop enumeration
            }
        }
        1
    }

    unsafe {
        let active = GetActiveWindow();
        if active != 0 && GetWindow(active, GW_OWNER) == 0 {
            return active;
        }
        let mut found: isize = 0;
        let tid = GetCurrentThreadId();
        EnumThreadWindows(tid, enum_proc, &mut found as *mut isize as isize);
        found
    }
}

/// Seamless, single-frame borderless fullscreen toggle on Windows.
/// Avoids winit's `set_maximized(false)` + `set_fullscreen(true)` double-transition
/// and suppresses DWM restore/maximize animations so fullscreening feels instant and in-place.
fn apply_player_fullscreen(ui: &AppWindow, enter: bool) {
    let state = ui.global::<AppState>();
    let win = ui.window();

    #[cfg(target_os = "windows")]
    {
        const GWL_STYLE: i32 = -16;
        const WS_MAXIMIZE: isize = 0x0100_0000;
        const WS_CAPTION: isize = 0x00C0_0000;
        const WS_THICKFRAME: isize = 0x0004_0000;
        const WS_MINIMIZEBOX: isize = 0x0002_0000;
        const WS_MAXIMIZEBOX: isize = 0x0001_0000;
        const WS_SYSMENU: isize = 0x0008_0000;
        const MONITOR_DEFAULTTONEAREST: u32 = 2;
        const HWND_TOP: isize = 0;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_FRAMECHANGED: u32 = 0x0020;
        const SWP_SHOWWINDOW: u32 = 0x0040;
        const SWP_NOOWNERZORDER: u32 = 0x0200;
        const SW_MAXIMIZE: i32 = 3;
        const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 3;

        #[repr(C)]
        struct MonitorInfo {
            cb_size: u32,
            rc_monitor: WinRect,
            rc_work: WinRect,
            dw_flags: u32,
        }

        #[link(name = "user32")]
        unsafe extern "system" {
            fn GetWindowLongPtrW(hwnd: isize, n_index: i32) -> isize;
            fn SetWindowLongPtrW(hwnd: isize, n_index: i32, dw_new_long: isize) -> isize;
            fn GetWindowRect(hwnd: isize, lp_rect: *mut WinRect) -> i32;
            fn MonitorFromWindow(hwnd: isize, dw_flags: u32) -> isize;
            fn GetMonitorInfoW(h_monitor: isize, lpmi: *mut MonitorInfo) -> i32;
            fn SetWindowPos(
                hwnd: isize,
                hwnd_insert_after: isize,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                u_flags: u32,
            ) -> i32;
            fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
        }
        #[link(name = "dwmapi")]
        unsafe extern "system" {
            fn DwmSetWindowAttribute(
                hwnd: isize,
                dw_attribute: u32,
                pv_attribute: *const std::ffi::c_void,
                cb_attribute: u32,
            ) -> i32;
        }

        let hwnd = find_main_app_hwnd();
        if hwnd != 0 {
            let slot = FULLSCREEN_SAVED_STATE.get_or_init(|| Mutex::new(None));
            unsafe {
                let disable_anim: i32 = 1;
                let enable_anim: i32 = 0;
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    &disable_anim as *const i32 as *const std::ffi::c_void,
                    std::mem::size_of::<i32>() as u32,
                );

                if enter {
                    let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                    let mut rect = WinRect::default();
                    GetWindowRect(hwnd, &mut rect);
                    let was_maximized = (style & WS_MAXIMIZE) != 0 || win.is_maximized();
                    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MonitorInfo {
                        cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                        rc_monitor: WinRect::default(),
                        rc_work: WinRect::default(),
                        dw_flags: 0,
                    };
                    if GetMonitorInfoW(hmon, &mut mi) != 0 {
                        {
                            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.is_none() {
                                *guard = Some(SavedFullscreenState {
                                    style,
                                    rect,
                                    work_rect: mi.rc_work,
                                    was_maximized,
                                });
                            }
                        }
                        state.set_win_maximized(was_maximized);
                        let fs_style = style
                            & !(WS_CAPTION
                                | WS_THICKFRAME
                                | WS_MINIMIZEBOX
                                | WS_MAXIMIZEBOX
                                | WS_SYSMENU
                                | WS_MAXIMIZE);
                        SetWindowLongPtrW(hwnd, GWL_STYLE, fs_style);
                        let rc = mi.rc_monitor;
                        SetWindowPos(
                            hwnd,
                            HWND_TOP,
                            rc.left,
                            rc.top,
                            rc.right - rc.left,
                            rc.bottom - rc.top,
                            SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                        );
                        DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_TRANSITIONS_FORCEDISABLED,
                            &enable_anim as *const i32 as *const std::ffi::c_void,
                            std::mem::size_of::<i32>() as u32,
                        );
                        return;
                    }
                } else {
                    let saved = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                    if let Some(saved) = saved {
                        if saved.was_maximized {
                            SetWindowLongPtrW(hwnd, GWL_STYLE, saved.style & !WS_MAXIMIZE);
                            let wr = saved.work_rect;
                            SetWindowPos(
                                hwnd,
                                HWND_TOP,
                                wr.left,
                                wr.top,
                                wr.right - wr.left,
                                wr.bottom - wr.top,
                                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                            );
                            ShowWindow(hwnd, SW_MAXIMIZE);
                            state.set_win_maximized(true);
                        } else {
                            SetWindowLongPtrW(hwnd, GWL_STYLE, saved.style);
                            let r = saved.rect;
                            SetWindowPos(
                                hwnd,
                                HWND_TOP,
                                r.left,
                                r.top,
                                r.right - r.left,
                                r.bottom - r.top,
                                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                            );
                            state.set_win_maximized(false);
                        }
                        DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_TRANSITIONS_FORCEDISABLED,
                            &enable_anim as *const i32 as *const std::ffi::c_void,
                            std::mem::size_of::<i32>() as u32,
                        );
                        return;
                    }
                }

                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    &enable_anim as *const i32 as *const std::ffi::c_void,
                    std::mem::size_of::<i32>() as u32,
                );
            }
        }
    }

    if enter {
        if win.is_maximized() {
            state.set_win_maximized(true);
            win.set_maximized(false);
        }
        win.set_fullscreen(true);
    } else {
        win.set_fullscreen(false);
        if state.get_win_maximized() {
            win.set_maximized(true);
        }
    }
}

thread_local! {
    static TORRENT_DETAIL_ALL_EPISODES: std::cell::RefCell<Vec<TorrentEpisodeData>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn current_torrent_all_episodes(fallback: &ModelRc<TorrentEpisodeData>) -> Vec<TorrentEpisodeData> {
    TORRENT_DETAIL_ALL_EPISODES.with(|cell| {
        let v = cell.borrow();
        if !v.is_empty() {
            v.clone()
        } else {
            (0..fallback.row_count())
                .filter_map(|i| fallback.row_data(i))
                .collect()
        }
    })
}

fn set_torrent_detail_episodes(
    ui: &AppWindow,
    detail: &mut TorrentDetailData,
    all_eps: Vec<TorrentEpisodeData>,
) {
    // Compute stats & Next Episode CTA on the full unfiltered season list
    detail.episodes = ModelRc::new(VecModel::from(all_eps.clone()));
    sync_torrent_detail_episode_stats(detail);

    TORRENT_DETAIL_ALL_EPISODES.with(|cell| {
        *cell.borrow_mut() = all_eps.clone();
    });

    let st = ui.global::<AppState>();
    let q = st.get_torrent_ep_search().to_string().trim().to_lowercase();
    let hide_watched = st.get_torrent_ep_hide_watched();
    let newest_first = st.get_torrent_ep_newest_first();

    let mut filtered: Vec<TorrentEpisodeData> = all_eps
        .into_iter()
        .filter(|e| {
            if hide_watched && e.watched {
                return false;
            }
            if !q.is_empty() {
                let code = format!("s{}e{}", e.season, e.episode);
                let num = e.episode.to_string();
                let name_lc = e.name.to_lowercase();
                if !code.contains(&q) && !num.contains(&q) && !name_lc.contains(&q) {
                    return false;
                }
            }
            true
        })
        .collect();

    if newest_first {
        filtered.reverse();
    }
    detail.episodes = ModelRc::new(VecModel::from(filtered));
}

fn sync_torrent_detail_episode_stats(detail: &mut TorrentDetailData) {
    let mut watched = 0i32;
    let mut total = 0i32;
    let mut in_progress_ep: Option<(i32, i32)> = None;
    let mut first_unwatched: Option<(i32, i32)> = None;
    let eps = detail.episodes.clone();
    for i in 0..eps.row_count() {
        if let Some(e) = eps.row_data(i) {
            if !e.is_unreleased {
                total += 1;
                if e.watched {
                    watched += 1;
                } else {
                    if in_progress_ep.is_none() && e.progress > 0.02 {
                        in_progress_ep = Some((e.season, e.episode));
                    }
                    if first_unwatched.is_none() {
                        first_unwatched = Some((e.season, e.episode));
                    }
                }
            }
        }
    }
    detail.watched_episodes_count = watched;
    detail.total_episodes_count = total;
    if let Some((s, ep)) = in_progress_ep {
        detail.next_episode_season = s;
        detail.next_episode_number = ep;
        detail.next_episode_label = format!("Resume S{s}E{ep}").into();
    } else if let Some((s, ep)) = first_unwatched {
        detail.next_episode_season = s;
        detail.next_episode_number = ep;
        detail.next_episode_label = if watched > 0 {
            format!("Continue S{s}E{ep}").into()
        } else {
            format!("Play S{s}E{ep}").into()
        };
    } else {
        detail.next_episode_season = 0;
        detail.next_episode_number = 0;
        detail.next_episode_label = "".into();
    }
}

fn sync_ftp_detail_episode_stats(detail: &mut DetailData) {
    let mut watched = 0i32;
    let mut total = 0i32;
    let mut first_unwatched: Option<(i32, i32, SharedString)> = None;
    let eps = detail.episodes.clone();
    for i in 0..eps.row_count() {
        if let Some(e) = eps.row_data(i) {
            if detail.selected_season == 0 || e.season == detail.selected_season {
                total += 1;
                if e.watched {
                    watched += 1;
                } else if first_unwatched.is_none() {
                    first_unwatched = Some((e.season, e.episode, e.media_id.clone()));
                }
            }
        }
    }
    detail.watched_episodes_count = watched;
    detail.total_episodes_count = total;
    if let Some((s, ep, mid)) = first_unwatched {
        detail.next_episode_media_id = mid;
        detail.next_episode_label = if watched > 0 {
            format!("Continue S{s}E{ep}").into()
        } else {
            format!("Play S{s}E{ep}").into()
        };
    } else {
        detail.next_episode_media_id = "".into();
        detail.next_episode_label = "".into();
    }
}

#[derive(Default)]
struct AniSkipCache {
    fetched_key: String,
    segments: Vec<(String, f64, f64)>,
}

static ANISKIP_CACHE: std::sync::OnceLock<Mutex<AniSkipCache>> = std::sync::OnceLock::new();

fn parse_anime_title_and_episode(title: &str, subtitle: &str) -> Option<(String, u32)> {
    let combined = format!("{title} {subtitle}");
    let re = regex::Regex::new(r"(?i)(?:S\d+\s*E(\d+)|\bEp(?:isode)?\.?\s*(\d+)\b|\bE(\d{1,3})\b)")
        .ok()?;
    let caps = re.captures(&combined)?;
    let ep_str = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))?
        .as_str();
    let ep_num: u32 = ep_str.parse().ok()?;
    if ep_num == 0 {
        return None;
    }
    let clean_title = title
        .split('·')
        .next()
        .unwrap_or(title)
        .split(" - ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_string();
    if clean_title.len() < 2 {
        return None;
    }
    Some((clean_title, ep_num))
}

fn ensure_aniskip_fetched_async(
    seg_key: &str,
    title: &str,
    subtitle: &str,
    rt: &Arc<tokio::runtime::Runtime>,
) {
    let cache = ANISKIP_CACHE.get_or_init(|| Mutex::new(AniSkipCache::default()));
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.fetched_key == seg_key {
            return;
        }
        guard.fetched_key = seg_key.to_string();
        guard.segments.clear();
    }

    let Some((show_title, ep_num)) = parse_anime_title_and_episode(title, subtitle) else {
        return;
    };
    let key_owned = seg_key.to_string();
    rt.spawn(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .user_agent("VeloFTP/1.1")
            .build()
        else {
            return;
        };

        // 1. Resolve MAL ID via Jikan
        let jikan_url = format!(
            "https://api.jikan.moe/v4/anime?q={}&limit=1",
            urlencoding_simple(&show_title)
        );
        let Ok(resp) = client.get(&jikan_url).send().await else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        let Ok(val) = resp.json::<serde_json::Value>().await else {
            return;
        };
        let Some(mal_id) = val
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("mal_id"))
            .and_then(|id| id.as_u64())
        else {
            return;
        };

        // 2. Query AniSkip v2 for OP / ED intervals
        let aniskip_url = format!(
            "https://api.aniskip.com/v2/skip-times/{mal_id}/{ep_num}?types=op&types=ed&episodeLength=0"
        );
        let Ok(sresp) = client.get(&aniskip_url).send().await else {
            return;
        };
        if !sresp.status().is_success() {
            return;
        }
        let Ok(sval) = sresp.json::<serde_json::Value>().await else {
            return;
        };
        let Some(results) = sval.get("results").and_then(|r| r.as_array()) else {
            return;
        };

        let mut segs: Vec<(String, f64, f64)> = Vec::new();
        for item in results {
            let skip_type = item
                .get("skipType")
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let label = match skip_type {
                "op" => "Skip Intro",
                "ed" => "Skip Outro",
                _ => continue,
            };
            if let Some(iv) = item.get("interval") {
                let start = iv.get("startTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let end = iv.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if end > start + 5.0 {
                    segs.push((label.to_string(), start, end));
                }
            }
        }

        if !segs.is_empty() {
            if let Some(c) = ANISKIP_CACHE.get() {
                let mut guard = c.lock().unwrap_or_else(|e| e.into_inner());
                if guard.fetched_key == key_owned {
                    guard.segments = segs;
                }
            }
        }
    });
}

fn lookup_active_aniskip_segment(seg_key: &str, pos_secs: f64) -> Option<(String, f64)> {
    let cache = ANISKIP_CACHE.get()?;
    let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.fetched_key != seg_key {
        return None;
    }
    for (lbl, start, end) in &guard.segments {
        if pos_secs >= *start && pos_secs < (*end - 0.5) {
            return Some((lbl.clone(), *end));
        }
    }
    None
}

fn urlencoding_simple(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn detect_os_reduced_motion() -> bool {
    #[cfg(target_os = "windows")]
    {
        const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(
                ui_action: u32,
                ui_param: u32,
                pv_param: *mut i32,
                f_win_ini: u32,
            ) -> i32;
        }
        let mut animations_enabled: i32 = 1;
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                &mut animations_enabled as *mut i32,
                0,
            )
        };
        if ok != 0 {
            return animations_enabled == 0;
        }
    }
    false
}

fn trigger_motion_entrance(ui: &AppWindow, animate_view: bool, animate_list: bool) {
    if ui.global::<Theme>().get_reduced_motion() {
        let state = ui.global::<AppState>();
        state.set_view_entered(true);
        state.set_list_entered(true);
        return;
    }

    let state = ui.global::<AppState>();
    state.set_motion_snap(true);
    if animate_view {
        state.set_view_entered(false);
    }
    if animate_list {
        state.set_list_entered(false);
    }

    let ui_weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(18), move || {
        if let Some(ui) = ui_weak.upgrade() {
            let st = ui.global::<AppState>();
            st.set_motion_snap(false);
            if animate_view {
                st.set_view_entered(true);
            }
            if animate_list {
                st.set_list_entered(true);
            }
        }
    });
}

fn show_download_toast(
    ui: &AppWindow,
    epoch_counter: &Arc<AtomicI64>,
    title: &str,
    subtitle: &str,
    is_completed: bool,
) {
    let my_epoch = epoch_counter.fetch_add(1, Ordering::Relaxed) + 1;
    ui.global::<AppState>().set_download_toast(ToastState {
        open: true,
        title: title.into(),
        subtitle: subtitle.into(),
        is_completed,
    });

    let ui_weak = ui.as_weak();
    let epoch_c = epoch_counter.clone();
    Timer::single_shot(Duration::from_millis(3800), move || {
        if epoch_c.load(Ordering::Relaxed) == my_epoch {
            if let Some(ui) = ui_weak.upgrade() {
                let mut t = ui.global::<AppState>().get_download_toast();
                t.open = false;
                ui.global::<AppState>().set_download_toast(t);
            }
        }
    });
}

fn media_download_state(mgr: &DownloadManager, media_id: &str) -> (i32, f32) {
    if media_id.is_empty() {
        return (0, 0.0);
    }
    let tasks = mgr.list_tasks();
    // Prefer latest task for this media_id
    if let Some(t) = tasks.into_iter().rev().find(|t| t.item.id == media_id) {
        let progress = if t.total_bytes > 0 {
            t.downloaded_bytes as f32 / t.total_bytes as f32
        } else {
            0.0
        };
        match t.status {
            DownloadStatus::Completed => (2, 1.0),
            DownloadStatus::Queued | DownloadStatus::Downloading | DownloadStatus::Paused => {
                (1, progress)
            }
            DownloadStatus::Cancelled | DownloadStatus::Failed(_) => (0, 0.0),
        }
    } else {
        (0, 0.0)
    }
}

fn refresh_downloads(
    ui: &AppWindow,
    mgr: &DownloadManager,
    completed_toasts: &Arc<Mutex<HashSet<String>>>,
    epoch_counter: &Arc<AtomicI64>,
) {
    let tasks = mgr.list_tasks();
    let total_tasks = tasks.len() as i32;
    let mut newly_completed: Option<String> = None;

    let state = ui.global::<AppState>();
    let active_filter = state.get_dl_filter().to_string();

    let mut active_count: i32 = 0;
    let mut paused_count: i32 = 0;
    let mut completed_count: i32 = 0;
    let mut completed_bytes: u64 = 0;

    let mut list: Vec<DownloadItemData> = Vec::with_capacity(tasks.len());
    for t in tasks {
        let progress = if t.total_bytes > 0 {
            t.downloaded_bytes as f32 / t.total_bytes as f32
        } else {
            0.0
        };
        let size_text = if t.total_bytes > 0 && t.status != DownloadStatus::Completed {
            format!(
                "{} / {}",
                format_bytes(t.downloaded_bytes),
                format_bytes(t.total_bytes)
            )
        } else {
            format_bytes(t.downloaded_bytes.max(t.total_bytes))
        };

        let (speed_text, eta_text) =
            if t.status == DownloadStatus::Downloading && t.speed_bps > 0 {
                let speed = format!("{}/s", format_bytes(t.speed_bps));
                let eta = if t.total_bytes > t.downloaded_bytes {
                    let rem_secs = (t.total_bytes - t.downloaded_bytes) / t.speed_bps.max(1);
                    if rem_secs >= 3600 {
                        format!("~{}h {}m", rem_secs / 3600, (rem_secs % 3600) / 60)
                    } else if rem_secs >= 60 {
                        format!("~{}m {}s", rem_secs / 60, rem_secs % 60)
                    } else {
                        format!("~{}s", rem_secs.max(1))
                    }
                } else {
                    "finishing".to_string()
                };
                (speed, eta)
            } else {
                (String::new(), String::new())
            };

        let (status, is_downloading, is_paused, is_completed, is_failed) = match &t.status {
            DownloadStatus::Queued => {
                active_count += 1;
                ("Queued".to_string(), true, false, false, false)
            }
            DownloadStatus::Downloading => {
                active_count += 1;
                (
                    format!("{:.0}%", progress * 100.0),
                    true,
                    false,
                    false,
                    false,
                )
            }
            DownloadStatus::Paused => {
                paused_count += 1;
                ("Paused".to_string(), false, true, false, false)
            }
            DownloadStatus::Completed => {
                completed_count += 1;
                completed_bytes += t.downloaded_bytes.max(t.total_bytes);
                if completed_toasts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(t.id.clone())
                {
                    newly_completed = Some(t.title.clone());
                }
                ("Completed".to_string(), false, false, true, false)
            }
            DownloadStatus::Cancelled => ("Cancelled".to_string(), false, false, false, true),
            DownloadStatus::Failed(e) => (format!("Failed: {e}"), false, false, false, true),
        };

        let matches_filter = match active_filter.as_str() {
            "Active" => is_downloading,
            "Completed" => is_completed,
            "Paused" => is_paused || is_failed,
            _ => true,
        };
        if !matches_filter {
            continue;
        }

        list.push(DownloadItemData {
            id: t.id.into(),
            title: t.title.into(),
            file_name: t.file_name.into(),
            progress,
            size_text: size_text.into(),
            speed_text: speed_text.into(),
            eta_text: eta_text.into(),
            status: status.into(),
            is_downloading,
            is_paused,
            is_completed,
            is_failed,
            can_retry: t.can_retry,
            dest_path: t.dest_path.to_string_lossy().to_string().into(),
        });
    }

    state.set_dl_active_count(active_count);
    state.set_dl_paused_count(paused_count);
    state.set_dl_completed_count(completed_count);
    state.set_dl_total_count(total_tasks);
    state.set_dl_total_size_text(if completed_bytes > 0 {
        format_bytes(completed_bytes).into()
    } else {
        "0 B".into()
    });

    // Update the existing VecModel in place so Slint never destroys/recreates
    // active Pause/Cancel/Folder/Play buttons mid-click while downloads tick.
    let existing_model = state.get_downloads_list();
    if let Some(vm) = existing_model
        .as_any()
        .downcast_ref::<VecModel<DownloadItemData>>()
    {
        let old_len = vm.row_count();
        let new_len = list.len();
        let common = old_len.min(new_len);
        for (i, item) in list.iter().take(common).enumerate() {
            if vm.row_data(i).as_ref() != Some(item) {
                vm.set_row_data(i, item.clone());
            }
        }
        if new_len > old_len {
            for item in list.into_iter().skip(old_len) {
                vm.push(item);
            }
        } else if old_len > new_len {
            for i in (new_len..old_len).rev() {
                vm.remove(i);
            }
        }
    } else {
        state.set_downloads_list(ModelRc::new(VecModel::from(list)));
    }

    if let Some(done_title) = newly_completed {
        show_download_toast(ui, epoch_counter, "Download Complete", &done_title, true);
        ui.global::<Actions>().invoke_refresh_offline_videos();
    }

    // Live-sync morphing download buttons inside DetailModal in-place (never rebuild ModelRc per tick)
    let mut detail = state.get_detail();
    if detail.open {
        let (ds, dp) = media_download_state(mgr, detail.primary_media_id.as_str());
        let primary_changed = detail.download_state != ds || (detail.download_progress - dp).abs() > 0.0005;
        if primary_changed {
            detail.download_state = ds;
            detail.download_progress = dp;
        }

        if let Some(vm) = detail
            .episodes
            .as_any()
            .downcast_ref::<VecModel<EpisodeItemData>>()
        {
            for i in 0..vm.row_count() {
                if let Some(mut ep) = vm.row_data(i) {
                    let (s, p) = media_download_state(mgr, ep.media_id.as_str());
                    if ep.download_state != s || (ep.download_progress - p).abs() > 0.0005 {
                        ep.download_state = s;
                        ep.download_progress = p;
                        vm.set_row_data(i, ep);
                    }
                }
            }
        }

        if let Some(vm) = detail
            .versions
            .as_any()
            .downcast_ref::<VecModel<VersionItemData>>()
        {
            for i in 0..vm.row_count() {
                if let Some(mut v) = vm.row_data(i) {
                    let (s, p) = media_download_state(mgr, v.media_id.as_str());
                    if v.download_state != s || (v.download_progress - p).abs() > 0.0005 {
                        v.download_state = s;
                        v.download_progress = p;
                        vm.set_row_data(i, v);
                    }
                }
            }
        }

        if primary_changed {
            state.set_detail(detail);
        }
    }
}

#[allow(dead_code)]
fn update_search_results(ui: &AppWindow, storage: &Storage, query: &str) {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        ui.global::<AppState>()
            .set_search_results(ModelRc::new(VecModel::from(Vec::<MediaCardData>::new())));
        return;
    }

    let items = storage.list_media().unwrap_or_default();
    let tmdb_map = build_tmdb_map(storage);
    let watched = storage.list_watched().unwrap_or_default();

    let matching: Vec<&MediaItem> = items
        .iter()
        .filter(|i| {
            i.title.to_lowercase().contains(&q)
                || i.file_name.to_lowercase().contains(&q)
                || i.server_name.to_lowercase().contains(&q)
        })
        .collect();

    let results = build_category_cards(&matching, &tmdb_map, &watched, "Title A-Z");
    ui.global::<AppState>()
        .set_search_results(ModelRc::new(VecModel::from(results)));
}

fn extract_episode_variant_tag(file_name: &str) -> Option<String> {
    static PART_RE: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    let lower = file_name.to_lowercase();
    let mut tags: Vec<String> = Vec::new();

    if let Some(re) = PART_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:^|[^a-z])(part|cour)[\s._-]*(\d{1,2})(?:$|[^0-9])").ok()
    }) {
        if let Some(caps) = re.captures(file_name) {
            let kind = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let num = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let label = if kind.eq_ignore_ascii_case("cour") {
                format!("Cour {num}")
            } else {
                format!("Part {num}")
            };
            tags.push(label);
        }
    }

    if lower.contains("remake") {
        tags.push("Remake".to_string());
    } else if lower.contains("uncut") {
        tags.push("Uncut".to_string());
    } else if lower.contains("extended") {
        tags.push("Extended".to_string());
    } else if lower.contains("director") && lower.contains("cut") {
        tags.push("Director's Cut".to_string());
    }

    if tags.is_empty() {
        None
    } else {
        Some(tags.join(" · "))
    }
}

struct PreparedEpisodeRow {
    media_id: String,
    season: i32,
    episode: i32,
    label: String,
    file_name: String,
    server_name: String,
    download_state: i32,
    download_progress: f32,
    watched: bool,
}

struct PreparedVersionRow {
    media_id: String,
    label: String,
    file_name: String,
    download_state: i32,
    download_progress: f32,
}

struct PreparedDetail {
    is_show: bool,
    item_key: String,
    tmdb_id: i32,
    in_watchlist: bool,
    in_currently_watching: bool,
    is_watched: bool,
    category_badge: String,
    title: String,
    meta_line: String,
    overview: String,
    server_name: String,
    primary_media_id: String,
    download_state: i32,
    download_progress: f32,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    seasons: Vec<i32>,
    selected_season: i32,
    episodes: Vec<PreparedEpisodeRow>,
    versions: Vec<PreparedVersionRow>,
    collection_title: String,
    collection_items: Vec<CardBlueprint>,
    #[allow(dead_code)]
    similar_items: Vec<CardBlueprint>,
}

fn compute_detail_bg(
    storage: &Storage,
    dl_mgr: &DownloadManager,
    id: &str,
    kind: &str,
    season_override: Option<i32>,
) -> Option<PreparedDetail> {
    let tmdb_map = build_tmdb_map(storage);
    let watchlist = storage.list_watchlist().unwrap_or_default();
    let watched = storage.list_watched().unwrap_or_default();

    if kind == "Show" {
        let items = storage.list_media().unwrap_or_default();
        let mut eps: Vec<MediaItem> = items
            .into_iter()
            .filter(|i| i.kind == MediaKind::Episode && item_group_key(i) == id)
            .collect();

        eps.sort_by(|a, b| {
            (a.season.unwrap_or(0), a.episode.unwrap_or(0))
                .cmp(&(b.season.unwrap_or(0), b.episode.unwrap_or(0)))
                .then_with(|| a.file_name.to_lowercase().cmp(&b.file_name.to_lowercase()))
        });
        if eps.is_empty() {
            return None;
        }

        let seasons_set: BTreeSet<i32> = eps.iter().map(|e| e.season.unwrap_or(0) as i32).collect();
        let mut seasons: Vec<i32> = seasons_set.iter().copied().filter(|&s| s > 0).collect();
        if seasons_set.contains(&0) {
            seasons.push(0);
        }
        let selected_season = season_override
            .filter(|s| seasons.contains(s))
            .unwrap_or_else(|| *seasons.first().unwrap_or(&0));

        let meta = tmdb_map.get(id);
        let cat = eps[0].effective_category(meta);
        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| eps[0].title.clone());

        let mut meta_parts = Vec::new();
        if let Some(y) = meta.and_then(|m| m.release_year.clone()) {
            meta_parts.push(y);
        }
        if let Some(r) = meta.and_then(|m| m.rating).filter(|r| *r > 0.0) {
            meta_parts.push(format!("{r:.1} ★"));
        }
        if let Some(g) = meta.map(|m| &m.genres).filter(|g| !g.is_empty()) {
            meta_parts.push(g.join(", "));
        }
        if meta_parts.is_empty() {
            meta_parts.push(format!("{} Episodes", eps.len()));
        }

        let episodes: Vec<PreparedEpisodeRow> = eps
            .iter()
            .filter(|e| e.season.unwrap_or(0) as i32 == selected_season)
            .map(|e| {
                let s = e.season.unwrap_or(0);
                let ep = e.episode.unwrap_or(0);
                let code = if s == 0 {
                    if ep > 0 {
                        format!("Movie / Special #{ep:02}")
                    } else {
                        "Movie / Special".to_string()
                    }
                } else if ep > 0 {
                    format!("S{s:02}E{ep:02}")
                } else {
                    format!("Season {s}")
                };
                let mut parts: Vec<String> = vec![code];
                if let Some(variant) = extract_episode_variant_tag(&e.file_name) {
                    parts.push(variant);
                }
                if let Some(q) = e.quality.as_deref().filter(|q| !q.is_empty()) {
                    parts.push(q.to_string());
                }
                if e.size_bytes > 0 {
                    parts.push(format_bytes(e.size_bytes));
                }
                if e.sidecar_subtitle_path.is_some() {
                    parts.push("CC".to_string());
                }
                let (dl_state, dl_prog) = media_download_state(dl_mgr, &e.id);
                let ep_watched = watched.contains(&format!("ep:{}", e.id)) || watched.contains(id);
                PreparedEpisodeRow {
                    media_id: e.id.clone(),
                    season: s as i32,
                    episode: ep as i32,
                    label: parts.join(" · "),
                    file_name: e.file_name.clone(),
                    server_name: e.server_name.clone(),
                    download_state: dl_state,
                    download_progress: dl_prog,
                    watched: ep_watched,
                }
            })
            .collect();

        Some(PreparedDetail {
            is_show: true,
            item_key: id.to_string(),
            tmdb_id: meta.map(|m| m.tmdb_id as i32).unwrap_or(0),
            in_watchlist: watchlist.contains(id),
            in_currently_watching: watched.contains(&format!("cw:{id}")),
            is_watched: watched.contains(id),
            category_badge: category_badge_for(cat).to_string(),
            title,
            meta_line: meta_parts.join(" · "),
            overview: meta.map(|m| m.overview.clone()).unwrap_or_default(),
            server_name: eps[0].server_name.clone(),
            primary_media_id: String::new(),
            download_state: 0,
            download_progress: 0.0,
            poster_path: meta.and_then(|m| m.poster_local_path.clone()),
            backdrop_path: meta.and_then(|m| m.backdrop_local_path.clone()),
            seasons,
            selected_season,
            episodes,
            versions: Vec::new(),
            collection_title: String::new(),
            collection_items: Vec::new(),
            similar_items: Vec::new(),
        })
    } else if let Ok(Some(item)) = storage.get_media(id) {
        let key = item_group_key(&item);
        let meta = tmdb_map.get(&key);
        let cat = item.effective_category(meta);
        let title = meta
            .map(|m| m.title.clone())
            .unwrap_or_else(|| item.title.clone());

        let all_items = storage.list_media().unwrap_or_default();
        let versions: Vec<PreparedVersionRow> = all_items
            .iter()
            .filter(|i| i.kind != MediaKind::Episode && item_group_key(i) == key)
            .map(|v| {
                let q = v.quality.clone().unwrap_or_else(|| v.extension.to_uppercase());
                let mut v_parts = vec![v.server_name.clone()];
                if !q.is_empty() {
                    v_parts.push(q);
                }
                if v.size_bytes > 0 {
                    v_parts.push(format_bytes(v.size_bytes));
                }
                let (dl_state, dl_prog) = media_download_state(dl_mgr, &v.id);
                PreparedVersionRow {
                    media_id: v.id.clone(),
                    label: v_parts.join(" · "),
                    file_name: v.file_name.clone(),
                    download_state: dl_state,
                    download_progress: dl_prog,
                }
            })
            .collect();

        let (collection_title, collection_items, similar_items) =
            find_collection_and_similar_blueprints(
                &item, &title, &key, meta, &all_items, &tmdb_map, &watched,
            );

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
        if item.sidecar_subtitle_path.is_some() {
            meta_parts.push("SRT Subtitles".to_string());
        }
        if let Some(r) = meta.and_then(|m| m.rating).filter(|r| *r > 0.0) {
            meta_parts.push(format!("{r:.1} ★"));
        }
        if let Some(g) = meta.map(|m| &m.genres).filter(|g| !g.is_empty()) {
            meta_parts.push(g.join(", "));
        }
        if meta_parts.is_empty() {
            meta_parts.push(item.extension.to_uppercase());
        }

        let (primary_dl_state, primary_dl_prog) = media_download_state(dl_mgr, &item.id);
        Some(PreparedDetail {
            is_show: false,
            item_key: key.clone(),
            tmdb_id: meta.map(|m| m.tmdb_id as i32).unwrap_or(0),
            in_watchlist: watchlist.contains(&key),
            in_currently_watching: watched.contains(&format!("cw:{key}")),
            is_watched: watched.contains(&key),
            category_badge: category_badge_for(cat).to_string(),
            title,
            meta_line: meta_parts.join(" · "),
            overview: meta.map(|m| m.overview.clone()).unwrap_or_default(),
            server_name: item.server_name,
            primary_media_id: item.id,
            download_state: primary_dl_state,
            download_progress: primary_dl_prog,
            poster_path: meta.and_then(|m| m.poster_local_path.clone()),
            backdrop_path: meta.and_then(|m| m.backdrop_local_path.clone()),
            seasons: Vec::new(),
            selected_season: 0,
            episodes: Vec::new(),
            versions,
            collection_title,
            collection_items,
            similar_items,
        })
    } else {
        None
    }
}

fn open_detail_modal_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    dl_mgr: DownloadManager,
    id: String,
    kind: String,
    season_override: Option<i32>,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let my_epoch = DETAIL_OPEN_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    let rt_for_rec = rt.clone();
    rt.spawn_blocking(move || {
        if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let Some(prep) = compute_detail_bg(&storage, &dl_mgr, &id, &kind, season_override) else {
            return;
        };
        if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch {
            return;
        }
        let pls = storage.list_playlists().unwrap_or_default();
        let saved_settings = storage.get_settings().unwrap_or_default();
        let tmdb_key_rec = saved_settings.tmdb_api_key.clone();
        let posters_dir_rec = storage.posters_dir();
        let rec_tmdb_id = prep.tmdb_id;
        let rec_is_show = prep.is_show;
        let ui_weak_rec = ui_weak.clone();
        let rt_rec = rt_for_rec;
        let _ = slint::invoke_from_event_loop(move || {
            if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch {
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                let (poster, has_poster) = load_image(prep.poster_path.as_deref());
                let (backdrop, has_backdrop) = load_image(prep.backdrop_path.as_deref());
                let ep_models: Vec<EpisodeItemData> = prep
                    .episodes
                    .into_iter()
                    .map(|e| EpisodeItemData {
                        media_id: e.media_id.into(),
                        season: e.season,
                        episode: e.episode,
                        label: e.label.into(),
                        file_name: e.file_name.into(),
                        server_name: e.server_name.into(),
                        download_state: e.download_state,
                        download_progress: e.download_progress,
                        watched: e.watched,
                    })
                    .collect();
                let ver_models: Vec<VersionItemData> = prep
                    .versions
                    .into_iter()
                    .map(|v| VersionItemData {
                        media_id: v.media_id.into(),
                        label: v.label.into(),
                        file_name: v.file_name.into(),
                        download_state: v.download_state,
                        download_progress: v.download_progress,
                    })
                    .collect();
                let coll_cards: Vec<MediaCardData> = prep
                    .collection_items
                    .into_iter()
                    .map(CardBlueprint::into_media_card)
                    .collect();
                // Populate "More Like This" asynchronously from TMDB (with posters) instead of local FTP list
                let sim_cards: Vec<MediaCardData> = Vec::new();
                let item_key = prep.item_key;
                let lib_status = saved_settings
                    .library_statuses
                    .get(&item_key)
                    .cloned()
                    .unwrap_or_else(|| {
                        if prep.in_currently_watching {
                            "watching".to_string()
                        } else {
                            String::new()
                        }
                    });
                let user_rating = saved_settings
                    .user_ratings
                    .get(&item_key)
                    .copied()
                    .unwrap_or(0) as i32;
                let mut detail = DetailData {
                    open: true,
                    is_show: prep.is_show,
                    item_key: item_key.clone().into(),
                    tmdb_id: prep.tmdb_id,
                    in_watchlist: prep.in_watchlist,
                    in_currently_watching: prep.in_currently_watching,
                    library_status: lib_status.into(),
                    user_rating,
                    is_watched: prep.is_watched,
                    category_badge: prep.category_badge.into(),
                    title: prep.title.into(),
                    meta_line: prep.meta_line.into(),
                    overview: prep.overview.into(),
                    server_name: prep.server_name.into(),
                    primary_media_id: prep.primary_media_id.into(),
                    download_state: prep.download_state,
                    download_progress: prep.download_progress,
                    poster,
                    has_poster,
                    backdrop,
                    has_backdrop,
                    seasons: ModelRc::new(VecModel::from(prep.seasons)),
                    selected_season: prep.selected_season,
                    watched_episodes_count: 0,
                    total_episodes_count: 0,
                    next_episode_media_id: SharedString::default(),
                    next_episode_label: SharedString::default(),
                    episodes: ModelRc::new(VecModel::from(ep_models)),
                    versions: ModelRc::new(VecModel::from(ver_models)),
                    similar_items: ModelRc::new(VecModel::from(sim_cards)),
                    collection_title: prep.collection_title.into(),
                    collection_items: ModelRc::new(VecModel::from(coll_cards)),
                    fix_match_open: false,
                    fix_match_results: ModelRc::new(VecModel::from(Vec::<TmdbMatchOption>::new())),
                    fix_match_status: SharedString::default(),
                };
                sync_ftp_detail_episode_stats(&mut detail);
                ui.global::<AppState>().set_detail(detail);
                let pl_models: Vec<PlaylistItemData> = pls
                    .into_iter()
                    .map(|p| PlaylistItemData {
                        id: p.id.into(),
                        name: p.name.into(),
                        count: p.item_keys.len() as i32,
                        contains_current: p.item_keys.iter().any(|k| k == &item_key),
                    })
                    .collect();
                ui.global::<AppState>()
                    .set_playlists(ModelRc::new(VecModel::from(pl_models)));
            }
        });

        // Fetch "More Like This" recommendations directly from TMDB with posters
        if rec_tmdb_id > 0 && !tmdb_key_rec.trim().is_empty() {
            rt_rec.spawn(async move {
                let recs = if rec_is_show {
                    match tmdb::get_series_details(&tmdb_key_rec, rec_tmdb_id as u64).await {
                        Ok(d) => d.recommendations,
                        Err(_) => return,
                    }
                } else {
                    match tmdb::get_movie_details(&tmdb_key_rec, rec_tmdb_id as u64).await {
                        Ok(d) => d.recommendations,
                        Err(_) => return,
                    }
                };
                if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch || recs.is_empty() {
                    return;
                }
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .unwrap_or_default();
                let mut rec_with_posters: Vec<(tmdb::TmdbRecommendation, Option<String>)> =
                    Vec::with_capacity(recs.len());
                for rec in recs {
                    let local = match rec.poster_path.as_deref() {
                        Some(p) => tmdb::cache_tmdb_image(&client, &posters_dir_rec, "w342", p).await,
                        None => None,
                    };
                    rec_with_posters.push((rec, local));
                }
                if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch {
                    return;
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if DETAIL_OPEN_EPOCH.load(Ordering::SeqCst) != my_epoch {
                        return;
                    }
                    if let Some(ui) = ui_weak_rec.upgrade() {
                        let mut detail = ui.global::<AppState>().get_detail();
                        if detail.tmdb_id != rec_tmdb_id {
                            return;
                        }
                        let rec_cards: Vec<MediaCardData> = rec_with_posters
                            .into_iter()
                            .map(|(r, local)| {
                                let (poster, has_poster) = load_image(local.as_deref());
                                MediaCardData {
                                    id: format!("torrent:{}:{}", r.media_type, r.tmdb_id).into(),
                                    kind: if r.media_type == "tv" {
                                        "torrent_series"
                                    } else {
                                        "torrent_movie"
                                    }
                                    .into(),
                                    category_badge: if r.media_type == "tv" {
                                        "SERIES"
                                    } else {
                                        "MOVIE"
                                    }
                                    .into(),
                                    title: r.title.into(),
                                    subtitle: r.year.into(),
                                    quality: "TMDB".into(),
                                    rating: r.rating.into(),
                                    server_name: "TMDB".into(),
                                    has_poster,
                                    poster,
                                    is_watched: false,
                                    version_count: 1,
                                }
                            })
                            .collect();
                        detail.similar_items = ModelRc::new(VecModel::from(rec_cards));
                        ui.global::<AppState>().set_detail(detail);
                    }
                });
            });
        }
    });
}

fn find_collection_and_similar_blueprints(
    _item: &MediaItem,
    title: &str,
    self_key: &str,
    meta: Option<&TmdbMetadata>,
    all_items: &[MediaItem],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    watched: &HashSet<String>,
) -> (String, Vec<CardBlueprint>, Vec<CardBlueprint>) {
    // 1. Franchise / Collection prefix (e.g., "Spider-Man", "The Avengers", "Harry Potter")
    let prefix_words: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| !w.is_empty())
        .collect();
    let franchise_prefix = if prefix_words.len() >= 2 {
        format!("{} {}", prefix_words[0], prefix_words[1]).to_lowercase()
    } else if !prefix_words.is_empty() && prefix_words[0].len() >= 5 {
        prefix_words[0].to_lowercase()
    } else {
        String::new()
    };

    let mut coll_refs = Vec::new();
    let mut sim_refs = Vec::new();
    let self_genres: HashSet<String> = meta
        .map(|m| m.genres.iter().cloned().collect())
        .unwrap_or_default();

    for other in all_items {
        if other.kind == MediaKind::Episode {
            continue;
        }
        let ok = item_group_key(other);
        if ok == self_key {
            continue;
        }
        let ometa = tmdb_map.get(&ok);
        let otitle = ometa
            .map(|m| m.title.as_str())
            .unwrap_or(other.title.as_str());
        if !franchise_prefix.is_empty() && otitle.to_lowercase().starts_with(&franchise_prefix) {
            coll_refs.push(other);
        } else if !self_genres.is_empty() {
            if let Some(om) = ometa {
                if om.genres.iter().any(|g| self_genres.contains(g)) {
                    sim_refs.push(other);
                }
            }
        }
    }

    let coll_cards: Vec<CardBlueprint> =
        build_category_blueprints(&coll_refs, tmdb_map, watched, "Year")
            .into_iter()
            .take(5)
            .collect();
    let sim_cards: Vec<CardBlueprint> =
        build_category_blueprints(&sim_refs, tmdb_map, watched, "Rating")
            .into_iter()
            .take(5)
            .collect();
    let coll_title = if coll_cards.is_empty() {
        String::new()
    } else {
        format!("More in this Collection ({})", coll_cards.len())
    };
    (coll_title, coll_cards, sim_cards)
}

struct ScannedOfflineEntry {
    path: PathBuf,
    title: String,
    subtitle: String,
    file_name: String,
    size_bytes: u64,
    modified_secs: u64,
    extension: String,
    quality: String,
    poster_path: Option<String>,
}

fn collect_offline_videos_recursive(
    dir: &Path,
    depth: usize,
    parent_folders: &[String],
    tmdb_map: &HashMap<String, TmdbMetadata>,
    out: &mut Vec<ScannedOfflineEntry>,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let folder_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let mut next_parents = parent_folders.to_vec();
            next_parents.push(folder_name);
            collect_offline_videos_recursive(&path, depth + 1, &next_parents, tmdb_map, out);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !parser::is_video_file(&file_name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size_bytes = meta.len();
        if size_bytes == 0 {
            continue;
        }
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let parsed = parser::parse_media_filename(&file_name, parent_folders);
        let ext = parser::extension_of(&file_name)
            .unwrap_or_else(|| "VID".to_string())
            .to_uppercase();

        let mut parts: Vec<String> = Vec::new();
        if let (Some(s), Some(e)) = (parsed.season, parsed.episode) {
            parts.push(format!("S{s:02}E{e:02}"));
        } else if let Some(y) = parsed.year {
            parts.push(y.to_string());
        }
        parts.push(ext.clone());
        parts.push(format_bytes(size_bytes));
        let subtitle = parts.join(" · ");

        let poster_path = tmdb_map
            .get(&parsed.tmdb_key)
            .and_then(|m| m.poster_local_path.clone())
            .filter(|p| Path::new(p).is_file());

        out.push(ScannedOfflineEntry {
            path,
            title: parsed.title,
            subtitle,
            file_name,
            size_bytes,
            modified_secs,
            extension: ext,
            quality: parsed.quality.unwrap_or_default(),
            poster_path,
        });
    }
}

fn refresh_offline_videos_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
) {
    let (dl_dir, query, sort_mode) = match ui_weak.upgrade() {
        Some(ui) => {
            let st = ui.global::<AppState>();
            (
                PathBuf::from(st.get_download_dir().trim()),
                st.get_offline_search_query().trim().to_lowercase(),
                st.get_offline_sort().to_string(),
            )
        }
        None => return,
    };

    rt.spawn_blocking(move || {
        let tmdb_map: HashMap<String, TmdbMetadata> = storage
            .list_tmdb()
            .unwrap_or_default()
            .into_iter()
            .map(|m| (m.key.clone(), m))
            .collect();
        let mut entries = Vec::new();
        if !dl_dir.as_os_str().is_empty() {
            collect_offline_videos_recursive(&dl_dir, 0, &[], &tmdb_map, &mut entries);
        }

        let total_count = entries.len() as i32;
        let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
        let total_size_text = if total_bytes > 0 {
            format_bytes(total_bytes)
        } else {
            "0 B".to_string()
        };

        if !query.is_empty() {
            entries.retain(|e| {
                e.title.to_lowercase().contains(&query)
                    || e.file_name.to_lowercase().contains(&query)
                    || e.subtitle.to_lowercase().contains(&query)
            });
        }

        match sort_mode.as_str() {
            "Name A–Z" => entries.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase())),
            "Largest" => entries.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes)),
            _ => entries.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs)),
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let items: Vec<OfflineVideoItem> = entries
                .into_iter()
                .map(|e| {
                    let poster = e
                        .poster_path
                        .as_deref()
                        .and_then(|p| slint::Image::load_from_path(Path::new(p)).ok());
                    let has_poster = poster.is_some();
                    OfflineVideoItem {
                        path: e.path.to_string_lossy().to_string().into(),
                        title: e.title.into(),
                        subtitle: e.subtitle.into(),
                        file_name: e.file_name.into(),
                        size_text: format_bytes(e.size_bytes).into(),
                        extension: e.extension.into(),
                        quality: e.quality.into(),
                        has_poster,
                        poster: poster.unwrap_or_default(),
                    }
                })
                .collect();

            let st = ui.global::<AppState>();
            st.set_offline_total_count(total_count);
            st.set_offline_total_size_text(total_size_text.into());
            st.set_offline_videos(ModelRc::new(VecModel::from(items)));
        });
    });
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FullBackup {
    version: String,
    servers: Vec<ServerConfig>,
    settings: AppSettings,
    watchlist: Vec<String>,
    playlists: Vec<models::CustomPlaylist>,
    history: Vec<WatchHistoryEntry>,
    #[serde(default)]
    torrent_addons: Vec<models::TorrentAddon>,
    #[serde(default)]
    torrent_library: Vec<models::TorrentLibraryEntry>,
    #[serde(default)]
    watched: Vec<String>,
}

fn show_player_osd(
    ui: &AppWindow,
    osd_epoch: &Arc<std::sync::atomic::AtomicU64>,
    text: &str,
) {
    let my_epoch = osd_epoch.fetch_add(1, Ordering::Relaxed) + 1;
    let mut p = ui.global::<AppState>().get_player();
    p.osd_text = text.into();
    p.osd_visible = true;
    ui.global::<AppState>().set_player(p);

    let ui_weak = ui.as_weak();
    let epoch_c = osd_epoch.clone();
    Timer::single_shot(Duration::from_millis(1300), move || {
        if epoch_c.load(Ordering::Relaxed) != my_epoch {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            let mut p = ui.global::<AppState>().get_player();
            p.osd_visible = false;
            ui.global::<AppState>().set_player(p);
        }
    });
}

fn find_local_sidecar_subtitle(video_path: &Path) -> Option<String> {
    let stem = video_path.file_stem()?.to_str()?;
    let parent = video_path.parent()?;
    for ext in ["srt", "vtt", "ass", "ssa"] {
        let candidate = parent.join(format!("{stem}.{ext}"));
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

fn load_local_subtitle_into_ui(ui: &AppWindow, bp: &BuiltinPlayer, sub_path: &str) {
    let res = bp.load_external_subtitle_file(sub_path);
    apply_loaded_subtitle(ui, sub_path, res);
}

fn build_season_episodes_for_player(storage: &Storage, item: &MediaItem) -> Vec<EpisodeItemData> {
    if item.kind != MediaKind::Episode {
        return Vec::new();
    }
    let key = item_group_key(item);
    let target_season = item.season.unwrap_or(1);
    let mut eps: Vec<MediaItem> = storage
        .list_media()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.kind == MediaKind::Episode
                && item_group_key(m) == key
                && m.season.unwrap_or(1) == target_season
        })
        .collect();
    eps.sort_by_key(|m| (m.episode.unwrap_or(0), m.file_name.clone()));

    eps.into_iter()
        .map(|ep| {
            let label = format!(
                "S{:02}E{:02}",
                ep.season.unwrap_or(1),
                ep.episode.unwrap_or(0)
            );
            let meta = format!(
                "{} · {}",
                ep.quality.as_deref().unwrap_or(&ep.extension.to_uppercase()),
                format_bytes(ep.size_bytes)
            );
            let ep_watched = storage
                .list_watched()
                .map(|w| w.contains(&format!("ep:{}", ep.id)))
                .unwrap_or(false);
            EpisodeItemData {
                media_id: ep.id.into(),
                season: ep.season.unwrap_or(1) as i32,
                episode: ep.episode.unwrap_or(0) as i32,
                label: label.into(),
                file_name: ep.file_name.into(),
                server_name: meta.into(),
                download_state: 0,
                download_progress: 0.0,
                watched: ep_watched,
            }
        })
        .collect()
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.trim()
            .trim_start_matches('v')
            .split(['.', '-'])
            .take(3)
            .filter_map(|p| p.parse::<u32>().ok())
            .collect()
    };
    let l = parse(latest);
    let c = parse(current);
    for i in 0..3 {
        let lv = *l.get(i).unwrap_or(&0);
        let cv = *c.get(i).unwrap_or(&0);
        if lv != cv {
            return lv > cv;
        }
    }
    false
}

fn spawn_update_check(
    ui_weak: Weak<AppWindow>,
    rt: Arc<tokio::runtime::Runtime>,
    manual: bool,
) {
    if manual {
        if let Some(ui) = ui_weak.upgrade() {
            ui.global::<AppState>()
                .set_update_status("Checking GitHub Releases...".into());
        }
    }
    rt.spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build();
        let Ok(client) = client else { return };
        let resp = client
            .get("https://api.github.com/repos/ViCiAsh/VeloFTP/releases/latest")
            .header("User-Agent", "VeloFTP-UpdateChecker")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await;

        let current = env!("CARGO_PKG_VERSION");
        let outcome = match resp {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(v) => {
                    let tag = v
                        .get("tag_name")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string();
                    let url = v
                        .get("html_url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("https://github.com/ViCiAsh/VeloFTP/releases")
                        .to_string();
                    if !tag.is_empty() && is_newer_version(&tag, current) {
                        Ok(Some((tag, url)))
                    } else {
                        Ok(None)
                    }
                }
                Err(e) => Err(e.to_string()),
            },
            Ok(r) => Err(format!("HTTP {}", r.status())),
            Err(e) => Err(e.to_string()),
        };

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = ui.global::<AppState>();
            match outcome {
                Ok(Some((tag, url))) => {
                    st.set_update_available(true);
                    st.set_update_version(tag.clone().into());
                    st.set_update_url(url.into());
                    st.set_update_status(format!("New version {tag} is available!").into());
                }
                Ok(None) => {
                    st.set_update_available(false);
                    if manual {
                        st.set_update_status(format!("You're up to date (v{current}).").into());
                    }
                }
                Err(e) => {
                    if manual {
                        st.set_update_status(format!("Update check failed: {e}").into());
                    }
                }
            }
        });
    });
}

fn clean_local_video_title(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Local Video");
    let parsed = parser::parse_media_filename(file_name, &[]);
    match (parsed.season, parsed.episode) {
        (Some(s), Some(e)) => format!("{} S{:02}E{:02}", parsed.title, s, e),
        _ => parsed.title,
    }
}

fn format_cache_usage_label(storage: &Storage, limit_mb: i32) -> String {
    let (_, bytes) = storage.non_library_cache_stats();
    let used = format_bytes(bytes);
    if limit_mb <= 0 {
        format!("{used} / Unlimited")
    } else if limit_mb >= 1024 {
        format!("{used} / {} GB", limit_mb / 1024)
    } else {
        format!("{used} / {limit_mb} MB")
    }
}

fn refresh_tmdb_catalogs_async(
    ui_weak: Weak<AppWindow>,
    storage: Storage,
    rt: Arc<tokio::runtime::Runtime>,
    page: u32,
    update_home: bool,
) {
    let page = page.max(1);
    let (sort_mode, genre_override, lang_pref, fav_genre, tmdb_key, cache_limit_mb) =
        if let Some(ui) = ui_weak.upgrade() {
            let st = ui.global::<AppState>();
            let mut key = st.get_tmdb_api_key().to_string();
            if key.trim().is_empty() {
                key = storage
                    .get_settings()
                    .map(|s| s.tmdb_api_key)
                    .unwrap_or_default();
            }
            (
                st.get_catalog_sort_mode().to_string(),
                st.get_selected_genre_filter().to_string(),
                st.get_pref_content_language().to_string(),
                st.get_pref_favorite_genres().to_string(),
                key,
                st.get_cache_size_limit_mb(),
            )
        } else {
            let s = storage.get_settings().unwrap_or_default();
            (
                s.pref_discovery_sort.clone(),
                "All Genres".to_string(),
                s.pref_content_language,
                s.pref_favorite_genres,
                s.tmdb_api_key,
                s.cache_size_limit_mb,
            )
        };

    if tmdb_key.trim().is_empty() {
        return;
    }

    let effective_genre = if !genre_override.is_empty() && genre_override != "All Genres" {
        genre_override
    } else {
        fav_genre
    };

    rt.spawn(async move {
        let (movies_res, shows_res, anime_res, docs_res) = tokio::join!(
            tmdb::discover_catalog_with_prefs(&tmdb_key, "movie", &sort_mode, &effective_genre, &lang_pref, page),
            tmdb::discover_catalog_with_prefs(&tmdb_key, "tv", &sort_mode, &effective_genre, &lang_pref, page),
            tmdb::discover_catalog_with_prefs(&tmdb_key, "anime", &sort_mode, &effective_genre, "Japanese", page),
            tmdb::discover_catalog_with_prefs(&tmdb_key, "documentary", &sort_mode, "", &lang_pref, page),
        );

        let movies = movies_res.unwrap_or_default();
        let shows = shows_res.unwrap_or_default();
        let anime = anime_res.unwrap_or_default();
        let docs = docs_res.unwrap_or_default();

        // Update shared DiscoverCatalogCache so search/filters stay in sync
        {
            let lock = DISCOVER_CACHE.get_or_init(|| Mutex::new(DiscoverCatalogCache::default()));
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !movies.is_empty() {
                g.movies = movies.clone();
            }
            if !shows.is_empty() {
                g.shows = shows.clone();
            }
            if !anime.is_empty() {
                g.anime = anime.clone();
            }
            if !docs.is_empty() {
                g.docs = docs.clone();
            }
        }

        // Cache posters concurrently (bounded semaphore) & hero backdrop for top title
        let posters_dir = storage.posters_dir();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        let hero_item = movies.first().or_else(|| shows.first()).cloned();
        let hero_backdrop_local = if let Some(ref h) = hero_item {
            match h.backdrop_path.as_deref() {
                Some(bp) => tmdb::cache_tmdb_image(&client, &posters_dir, "w780", bp).await,
                None => None,
            }
        } else {
            None
        };

        let mut all_paths: Vec<String> = Vec::new();
        for item in movies
            .iter()
            .chain(shows.iter())
            .chain(anime.iter())
            .chain(docs.iter())
        {
            if let Some(ref p) = item.poster_path {
                all_paths.push(p.clone());
            }
        }
        all_paths.sort();
        all_paths.dedup();

        let sem = Arc::new(tokio::sync::Semaphore::new(6));
        let mut futs = Vec::new();
        for p in all_paths {
            let c = client.clone();
            let dir = posters_dir.clone();
            let s = sem.clone();
            futs.push(tokio::spawn(async move {
                let _p = s.acquire().await;
                let _ = tmdb::cache_tmdb_image(&c, &dir, "w342", &p).await;
            }));
        }
        for f in futs {
            let _ = f.await;
        }

        let _ = storage.enforce_cache_limit_mb(cache_limit_mb);
        let usage_lbl = format_cache_usage_label(&storage, cache_limit_mb);

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let st = ui.global::<AppState>();
                let watched_progs: HashSet<String> = storage
                    .list_torrent_progress()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.watched)
                    .map(|p| p.key)
                    .collect();
                let unwatched_only = st.get_unwatched_only();

                let to_cards = |list: &[tmdb::TmdbSearchResult], force_anime: bool| -> Vec<MediaCardData> {
                    list.iter()
                        .filter_map(|item| {
                            let is_tv = item.media_type == "tv";
                            let pkey = format!("{}:{}", if is_tv { "tv" } else { "movie" }, item.tmdb_id);
                            let is_watched = watched_progs.contains(&pkey);
                            if unwatched_only && is_watched {
                                return None;
                            }
                            let card = tmdb_search_result_to_card(
                                item,
                                &posters_dir,
                                &watched_progs,
                                force_anime,
                            );
                            Some(card)
                        })
                        .collect()
                };

                let movie_cards = to_cards(&movies, false);
                let show_cards = to_cards(&shows, false);
                let anime_cards = to_cards(&anime, true);
                let doc_cards = to_cards(&docs, false);

                // Populate TMDB-first category tabs
                if !movie_cards.is_empty() {
                    st.set_movies_list(ModelRc::new(VecModel::from(movie_cards.clone())));
                }
                if !show_cards.is_empty() {
                    st.set_shows_list(ModelRc::new(VecModel::from(show_cards.clone())));
                }
                if !anime_cards.is_empty() {
                    st.set_anime_list(ModelRc::new(VecModel::from(anime_cards.clone())));
                }
                if !doc_cards.is_empty() {
                    st.set_others_list(ModelRc::new(VecModel::from(doc_cards)));
                }

                // Populate Home Dashboard fresh from TMDB (only on startup or preference changes)
                if update_home {
                    let mut trending_mix: Vec<MediaCardData> = Vec::new();
                    for i in 0..10 {
                        if let Some(m) = movie_cards.get(i) {
                            trending_mix.push(m.clone());
                        }
                        if let Some(s) = show_cards.get(i) {
                            trending_mix.push(s.clone());
                        }
                    }
                    if !trending_mix.is_empty() {
                        st.set_recent_items(ModelRc::new(VecModel::from(trending_mix)));
                    }
                    let mut top_rated: Vec<MediaCardData> = movie_cards
                        .iter()
                        .chain(show_cards.iter())
                        .cloned()
                        .collect();
                    top_rated.sort_by(|a, b| {
                        let ra = a.rating.parse::<f32>().unwrap_or(0.0);
                        let rb = b.rating.parse::<f32>().unwrap_or(0.0);
                        rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    top_rated.truncate(16);
                    if !top_rated.is_empty() {
                        st.set_top_rated_items(ModelRc::new(VecModel::from(top_rated)));
                    }
                    if !anime_cards.is_empty() {
                        st.set_anime_spotlight_items(ModelRc::new(VecModel::from(
                            anime_cards.into_iter().take(16).collect::<Vec<_>>(),
                        )));
                    }

                    // Populate Home Hero spotlight from top TMDB item
                    if let Some(h) = hero_item {
                        let is_tv = h.media_type == "tv";
                        let year = h
                            .release_date
                            .as_deref()
                            .or(h.first_air_date.as_deref())
                            .and_then(|d| d.get(..4))
                            .unwrap_or("");
                        let rating = h
                            .vote_average
                            .filter(|r| *r > 0.0)
                            .map(|r| format!("★ {r:.1}"))
                            .unwrap_or_default();
                        let meta = format!(
                            "{}  ·  {}  ·  {}",
                            if is_tv { "SERIES" } else { "MOVIE" },
                            year,
                            rating
                        );
                        let (backdrop, has_backdrop) = load_image(hero_backdrop_local.as_deref());
                        st.set_hero(HeroData {
                            visible: true,
                            id: format!("torrent:{}:{}", if is_tv { "tv" } else { "movie" }, h.tmdb_id).into(),
                            kind: if is_tv { "torrent_series" } else { "torrent_movie" }.into(),
                            primary_media_id: SharedString::default(),
                            title: h.title.into(),
                            meta_line: meta.into(),
                            overview: h.overview.into(),
                            category_badge: format!("TMDB · {}", sort_mode.to_uppercase()).into(),
                            backdrop,
                            has_backdrop,
                        });
                    }
                }

                st.set_cache_usage_text(usage_lbl.into());
            }
        });
    });
}

fn lang_match_token(lang: &str) -> &'static str {
    match lang {
        "English" => "eng",
        "Japanese" => "jpn",
        "Hindi" => "hin",
        "Spanish" => "spa",
        "Korean" => "kor",
        "Arabic" => "ara",
        "French" => "fre",
        _ => "",
    }
}

fn lang_matches_label(pref: &str, track_label: &str) -> bool {
    let low_label = track_label.to_lowercase();
    let tok = lang_match_token(pref);
    if !tok.is_empty() && low_label.contains(tok) {
        return true;
    }
    let low_pref = pref.trim().to_lowercase();
    !low_pref.is_empty() && low_pref != "default" && low_label.contains(&low_pref)
}

fn player_show_pref_key(storage: &Storage, media_id: &str, title: &str) -> String {
    if !media_id.is_empty() {
        if let Ok(Some(item)) = storage.get_media(media_id) {
            return item_group_key(&item);
        }
        if let Some(rest) = media_id.strip_prefix("torrent-ep:") {
            let parts: Vec<&str> = rest.split(':').collect();
            if parts.len() >= 2 {
                return format!("torrent:tv:{}", parts[1]);
            }
        }
    }
    let clean = title
        .split('·')
        .next()
        .unwrap_or(title)
        .trim()
        .to_lowercase();
    format!("show:{clean}")
}
