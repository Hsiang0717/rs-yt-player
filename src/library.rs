use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub fn format_duration_secs(seconds: f64) -> String {
    let total_secs = seconds.max(0.0).round() as u64;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackRecord {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_secs: Option<f64>,
    pub thumbnail_url: Option<String>,
}

impl TrackRecord {
    pub fn video_url(&self) -> String {
        if self.id.starts_with("http://") || self.id.starts_with("https://") {
            self.id.clone()
        } else {
            format!("https://www.youtube.com/watch?v={}", self.id)
        }
    }

    pub fn duration_label(&self) -> String {
        let Some(duration) = self.duration_secs else {
            return "--:--".into();
        };
        format_duration_secs(duration)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    One,
    All,
}

impl RepeatMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "REPEAT OFF",
            Self::One => "REPEAT ONE",
            Self::All => "REPEAT ALL",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::One,
            Self::One => Self::All,
            Self::All => Self::Off,
        }
    }
}

fn default_volume() -> f32 {
    1.0
}

fn default_autoplay() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LibraryData {
    #[serde(default)]
    favorites: Vec<TrackRecord>,
    #[serde(default)]
    recent: Vec<TrackRecord>,
    #[serde(default)]
    repeat_mode: RepeatMode,
    #[serde(default)]
    shuffle_enabled: bool,
    #[serde(default = "default_volume")]
    volume: f32,
    #[serde(default)]
    muted: bool,
    #[serde(default = "default_autoplay")]
    autoplay_enabled: bool,
    #[serde(default)]
    always_on_top: bool,
    #[serde(default)]
    queue_expanded: bool,
    #[serde(default)]
    window_pos: Option<(i32, i32)>,
    #[serde(default)]
    last_track: Option<TrackRecord>,
    #[serde(default)]
    last_position_secs: f32,
    #[serde(default)]
    saved_queue: Vec<TrackRecord>,
}

impl Default for LibraryData {
    fn default() -> Self {
        Self {
            favorites: Vec::new(),
            recent: Vec::new(),
            repeat_mode: RepeatMode::Off,
            shuffle_enabled: false,
            volume: 1.0,
            muted: false,
            autoplay_enabled: true,
            always_on_top: false,
            queue_expanded: false,
            window_pos: None,
            last_track: None,
            last_position_secs: 0.0,
            saved_queue: Vec::new(),
        }
    }
}

struct PersistSignal {
    dirty: bool,
    shutdown: bool,
}

struct LibraryPersister {
    signal: Arc<(Mutex<PersistSignal>, Condvar)>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LibraryPersister {
    fn spawn(data: Arc<Mutex<LibraryData>>, path: Arc<PathBuf>) -> Self {
        let signal = Arc::new((
            Mutex::new(PersistSignal {
                dirty: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let signal_bg = Arc::clone(&signal);
        let handle = std::thread::Builder::new()
            .name("library-persister".to_string())
            .spawn(move || {
                let (lock, cvar) = &*signal_bg;
                loop {
                    let mut guard = lock.lock().unwrap();
                    while !guard.dirty && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap();
                    }
                    if guard.shutdown {
                        let needs_flush = guard.dirty;
                        guard.dirty = false;
                        drop(guard);
                        if needs_flush {
                            let snapshot = data.lock().unwrap().clone();
                            write_library_atomic(&path, &snapshot);
                        }
                        break;
                    }
                    // Coalesce rapid mutations (e.g. volume drags) over a 300ms window
                    let deadline = Instant::now() + Duration::from_millis(300);
                    while !guard.shutdown {
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        let (next_guard, timeout) = cvar.wait_timeout(guard, rem).unwrap();
                        guard = next_guard;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                    guard.dirty = false;
                    drop(guard);
                    let snapshot = data.lock().unwrap().clone();
                    write_library_atomic(&path, &snapshot);
                }
            })
            .ok();

        Self {
            signal,
            handle: Mutex::new(handle),
        }
    }

    fn mark_dirty(&self) {
        let (lock, cvar) = &*self.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.dirty = true;
            cvar.notify_one();
        }
    }
}

impl Drop for LibraryPersister {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            cvar.notify_one();
        }
        if let Ok(mut handle_guard) = self.handle.lock()
            && let Some(handle) = handle_guard.take()
        {
            let _ = handle.join();
        }
    }
}

pub fn sanitize_cache_id(id: &str) -> String {
    id.chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .collect()
}

fn scan_cached_audio_ids(dir: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(ext, "m4a" | "webm" | "opus" | "mp3") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.len() > 1024
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            ids.insert(stem.to_string());
        }
    }
    ids
}

fn write_library_atomic(path: &Path, data: &LibraryData) {
    let result = (|| -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(data)?;
        std::fs::write(&tmp_path, &bytes)?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        warn!("Could not save music library atomically: {:#}", error);
    }
}

#[derive(Clone)]
pub struct LibraryStore {
    data: Arc<Mutex<LibraryData>>,
    path: Arc<PathBuf>,
    persister: Arc<LibraryPersister>,
    cached_audio_ids: Arc<RwLock<HashSet<String>>>,
    ui_revision: Arc<AtomicU64>,
}

impl LibraryStore {
    pub fn load() -> Self {
        Self::load_from_path(data_path())
    }

    fn load_from_path(path: PathBuf) -> Self {
        let bak_path = path.with_extension("json.bak");
        let data = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<LibraryData>(&bytes) {
                Ok(data) => data,
                Err(error) => {
                    warn!("Corrupted library.json detected ({:#}); backing up to .bak", error);
                    let _ = std::fs::copy(&path, &bak_path);
                    if let Ok(bak_bytes) = std::fs::read(&bak_path)
                        && let Ok(recovered) = serde_json::from_slice::<LibraryData>(&bak_bytes)
                    {
                        info!("Recovered library state from backup file.");
                        recovered
                    } else {
                        LibraryData::default()
                    }
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LibraryData::default(),
            Err(error) => {
                warn!("Could not open saved music library: {:#}", error);
                LibraryData::default()
            }
        };
        let data = Arc::new(Mutex::new(data));
        let path = Arc::new(path);
        let audio_dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("audio_cache");
        let cached_audio_ids = Arc::new(RwLock::new(scan_cached_audio_ids(&audio_dir)));
        let persister = Arc::new(LibraryPersister::spawn(Arc::clone(&data), Arc::clone(&path)));
        Self {
            data,
            path,
            persister,
            cached_audio_ids,
            ui_revision: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn flush(&self) {
        let (lock, _) = &*self.persister.signal;
        if let Ok(mut guard) = lock.lock() {
            guard.dirty = false;
        }
        let snapshot = self.data.lock().unwrap().clone();
        write_library_atomic(&self.path, &snapshot);
    }

    pub fn favorite_ids_snapshot(&self) -> HashSet<String> {
        self.data
            .lock()
            .unwrap()
            .favorites
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn ui_revision(&self) -> u64 {
        self.ui_revision.load(Ordering::Acquire)
    }

    pub fn cached_audio_snapshot(&self) -> HashSet<String> {
        self.cached_audio_ids.read().unwrap().clone()
    }

    pub fn mark_audio_cached(&self, id: &str) {
        let safe_id = sanitize_cache_id(id);
        if !safe_id.is_empty() && self.cached_audio_ids.write().unwrap().insert(safe_id) {
            self.ui_revision.fetch_add(1, Ordering::Release);
        }
    }

    pub fn favorites(&self) -> Vec<TrackRecord> {
        self.data.lock().unwrap().favorites.clone()
    }

    pub fn recent(&self) -> Vec<TrackRecord> {
        self.data.lock().unwrap().recent.clone()
    }

    pub fn find_track(&self, id: &str) -> Option<TrackRecord> {
        let data = self.data.lock().unwrap();
        data.favorites
            .iter()
            .chain(data.recent.iter())
            .chain(data.saved_queue.iter())
            .chain(data.last_track.iter())
            .find(|t| t.id == id)
            .cloned()
    }

    pub fn is_favorite(&self, id: &str) -> bool {
        self.data
            .lock()
            .unwrap()
            .favorites
            .iter()
            .any(|track| track.id == id)
    }

    /// Toggle a favorite and return its new favorite state.
    pub fn toggle_favorite(&self, track: TrackRecord) -> bool {
        let mut data = self.data.lock().unwrap();
        let favorited = if let Some(index) = data.favorites.iter().position(|saved| saved.id == track.id) {
            data.favorites.remove(index);
            false
        } else {
            data.favorites.insert(0, track);
            true
        };
        self.ui_revision.fetch_add(1, Ordering::Release);
        self.save_locked(&data);
        favorited
    }

    /// Add multiple tracks to favorites if they are not already favorited.
    /// Newly added tracks are prepended at the head of favorites in their original playlist order.
    /// Returns the list of newly added tracks.
    pub fn add_favorites(&self, tracks: Vec<TrackRecord>) -> Vec<TrackRecord> {
        let mut data = self.data.lock().unwrap();
        let mut added = Vec::new();
        for track in tracks {
            if !track.id.is_empty() && !data.favorites.iter().any(|saved| saved.id == track.id) {
                added.push(track);
            }
        }
        if !added.is_empty() {
            for track in added.iter().rev() {
                data.favorites.insert(0, track.clone());
            }
            self.ui_revision.fetch_add(1, Ordering::Release);
            self.save_locked(&data);
        }
        added
    }

    pub fn record_played(&self, track: TrackRecord) {
        let mut data = self.data.lock().unwrap();
        data.recent.retain(|saved| saved.id != track.id);
        data.recent.insert(0, track.clone());
        data.recent.truncate(100);
        data.last_track = Some(track);
        self.save_locked(&data);
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.data.lock().unwrap().repeat_mode
    }

    pub fn set_repeat_mode(&self, mode: RepeatMode) {
        let mut data = self.data.lock().unwrap();
        data.repeat_mode = mode;
        self.save_locked(&data);
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.data.lock().unwrap().shuffle_enabled
    }

    pub fn set_shuffle_enabled(&self, enabled: bool) {
        let mut data = self.data.lock().unwrap();
        data.shuffle_enabled = enabled;
        self.save_locked(&data);
    }

    pub fn volume(&self) -> f32 {
        self.data.lock().unwrap().volume.clamp(0.0, 1.0)
    }

    pub fn is_muted(&self) -> bool {
        self.data.lock().unwrap().muted
    }

    pub fn set_volume_state(&self, volume: f32, muted: bool) {
        let mut data = self.data.lock().unwrap();
        let clamped = volume.clamp(0.0, 1.0);
        if (data.volume - clamped).abs() < 0.005 && data.muted == muted {
            return;
        }
        data.volume = clamped;
        data.muted = muted;
        self.save_locked(&data);
    }

    pub fn autoplay_enabled(&self) -> bool {
        self.data.lock().unwrap().autoplay_enabled
    }

    pub fn set_autoplay_enabled(&self, enabled: bool) {
        let mut data = self.data.lock().unwrap();
        data.autoplay_enabled = enabled;
        self.save_locked(&data);
    }

    pub fn always_on_top(&self) -> bool {
        self.data.lock().unwrap().always_on_top
    }

    pub fn set_always_on_top(&self, enabled: bool) {
        let mut data = self.data.lock().unwrap();
        data.always_on_top = enabled;
        self.save_locked(&data);
    }

    pub fn queue_expanded(&self) -> bool {
        self.data.lock().unwrap().queue_expanded
    }

    pub fn set_queue_expanded(&self, expanded: bool) {
        let mut data = self.data.lock().unwrap();
        if data.queue_expanded == expanded {
            return;
        }
        data.queue_expanded = expanded;
        self.save_locked(&data);
    }

    pub fn window_pos(&self) -> Option<(i32, i32)> {
        self.data.lock().unwrap().window_pos
    }

    pub fn set_window_pos(&self, x: i32, y: i32) {
        let mut data = self.data.lock().unwrap();
        if data.window_pos == Some((x, y)) {
            return;
        }
        data.window_pos = Some((x, y));
        self.save_locked(&data);
    }

    pub fn last_session(&self) -> (Option<TrackRecord>, f32, Vec<TrackRecord>) {
        let data = self.data.lock().unwrap();
        (
            data.last_track.clone(),
            data.last_position_secs,
            data.saved_queue.clone(),
        )
    }

    pub fn update_playback_position(&self, pos_secs: f32) {
        let mut data = self.data.lock().unwrap();
        if (data.last_position_secs - pos_secs).abs() < 2.0 {
            return;
        }
        data.last_position_secs = pos_secs.max(0.0);
        self.save_locked(&data);
    }

    pub fn save_queue(&self, items: Vec<TrackRecord>) {
        let mut data = self.data.lock().unwrap();
        if data.saved_queue == items {
            return;
        }
        data.saved_queue = items;
        self.save_locked(&data);
    }

    pub fn audio_cache_dir(&self) -> PathBuf {
        self.path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("audio_cache")
    }

    pub fn find_cached_audio(&self, id: &str) -> Option<PathBuf> {
        let safe_id = sanitize_cache_id(id);
        if safe_id.is_empty() {
            return None;
        }
        let dir = self.audio_cache_dir();
        for ext in &["m4a", "webm", "opus", "mp3"] {
            let candidate = dir.join(format!("{}.{}", safe_id, ext));
            if candidate.is_file() {
                if let Ok(meta) = std::fs::metadata(&candidate) {
                    if meta.len() > 1024 {
                        if self.cached_audio_ids.write().unwrap().insert(safe_id) {
                            self.ui_revision.fetch_add(1, Ordering::Release);
                        }
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    pub fn is_audio_cached(&self, id: &str) -> bool {
        let safe_id = sanitize_cache_id(id);
        if safe_id.is_empty() {
            return false;
        }
        if self.cached_audio_ids.read().unwrap().contains(&safe_id) {
            return true;
        }
        self.find_cached_audio(id).is_some()
    }

    pub fn touch_cached_audio(&self, id: &str) {
        if let Some(path) = self.find_cached_audio(id) {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(std::time::SystemTime::now()));
        }
    }

    pub fn cover_path(&self, id: &str) -> PathBuf {
        let safe_id: String = id
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
            .collect();
        self.path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("covers")
            .join(format!("{}.png", safe_id))
    }

    pub fn store_cover(&self, id: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
        let path = self.cover_path(id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let image = image::load_from_memory(bytes)?;
        let resized = if image.width() > 256 || image.height() > 256 {
            image.thumbnail(256, 256)
        } else {
            image
        };
        resized.save_with_format(&path, image::ImageFormat::Png)?;
        Ok(path)
    }

    /// Background non-blocking LRU disk cache pruning + legacy temp file cleanup.
    /// Does NOT decode PNG files on startup!
    pub fn prune_cache_async(&self, max_covers: usize) {
        let covers_dir = self
            .path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("covers");
        let audio_dir = self.audio_cache_dir();
        let favorite_ids: std::collections::HashSet<String> = self
            .favorites()
            .into_iter()
            .map(|t| {
                t.id.chars()
                    .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
                    .collect()
            })
            .collect();

        let cached_audio_ids = Arc::clone(&self.cached_audio_ids);
        let ui_revision = Arc::clone(&self.ui_revision);
        std::thread::spawn(move || {
            // 1. Clean up any legacy %TEMP%\rs_yt_cover_*.png files
            if let Ok(temp_entries) = std::fs::read_dir(std::env::temp_dir()) {
                for entry in temp_entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && name.starts_with("rs_yt_cover_")
                        && name.ends_with(".png")
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }

            // 2. Evict oldest non-favorite cover files if count exceeds max_covers
            if covers_dir.exists()
                && let Ok(entries) = std::fs::read_dir(&covers_dir)
            {
                let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("png") {
                            return None;
                        }
                        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                        if favorite_ids.contains(stem) {
                            return None;
                        }
                        let modified = entry
                            .metadata()
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                        Some((path, modified))
                    })
                    .collect();

                if files.len() > max_covers {
                    files.sort_by_key(|(_, modified)| *modified);
                    let to_remove = files.len() - max_covers;
                    for (path, _) in files.into_iter().take(to_remove) {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }

            // 3. Audio Cache: clean temporary/part files and enforce LRU budget (3GB or 200 non-favorite songs)
            const MAX_AUDIO_CACHE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
            const MAX_AUDIO_CACHE_COUNT: usize = 200;
            if audio_dir.exists()
                && let Ok(entries) = std::fs::read_dir(&audio_dir)
            {
                let mut audio_files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
                let mut total_bytes: u64 = 0;

                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    // Remove incomplete / part downloads older than 1 hour or immediate cleanup
                    if name.ends_with(".part") || name.ends_with(".downloading") || name.ends_with(".ytdl") {
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }

                    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    let Ok(meta) = entry.metadata() else { continue };
                    let size = meta.len();
                    total_bytes = total_bytes.saturating_add(size);

                    // Pinned favorites are never evicted
                    if !favorite_ids.contains(stem) {
                        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                        audio_files.push((path, size, modified));
                    }
                }

                if total_bytes > MAX_AUDIO_CACHE_BYTES || audio_files.len() > MAX_AUDIO_CACHE_COUNT {
                    audio_files.sort_by_key(|(_, _, modified)| *modified);
                    let mut remaining_count = audio_files.len();
                    for (path, size, _) in audio_files {
                        if total_bytes <= MAX_AUDIO_CACHE_BYTES && remaining_count <= MAX_AUDIO_CACHE_COUNT {
                            break;
                        }
                        if std::fs::remove_file(&path).is_ok() {
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                                && cached_audio_ids.write().unwrap().remove(stem)
                            {
                                ui_revision.fetch_add(1, Ordering::Release);
                            }
                            total_bytes = total_bytes.saturating_sub(size);
                            remaining_count = remaining_count.saturating_sub(1);
                        }
                    }
                }
            }
        });
    }

    fn save_locked(&self, _data: &LibraryData) {
        self.persister.mark_dirty();
    }
}

fn data_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("YouTubeAudioPlayer").join("library.json")
}

#[cfg(test)]
mod tests {
    use super::{LibraryStore, RepeatMode, TrackRecord, format_duration_secs};
    use std::path::PathBuf;

    struct TempLibraryDir(PathBuf);

    impl TempLibraryDir {
        fn new() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rs-yt-player-library-test-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create isolated library test directory");
            Self(path)
        }
    }

    impl Drop for TempLibraryDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample_track(id: &str) -> TrackRecord {
        TrackRecord {
            id: id.into(),
            title: format!("Track {id}"),
            artist: "Test artist".into(),
            duration_secs: Some(123.0),
            thumbnail_url: Some(format!("https://example.invalid/{id}.jpg")),
        }
    }

    #[test]
    fn favorites_history_session_and_modes_survive_atomic_reload() {
        let temp = TempLibraryDir::new();
        let path = temp.0.join("library.json");
        let store = LibraryStore::load_from_path(path.clone());
        store.toggle_favorite(sample_track("favorite"));
        store.record_played(sample_track("recent"));
        store.set_repeat_mode(RepeatMode::All);
        store.set_shuffle_enabled(true);
        store.set_volume_state(0.65, false);
        store.set_autoplay_enabled(false);
        store.set_always_on_top(true);
        store.update_playback_position(42.5);
        store.save_queue(vec![sample_track("queued-1")]);
        drop(store);

        let reloaded = LibraryStore::load_from_path(path);
        assert!(reloaded.is_favorite("favorite"));
        assert_eq!(reloaded.recent()[0].id, "recent");
        assert_eq!(reloaded.repeat_mode(), RepeatMode::All);
        assert!(reloaded.shuffle_enabled());
        assert!((reloaded.volume() - 0.65).abs() < 0.01);
        assert!(!reloaded.autoplay_enabled());
        assert!(reloaded.always_on_top());
        let (last_track, last_pos, saved_queue) = reloaded.last_session();
        assert_eq!(last_track.unwrap().id, "recent");
        assert!((last_pos - 42.5).abs() < 0.01);
        assert_eq!(saved_queue.len(), 1);
    }

    #[test]
    fn formats_multi_hour_and_standard_durations() {
        assert_eq!(format_duration_secs(65.0), "01:05");
        assert_eq!(format_duration_secs(11142.0), "03:05:42");
    }

    #[test]
    fn audio_cache_detection_and_path_resolution() {
        let temp = TempLibraryDir::new();
        let path = temp.0.join("library.json");
        let store = LibraryStore::load_from_path(path);
        let cache_dir = store.audio_cache_dir();
        std::fs::create_dir_all(&cache_dir).unwrap();

        assert!(!store.is_audio_cached("test_track_1"));

        // Create a dummy cached file (> 1024 bytes)
        let dummy_file = cache_dir.join("test_track_1.m4a");
        std::fs::write(&dummy_file, vec![0u8; 2048]).unwrap();

        assert!(store.is_audio_cached("test_track_1"));
        assert_eq!(
            store.find_cached_audio("test_track_1"),
            Some(dummy_file)
        );
    }

    #[test]
    fn batch_add_favorites_deduplicates_and_preserves_order() {
        let temp = TempLibraryDir::new();
        let path = temp.0.join("library.json");
        let store = LibraryStore::load_from_path(path.clone());

        // Pre-populate with one favorite
        store.toggle_favorite(sample_track("track-2"));

        // Batch add [track-1, track-2, track-3]
        let batch = vec![
            sample_track("track-1"),
            sample_track("track-2"), // already exists
            sample_track("track-3"),
        ];
        let added = store.add_favorites(batch);
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].id, "track-1");
        assert_eq!(added[1].id, "track-3");

        // Favorites should have newly added tracks prepended in original order
        let favs = store.favorites();
        assert_eq!(favs.len(), 3);
        assert_eq!(favs[0].id, "track-1");
        assert_eq!(favs[1].id, "track-3");
        assert_eq!(favs[2].id, "track-2");

        // Adding all duplicates returns empty vec
        let second_batch = vec![sample_track("track-1"), sample_track("track-3")];
        let added2 = store.add_favorites(second_batch);
        assert!(added2.is_empty());
        assert_eq!(store.favorites().len(), 3);
    }

    #[test]
    fn ui_revision_tracks_cache_and_favorite_mutations() {
        let temp = TempLibraryDir::new();
        let path = temp.0.join("library.json");
        let store = LibraryStore::load_from_path(path);
        let cache_dir = store.audio_cache_dir();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let rev0 = store.ui_revision();
        store.mark_audio_cached("track_a");
        let rev1 = store.ui_revision();
        assert!(rev1 > rev0);

        // Idempotent mark does not bump revision
        store.mark_audio_cached("track_a");
        assert_eq!(store.ui_revision(), rev1);

        // Disk cache discovery bumps revision once
        std::fs::write(cache_dir.join("track_b.m4a"), vec![0u8; 2048]).unwrap();
        assert!(store.find_cached_audio("track_b").is_some());
        let rev2 = store.ui_revision();
        assert!(rev2 > rev1);
        assert!(store.find_cached_audio("track_b").is_some());
        assert_eq!(store.ui_revision(), rev2);

        // Favorite mutations bump revision
        store.toggle_favorite(sample_track("fav_1"));
        let rev3 = store.ui_revision();
        assert!(rev3 > rev2);
        assert!(store.add_favorites(vec![sample_track("fav_1")]).is_empty());
        assert_eq!(store.ui_revision(), rev3);
        assert_eq!(store.add_favorites(vec![sample_track("fav_2")]).len(), 1);
        assert!(store.ui_revision() > rev3);
    }
}