use crate::extractor::{AudioMetadata, SearchResult};
use crate::library::{LibraryStore, TrackRecord, sanitize_cache_id};
use crate::queue::PlayQueue;
use crate::{AppWindow, TrackRow};
use slint::ComponentHandle;
use std::cell::RefCell;
use std::collections::HashMap;
use tracing::info;

const COVER_CACHE_CAPACITY: usize = 250;
const COVER_CACHE_EVICT_BATCH: usize = 32;

struct CoverLruCache {
    entries: HashMap<String, (slint::Image, u64)>,
    tick: u64,
}

impl CoverLruCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    fn get(&mut self, id: &str) -> Option<slint::Image> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((img, last_used)) = self.entries.get_mut(id) {
            *last_used = tick;
            return Some(img.clone());
        }
        None
    }

    fn insert(&mut self, id: String, img: slint::Image) {
        if self.entries.len() >= COVER_CACHE_CAPACITY && !self.entries.contains_key(&id) {
            let mut oldest: Vec<(String, u64)> = self
                .entries
                .iter()
                .map(|(k, (_, used))| (k.clone(), *used))
                .collect();
            oldest.sort_unstable_by_key(|(_, used)| *used);
            for (evict_key, _) in oldest.into_iter().take(COVER_CACHE_EVICT_BATCH) {
                self.entries.remove(&evict_key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(id, (img, self.tick));
    }
}

thread_local! {
    static COVER_IMAGE_CACHE: RefCell<CoverLruCache> = RefCell::new(CoverLruCache::new());
}

/// Loads a track cover image using an in-memory UI thread LRU cache to avoid redundant PNG disk decoding.
pub fn load_cached_cover_image(library: &LibraryStore, id: &str) -> Option<slint::Image> {
    if id.is_empty() {
        return None;
    }
    let cached = COVER_IMAGE_CACHE.with(|cache| cache.borrow_mut().get(id));
    if let Some(img) = cached {
        return Some(img);
    }
    let cover_file = library.cover_path(id);
    if !cover_file.exists() {
        return None;
    }
    let img = slint::Image::load_from_path(&cover_file).ok()?;
    COVER_IMAGE_CACHE.with(|cache| {
        cache.borrow_mut().insert(id.to_string(), img.clone());
    });
    Some(img)
}

pub fn sanitize_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\u{FFFD}' && c != '\u{FFFC}' && (!c.is_control() || c == ' '))
        .collect()
}

pub fn record_from_search(result: SearchResult) -> TrackRecord {
    TrackRecord {
        id: result.id,
        title: sanitize_text(&result.title),
        artist: sanitize_text(&result.uploader.unwrap_or_else(|| "Unknown artist".into())),
        duration_secs: result.duration,
        thumbnail_url: result.thumbnail,
    }
}

pub fn record_from_audio(meta: &AudioMetadata) -> TrackRecord {
    TrackRecord {
        id: meta.id.clone(),
        title: sanitize_text(&meta.title),
        artist: sanitize_text(
            &meta
                .uploader
                .clone()
                .unwrap_or_else(|| "Unknown artist".into()),
        ),
        duration_secs: meta.duration,
        thumbnail_url: meta.thumbnail.clone(),
    }
}

pub fn requested_video_id(query: &str) -> Option<&str> {
    let query = query.split_once('?')?.1.split('#').next()?;
    query.split('&').find_map(|part| {
        part.split_once('=')
            .filter(|(key, _)| *key == "v")
            .map(|(_, value)| value)
    })
}

pub fn query_video_id(query: &str) -> String {
    requested_video_id(query)
        .map(str::to_string)
        .unwrap_or_else(|| query.to_string())
}

pub fn track_row_model(
    tracks: Vec<(TrackRecord, String)>,
    library: &LibraryStore,
    current_key: Option<&str>,
) -> slint::ModelRc<TrackRow> {
    let curr = current_key.unwrap_or_default();
    let curr_vid = if !curr.is_empty() {
        query_video_id(curr)
    } else {
        String::new()
    };

    let favorite_ids = library.favorite_ids_snapshot();
    let cached_audio_ids = library.cached_audio_snapshot();

    let rows = tracks
        .into_iter()
        .map(|(track, key)| {
            let cover = load_cached_cover_image(library, &track.id).unwrap_or_default();
            let duration = track.duration_label();
            let is_current = if !curr.is_empty() {
                key == curr
                    || (!track.id.is_empty() && (track.id == curr_vid || curr.contains(&track.id)))
            } else {
                false
            };
            let is_favorite = favorite_ids.contains(&track.id);
            let is_cached = cached_audio_ids.contains(&sanitize_cache_id(&track.id));
            TrackRow {
                key: slint::SharedString::from(key),
                title: slint::SharedString::from(track.title),
                artist: slint::SharedString::from(track.artist),
                duration: slint::SharedString::from(duration),
                cover,
                is_current,
                is_favorite,
                is_cached,
            }
        })
        .collect::<Vec<_>>();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

pub fn records_model(
    records: Vec<TrackRecord>,
    library: &LibraryStore,
    current_key: Option<&str>,
) -> slint::ModelRc<TrackRow> {
    track_row_model(
        records
            .into_iter()
            .map(|record| {
                let key = record.video_url();
                (record, key)
            })
            .collect(),
        library,
        current_key,
    )
}

pub fn queue_items_model(queue: &PlayQueue, library: &LibraryStore) -> slint::ModelRc<TrackRow> {
    let current_key = queue.current_query();
    let history_len = queue.history_len();
    let favorite_ids = library.favorite_ids_snapshot();
    let cached_audio_ids = library.cached_audio_snapshot();
    let rows = queue
        .all_playlist_items()
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let track = TrackRecord {
                id: query_video_id(&item.query),
                title: item.title,
                artist: item.artist,
                duration_secs: item.duration_secs,
                thumbnail_url: item.thumbnail_url,
            };
            let cover = load_cached_cover_image(library, &track.id).unwrap_or_default();
            let duration = track.duration_label();
            let is_current = current_key.is_some() && index == history_len;
            let is_favorite = favorite_ids.contains(&track.id);
            let is_cached = cached_audio_ids.contains(&sanitize_cache_id(&track.id));
            TrackRow {
                key: slint::SharedString::from(item.query),
                title: slint::SharedString::from(track.title),
                artist: slint::SharedString::from(track.artist),
                duration: slint::SharedString::from(duration),
                cover,
                is_current,
                is_favorite,
                is_cached,
            }
        })
        .collect::<Vec<_>>();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

pub fn current_queue_index(queue: &PlayQueue) -> i32 {
    if queue.current_query().is_some() {
        queue.current_index().map(|idx| idx as i32).unwrap_or(-1)
    } else {
        -1
    }
}

static LAST_SYNCED_QUEUE_REV: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
static LAST_SYNCED_LIBRARY_REV: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

pub fn sync_queue_to_ui(ui: &AppWindow, queue: &PlayQueue, library: &LibraryStore) {
    let queue_rev = queue.revision();
    let library_rev = library.ui_revision();
    ui.set_queue_items(queue_items_model(queue, library));
    ui.set_current_queue_index(current_queue_index(queue));
    LAST_SYNCED_QUEUE_REV.store(queue_rev, std::sync::atomic::Ordering::Release);
    LAST_SYNCED_LIBRARY_REV.store(library_rev, std::sync::atomic::Ordering::Release);
}

pub fn sync_queue_to_ui_if_needed(ui: &AppWindow, queue: &PlayQueue, library: &LibraryStore) {
    let queue_rev = queue.revision();
    let library_rev = library.ui_revision();
    if LAST_SYNCED_QUEUE_REV.load(std::sync::atomic::Ordering::Acquire) != queue_rev
        || LAST_SYNCED_LIBRARY_REV.load(std::sync::atomic::Ordering::Acquire) != library_rev
    {
        sync_queue_to_ui(ui, queue, library);
    }
}

pub fn apply_queue_expanded(ui: &AppWindow, expanded: bool) {
    let current_size = ui.window().size().to_logical(ui.window().scale_factor());
    let logical_w = current_size.width.max(540.0);
    let target_h = if expanded {
        current_size.height.max(460.0)
    } else {
        185.0
    };
    let size_changes = (current_size.height - target_h).abs() > 0.5
        || (current_size.width - logical_w).abs() > 0.5;

    ui.set_queue_expanded(expanded);

    if size_changes {
        #[cfg(target_os = "windows")]
        if ui.window().is_visible() {
            crate::win32_window::flush_dwm();
        }

        ui.window()
            .set_size(slint::LogicalSize::new(logical_w, target_h));
        ui.window().request_redraw();
    }
}

pub async fn cache_track_cover(
    client: reqwest::Client,
    library: LibraryStore,
    track: TrackRecord,
) {
    if library.cover_path(&track.id).exists() {
        return;
    }
    let Some(url) = track.thumbnail_url else {
        return;
    };
    if let Ok(response) = client.get(url).send().await
        && response.status().is_success()
        && let Ok(bytes) = response.bytes().await
        && let Err(error) = library.store_cover(&track.id, &bytes)
    {
        info!("Could not cache cover art: {:#}", error);
    }
}

pub fn is_url(query: &str) -> bool {
    query.starts_with("http://") || query.starts_with("https://") || query.starts_with("www.")
}