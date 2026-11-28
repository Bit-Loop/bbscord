//! Integrated TUI runtime loop (`run_interactive`) and 10-frame E2E verifier (`run_headless_smoke`).

use std::collections::{HashMap, HashSet};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bbs_core::{
    BackendEvent, CharsetMode, GraphicsTier, OsKeyringStore, ResolvedCharset, RgbaFrame, UiAction,
    VideoSinkKind, ViewportGeometry, mock_ids,
};
use bbs_runtime_term::{
    DEFAULT_DECODE_CONCURRENCY, DEFAULT_ENCODE_CONCURRENCY, DEFAULT_MEDIA_CACHE_BYTES,
    DecodeLimits, DecodedMedia, FramePacer, GifAnimationPlayer, MediaDecoderPool,
    MediaEncodeRequest, MediaEncoderPool, MediaFitMode, MediaRenderer, MediaWidget, ProbeOptions,
    ProbeReport, PtyBandwidthGovernor, RenderedMedia, RenderedMediaFrame, ResizeDebouncer,
    ScrollProxyDebouncer, TerminalEnv, TerminalSignal, TtyGuard, TtyGuardConfig,
    install_panic_hook, kitty_delete_all_data_seq_for, kitty_delete_image_data_seq_for,
    negotiate_capabilities, normalize_key_event, probe_terminal_async, query_stdout_winsize,
};
use bbs_tui::theme::{ThemeCatalog, ThemeDirs};
use bbs_tui::{App, Effect, ImageSlot, Mode, TuiConfig};
use bbs_voice::InputMode;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use tracing::warn;

use crate::bridge::{RuntimeServices, default_fingerprint};
use crate::cli::Cli;
use crate::config::{AppConfig, OptionalApiSecrets, save_config};
use crate::login::{ensure_interactive_tty, run_interactive_login, try_resolve_stored_token};
use crate::platform::{
    ClipboardPayload, cleanup_managed_clipboard_temps_for_pid, copy_to_clipboard,
    detect_local_utc_offset_minutes, extract_dropped_file_paths, open_external_url,
    read_clipboard_payload, run_external_editor,
};

/// Negative-cache cooldown preventing failed/404/unsupported media URLs from triggering 10 Hz
/// re-fetch storms.
const FAILED_URL_COOLDOWN: Duration = Duration::from_secs(60);

/// Upper bound on cached encoded frames kept in memory by [`MediaCoordinator`].
const MAX_ENCODED_FRAMES: usize = 256;

/// Retry interval when the PTY bandwidth governor defers an image/GIF frame.
const GOVERNOR_RETRY_DELAY: Duration = Duration::from_millis(100);

type EncodedCacheKey = (String, usize, u16, u16, GraphicsTier);
type DecodedOutcome = (String, Option<Arc<DecodedMedia>>, Vec<String>);

struct CachedEncodedFrame {
    media: RenderedMedia,
    is_animated: bool,
    emitted: bool,
    last_used_seq: u64,
}

/// Media pipeline state pairing `bbs-tui`'s [`ImageSlot`]s with `bbs-runtime-term`'s
/// `MediaRenderer`, `MediaDecoderPool`, off-thread `MediaEncoderPool`, `GifAnimationPlayer`,
/// `ScrollProxyDebouncer`, and `PtyBandwidthGovernor`.
struct MediaCoordinator {
    renderer: MediaRenderer,
    encoder: MediaEncoderPool,
    encoded_rx: mpsc::UnboundedReceiver<RenderedMediaFrame>,
    pool: Arc<MediaDecoderPool>,
    pacer: FramePacer,
    governor: PtyBandwidthGovernor,
    governor_deferred_at: Option<Instant>,
    scroll_proxy: ScrollProxyDebouncer,
    players: HashMap<String, GifAnimationPlayer>,
    encoded: HashMap<EncodedCacheKey, CachedEncodedFrame>,
    active_slot_urls: HashSet<String>,
    pending_kitty_deletes: Vec<u32>,
    /// Active `KittyDirect` placements currently displayed on the terminal's graphics layer
    /// (`(kitty_id, screen_rect)`), tracked explicitly so moves, scrolls, media switches, GIF
    /// frame advances, modal occlusion, and HalfBlock proxy swaps immediately delete stale
    /// placements instead of stacking ghosts over text (Konsole / WezTerm).
    active_direct_placements: Vec<(u32, Rect)>,
    /// Desired `KittyDirect` placements staged during `overlay_pixel_slots` for out-of-band
    /// emission immediately after `terminal.draw(...)` (inside DEC Mode 2026 sync).
    desired_direct_placements: Vec<(u32, Rect, String)>,
    /// Set on resize, `Ctrl+L` repaint, `SIGCONT`, theme switch, or `clear_encoded` to force a
    /// clean `a=d,d=A,q=2` sweep and full redraw of visible `KittyDirect` placements.
    pending_direct_clear_all: bool,
    access_seq: u64,
    in_flight: HashSet<String>,
    failed_urls: HashMap<String, Instant>,
    decoded_tx: mpsc::UnboundedSender<DecodedOutcome>,
    decoded_rx: mpsc::UnboundedReceiver<DecodedOutcome>,
    last_slot_geom: Vec<(String, Rect, Rect)>,
    cell_px: (u16, u16),
    charset: ResolvedCharset,
    tmux_passthrough: bool,
    use_kitty_zlib: bool,
}

impl MediaCoordinator {
    #[cfg(test)]
    fn new(report: &ProbeReport) -> Self {
        Self::with_overrides(
            report,
            report.capabilities.graphics_tier,
            report.resolved_charset,
        )
    }

    fn with_overrides(
        report: &ProbeReport,
        effective_tier: GraphicsTier,
        effective_charset: ResolvedCharset,
    ) -> Self {
        let (decoded_tx, decoded_rx) = mpsc::unbounded_channel();
        let (encoder, encoded_rx) = MediaEncoderPool::with_options(
            DEFAULT_ENCODE_CONCURRENCY,
            effective_charset,
            report.tmux_passthrough_active,
        );
        let encoder = encoder.with_kitty_zlib(report.kitty_zlib_compression);
        let renderer = MediaRenderer::new(
            effective_tier,
            effective_charset,
            report.cell_pixels,
            report.tmux_passthrough_active,
        )
        .with_kitty_zlib(report.kitty_zlib_compression);
        Self {
            renderer,
            encoder,
            encoded_rx,
            // 128 MiB decoded RGBA cache prevents an 8-tile 4x2 GIF picker page from self-evicting.
            pool: Arc::new(MediaDecoderPool::new(
                DEFAULT_DECODE_CONCURRENCY,
                DEFAULT_MEDIA_CACHE_BYTES.saturating_mul(2),
                DecodeLimits::default(),
            )),
            pacer: FramePacer::from_capabilities(&report.capabilities),
            governor: PtyBandwidthGovernor::for_session(report.capabilities.over_ssh),
            governor_deferred_at: None,
            scroll_proxy: ScrollProxyDebouncer::with_default_window(),
            players: HashMap::new(),
            encoded: HashMap::new(),
            active_slot_urls: HashSet::new(),
            pending_kitty_deletes: Vec::new(),
            active_direct_placements: Vec::new(),
            desired_direct_placements: Vec::new(),
            pending_direct_clear_all: false,
            access_seq: 0,
            in_flight: HashSet::new(),
            failed_urls: HashMap::new(),
            decoded_tx,
            decoded_rx,
            last_slot_geom: Vec::new(),
            cell_px: (report.cell_pixels.0.max(1), report.cell_pixels.1.max(1)),
            charset: effective_charset,
            tmux_passthrough: report.tmux_passthrough_active,
            use_kitty_zlib: report.kitty_zlib_compression,
        }
    }

    fn uses_halfblock_images(&self) -> bool {
        self.renderer.tier() == GraphicsTier::HalfBlock
    }

    fn set_cell_pixels(&mut self, cell_px: (u16, u16)) {
        self.cell_px = (cell_px.0.max(1), cell_px.1.max(1));
        self.renderer.set_cell_pixels(self.cell_px);
    }

    fn queue_kitty_delete(&mut self, frame: &CachedEncodedFrame) {
        if frame.emitted
            && let Some(id) = frame.media.kitty_id()
        {
            // `KittyDirect` frees non-visible placements via `a=d,d=I` / `d=A` as soon as they
            // leave the screen, so only queue an eviction delete if `id` is still live on screen.
            if matches!(frame.media, RenderedMedia::KittyDirect(_))
                && !self
                    .active_direct_placements
                    .iter()
                    .any(|(active_id, _)| *active_id == id)
            {
                return;
            }
            self.pending_kitty_deletes.push(id);
        }
    }

    fn invalidate_direct_placements(&mut self) {
        if self.renderer.tier() == GraphicsTier::KittyDirect {
            self.active_direct_placements.clear();
            self.desired_direct_placements.clear();
            self.pending_direct_clear_all = true;
        }
    }

    fn drain_kitty_delete_sequences(&mut self) -> Vec<u8> {
        let need_direct_wipe = self.renderer.tier() == GraphicsTier::KittyDirect
            && (!self.active_direct_placements.is_empty() || self.pending_direct_clear_all);
        if !need_direct_wipe && self.pending_kitty_deletes.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.pending_kitty_deletes.len() * 32 + 32);
        if need_direct_wipe {
            out.extend_from_slice(kitty_delete_all_data_seq_for(self.tmux_passthrough));
            self.active_direct_placements.clear();
            self.desired_direct_placements.clear();
            self.pending_direct_clear_all = false;
            self.pending_kitty_deletes.clear();
            return out;
        }
        for id in self.pending_kitty_deletes.drain(..) {
            out.extend_from_slice(
                kitty_delete_image_data_seq_for(id, self.tmux_passthrough).as_bytes(),
            );
        }
        out
    }

    /// Build the post-`terminal.draw` escape byte stream reconciling out-of-band `KittyDirect`
    /// placements (`a=d` + cursor-positioned `a=T`) and draining any deferred `KittyPlaceholder`
    /// eviction deletes, while preserving/restoring the terminal cursor position.
    fn drain_post_draw_sequences(&mut self, cursor: Option<(u16, u16)>) -> Vec<u8> {
        use std::fmt::Write as _;

        if self.renderer.tier() != GraphicsTier::KittyDirect {
            return self.drain_kitty_delete_sequences();
        }

        let desired = std::mem::take(&mut self.desired_direct_placements);

        // If nothing is visible on the direct graphics layer, perform a clean global `d=A` sweep
        // whenever anything was previously placed or invalidated (e.g., entering HalfBlock scroll
        // proxy, opening a full-screen modal, switching channels, or resizing).
        if desired.is_empty() {
            let mut out = Vec::new();
            if !self.active_direct_placements.is_empty() || self.pending_direct_clear_all {
                out.extend_from_slice(kitty_delete_all_data_seq_for(self.tmux_passthrough));
                self.active_direct_placements.clear();
                self.pending_direct_clear_all = false;
                self.pending_kitty_deletes.clear();
            } else if !self.pending_kitty_deletes.is_empty() {
                for id in self.pending_kitty_deletes.drain(..) {
                    out.extend_from_slice(
                        kitty_delete_image_data_seq_for(id, self.tmux_passthrough).as_bytes(),
                    );
                }
            }
            return out;
        }

        let mut out = Vec::new();
        let mut deleted_ids: HashSet<u32> = HashSet::new();

        if self.pending_direct_clear_all {
            out.extend_from_slice(kitty_delete_all_data_seq_for(self.tmux_passthrough));
            self.pending_direct_clear_all = false;
            self.pending_kitty_deletes.clear();
            emit_direct_placements(&mut out, &desired, cursor);
            self.active_direct_placements = desired.into_iter().map(|(id, r, _)| (id, r)).collect();
            return out;
        }

        let desired_pairs: HashSet<(u32, Rect)> =
            desired.iter().map(|(id, r, _)| (*id, *r)).collect();
        let active_pairs: HashSet<(u32, Rect)> =
            self.active_direct_placements.iter().copied().collect();

        // Collect every active placement that disappeared, moved, resized, or changed image ID.
        let mut stale_by_id: HashMap<u32, Vec<Rect>> = HashMap::new();
        for &(id, rect) in &self.active_direct_placements {
            if !desired_pairs.contains(&(id, rect)) {
                stale_by_id.entry(id).or_default().push(rect);
            }
        }

        // Any desired placement NOT already live at the exact same `(id, rect)` — or whose `id`
        // is being deleted because another placement of that same `id` moved/disappeared — must
        // be drawn in this pass.
        let to_draw: Vec<(u32, Rect, String)> = desired
            .iter()
            .filter(|(id, rect, _)| {
                !active_pairs.contains(&(*id, *rect)) || stale_by_id.contains_key(id)
            })
            .cloned()
            .collect();

        // Split stale IDs into:
        // - `post_deletes`: replaced in-place at the EXACT same `Rect` by a *different* ID (e.g.
        //   animated GIF frame N -> N+1), deleted AFTER drawing the new frame to prevent flicker.
        // - `pre_deletes`: removed, moved, resized, or switched to a different box size, deleted
        //   BEFORE drawing new placements so old graphics never show behind or beside new ones.
        let mut pre_deletes: Vec<u32> = Vec::new();
        let mut post_deletes: Vec<u32> = Vec::new();
        for (old_id, old_rects) in &stale_by_id {
            let still_drawn_same_id = to_draw.iter().any(|(id, _, _)| id == old_id);
            let replaced_in_place = !still_drawn_same_id
                && old_rects.len() == 1
                && to_draw
                    .iter()
                    .any(|(new_id, new_rect, _)| new_id != old_id && *new_rect == old_rects[0]);
            if replaced_in_place {
                post_deletes.push(*old_id);
            } else {
                pre_deletes.push(*old_id);
            }
        }
        pre_deletes.sort_unstable();
        post_deletes.sort_unstable();

        for id in pre_deletes {
            out.extend_from_slice(
                kitty_delete_image_data_seq_for(id, self.tmux_passthrough).as_bytes(),
            );
            deleted_ids.insert(id);
        }

        if !to_draw.is_empty() {
            emit_direct_placements(&mut out, &to_draw, cursor);
        }

        for id in post_deletes {
            out.extend_from_slice(
                kitty_delete_image_data_seq_for(id, self.tmux_passthrough).as_bytes(),
            );
            deleted_ids.insert(id);
        }

        for id in self.pending_kitty_deletes.drain(..) {
            if !deleted_ids.contains(&id)
                && !desired_pairs.iter().any(|(did, _)| *did == id)
                && deleted_ids.insert(id)
            {
                let mut seq = String::new();
                let _ = write!(
                    seq,
                    "{}",
                    kitty_delete_image_data_seq_for(id, self.tmux_passthrough)
                );
                out.extend_from_slice(seq.as_bytes());
            }
        }

        self.active_direct_placements = desired.into_iter().map(|(id, r, _)| (id, r)).collect();
        out
    }

    fn clear_encoded(&mut self) {
        let old = std::mem::take(&mut self.encoded);
        for (_, entry) in old {
            self.queue_kitty_delete(&entry);
        }
        self.invalidate_direct_placements();
        self.encoder.clear_in_flight();
        self.in_flight.clear();
        self.governor_deferred_at = None;
    }

    fn scroll_settle_deadline(&self, now: Instant) -> Option<Instant> {
        if self.scroll_proxy.should_use_proxy(self.renderer.tier(), now) {
            self.scroll_proxy.settle_deadline()
        } else {
            None
        }
    }

    fn governor_retry_deadline(&self, now: Instant) -> Option<Instant> {
        self.governor_deferred_at.map(|ts| {
            let target = ts + GOVERNOR_RETRY_DELAY;
            if target <= now { now } else { target }
        })
    }

    fn remove_encoded_for_url(&mut self, key: &str) {
        let mut removed_ids = Vec::new();
        self.encoded.retain(|(u, _, _, _, _), entry| {
            if u == key {
                if entry.emitted
                    && let Some(id) = entry.media.kitty_id()
                {
                    removed_ids.push(id);
                }
                false
            } else {
                true
            }
        });
        self.pending_kitty_deletes.extend(removed_ids);
    }

    fn evict_encoded_if_full(&mut self) {
        if self.encoded.len() < MAX_ENCODED_FRAMES {
            return;
        }
        let target_len = (MAX_ENCODED_FRAMES * 3) / 4;
        let to_evict = self.encoded.len().saturating_sub(target_len).max(1);

        // Prefer evicting non-visible URLs first (oldest LRU sequence), then oldest non-poster
        // frames of visible animations, keeping visible Frame 0 posters and MRU frames intact.
        let mut candidates: Vec<(bool, bool, u64, EncodedCacheKey)> = self
            .encoded
            .iter()
            .map(|(k, v)| {
                let visible = self.active_slot_urls.contains(&k.0);
                (visible, visible && k.1 == 0, v.last_used_seq, k.clone())
            })
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

        for (_, _, _, key) in candidates.into_iter().take(to_evict) {
            if let Some(entry) = self.encoded.remove(&key) {
                self.queue_kitty_delete(&entry);
            }
        }
    }

    fn evict_keys(&mut self, evicted: &[String], app: &mut App) {
        for key in evicted {
            app.images.remove(key);
            self.players.remove(key);
            self.remove_encoded_for_url(key);
        }
    }

    fn ingest_video_frame(&mut self, frame: &bbs_core::VideoFrame, app: &mut App) {
        let rgba = RgbaFrame {
            width: frame.width,
            height: frame.height,
            delay_ms: 100,
            pixels: frame.rgba.clone(),
        };
        // Key MUST match raw `frame.stream_key` emitted by `bbs-tui/src/panes.rs` Stage `ImageSlot`.
        let key = frame.stream_key.clone();
        if self.uses_halfblock_images() {
            app.images.insert(key.clone(), rgba.clone());
        }
        let decoded = DecodedMedia::from_rgba_frames(
            key.clone(),
            Some(format!("{}.rgba", frame.stream_key)),
            frame.width,
            frame.height,
            vec![rgba],
        );
        let outcome = self.pool.insert_cached(Arc::new(decoded));
        self.evict_keys(&outcome.evicted_keys, app);
        self.remove_encoded_for_url(&key);
    }

    fn apply_decoded_outcome(&mut self, outcome: DecodedOutcome, app: &mut App) -> bool {
        let (key, maybe_media, evicted) = outcome;
        self.in_flight.remove(&key);
        self.evict_keys(&evicted, app);

        let Some(media) = maybe_media else {
            self.failed_urls.insert(key, Instant::now());
            return false;
        };
        self.failed_urls.remove(&key);
        if self.uses_halfblock_images()
            && let Some(first) = media.frame(0)
        {
            app.images.insert(key.clone(), first.clone());
        }
        if media.is_animated {
            self.players.insert(
                key.clone(),
                GifAnimationPlayer::new(Arc::clone(&media), false),
            );
        } else {
            self.players.remove(&key);
        }
        let insert_outcome = self.pool.insert_cached(media);
        self.evict_keys(&insert_outcome.evicted_keys, app);
        self.remove_encoded_for_url(&key);
        true
    }

    fn ingest_decoded(&mut self, app: &mut App) -> bool {
        let mut changed = false;
        while let Ok(outcome) = self.decoded_rx.try_recv() {
            if self.apply_decoded_outcome(outcome, app) {
                changed = true;
            }
        }
        changed
    }

    fn apply_encoded_frame(&mut self, frame: RenderedMediaFrame) {
        let Some((url, idx_str)) = frame.key.rsplit_once('\0') else {
            return;
        };
        let Ok(frame_idx) = idx_str.parse::<usize>() else {
            return;
        };
        self.evict_encoded_if_full();
        self.access_seq = self.access_seq.wrapping_add(1);
        let cache_key = (
            url.to_string(),
            frame_idx,
            frame.width_cells,
            frame.height_cells,
            frame.tier,
        );
        // Cache BEFORE checking `PtyBandwidthGovernor` so throttled frames are never re-encoded at 10 Hz.
        if let Some(prev) = self.encoded.insert(
            cache_key,
            CachedEncodedFrame {
                media: frame.media,
                is_animated: frame.is_animated,
                emitted: false,
                last_used_seq: self.access_seq,
            },
        ) {
            self.queue_kitty_delete(&prev);
        }
    }

    fn ingest_encoded(&mut self) -> bool {
        let mut changed = false;
        while let Ok(frame) = self.encoded_rx.try_recv() {
            self.apply_encoded_frame(frame);
            changed = true;
        }
        changed
    }

    fn sync_mock_gif_frames(&mut self, page: &bbs_core::GifSearchPage, app: &mut App) {
        for item in &page.items {
            if let Some(ref frames) = item.preview_rgba_frames
                && !frames.is_empty()
            {
                if self.uses_halfblock_images() {
                    app.images.insert(item.preview_url.clone(), frames[0].clone());
                }
                let decoded = DecodedMedia::from_rgba_frames(
                    item.preview_url.clone(),
                    Some(format!("{}.gif", item.id)),
                    frames[0].width,
                    frames[0].height,
                    frames.clone(),
                );
                let arc = Arc::new(decoded);
                let outcome = self.pool.insert_cached(Arc::clone(&arc));
                self.evict_keys(&outcome.evicted_keys, app);
                if arc.is_animated {
                    self.players.insert(
                        item.preview_url.clone(),
                        GifAnimationPlayer::new(arc, false),
                    );
                }
            }
        }
    }

    fn request_missing_slots(
        &mut self,
        slots: &[ImageSlot],
        services: &RuntimeServices,
        app: &mut App,
    ) {
        let now = Instant::now();
        self.failed_urls
            .retain(|_, failed_at| now.saturating_duration_since(*failed_at) < FAILED_URL_COOLDOWN);

        for slot in slots {
            // Local file preview inside the `Alt+A` attachment browser (`file://<path>`).
            if let Some(local_path) = slot.url.strip_prefix("file://") {
                if self.pool.get_cached(&slot.url).is_some()
                    || self.in_flight.contains(&slot.url)
                    || self.failed_urls.contains_key(&slot.url)
                {
                    continue;
                }
                self.in_flight.insert(slot.url.clone());
                let pool = Arc::clone(&self.pool);
                let tx = self.decoded_tx.clone();
                let url = slot.url.clone();
                let path = std::path::PathBuf::from(local_path);
                tokio::spawn(async move {
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("preview.bin")
                        .to_string();
                    let (result, evicted) = match tokio::fs::metadata(&path).await {
                        Ok(meta) if meta.is_file() && meta.len() <= 32 * 1024 * 1024 => {
                            match tokio::fs::read(&path).await {
                                Ok(bytes) => {
                                    match pool
                                        .decode_and_cache(url.clone(), bytes, Some(name))
                                        .await
                                    {
                                        Ok((decoded, evicted)) => (Some(decoded), evicted),
                                        Err(_) => (None, Vec::new()),
                                    }
                                }
                                Err(_) => (None, Vec::new()),
                            }
                        }
                        _ => (None, Vec::new()),
                    };
                    let _ = tx.send((url, result, evicted));
                });
                continue;
            }
            // Inline video stream keys (e.g. `guild:...` / `call:...`) are populated directly by
            // `ingest_video_frame` and must never be HTTP-fetched or replaced with mock previews.
            if !slot.url.starts_with("http://") && !slot.url.starts_with("https://") {
                continue;
            }
            if self.pool.get_cached(&slot.url).is_some()
                || self.in_flight.contains(&slot.url)
                || self.failed_urls.contains_key(&slot.url)
            {
                continue;
            }
            self.in_flight.insert(slot.url.clone());

            if let Some(ref rest) = services.rest_client {
                let rest = Arc::clone(rest);
                let pool = Arc::clone(&self.pool);
                let tx = self.decoded_tx.clone();
                let url = slot.url.clone();
                tokio::spawn(async move {
                    let (result, evicted) = fetch_and_decode_with_fallback(&rest, &pool, &url).await;
                    // Always notify completion so failed fetches release `in_flight` and enter cooldown.
                    let _ = tx.send((url, result, evicted));
                });
            } else {
                // Offline mock mode: synthesize a crisp deterministic preview frame so pixel tiers render offline.
                let frame = synthesize_mock_preview_frame(&slot.url, 32, 24);
                if self.uses_halfblock_images() {
                    app.images.insert(slot.url.clone(), frame.clone());
                }
                let decoded = DecodedMedia::from_rgba_frames(
                    slot.url.clone(),
                    Some("mock-preview.png".to_string()),
                    frame.width,
                    frame.height,
                    vec![frame],
                );
                let outcome = self.pool.insert_cached(Arc::new(decoded));
                self.evict_keys(&outcome.evicted_keys, app);
                self.in_flight.remove(&slot.url);
            }
        }
    }

    fn tick_animations(&mut self, slots: &[ImageSlot], app: &mut App, now: Instant) -> bool {
        let mut any_changed = false;
        let halfblock = self.uses_halfblock_images();
        for slot in slots {
            // Tick ANY visible slot that decoded with animation frames (GIF or animated WebP),
            // even if the slot's URL lacked a `.gif` suffix.
            if let Some(player) = self.players.get_mut(&slot.url) {
                player.set_focused(slot.focused);
                if player.tick(now, &self.pacer).is_some() {
                    if halfblock && let Some(frame) = player.current_frame() {
                        app.images.insert(slot.url.clone(), frame.clone());
                    }
                    any_changed = true;
                }
            }
        }
        any_changed
    }

    fn enqueue_encode_frame(
        &self,
        url: &str,
        media: &DecodedMedia,
        frame_idx: usize,
        encode_w: u16,
        encode_h: u16,
        target_tier: GraphicsTier,
    ) {
        let Some(rgba) = media.frame(frame_idx) else {
            return;
        };
        // Enqueue off-main-thread encoding via `MediaEncoderPool` (deduplicated per
        // `(job_key, width, height, tier)` so `terminal.draw` never stalls).
        let stable_job_key = format!("{url}\0{frame_idx}");
        let mut req = MediaEncodeRequest::new(
            stable_job_key,
            Arc::new(rgba.clone()),
            encode_w,
            encode_h,
            target_tier,
            self.cell_px,
        );
        // `bbs-tui`'s `image_box` already avoids upscaling chat attachments past native
        // pixels, while GIF picker tiles & downscaled proxies should fill their box cleanly.
        req.fit = MediaFitMode::ScaleToFit;
        req.charset = self.charset;
        req.tmux_passthrough = self.tmux_passthrough;
        req.use_kitty_zlib = self.use_kitty_zlib;
        req.title = media.title.clone();
        req.is_animated = media.is_animated;

        let _ = self.encoder.enqueue_request(req);
    }

    fn overlay_pixel_slots(
        &mut self,
        slots: &[ImageSlot],
        buf: &mut ratatui::buffer::Buffer,
        is_resizing: bool,
        now: Instant,
    ) {
        self.desired_direct_placements.clear();

        if matches!(
            self.renderer.tier(),
            GraphicsTier::HalfBlock | GraphicsTier::TextTagOnly
        ) {
            return;
        }

        self.active_slot_urls.clear();
        for slot in slots {
            self.active_slot_urls.insert(slot.url.clone());
        }

        // Compare ONLY geometry `(url, rect, visible)` — NOT `focused` — so moving selection
        // never triggers a spurious 150 ms HalfBlock scroll-proxy flash.
        let current_geom: Vec<(String, Rect, Rect)> = slots
            .iter()
            .map(|s| (s.url.clone(), s.rect, s.visible))
            .collect();
        if current_geom != self.last_slot_geom {
            self.scroll_proxy.on_scroll(now);
            self.last_slot_geom = current_geom;
        }
        let use_proxy = is_resizing
            || self
                .scroll_proxy
                .should_use_proxy(self.renderer.tier(), now);
        let target_tier = if use_proxy {
            GraphicsTier::HalfBlock
        } else {
            self.renderer.tier()
        };

        let mut any_deferred = false;

        for slot in slots {
            if slot.visible.width == 0 || slot.visible.height == 0 {
                continue;
            }
            let Some(media) = self.pool.get_cached(&slot.url) else {
                continue;
            };
            let frame_idx = self
                .players
                .get(&slot.url)
                .map_or(0, GifAnimationPlayer::frame_index);

            // On KittyPlaceholder, encode ONCE at full `slot.rect` dimensions and slice vertically
            // via `clip_top` row diacritics — zero re-encode and zero re-upload while scrolling!
            let (encode_w, encode_h, skip_rows) = if target_tier == GraphicsTier::KittyPlaceholder {
                (
                    slot.rect.width.max(slot.visible.width),
                    slot.rect.height.max(slot.visible.height),
                    slot.clip_top,
                )
            } else {
                (slot.visible.width, slot.visible.height, 0)
            };

            let key: EncodedCacheKey = (
                slot.url.clone(),
                frame_idx,
                encode_w,
                encode_h,
                target_tier,
            );

            self.access_seq = self.access_seq.wrapping_add(1);
            let seq = self.access_seq;

            let mut rendered_current = false;
            if let Some(entry) = self.encoded.get_mut(&key) {
                entry.last_used_seq = seq;
                if !entry.emitted {
                    let est = entry.media.estimated_pty_bytes();
                    // Frame 0 is the poster frame needed so the user sees the image/GIF at all;
                    // meter it with static token-bucket debt so SSH / multi-tile GIF grids never
                    // permanently starve initial frames.
                    let meter_as_anim = entry.is_animated && frame_idx > 0;
                    if self.governor.can_emit_for(est, meter_as_anim, now) {
                        self.governor.record_emitted(est, now);
                        entry.emitted = true;
                    } else {
                        any_deferred = true;
                    }
                }
                if entry.emitted {
                    render_or_stage_slot_media(
                        &entry.media,
                        slot.visible,
                        skip_rows,
                        buf,
                        &mut self.desired_direct_placements,
                    );
                    rendered_current = true;
                }
            } else {
                self.enqueue_encode_frame(&slot.url, &media, frame_idx, encode_w, encode_h, target_tier);
            }

            if rendered_current {
                // 1-frame lookahead pre-encoding for focused animated GIFs so Frame N+1 is already
                // encoded in `self.encoded` before the next tick arrives (zero swap latency/flicker).
                if slot.focused
                    && media.is_animated
                    && media.frame_count() > 1
                    && target_tier == self.renderer.tier()
                {
                    let next_idx = (frame_idx + 1) % media.frame_count();
                    let next_key = (
                        slot.url.clone(),
                        next_idx,
                        encode_w,
                        encode_h,
                        target_tier,
                    );
                    if !self.encoded.contains_key(&next_key) {
                        self.enqueue_encode_frame(
                            &slot.url,
                            &media,
                            next_idx,
                            encode_w,
                            encode_h,
                            target_tier,
                        );
                    }
                }
                continue;
            }

            // While the requested frame is encoding off-thread or waiting for the animation
            // bandwidth budget, keep holding the MOST RECENTLY displayed frame at the EXACT same
            // tier — never an arbitrary `HashMap::iter().find()` bucket (which strobes backwards
            // to Frame 0 / earlier frames on every tick).
            if let Some((_, fallback)) = self
                .encoded
                .iter()
                .filter(|((u, _, w, h, t), v)| {
                    u == &slot.url
                        && *w == encode_w
                        && *h == encode_h
                        && *t == target_tier
                        && v.emitted
                })
                .max_by_key(|(_, v)| v.last_used_seq)
            {
                render_or_stage_slot_media(
                    &fallback.media,
                    slot.visible,
                    skip_rows,
                    buf,
                    &mut self.desired_direct_placements,
                );
            }
        }

        self.governor_deferred_at = if any_deferred { Some(now) } else { None };
    }
}

/// Render `media` into `buf` for cell-backed tiers (`KittyPlaceholder`, `HalfBlock`, `Sixel`,
/// `ITerm2`, `TextTag`), or blank `slot_visible` cleanly and stage out-of-band emission for
/// `KittyDirect` (Konsole / WezTerm) so Ratatui's cell diff and cursor tracker never desync.
fn render_or_stage_slot_media(
    media: &RenderedMedia,
    slot_visible: Rect,
    skip_rows: u16,
    buf: &mut ratatui::buffer::Buffer,
    desired_direct: &mut Vec<(u32, Rect, String)>,
) {
    if let RenderedMedia::KittyDirect(direct) = media {
        for y in slot_visible.top()..slot_visible.bottom() {
            for x in slot_visible.left()..slot_visible.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    let bg = cell.bg;
                    cell.reset();
                    cell.set_bg(bg);
                }
            }
        }
        if direct.size.width > 0 && direct.size.height > 0 {
            let draw_w = slot_visible.width.min(direct.size.width);
            let draw_h = slot_visible.height.min(direct.size.height);
            let render_area = Rect::new(slot_visible.x, slot_visible.y, draw_w, draw_h);
            desired_direct.push((direct.id, render_area, direct.payload.clone()));
        }
    } else {
        let widget = MediaWidget::new(media).with_skip_rows(skip_rows);
        ratatui::widgets::Widget::render(widget, slot_visible, buf);
    }
}

/// Emit cursor-positioned `KittyDirect` APC placements wrapped in DECSC/DECRC (`\x1b7` .. `\x1b8`)
/// plus explicit cursor restoration when `cursor` is `Some((x, y))`.
fn emit_direct_placements(
    out: &mut Vec<u8>,
    placements: &[(u32, Rect, String)],
    cursor: Option<(u16, u16)>,
) {
    use std::fmt::Write as _;

    out.extend_from_slice(b"\x1b7");
    let mut cup = String::with_capacity(16);
    for (_, rect, payload) in placements {
        cup.clear();
        let row = u32::from(rect.y) + 1;
        let col = u32::from(rect.x) + 1;
        let _ = write!(cup, "\x1b[{row};{col}H");
        out.extend_from_slice(cup.as_bytes());
        out.extend_from_slice(payload.as_bytes());
    }
    out.extend_from_slice(b"\x1b8");
    if let Some((cx, cy)) = cursor {
        cup.clear();
        let row = u32::from(cy) + 1;
        let col = u32::from(cx) + 1;
        let _ = write!(cup, "\x1b[{row};{col}H");
        out.extend_from_slice(cup.as_bytes());
    }
}

/// Remove `format=webp` from a Discord proxy URL as a fallback when WebP transcoding fails
/// (for instance on exotic `.svg` or edge-case CDN assets).
fn strip_webp_format_param(url: &str) -> Option<String> {
    let (before_frag, frag) = match url.find('#') {
        Some(idx) => (&url[..idx], Some(&url[idx..])),
        None => (url, None),
    };
    let (base, query) = before_frag.split_once('?')?;
    let mut removed = false;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            if pair.eq_ignore_ascii_case("format=webp") {
                removed = true;
                false
            } else {
                !pair.is_empty()
            }
        })
        .collect();
    if !removed {
        return None;
    }
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push_str(f);
    }
    Some(out)
}

fn redacted_url_host(url: &str) -> &str {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("unknown")
}

async fn fetch_and_decode_with_fallback(
    rest: &bbs_protocol::DiscordRestClient,
    pool: &MediaDecoderPool,
    cache_url: &str,
) -> (Option<Arc<DecodedMedia>>, Vec<String>) {
    let name = cache_url
        .rsplit('/')
        .next()
        .unwrap_or("image.bin")
        .split('?')
        .next()
        .unwrap_or("image.bin")
        .to_string();

    let mut attempts = vec![cache_url.to_string()];
    if let Some(fallback) = strip_webp_format_param(cache_url) {
        attempts.push(fallback);
    }

    for (idx, attempt_url) in attempts.iter().enumerate() {
        match rest.fetch_attachment_bytes(attempt_url).await {
            Ok((bytes, _)) => {
                match pool
                    .decode_and_cache(cache_url.to_string(), bytes, Some(name.clone()))
                    .await
                {
                    Ok((decoded, evicted)) => return (Some(decoded), evicted),
                    Err(err) => {
                        warn!(
                            host = redacted_url_host(attempt_url),
                            attempt = idx + 1,
                            error = %err,
                            "media decode failed"
                        );
                    }
                }
            }
            Err(err) => {
                warn!(
                    host = redacted_url_host(attempt_url),
                    attempt = idx + 1,
                    error = %err,
                    "media fetch failed"
                );
            }
        }
    }

    (None, Vec::new())
}

fn synthesize_mock_preview_frame(seed_str: &str, width: u32, height: u32) -> RgbaFrame {
    let seed: u32 = seed_str
        .bytes()
        .fold(17u32, |acc, b| acc.wrapping_mul(31).wrapping_add(u32::from(b)));
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 8 + (seed & 0xFF)) % 256) as u8;
            let g = ((y * 10 + ((seed >> 8) & 0xFF)) % 256) as u8;
            let b = (((x + y) * 6 + ((seed >> 16) & 0xFF)) % 256) as u8;
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
    }
    RgbaFrame {
        width,
        height,
        delay_ms: 120,
        pixels,
    }
}

/// Build [`ProbeOptions`] by merging CLI overrides with persisted [`AppConfig`].
#[must_use]
pub fn build_probe_options(cli: &Cli, app_cfg: &AppConfig) -> ProbeOptions {
    let charset_override = cli
        .charset
        .map(CharsetMode::from)
        .or_else(|| app_cfg.parsed_charset())
        .unwrap_or(CharsetMode::Auto);
    let graphics_override = cli
        .graphics
        .and_then(|g| g.to_tier_override())
        .or_else(|| app_cfg.parsed_graphics());
    let color_depth_override = cli
        .color
        .and_then(|c| c.to_depth_override())
        .or_else(|| app_cfg.parsed_color_depth());

    ProbeOptions {
        geometry_override: cli.geometry,
        charset_override,
        graphics_override,
        color_depth_override,
        tmux_passthrough: cli.tmux_passthrough,
        skip_active_probe: cli.no_probe || cli.headless_smoke,
        ..ProbeOptions::default()
    }
}

/// Build resolved [`TuiConfig`] from a [`ProbeReport`], [`TerminalEnv`], [`AppConfig`], and [`Cli`].
#[must_use]
pub fn build_tui_config(
    report: &ProbeReport,
    env: &TerminalEnv,
    app_cfg: &AppConfig,
    cli: &Cli,
) -> TuiConfig {
    let mut cfg = TuiConfig::from_capabilities(
        &report.capabilities,
        env.locale_is_utf8(),
        env.term.as_deref(),
    );

    if let Some(charset_arg) = cli.charset {
        cfg.charset = CharsetMode::from(charset_arg)
            .resolve_with_vt(env.locale_is_utf8(), env.is_linux_vt());
    } else if report.vt_safe_charset && app_cfg.parsed_charset().is_none() {
        cfg.charset = ResolvedCharset::VtSafe;
    }

    if let Some(graphics) = cli
        .graphics
        .and_then(|g| g.to_tier_override())
        .or_else(|| app_cfg.parsed_graphics())
    {
        cfg.graphics = graphics;
    }
    if cfg.charset == ResolvedCharset::Ascii7Bit {
        cfg.graphics = GraphicsTier::TextTagOnly;
    }
    if let Some(depth) = cli
        .color
        .and_then(|c| c.to_depth_override())
        .or_else(|| app_cfg.parsed_color_depth())
    {
        cfg.depth = depth;
    }

    cfg.lcd_a02 = cli.lcd_a02 || app_cfg.lcd_a02;
    cfg.frame = app_cfg.parsed_frame_style();
    cfg.gradient_borders = app_cfg.gradient_borders && !cfg.low_bandwidth;
    cfg.ctrl_k = app_cfg.ctrl_k;
    cfg.max_decks = app_cfg.max_decks.clamp(1, 3);
    cfg.prefer_inline_video = app_cfg.prefer_inline_video;
    cfg.inline_video_low_tier = app_cfg.inline_video_low_tier;
    cfg.inline_video_ssh = app_cfg.inline_video_ssh;
    cfg.cell_px = report.cell_pixels;
    cfg.theme = cli.theme.clone().unwrap_or_else(|| app_cfg.theme.clone());
    cfg
}

/// Apply the requested theme (by exact label or slug) from the discovered [`ThemeCatalog`].
fn apply_initial_theme(app: &mut App, catalog: &ThemeCatalog, requested: &str) {
    if let Some(idx) = catalog.position(requested)
        && let Ok(spec) = catalog.load(idx)
    {
        app.cfg.theme = spec.name.clone();
        app.set_theme(spec);
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Clear a fullscreen Ratatui terminal and reset its diff back-buffer without issuing a blocking
/// `CSI 6n` DSR cursor-position query on stdin.
///
/// In `ratatui 0.30`, [`Terminal::clear`] queries `backend.get_cursor_position()`, which crashes
/// on TTYs that do not answer DSR (serial/LCD/dumb/slow SSH/real PTYs) and races with
/// `crossterm::event::EventStream`. Calling [`Terminal::resize`] on a fullscreen viewport runs
/// `clear_region(ClearType::All)` and resets the previous buffer directly with zero stdin I/O.
fn clear_fullscreen_without_dsr<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
) -> std::result::Result<(), B::Error> {
    let size = terminal.size()?;
    terminal.resize(Rect::from((ratatui::layout::Position::ORIGIN, size)))
}

/// Run the full integrated interactive TUI runtime (`--mock-demo` or live Discord mode).
pub async fn run_interactive(
    cli: &Cli,
    config_path: &Path,
    mut app_cfg: AppConfig,
    api_secrets: OptionalApiSecrets,
) -> Result<()> {
    ensure_interactive_tty()?;

    // 1. Install panic hook BEFORE touching raw mode or alternate screen.
    install_panic_hook();

    // 2. Startup capability & geometry probe.
    let env = TerminalEnv::from_process();
    let probe_opts = build_probe_options(cli, &app_cfg);
    let probe_report = probe_terminal_async(probe_opts)
        .await
        .context("terminal capability probe failed")?;

    let tui_cfg = build_tui_config(&probe_report, &env, &app_cfg, cli);

    // 3. Enter RAII TtyGuard and subscribe to POSIX signals (`SIGWINCH`, `SIGCONT`, `SIGTERM`, `SIGHUP`).
    let mut guard_cfg = TtyGuardConfig::from_probe(&probe_report);
    guard_cfg.enable_mouse = guard_cfg.enable_mouse
        && tui_cfg.charset != ResolvedCharset::Ascii7Bit
        && probe_report.capabilities.geometry.cols >= 24
        && probe_report.capabilities.geometry.rows > 4;
    let mut tty_guard =
        TtyGuard::enter(guard_cfg).context("failed to initialize raw terminal guard")?;
    #[cfg(unix)]
    let mut signal_rx = bbs_runtime_term::spawn_signal_listener()
        .context("failed to start POSIX signal listener")?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("failed to construct Ratatui terminal")?;
    clear_fullscreen_without_dsr(&mut terminal)?;

    // 4. Construct either mock or live services (running interactive QR/Token login if needed).
    let (mut services, mut backend_rx) = if cli.mock_demo {
        let pair = RuntimeServices::build_mock();
        pair.0.seed_mock_state().await?;
        pair
    } else {
        let keyring = OsKeyringStore::new();
        let fingerprint = default_fingerprint()?;
        let auth = match try_resolve_stored_token(&keyring, cli.import_discordo_keyring)? {
            Some(resolved) => resolved,
            None => {
                let Some(logged_in) = run_interactive_login(
                    &mut terminal,
                    fingerprint.clone(),
                    tui_cfg.charset,
                    &keyring,
                )
                .await?
                else {
                    return Ok(());
                };
                logged_in
            }
        };
        tracing::info!(origin = ?auth.origin, "starting live Discord session");
        clear_fullscreen_without_dsr(&mut terminal)?;
        RuntimeServices::build_live(auth.token, &app_cfg, &api_secrets, fingerprint).await?
    };

    // 5. Initialize TUI model + theme catalog + media coordinator + 100 ms resize debouncer.
    let theme_dirs = ThemeDirs::from_env();
    let catalog = ThemeCatalog::discover(&theme_dirs);
    let mut app = App::new(tui_cfg.clone());
    app.utc_offset_min = detect_local_utc_offset_minutes();
    app.show_sidebar = app_cfg.show_sidebar;
    app.show_members = app_cfg.show_members;
    app.theme_dirs = theme_dirs;
    apply_initial_theme(&mut app, &catalog, &tui_cfg.theme);

    let mut persisted_theme = app.theme().name().to_string();
    let mut last_rendered_theme = persisted_theme.clone();
    let mut media =
        MediaCoordinator::with_overrides(&probe_report, tui_cfg.graphics, tui_cfg.charset);
    let mut debouncer = ResizeDebouncer::with_default_window(probe_report.capabilities.geometry);
    let sync_output = probe_report.capabilities.synchronized_output;
    let osc52 = probe_report.capabilities.osc52_clipboard;
    let mut term_events = EventStream::new();
    let mut tick_interval = tokio::time::interval(Duration::from_millis(100));
    let mut tick_count = 0u64;
    let mut ptt_held = false;
    let mut should_quit = false;

    while !should_quit {
        let now = Instant::now();
        media.ingest_decoded(&mut app);
        media.ingest_encoded();

        // When the rendered theme changes (including live preview in F2/Ctrl+T), Ratatui repaints
        // cell backgrounds everywhere — invalidate direct placements so they redraw cleanly on top.
        if app.theme().name() != last_rendered_theme {
            last_rendered_theme = app.theme().name().to_string();
            media.invalidate_direct_placements();
        }

        // Emit frame wrapped in DEC Mode 2026 synchronized output when supported.
        if sync_output {
            let mut out = io::stdout();
            let _ = out.write_all(bbs_runtime_term::tty_guard::BEGIN_SYNC_OUTPUT_SEQ);
            let _ = out.flush();
        }

        let mut final_cursor: Option<(u16, u16)> = None;
        terminal.draw(|frame| {
            let area = frame.area();
            let cursor = app.render_buffer(area, frame.buffer_mut());
            final_cursor = cursor;
            let slots = app.image_slots().to_vec();
            media.overlay_pixel_slots(&slots, frame.buffer_mut(), debouncer.is_debouncing(), now);
            if let Some((x, y)) = cursor {
                frame.set_cursor_position(ratatui::layout::Position::new(x, y));
            }
        })?;

        // Flush post-draw Kitty sequences AFTER `terminal.draw` (and before closing DEC Mode 2026):
        // - `KittyPlaceholder`: deferred `a=d,d=I,i=<id>,q=2` eviction deletes after placeholders clear.
        // - `KittyDirect` (Konsole / WezTerm): stale placement deletes + cursor-positioned `a=T`
        //   placements with cursor restoration, completely out-of-band from Ratatui's cell diff.
        let post_draw = media.drain_post_draw_sequences(final_cursor);
        if sync_output || !post_draw.is_empty() {
            let mut out = io::stdout();
            if !post_draw.is_empty() {
                let _ = out.write_all(&post_draw);
            }
            if sync_output {
                let _ = out.write_all(bbs_runtime_term::tty_guard::END_SYNC_OUTPUT_SEQ);
            }
            let _ = out.flush();
        }

        let current_slots = app.image_slots().to_vec();
        media.request_missing_slots(&current_slots, &services, &mut app);

        // Persist theme changes committed via the F2 / Ctrl+T theme picker.
        if app.theme().name() != persisted_theme && app.cfg.theme == app.theme().name() {
            persisted_theme = app.theme().name().to_string();
            app_cfg.theme = persisted_theme.clone();
            if let Err(err) = save_config(config_path, &app_cfg) {
                warn!(error = %err, "failed to persist theme change to config.toml");
            }
        }

        let mut effects: Vec<Effect> = Vec::new();
        let debounce_deadline = debouncer.next_deadline();
        let debounce_sleep = async move {
            match debounce_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let scroll_settle_deadline = media.scroll_settle_deadline(Instant::now());
        let scroll_settle_sleep = async move {
            match scroll_settle_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let governor_retry_deadline = media.governor_retry_deadline(Instant::now());
        let governor_retry_sleep = async move {
            match governor_retry_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };

        let sig_recv = async {
            #[cfg(unix)]
            {
                signal_rx.recv().await
            }
            #[cfg(not(unix))]
            {
                std::future::pending::<Option<TerminalSignal>>().await
            }
        };

        tokio::select! {
            biased;
            maybe_sig = sig_recv => {
                match maybe_sig {
                    Some(TerminalSignal::Resize(geom)) => {
                        if let Some(px) = geom.cell_pixels() {
                            app.cfg.cell_px = px;
                            media.set_cell_pixels(px);
                        }
                        media.invalidate_direct_placements();
                        debouncer.on_resize_now(geom);
                        effects.extend(app.handle_resize(geom.cols, geom.rows));
                    }
                    Some(TerminalSignal::Continued(geom)) => {
                        if let Ok(resume) = tty_guard.resume_after_sigcont() {
                            debouncer.commit_immediate(resume.geometry);
                            media.clear_encoded();
                            let _ = clear_fullscreen_without_dsr(&mut terminal);
                            effects.extend(app.handle_resize(resume.geometry.cols, resume.geometry.rows));
                        } else {
                            debouncer.commit_immediate(geom);
                            let _ = clear_fullscreen_without_dsr(&mut terminal);
                        }
                        if app.store.connection != bbs_core::ConnectionState::Ready
                            && let Some(ref gw) = services.gateway
                        {
                            let _ = gw.reconnect_now();
                        }
                    }
                    Some(TerminalSignal::Terminate) => {
                        should_quit = true;
                    }
                    None => {}
                }
            }
            maybe_term = term_events.next() => {
                match maybe_term {
                    Some(Ok(Event::Key(raw_key))) => {
                        handle_interactive_key(
                            raw_key,
                            &mut app,
                            &app_cfg,
                            &services,
                            &mut ptt_held,
                            osc52,
                            &mut effects,
                        );
                    }
                    Some(Ok(Event::Mouse(mouse_ev))) => {
                        effects.extend(app.handle_mouse(mouse_ev));
                    }
                    Some(Ok(Event::Paste(text))) => {
                        handle_terminal_paste(&mut app, &text, &mut effects);
                    }
                    Some(Ok(Event::FocusLost)) => {
                        if ptt_held {
                            ptt_held = false;
                            services.set_ptt_active(false);
                        }
                    }
                    Some(Ok(Event::Resize(cols, rows))) => {
                        let geom = query_stdout_winsize()
                            .unwrap_or_else(|| ViewportGeometry::new(cols, rows));
                        if let Some(px) = geom.cell_pixels() {
                            app.cfg.cell_px = px;
                            media.set_cell_pixels(px);
                        }
                        media.invalidate_direct_placements();
                        debouncer.on_resize_now(geom);
                        effects.extend(app.handle_resize(cols, rows));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        should_quit = true;
                    }
                }
            }
            maybe_ev = backend_rx.recv() => {
                if let Some(ev) = maybe_ev {
                    match &ev {
                        BackendEvent::VideoFrameReceived(frame) => {
                            media.ingest_video_frame(frame, &mut app);
                        }
                        BackendEvent::GifSearchResults { page, .. } => {
                            media.sync_mock_gif_frames(page, &mut app);
                        }
                        _ => {}
                    }
                    effects.extend(app.handle_event(ev));
                }
            }
            maybe_decoded = media.decoded_rx.recv() => {
                if let Some(outcome) = maybe_decoded {
                    let _ = media.apply_decoded_outcome(outcome, &mut app);
                }
            }
            maybe_encoded = media.encoded_rx.recv() => {
                if let Some(frame) = maybe_encoded {
                    media.apply_encoded_frame(frame);
                }
            }
            () = debounce_sleep => {
                if let Some(settled) = debouncer.poll_settled_now() {
                    if let Some(px) = settled.geometry.cell_pixels() {
                        app.cfg.cell_px = px;
                        media.set_cell_pixels(px);
                    }
                    media.clear_encoded();
                }
            }
            () = scroll_settle_sleep => {}
            () = governor_retry_sleep => {}
            _ = tick_interval.tick() => {
                tick_count = tick_count.saturating_add(1);
                let now_tick = Instant::now();
                effects.extend(app.tick(current_unix_ms()));
                let slots = app.image_slots().to_vec();
                let _ = media.tick_animations(&slots, &mut app, now_tick);

                // In --mock-demo, animate deterministic voice VU levels and SMPTE test cards.
                if let Some(ref mv) = services.mock_voice {
                    let _ = mv.step_audio_levels(tick_count);
                }
                if tick_count.is_multiple_of(3)
                    && let Some(ref mvid) = services.mock_video
                {
                    for key in [mock_ids::STREAM_RETRONET, mock_ids::STREAM_GROUP_DM] {
                        if mvid.active_sink(key).ok().flatten() == Some(VideoSinkKind::InlineTerminal) {
                            let _ = mvid.emit_test_frame(key, 64, 36);
                        }
                    }
                }
            }
        }

        if ptt_held && app.store.voice.is_none() {
            ptt_held = false;
            services.set_ptt_active(false);
        }
        drain_platform_requests(&mut app, osc52);

        // Execute returned TUI Effects.
        for effect in effects {
            match effect {
                Effect::Action(UiAction::Quit) | Effect::Quit => {
                    should_quit = true;
                }
                Effect::Action(UiAction::SwitchTheme(name)) => {
                    let fresh_catalog = ThemeCatalog::discover(&app.theme_dirs);
                    if let Some(idx) = fresh_catalog.position(&name)
                        && let Ok(spec) = fresh_catalog.load(idx)
                    {
                        app.cfg.theme = spec.name.clone();
                        app.set_theme(spec);
                        persisted_theme = app.theme().name().to_string();
                        app_cfg.theme = persisted_theme.clone();
                        let _ = save_config(config_path, &app_cfg);
                    }
                }
                Effect::Action(action) => {
                    services.dispatch_action(action);
                }
                Effect::Redraw => {
                    let _ = tty_guard.refresh_modes();
                    media.clear_encoded();
                    let _ = clear_fullscreen_without_dsr(&mut terminal);
                    if app.store.connection != bbs_core::ConnectionState::Ready
                        && let Some(ref gw) = services.gateway
                    {
                        let _ = gw.reconnect_now();
                    }
                }
                Effect::Suspend => {
                    if let Ok(resume) = tty_guard.suspend() {
                        debouncer.commit_immediate(resume.geometry);
                        media.clear_encoded();
                        let _ = clear_fullscreen_without_dsr(&mut terminal);
                        let _ = app.handle_resize(resume.geometry.cols, resume.geometry.rows);
                    }
                }
                Effect::ExternalEditor(initial) => {
                    if let Ok((maybe_edited, resume)) = run_external_editor(&mut tty_guard, &initial)
                    {
                        if let Some(edited) = maybe_edited {
                            app.set_composer_text(&edited);
                        }
                        debouncer.commit_immediate(resume.geometry);
                        media.clear_encoded();
                        let _ = clear_fullscreen_without_dsr(&mut terminal);
                    }
                }
                Effect::SendAsFile {
                    channel_id,
                    content,
                    reply_to,
                } => {
                    services.dispatch_send_as_file(channel_id, content, reply_to);
                }
                Effect::PasteClipboard => {
                    let clip_res = tokio::time::timeout(
                        Duration::from_millis(1500),
                        tokio::task::spawn_blocking(read_clipboard_payload),
                    )
                    .await;
                    match clip_res {
                        Ok(Ok(Ok(Some(ClipboardPayload::ImageFile(path))))) => {
                            let _ = app.stage_attachment(path.to_string_lossy().into_owned());
                            if !app.has_modal() {
                                app.mode = Mode::Insert;
                            }
                        }
                        Ok(Ok(Ok(Some(ClipboardPayload::Files(paths))))) => {
                            for path in paths {
                                let _ = app.stage_attachment(path.to_string_lossy().into_owned());
                            }
                            if !app.has_modal() {
                                app.mode = Mode::Insert;
                            }
                        }
                        Ok(Ok(Ok(Some(ClipboardPayload::Text(text))))) => {
                            let mut extra = Vec::new();
                            handle_terminal_paste(&mut app, &text, &mut extra);
                        }
                        Ok(Ok(Ok(None))) => {
                            let _ = app.handle_event(BackendEvent::ErrorBanner {
                                scope: "clipboard".to_string(),
                                message: "System clipboard is empty.".to_string(),
                                recoverable: true,
                            });
                        }
                        Ok(Ok(Err(err))) => {
                            let _ = app.handle_event(BackendEvent::ErrorBanner {
                                scope: "clipboard".to_string(),
                                message: err.to_string(),
                                recoverable: true,
                            });
                        }
                        _ => {
                            let _ = app.handle_event(BackendEvent::ErrorBanner {
                                scope: "clipboard".to_string(),
                                message: "Clipboard read timed out.".to_string(),
                                recoverable: true,
                            });
                        }
                    }
                }
                Effect::Bell => {
                    let mut out = io::stdout();
                    let _ = out.write_all(b"\x07");
                    let _ = out.flush();
                }
            }
        }
    }

    media.clear_encoded();
    let final_deletes = media.drain_kitty_delete_sequences();
    if !final_deletes.is_empty() {
        let mut out = io::stdout();
        let _ = out.write_all(&final_deletes);
        let _ = out.flush();
    }
    cleanup_managed_clipboard_temps_for_pid();
    services.shutdown().await;
    drop(terminal);
    let _ = tty_guard.restore();
    Ok(())
}

fn handle_terminal_paste(app: &mut App, text: &str, effects: &mut Vec<Effect>) {
    if !app.has_modal() {
        let dropped = extract_dropped_file_paths(text);
        if !dropped.is_empty() {
            for path in dropped {
                let _ = app.stage_attachment(path.to_string_lossy().into_owned());
            }
            app.mode = Mode::Insert;
            return;
        }
    }
    effects.extend(app.handle_paste(text));
}

fn handle_interactive_key(
    raw_key: crossterm::event::KeyEvent,
    app: &mut App,
    app_cfg: &AppConfig,
    services: &RuntimeServices,
    ptt_held: &mut bool,
    osc52: bool,
    effects: &mut Vec<Effect>,
) {
    let key = normalize_key_event(raw_key);
    let ptt_enabled = app_cfg.voice.resolved_input_mode() == InputMode::PushToTalk;

    if ptt_enabled
        && matches_ptt_key(key.code, &app_cfg.voice.ptt_key)
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
    {
        if key.kind == KeyEventKind::Release {
            if *ptt_held {
                *ptt_held = false;
                services.set_ptt_active(false);
            }
            return;
        }
        let allow_intercept = matches!(key.code, KeyCode::F(_))
            || (app.mode == Mode::Normal && !app.has_modal());
        if allow_intercept && app.store.voice.is_some() {
            if !*ptt_held {
                *ptt_held = true;
                services.set_ptt_active(true);
            }
            return;
        }
    }

    // Optional Shift-free clipboard / URL convenience chords in NORMAL mode:
    if key.kind != KeyEventKind::Release
        && key.modifiers.contains(KeyModifiers::ALT)
        && key.code == KeyCode::Char('y')
        && let Some(msg_text) = selected_message_text(app)
    {
        let _ = copy_to_clipboard(&msg_text, osc52);
    } else if key.kind != KeyEventKind::Release
        && key.modifiers.contains(KeyModifiers::ALT)
        && key.code == KeyCode::Char('o')
        && let Some(url) = selected_message_url(app)
    {
        let _ = open_external_url(&url);
    } else {
        effects.extend(app.handle_key(key));
    }
}

fn drain_platform_requests(app: &mut App, osc52: bool) {
    while let Some(url) = app.take_open_url() {
        let _ = open_external_url(&url);
    }
    while let Some(text) = app.take_copy_text() {
        let _ = copy_to_clipboard(&text, osc52);
    }
}

fn matches_ptt_key(code: KeyCode, ptt_key: &str) -> bool {
    let spec = ptt_key.trim();
    if spec.is_empty() {
        return false;
    }
    if spec.eq_ignore_ascii_case("space") {
        return code == KeyCode::Char(' ');
    }
    if spec.eq_ignore_ascii_case("tab") {
        return code == KeyCode::Tab;
    }
    if spec.eq_ignore_ascii_case("enter") {
        return code == KeyCode::Enter;
    }
    if let Some(rest) = spec.strip_prefix('f').or_else(|| spec.strip_prefix('F'))
        && let Ok(n) = rest.parse::<u8>()
        && (1..=24).contains(&n)
    {
        return code == KeyCode::F(n);
    }
    let mut chars = spec.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return matches!(code, KeyCode::Char(c) if c.eq_ignore_ascii_case(&ch));
    }
    false
}

fn selected_message_text(app: &App) -> Option<String> {
    let id = app.selected?;
    let msgs = app.active_messages()?;
    msgs.iter().find(|m| m.id == id).map(|m| m.content.clone())
}

fn selected_message_url(app: &App) -> Option<String> {
    let id = app.selected?;
    let msgs = app.active_messages()?;
    let msg = msgs.iter().find(|m| m.id == id)?;
    if let Some(url) = msg.embeds.iter().find_map(|e| e.url.clone()) {
        return Some(url);
    }
    if let Some(att) = msg.attachments.first() {
        return Some(att.url.clone());
    }
    msg.content
        .split_whitespace()
        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
        .map(ToOwned::to_owned)
}

/// Run 10 full integrated render/update frames across `16×2`, `80×24`, and `512×144`
/// against the complete offline mock stack (`MockDiscordBackend`, `MockGifProvider`,
/// `MockVoiceEngine`, `MockVideoStreamEngine`), `ThemeCatalog`, and `MediaRenderer`, then exit `0`.
pub async fn run_headless_smoke(cli: &Cli, app_cfg: &AppConfig) -> Result<SmokeSummary> {
    let env = TerminalEnv::default();
    let probe_opts = ProbeOptions {
        geometry_override: Some(ViewportGeometry::new(80, 24)),
        charset_override: cli
            .charset
            .map(CharsetMode::from)
            .unwrap_or(CharsetMode::Utf8),
        graphics_override: cli
            .graphics
            .and_then(|g| g.to_tier_override())
            .or(Some(GraphicsTier::HalfBlock)),
        skip_active_probe: true,
        ..ProbeOptions::default()
    };
    let report = negotiate_capabilities(
        &env,
        ViewportGeometry::new(80, 24),
        bbs_runtime_term::GeometrySource::CliOverride,
        &bbs_runtime_term::ProbeResponse::default(),
        &probe_opts,
        false,
        true,
    );

    let tui_cfg = build_tui_config(&report, &env, app_cfg, cli);
    let catalog = ThemeCatalog::discover(&ThemeDirs::from_env());
    let mut app = App::new(tui_cfg.clone());
    app.cfg.prefer_inline_video = true;
    app.cfg.inline_video_low_tier = true;
    apply_initial_theme(&mut app, &catalog, &tui_cfg.theme);

    let (mut services, mut backend_rx) = RuntimeServices::build_mock();
    services.seed_mock_state().await?;

    let mut media = MediaCoordinator::with_overrides(&report, tui_cfg.graphics, tui_cfg.charset);
    let mut debouncer = ResizeDebouncer::with_default_window(ViewportGeometry::new(80, 24));
    let mut frames_rendered = 0usize;
    let mut total_image_slots = 0usize;

    // Helper closure to drain pending backend events into `app`.
    let drain_events = |app: &mut App,
                        media: &mut MediaCoordinator,
                        rx: &mut mpsc::UnboundedReceiver<BackendEvent>| {
        while let Ok(ev) = rx.try_recv() {
            match &ev {
                BackendEvent::VideoFrameReceived(frame) => {
                    media.ingest_video_frame(frame, app);
                }
                BackendEvent::GifSearchResults { page, .. } => {
                    media.sync_mock_gif_frames(page, app);
                }
                _ => {}
            }
            let _ = app.handle_event(ev);
        }
    };

    // Frame plan: 10 integrated frames covering 16x2 (ASCII + UTF-8), 80x24, and 512x144.
    let stages: [(u16, u16, ResolvedCharset, &str); 10] = [
        (16, 2, ResolvedCharset::Ascii7Bit, "micro-16x2-ascii-read"),
        (16, 2, ResolvedCharset::Utf8, "micro-16x2-utf8-nav"),
        (16, 2, ResolvedCharset::Ascii7Bit, "micro-16x2-ascii-compose"),
        (80, 24, ResolvedCharset::Utf8, "standard-80x24-chat"),
        (80, 24, ResolvedCharset::Utf8, "standard-80x24-theme-switch"),
        (80, 24, ResolvedCharset::Utf8, "standard-80x24-voice-call"),
        (512, 144, ResolvedCharset::Utf8, "ultrawide-512x144-cockpit"),
        (512, 144, ResolvedCharset::Utf8, "ultrawide-512x144-inline-video"),
        (512, 144, ResolvedCharset::Utf8, "ultrawide-512x144-gif-picker"),
        (80, 24, ResolvedCharset::Utf8, "standard-80x24-reflow-restore"),
    ];

    for (idx, (cols, rows, charset, _label)) in stages.into_iter().enumerate() {
        let now = Instant::now();
        app.cfg.charset = charset;
        let geom = ViewportGeometry::new(cols, rows);
        debouncer.on_resize(geom, now);
        let _ = app.handle_resize(cols, rows);

        // Drive realistic cross-crate interactions across frames.
        match idx {
            0 => {
                app.select_channel(mock_ids::CH_RETRONET_GENERAL);
            }
            1 => {
                // Micro navigation key
                let _ = app.handle_key(crossterm::event::KeyEvent::new(
                    KeyCode::Down,
                    KeyModifiers::NONE,
                ));
            }
            3 => {
                // Send a message through MockDiscordBackend
                let _ = services
                    .discord
                    .send_message(mock_ids::CH_RETRONET_GENERAL, "smoke test ping", None)
                    .await?;
            }
            4 => {
                // Hot-switch theme from discovered ThemeCatalog
                if catalog.entries.len() > 1
                    && let Ok(spec) = catalog.load(1)
                {
                    app.cfg.theme = spec.name.clone();
                    app.set_theme(spec);
                }
            }
            5 => {
                // Join Group DM voice call (DAVE E2EE) + advance VU meter levels
                let _ = services
                    .voice
                    .join_voice(None, mock_ids::CH_GROUP_DM_OPS)
                    .await?;
                if let Some(ref mv) = services.mock_voice {
                    let _ = mv.step_audio_levels(5);
                }
            }
            6 => {
                // Watch inline SMPTE video stream in UltraWide Stage deck
                let _ = services
                    .video
                    .watch_stream(mock_ids::STREAM_GROUP_DM, VideoSinkKind::InlineTerminal)
                    .await?;
            }
            7 => {
                // Emit additional synthetic SMPTE frame & advance VU meters
                if let Some(ref mvid) = services.mock_video {
                    let _ = mvid.emit_test_frame(mock_ids::STREAM_GROUP_DM, 64, 36);
                }
                if let Some(ref mv) = services.mock_voice {
                    let _ = mv.step_audio_levels(8);
                }
            }
            8 => {
                // Search MockGifProvider and feed animated RGBA frames into MediaCoordinator
                let page = services.gifs.trending(6, None).await?;
                let _ = services.event_tx.send(BackendEvent::GifSearchResults {
                    request_id: 1,
                    page,
                });
            }
            9 => {
                // Settle resize debouncer cleanly
                let _ = debouncer.poll_settled(now + Duration::from_millis(150));
            }
            _ => {}
        }

        drain_events(&mut app, &mut media, &mut backend_rx);
        let _ = app.tick(1_700_000_000_000 + (idx as u64) * 150);
        media.ingest_decoded(&mut app);
        media.ingest_encoded();

        let mut terminal = Terminal::new(TestBackend::new(cols, rows))
            .context("failed to construct TestBackend for headless smoke")?;
        terminal.draw(|frame| {
            let area = Rect::new(0, 0, cols, rows);
            let _ = app.render_buffer(area, frame.buffer_mut());
            let slots = app.image_slots().to_vec();
            media.overlay_pixel_slots(&slots, frame.buffer_mut(), false, now);
        })?;

        let slots = app.image_slots().to_vec();
        media.request_missing_slots(&slots, &services, &mut app);
        total_image_slots = total_image_slots.saturating_add(slots.len());
        frames_rendered = frames_rendered.saturating_add(1);
    }

    services.shutdown().await;

    Ok(SmokeSummary {
        frames_rendered,
        themes_discovered: catalog.entries.len(),
        active_theme: app.theme().name().to_string(),
        total_image_slots,
    })
}

/// Summary metrics produced by [`run_headless_smoke`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeSummary {
    /// Total integrated frames rendered across `16×2`, `80×24`, and `512×144`.
    pub frames_rendered: usize,
    /// Number of themes discovered across built-ins, user dir, and host `btop` themes.
    pub themes_discovered: usize,
    /// Active theme name at end of smoke run.
    pub active_theme: String,
    /// Total [`ImageSlot`]s emitted across all rendered frames.
    pub total_image_slots: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbs_core::{MockVideoStreamEngine, VideoFrame};
    use clap::Parser as _;

    #[tokio::test]
    async fn headless_smoke_renders_ten_integrated_frames_cleanly() {
        let cli = Cli::try_parse_from(["bbscord", "--headless-smoke"]).unwrap();
        let summary = run_headless_smoke(&cli, &AppConfig::default())
            .await
            .unwrap();
        assert_eq!(summary.frames_rendered, 10);
        assert!(summary.themes_discovered >= 10);
    }

    #[tokio::test]
    async fn video_frame_key_matches_stream_slot_and_skips_http_fetch() {
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::HalfBlock),
            ..ProbeOptions::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &bbs_runtime_term::ProbeResponse::default(),
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        assert_eq!(media.renderer.tier(), GraphicsTier::HalfBlock);
        let mut app = App::new(TuiConfig::default());
        let (mut services, _rx) = RuntimeServices::build_mock();

        // Non-HTTP stream key slot before any frame arrives MUST NOT populate a fake preview or stick in_flight.
        let slot = ImageSlot {
            url: mock_ids::STREAM_GROUP_DM.to_string(),
            rect: Rect::new(0, 0, 20, 10),
            visible: Rect::new(0, 0, 20, 10),
            clip_top: 0,
            animated: true,
            focused: true,
        };
        media.request_missing_slots(std::slice::from_ref(&slot), &services, &mut app);
        assert!(media.pool.get_cached(mock_ids::STREAM_GROUP_DM).is_none());
        assert!(!media.in_flight.contains(mock_ids::STREAM_GROUP_DM));

        // Real VideoFrame ingested under raw `frame.stream_key` matches `ImageSlot.url`.
        let frame: VideoFrame =
            MockVideoStreamEngine::generate_test_card_frame(mock_ids::STREAM_GROUP_DM, 1, 32, 18);
        media.ingest_video_frame(&frame, &mut app);
        assert!(media.pool.get_cached(mock_ids::STREAM_GROUP_DM).is_some());
        assert!(app.images.contains_key(mock_ids::STREAM_GROUP_DM));

        // Failed async decode notifies `(url, None, evicted)`, clears `in_flight`, and enters 60s cooldown.
        let failed_url = "https://example.invalid/broken.png".to_string();
        media.in_flight.insert(failed_url.clone());
        media
            .decoded_tx
            .send((failed_url.clone(), None, Vec::new()))
            .unwrap();
        assert!(!media.ingest_decoded(&mut app));
        assert!(!media.in_flight.contains(&failed_url));
        assert!(media.failed_urls.contains_key(&failed_url));

        // Subsequent slot request during cooldown MUST NOT re-enter `in_flight`.
        let failed_slot = ImageSlot {
            url: failed_url.clone(),
            rect: Rect::new(0, 0, 10, 5),
            visible: Rect::new(0, 0, 10, 5),
            clip_top: 0,
            animated: false,
            focused: false,
        };
        media.request_missing_slots(&[failed_slot], &services, &mut app);
        assert!(!media.in_flight.contains(&failed_url));

        services.shutdown().await;
    }

    #[tokio::test]
    async fn kitty_tier_skips_halfblock_app_images_and_ignores_focus_changes_for_scroll_proxy() {
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::KittyPlaceholder),
            ..ProbeOptions::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &bbs_runtime_term::ProbeResponse::default(),
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        assert_eq!(media.renderer.tier(), GraphicsTier::KittyPlaceholder);
        let mut app = App::new(TuiConfig::default());

        let frame: VideoFrame =
            MockVideoStreamEngine::generate_test_card_frame(mock_ids::STREAM_GROUP_DM, 1, 32, 18);
        media.ingest_video_frame(&frame, &mut app);
        // Pixel tiers rely on MediaDecoderPool + MediaEncoderPool, not duplicated HalfBlock app.images.
        assert!(media.pool.get_cached(mock_ids::STREAM_GROUP_DM).is_some());
        assert!(!app.images.contains_key(mock_ids::STREAM_GROUP_DM));

        // First render establishes slot geometry; after settle, toggling `focused` must NOT re-trigger scroll proxy.
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let t0 = Instant::now();
        let slot_unfocused = ImageSlot {
            url: mock_ids::STREAM_GROUP_DM.to_string(),
            rect: Rect::new(2, 2, 20, 10),
            visible: Rect::new(2, 2, 20, 10),
            clip_top: 0,
            animated: true,
            focused: false,
        };
        media.overlay_pixel_slots(std::slice::from_ref(&slot_unfocused), &mut buf, false, t0);
        let t_settled = t0 + Duration::from_millis(500);
        assert!(media.scroll_settle_deadline(t_settled).is_none());

        let mut slot_focused = slot_unfocused;
        slot_focused.focused = true;
        media.overlay_pixel_slots(&[slot_focused], &mut buf, false, t_settled);
        assert!(media.scroll_settle_deadline(t_settled).is_none());
    }

    #[test]
    fn matches_ptt_key_handles_chars_fkeys_and_specials() {
        assert!(matches_ptt_key(KeyCode::Char('v'), "v"));
        assert!(matches_ptt_key(KeyCode::Char('V'), "v"));
        assert!(matches_ptt_key(KeyCode::Char(' '), "space"));
        assert!(matches_ptt_key(KeyCode::Tab, "TAB"));
        assert!(matches_ptt_key(KeyCode::F(12), "f12"));
        assert!(matches_ptt_key(KeyCode::F(4), "F4"));
        assert!(!matches_ptt_key(KeyCode::Char('x'), "v"));
        assert!(!matches_ptt_key(KeyCode::F(4), ""));
    }

    #[test]
    fn clear_fullscreen_without_dsr_never_queries_cursor_position() {
        use ratatui::backend::{Backend, ClearType, WindowSize};
        use ratatui::buffer::Cell;
        use ratatui::layout::{Position, Size};

        struct NoDsrBackend {
            inner: TestBackend,
            clear_calls: usize,
        }

        impl Backend for NoDsrBackend {
            type Error = io::Error;

            fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
            where
                I: Iterator<Item = (u16, u16, &'a Cell)>,
            {
                let _ = self.inner.draw(content);
                Ok(())
            }

            fn hide_cursor(&mut self) -> io::Result<()> {
                let _ = self.inner.hide_cursor();
                Ok(())
            }

            fn show_cursor(&mut self) -> io::Result<()> {
                let _ = self.inner.show_cursor();
                Ok(())
            }

            fn get_cursor_position(&mut self) -> io::Result<Position> {
                Err(io::Error::other(
                    "DSR cursor query must not be invoked on clear",
                ))
            }

            fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
                let _ = self.inner.set_cursor_position(position);
                Ok(())
            }

            fn clear(&mut self) -> io::Result<()> {
                self.clear_calls += 1;
                let _ = self.inner.clear();
                Ok(())
            }

            fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
                self.clear_calls += 1;
                let _ = self.inner.clear_region(clear_type);
                Ok(())
            }

            fn size(&self) -> io::Result<Size> {
                Ok(Size::new(16, 2))
            }

            fn window_size(&mut self) -> io::Result<WindowSize> {
                Ok(WindowSize {
                    columns_rows: Size::new(16, 2),
                    pixels: Size::new(128, 32),
                })
            }

            fn flush(&mut self) -> io::Result<()> {
                let _ = self.inner.flush();
                Ok(())
            }
        }

        let backend = NoDsrBackend {
            inner: TestBackend::new(16, 2),
            clear_calls: 0,
        };
        let mut terminal = Terminal::new(backend).unwrap();

        // Standard `Terminal::clear()` fails without DSR support, while our helper succeeds cleanly.
        assert!(terminal.clear().is_err());
        clear_fullscreen_without_dsr(&mut terminal).unwrap();
        assert_eq!(terminal.backend().clear_calls, 1);

        // Draw a symbol, clear without DSR, and verify the next draw repaints cleanly.
        terminal
            .draw(|f| {
                f.buffer_mut()[(0, 0)].set_symbol("X");
            })
            .unwrap();
        assert_eq!(terminal.backend().inner.buffer()[(0, 0)].symbol(), "X");

        clear_fullscreen_without_dsr(&mut terminal).unwrap();
        assert_eq!(terminal.backend().inner.buffer()[(0, 0)].symbol(), " ");

        terminal
            .draw(|f| {
                f.buffer_mut()[(0, 0)].set_symbol("X");
            })
            .unwrap();
        assert_eq!(terminal.backend().inner.buffer()[(0, 0)].symbol(), "X");
    }

    #[test]
    fn f2_theme_commit_updates_cfg_theme_for_persistence() {
        let mut app = App::new(TuiConfig::default());
        let initial = app.theme().name().to_string();
        assert_eq!(app.cfg.theme, initial);

        // Open theme switcher via F2, move down one entry, commit with Enter.
        let _ = app.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::F(2),
            KeyModifiers::NONE,
        ));
        let _ = app.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        ));
        // Hover preview MUST NOT mutate cfg.theme before Enter commit.
        assert_eq!(app.cfg.theme, initial);

        let _ = app.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ));
        assert_ne!(app.theme().name(), initial);
        assert_eq!(app.cfg.theme, app.theme().name());
    }

    #[tokio::test]
    async fn kitty_placeholder_vertical_clip_top_slices_without_reencoding() {
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::KittyPlaceholder),
            ..ProbeOptions::default()
        };
        let probe_resp = bbs_runtime_term::ProbeResponse {
            kitty_graphics: true,
            kitty_zlib_compression: true,
            ..Default::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &probe_resp,
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        let mut app = App::new(TuiConfig::default());

        let url = "https://cdn.example/clip-test.png".to_string();
        // 80x96 pixels matches 10x6 cells at default 8x16 cell_px -> exact c=10,r=6 placement.
        let rgba = RgbaFrame {
            width: 80,
            height: 96,
            delay_ms: 0,
            pixels: vec![0x77; 80 * 96 * 4],
        };
        let decoded = DecodedMedia::from_rgba_frames(
            url.clone(),
            Some("clip-test.png".to_string()),
            80,
            96,
            vec![rgba],
        );
        assert!(media.apply_decoded_outcome((url.clone(), Some(Arc::new(decoded)), Vec::new()), &mut app));

        // Frame 1: full unclipped slot triggers off-thread encode at full 10x6 rect.
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let t0 = Instant::now();
        let full_slot = ImageSlot {
            url: url.clone(),
            rect: Rect::new(4, 2, 10, 6),
            visible: Rect::new(4, 2, 10, 6),
            clip_top: 0,
            animated: false,
            focused: false,
        };
        media.overlay_pixel_slots(std::slice::from_ref(&full_slot), &mut buf, false, t0);
        let encoded = tokio::time::timeout(Duration::from_secs(2), media.encoded_rx.recv())
            .await
            .expect("encoder timed out")
            .expect("encoder channel closed");
        media.apply_encoded_frame(encoded);
        assert_eq!(media.encoded.len(), 1);

        // Render full slot: emits one-shot APC payload containing c=10,r=6,C=1,o=z.
        let t1 = t0 + Duration::from_millis(200);
        media.overlay_pixel_slots(std::slice::from_ref(&full_slot), &mut buf, false, t1);
        let top_left = buf[(4, 2)].symbol().to_string();
        assert!(top_left.contains("a=T,U=1,C=1,f=32,o=z,"), "got: {top_left}");
        assert!(top_left.contains(",c=10,r=6,"), "got: {top_left}");

        // Frame 2: scroll image up by 2 rows (clip_top = 2, visible height = 4).
        // Must reuse the EXACT same encoded cache entry and emit row-2 diacritic U+030D without re-uploading!
        let mut buf2 = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let scrolled_slot = ImageSlot {
            url,
            rect: Rect::new(4, 0, 10, 6),
            visible: Rect::new(4, 0, 10, 4),
            clip_top: 2,
            animated: false,
            focused: false,
        };
        media.overlay_pixel_slots(
            std::slice::from_ref(&scrolled_slot),
            &mut buf2,
            false,
            t1 + Duration::from_millis(50),
        );
        assert_eq!(media.encoded.len(), 1);
        let sliced_top = buf2[(4, 0)].symbol();
        assert!(!sliced_top.contains("a=T"), "scroll slice must not re-transmit APC");
        assert!(
            sliced_top.starts_with("\u{10EEEE}\u{030E}\u{0305}"),
            "expected row=2 (U+030E) col=0 (U+0305), got: {sliced_top:?}"
        );
    }

    #[tokio::test]
    async fn gif_frame_zero_uses_static_debt_under_ssh_bandwidth_budget() {
        let env = TerminalEnv {
            ssh_connection: Some("1.2.3.4 1234 5.6.7.8 22".to_string()),
            ..Default::default()
        };
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::KittyPlaceholder),
            ..ProbeOptions::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &bbs_runtime_term::ProbeResponse::default(),
            &opts,
            false,
            true,
        );
        assert!(report.capabilities.over_ssh);
        let mut media = MediaCoordinator::new(&report);
        let mut app = App::new(TuiConfig::default());

        // 2-frame animated GIF with noisy pixels whose encoded payload exceeds the 50 KiB SSH anim cap
        // if metered strictly as animation, yet MUST still display Frame 0 via static debt.
        let url = "https://cdn.example/anim.webp".to_string();
        let pixels: Vec<u8> = (0..(96 * 96 * 4))
            .map(|i| ((i * 73 + 19) % 251) as u8)
            .collect();
        let f0 = RgbaFrame {
            width: 96,
            height: 96,
            delay_ms: 80,
            pixels: pixels.clone(),
        };
        let f1 = RgbaFrame {
            width: 96,
            height: 96,
            delay_ms: 80,
            pixels,
        };
        let decoded = DecodedMedia::from_rgba_frames(
            url.clone(),
            Some("anim.webp".to_string()),
            96,
            96,
            vec![f0, f1],
        );
        assert!(decoded.is_animated);
        media.apply_decoded_outcome((url.clone(), Some(Arc::new(decoded)), Vec::new()), &mut app);

        let slot = ImageSlot {
            url: url.clone(),
            rect: Rect::new(2, 2, 16, 8),
            visible: Rect::new(2, 2, 16, 8),
            clip_top: 0,
            animated: true,
            focused: true,
        };
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let t0 = Instant::now();
        media.overlay_pixel_slots(std::slice::from_ref(&slot), &mut buf, false, t0);
        let encoded = tokio::time::timeout(Duration::from_secs(2), media.encoded_rx.recv())
            .await
            .expect("encoder timed out")
            .expect("encoder channel closed");
        media.apply_encoded_frame(encoded);

        media.overlay_pixel_slots(std::slice::from_ref(&slot), &mut buf, false, t0);
        assert!(
            buf[(2, 2)].symbol().contains('\u{10EEEE}'),
            "Frame 0 of animated GIF must render on SSH instead of starving"
        );
    }

    #[test]
    fn evict_encoded_if_full_preserves_visible_slots_and_queues_kitty_deletes() {
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::KittyPlaceholder),
            ..ProbeOptions::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &bbs_runtime_term::ProbeResponse::default(),
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        let decoded = DecodedMedia::from_rgba_frames(
            "https://cdn.example/tile.png".to_string(),
            Some("tile.png".to_string()),
            4,
            4,
            vec![RgbaFrame {
                width: 4,
                height: 4,
                delay_ms: 0,
                pixels: [10, 20, 30, 255].repeat(16),
            }],
        );

        let visible_url = "https://cdn.example/visible.png".to_string();
        media.active_slot_urls.insert(visible_url.clone());

        // Insert visible entry first (oldest LRU seq!) + MAX_ENCODED_FRAMES-1 non-visible entries.
        let vis_media = media
            .renderer
            .render_frame(&decoded, 0, 4, 2, MediaFitMode::ScaleToFit)
            .expect("render kitty placeholder");
        let vis_id = vis_media.kitty_id().expect("expected Kitty placeholder ID");
        let vis_key = (
            visible_url.clone(),
            0usize,
            4u16,
            2u16,
            GraphicsTier::KittyPlaceholder,
        );
        media.encoded.insert(
            vis_key.clone(),
            CachedEncodedFrame {
                media: vis_media,
                is_animated: false,
                emitted: true,
                last_used_seq: 1,
            },
        );

        let mut first_offscreen_id = 0u32;
        for i in 1..MAX_ENCODED_FRAMES {
            let rendered = media
                .renderer
                .render_frame(&decoded, 0, 4, 2, MediaFitMode::ScaleToFit)
                .expect("render kitty placeholder");
            if i == 1 {
                first_offscreen_id = rendered.kitty_id().expect("expected Kitty placeholder ID");
            }
            media.encoded.insert(
                (
                    format!("https://cdn.example/offscreen-{i}.png"),
                    0,
                    4,
                    2,
                    GraphicsTier::KittyPlaceholder,
                ),
                CachedEncodedFrame {
                    media: rendered,
                    is_animated: false,
                    emitted: true,
                    last_used_seq: 100 + i as u64,
                },
            );
        }

        assert_eq!(media.encoded.len(), MAX_ENCODED_FRAMES);
        media.evict_encoded_if_full();

        // Visible slot MUST survive even though its LRU sequence was the oldest!
        assert!(media.encoded.contains_key(&vis_key));
        assert_eq!(media.encoded.len(), (MAX_ENCODED_FRAMES * 3) / 4);

        let deletes = String::from_utf8(media.drain_kitty_delete_sequences()).unwrap();
        assert!(deletes.contains(&format!("\x1b_Ga=d,d=I,i={first_offscreen_id},q=2\x1b\\")));
        assert!(!deletes.contains(&format!("i={vis_id},")));
        assert!(media.drain_kitty_delete_sequences().is_empty());
    }

    #[test]
    fn strip_webp_format_param_removes_only_webp_format() {
        let url = "https://media.discordapp.net/attachments/1/2/a.gif?ex=abc&format=webp&width=320&animated=true#frag";
        let stripped = strip_webp_format_param(url).expect("should strip format=webp");
        assert_eq!(
            stripped,
            "https://media.discordapp.net/attachments/1/2/a.gif?ex=abc&width=320&animated=true#frag"
        );
        assert!(strip_webp_format_param("https://cdn.example/plain.png?width=320").is_none());
    }

    #[tokio::test]
    async fn gif_animation_fallback_holds_mru_frame_and_preencodes_lookahead() {
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::KittyPlaceholder),
            ..ProbeOptions::default()
        };
        let probe_resp = bbs_runtime_term::ProbeResponse {
            kitty_graphics: true,
            kitty_zlib_compression: true,
            ..Default::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &probe_resp,
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        let mut app = App::new(TuiConfig::default());

        let url = "https://cdn.example/smooth-search.webp".to_string();
        let make_frame = |v: u8| RgbaFrame {
            width: 32,
            height: 32,
            delay_ms: 80,
            pixels: [v, v.wrapping_add(30), v.wrapping_add(60), 255].repeat(32 * 32),
        };
        let decoded = Arc::new(DecodedMedia::from_rgba_frames(
            url.clone(),
            Some("smooth-search.webp".to_string()),
            32,
            32,
            vec![make_frame(10), make_frame(70), make_frame(130), make_frame(190)],
        ));
        assert!(media.apply_decoded_outcome((url.clone(), Some(Arc::clone(&decoded)), Vec::new()), &mut app));

        // Seed emitted frames 0, 1, 2 (with frame 2 having the highest last_used_seq) plus a
        // stray HalfBlock proxy entry with an even newer seq to prove tier filtering works!
        let f0 = media
            .renderer
            .render_frame(&decoded, 0, 10, 6, MediaFitMode::ScaleToFit)
            .expect("render f0");
        let f1 = media
            .renderer
            .render_frame(&decoded, 1, 10, 6, MediaFitMode::ScaleToFit)
            .expect("render f1");
        let f2 = media
            .renderer
            .render_frame(&decoded, 2, 10, 6, MediaFitMode::ScaleToFit)
            .expect("render f2");
        let id2 = f2.kitty_id().expect("f2 kitty id");
        let hb_renderer = MediaRenderer::new(
            GraphicsTier::HalfBlock,
            ResolvedCharset::Utf8,
            (8, 16),
            false,
        );
        let hb = hb_renderer
            .render_frame(&decoded, 0, 10, 6, MediaFitMode::ScaleToFit)
            .expect("render hb");

        media.encoded.insert(
            (url.clone(), 0, 10, 6, GraphicsTier::KittyPlaceholder),
            CachedEncodedFrame { media: f0, is_animated: true, emitted: true, last_used_seq: 10 },
        );
        media.encoded.insert(
            (url.clone(), 1, 10, 6, GraphicsTier::KittyPlaceholder),
            CachedEncodedFrame { media: f1, is_animated: true, emitted: true, last_used_seq: 20 },
        );
        media.encoded.insert(
            (url.clone(), 2, 10, 6, GraphicsTier::KittyPlaceholder),
            CachedEncodedFrame { media: f2, is_animated: true, emitted: true, last_used_seq: 30 },
        );
        media.encoded.insert(
            (url.clone(), 0, 10, 6, GraphicsTier::HalfBlock),
            CachedEncodedFrame { media: hb, is_animated: true, emitted: true, last_used_seq: 99 },
        );

        let slot = ImageSlot {
            url: url.clone(),
            rect: Rect::new(4, 2, 10, 6),
            visible: Rect::new(4, 2, 10, 6),
            clip_top: 0,
            animated: true,
            focused: true,
        };

        // Advance player to Frame 3 (not yet in `self.encoded`): fallback MUST hold Frame 2's
        // exact Kitty ID (never strobe back to Frame 0/1 or HalfBlock!) and enqueue Frame 3.
        let t0 = Instant::now();
        for step in 0..4 {
            let _ = media.tick_animations(
                std::slice::from_ref(&slot),
                &mut app,
                t0 + Duration::from_millis(step * 120),
            );
        }
        assert_eq!(media.players.get(&url).map(GifAnimationPlayer::frame_index), Some(3));

        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot),
            &mut buf,
            false,
            t0 + Duration::from_millis(400),
        );
        let [_, r, g, b] = id2.to_be_bytes();
        assert_eq!(
            buf[(4, 2)].fg,
            ratatui::style::Color::Rgb(r, g, b),
            "fallback must hold MRU Frame 2 instead of strobing to an earlier HashMap bucket or HalfBlock"
        );
        assert!(buf[(4, 2)].symbol().contains('\u{10EEEE}'));

        // Frame 3 arrives from encoder; rendering Frame 3 should also pre-encode lookahead (Frame 0
        // is already cached, so test lookahead by removing Frame 0 and rendering Frame 3!).
        let encoded_f3 = tokio::time::timeout(Duration::from_secs(2), media.encoded_rx.recv())
            .await
            .expect("f3 encode timed out")
            .expect("encoder closed");
        assert!(encoded_f3.key.ends_with("\x003"));
        media.apply_encoded_frame(encoded_f3);

        media.encoded.remove(&(url.clone(), 0, 10, 6, GraphicsTier::KittyPlaceholder));
        let mut buf2 = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot),
            &mut buf2,
            false,
            t0 + Duration::from_millis(450),
        );
        let lookahead = tokio::time::timeout(Duration::from_secs(2), media.encoded_rx.recv())
            .await
            .expect("lookahead frame 0 timed out")
            .expect("encoder closed");
        assert!(
            lookahead.key.ends_with("\x000"),
            "rendering Frame 3 must pre-encode next wrap-around Frame 0, got {}",
            lookahead.key
        );
    }

    #[tokio::test]
    async fn attach_browser_local_file_preview_and_drag_drop_staging() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "bbscord-attach-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // Write a tiny valid 1x1 PNG file + a plain text file.
        let png_path = dir.join("pixel.png");
        let txt_path = dir.join("notes.txt");
        // Valid 1x1 red PNG (68 bytes).
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&png_path, png_bytes).unwrap();
        std::fs::write(&txt_path, b"hello attachment").unwrap();

        // 1. Drag-and-drop paste stages both files directly into `composer.attachments`.
        let mut app = App::new(TuiConfig::default());
        let mut effects = Vec::new();
        let drop_str = format!("'{}' '{}'", png_path.display(), txt_path.display());
        handle_terminal_paste(&mut app, &drop_str, &mut effects);
        assert_eq!(app.composer.attachments.len(), 2);
        assert_eq!(app.mode, Mode::Insert);

        // Alt+X pops the last staged attachment cleanly.
        let _ = app.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::ALT,
        ));
        assert_eq!(app.composer.attachments.len(), 1);

        // Ctrl+V emits Effect::PasteClipboard.
        let clip_effects = app.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL,
        ));
        assert!(clip_effects.iter().any(|e| matches!(e, Effect::PasteClipboard)));

        // 2. `request_missing_slots` decodes local `file://` image previews asynchronously.
        let env = TerminalEnv::default();
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            graphics_override: Some(GraphicsTier::HalfBlock),
            ..ProbeOptions::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(80, 24),
            bbs_runtime_term::GeometrySource::CliOverride,
            &bbs_runtime_term::ProbeResponse::default(),
            &opts,
            false,
            true,
        );
        let mut media = MediaCoordinator::new(&report);
        let (mut services, _rx) = RuntimeServices::build_mock();
        let file_url = format!("file://{}", png_path.display());
        let slot = ImageSlot {
            url: file_url.clone(),
            rect: Rect::new(0, 0, 10, 6),
            visible: Rect::new(0, 0, 10, 6),
            clip_top: 0,
            animated: false,
            focused: true,
        };
        media.request_missing_slots(std::slice::from_ref(&slot), &services, &mut app);
        let outcome = tokio::time::timeout(Duration::from_secs(2), media.decoded_rx.recv())
            .await
            .expect("local file decode timed out")
            .expect("decoded channel closed");
        assert!(media.apply_decoded_outcome(outcome, &mut app));
        assert!(media.pool.get_cached(&file_url).is_some());
        assert!(app.images.contains_key(&file_url));

        services.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn kitty_direct_konsole_placement_lifecycle_scroll_switch_gif_and_cursor() {
        let env = TerminalEnv {
            konsole_version: Some("240800".to_string()),
            ..TerminalEnv::default()
        };
        let opts = ProbeOptions {
            charset_override: CharsetMode::Utf8,
            ..ProbeOptions::default()
        };
        let probe_resp = bbs_runtime_term::ProbeResponse {
            kitty_graphics: true,
            kitty_zlib_compression: true,
            ..Default::default()
        };
        let report = negotiate_capabilities(
            &env,
            ViewportGeometry::new(100, 30),
            bbs_runtime_term::GeometrySource::CliOverride,
            &probe_resp,
            &opts,
            false,
            true,
        );
        assert_eq!(report.capabilities.graphics_tier, GraphicsTier::KittyDirect);

        let mut media = MediaCoordinator::new(&report);
        let mut app = App::new(TuiConfig::default());

        let make_frame = |r: u8, g: u8, b: u8| RgbaFrame {
            width: 32,
            height: 32,
            delay_ms: 80,
            pixels: [r, g, b, 255].repeat(32 * 32),
        };
        let gif_url = "https://cdn.example/konsole-cat.gif".to_string();
        let gif_media = Arc::new(DecodedMedia::from_rgba_frames(
            gif_url.clone(),
            Some("konsole-cat.gif".to_string()),
            32,
            32,
            vec![make_frame(200, 40, 40), make_frame(40, 200, 40)],
        ));
        let photo_url = "https://cdn.example/konsole-desk.png".to_string();
        let photo_media = Arc::new(DecodedMedia::from_rgba_frames(
            photo_url.clone(),
            Some("konsole-desk.png".to_string()),
            32,
            32,
            vec![make_frame(40, 40, 200)],
        ));
        assert!(media.apply_decoded_outcome(
            (gif_url.clone(), Some(Arc::clone(&gif_media)), Vec::new()),
            &mut app
        ));
        assert!(media.apply_decoded_outcome(
            (photo_url.clone(), Some(Arc::clone(&photo_media)), Vec::new()),
            &mut app
        ));

        let gif_f0 = media
            .renderer
            .render_frame(&gif_media, 0, 12, 6, MediaFitMode::ScaleToFit)
            .expect("gif f0");
        let gif_f1 = media
            .renderer
            .render_frame(&gif_media, 1, 12, 6, MediaFitMode::ScaleToFit)
            .expect("gif f1");
        let photo_f0 = media
            .renderer
            .render_frame(&photo_media, 0, 18, 8, MediaFitMode::ScaleToFit)
            .expect("photo f0");
        let gif_id0 = gif_f0.kitty_id().expect("gif_id0");
        let gif_id1 = gif_f1.kitty_id().expect("gif_id1");
        let photo_id = photo_f0.kitty_id().expect("photo_id");

        media.encoded.insert(
            (gif_url.clone(), 0, 12, 6, GraphicsTier::KittyDirect),
            CachedEncodedFrame {
                media: gif_f0,
                is_animated: true,
                emitted: true,
                last_used_seq: 1,
            },
        );
        media.encoded.insert(
            (gif_url.clone(), 1, 12, 6, GraphicsTier::KittyDirect),
            CachedEncodedFrame {
                media: gif_f1,
                is_animated: true,
                emitted: true,
                last_used_seq: 2,
            },
        );
        media.encoded.insert(
            (photo_url.clone(), 0, 18, 8, GraphicsTier::KittyDirect),
            CachedEncodedFrame {
                media: photo_f0,
                is_animated: false,
                emitted: true,
                last_used_seq: 3,
            },
        );

        let slot_gif = ImageSlot {
            url: gif_url.clone(),
            rect: Rect::new(4, 2, 12, 6),
            visible: Rect::new(4, 2, 12, 6),
            clip_top: 0,
            animated: true,
            focused: true,
        };
        let t0 = Instant::now();
        // Prime geometry & settle past 150 ms scroll proxy window.
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 100, 30));
        media.overlay_pixel_slots(std::slice::from_ref(&slot_gif), &mut buf, false, t0);
        let _ = media.drain_post_draw_sequences(None);

        // 1. Initial settled KittyDirect render:
        //    - Buffer cells must be clean blank spaces (NO APC string, NO Skip/ForcedWidth)
        //      while preserving the pane's themed background color.
        //    - Post-draw stream emits DECSC, CUP(row=3,col=5), `a=T,...,i=gif_id0`, DECRC, and
        //      explicit composer cursor restore CUP(row=23,col=13).
        let t1 = t0 + Duration::from_millis(250);
        let mut buf1 = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 100, 30));
        buf1[(4, 2)]
            .set_symbol("X")
            .set_bg(ratatui::style::Color::Rgb(16, 20, 24));
        media.overlay_pixel_slots(std::slice::from_ref(&slot_gif), &mut buf1, false, t1);
        let mut dirty_prev = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 100, 30));
        dirty_prev[(4, 2)].set_symbol("X");
        dirty_prev[(5, 2)].set_symbol("Y");
        for y in 2..8 {
            for x in 4..16 {
                assert_eq!(buf1[(x, y)].symbol(), " ");
            }
        }
        // Neither `(4, 2)` nor `(5, 2)` may be marked `Skip` or `ForcedWidth` — Ratatui's
        // buffer diff must emit clean space updates for every previously dirty cell!
        let diff_coords: Vec<(u16, u16)> = dirty_prev
            .diff(&buf1)
            .into_iter()
            .map(|(x, y, _)| (x, y))
            .collect();
        assert!(diff_coords.contains(&(4, 2)));
        assert!(diff_coords.contains(&(5, 2)));
        assert_eq!(buf1[(4, 2)].bg, ratatui::style::Color::Rgb(16, 20, 24));

        let seq1 = String::from_utf8(media.drain_post_draw_sequences(Some((12, 22)))).unwrap();
        assert!(seq1.contains("\x1b7\x1b[3;5H"));
        assert!(seq1.contains(&format!("i={gif_id0},")));
        assert!(seq1.ends_with("\x1b8\x1b[23;13H"));

        // 2. Unchanged steady-state frame emits ZERO post-draw bytes (no retransmit, no flicker).
        media.overlay_pixel_slots(std::slice::from_ref(&slot_gif), &mut buf1, false, t1);
        assert!(media.drain_post_draw_sequences(Some((12, 22))).is_empty());

        // 3. In-place GIF frame swap at the exact same Rect draws frame 1 FIRST, then deletes
        //    frame 0 via `a=d,d=I,i=gif_id0,q=2` (zero flicker AND zero frame stacking).
        let _ = media.tick_animations(
            std::slice::from_ref(&slot_gif),
            &mut app,
            t1 + Duration::from_millis(120),
        );
        let _ = media.tick_animations(
            std::slice::from_ref(&slot_gif),
            &mut app,
            t1 + Duration::from_millis(240),
        );
        assert_eq!(media.players.get(&gif_url).map(GifAnimationPlayer::frame_index), Some(1));
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot_gif),
            &mut buf1,
            false,
            t1 + Duration::from_millis(250),
        );
        let seq_anim = String::from_utf8(media.drain_post_draw_sequences(None)).unwrap();
        let draw_new_pos = seq_anim
            .find(&format!("i={gif_id1},"))
            .expect("must draw gif frame 1");
        let del_old_pos = seq_anim
            .find(&format!("\x1b_Ga=d,d=I,i={gif_id0},q=2\x1b\\"))
            .expect("must delete previous gif frame 0");
        assert!(
            draw_new_pos < del_old_pos,
            "same-rect GIF swap should draw new frame before deleting old frame"
        );

        // 4. Media deck switch to a different-sized photo (with settled clock) deletes the old
        //    GIF placement BEFORE drawing the photo (preventing GIF-over-photo overlap).
        let slot_photo = ImageSlot {
            url: photo_url.clone(),
            rect: Rect::new(4, 2, 18, 8),
            visible: Rect::new(4, 2, 18, 8),
            clip_top: 0,
            animated: false,
            focused: true,
        };
        media.last_slot_geom = vec![(photo_url.clone(), slot_photo.rect, slot_photo.visible)];
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot_photo),
            &mut buf1,
            false,
            t1 + Duration::from_millis(500),
        );
        let seq_switch = String::from_utf8(media.drain_post_draw_sequences(None)).unwrap();
        let del_gif_pos = seq_switch
            .find(&format!("\x1b_Ga=d,d=I,i={gif_id1},q=2\x1b\\"))
            .expect("media switch must delete old gif placement");
        let draw_photo_pos = seq_switch
            .find(&format!("i={photo_id},"))
            .expect("media switch must draw new photo");
        assert!(
            del_gif_pos < draw_photo_pos,
            "different-sized media switch must delete old image before placing new image"
        );

        // 5. Scrolling / modal occlusion drops direct placements -> emits global `a=d,d=A,q=2`
        //    immediately so zero ghost trails remain over scrolled chat text or modals.
        let slot_scrolled = ImageSlot {
            url: photo_url.clone(),
            rect: Rect::new(4, 5, 18, 8),
            visible: Rect::new(4, 5, 18, 8),
            clip_top: 0,
            animated: false,
            focused: true,
        };
        let t_scroll = t1 + Duration::from_millis(600);
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot_scrolled),
            &mut buf1,
            false,
            t_scroll,
        );
        let seq_scroll = String::from_utf8(media.drain_post_draw_sequences(None)).unwrap();
        assert_eq!(seq_scroll, "\x1b_Ga=d,d=A,q=2\x1b\\");

        // After scroll settles (>150ms), emits ONLY the new settled coordinates (row 6, col 5).
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot_scrolled),
            &mut buf1,
            false,
            t_scroll + Duration::from_millis(250),
        );
        let seq_settled = String::from_utf8(media.drain_post_draw_sequences(None)).unwrap();
        assert!(seq_settled.contains("\x1b[6;5H"));
        assert!(seq_settled.contains(&format!("i={photo_id},")));

        // 6. Resize/theme invalidation forces a clean `d=A` wipe + redraw of visible placements.
        media.invalidate_direct_placements();
        media.overlay_pixel_slots(
            std::slice::from_ref(&slot_scrolled),
            &mut buf1,
            false,
            t_scroll + Duration::from_millis(300),
        );
        let seq_inval = String::from_utf8(media.drain_post_draw_sequences(None)).unwrap();
        assert!(seq_inval.starts_with("\x1b_Ga=d,d=A,q=2\x1b\\"));
        assert!(seq_inval.contains(&format!("i={photo_id},")));
    }
}
