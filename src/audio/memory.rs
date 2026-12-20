// SPDX-FileCopyrightText: 2026  Amberol contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Keeps playback memory within the limits requested for Amberol:
//!
//! * the default explicit limit is 128 MiB;
//! * automatic mode allows tracks up to 100 MiB at most 150 MiB, and larger
//!   tracks their own size plus 50 MiB;
//! * the user can configure an explicit limit (or its automatic mode);
//! * only the last two played songs keep their cached artwork data.
//!
//! Audio is streamed from disk, so the played file is not held in memory.
//! What does grow is artwork and per-song UI state, especially when a queue
//! contains thousands of tracks. Cover textures are loaded lazily and their
//! caches are bounded, while this module provides a final safety net: if the
//! process still exceeds the playback budget, it drops the caches and asks the
//! allocator to return the freed pages to the system.

use std::{
    cell::RefCell,
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use gtk::glib::{self, ControlFlow};
use gtk::prelude::ObjectExt;
use log::{debug, warn};
use once_cell::sync::{Lazy, OnceCell};

use crate::{
    album::Album,
    audio::{cover_cache, CoverCache, Song},
    utils,
};

/// How many recently played songs keep their cached artwork data.
const RECENT_SONG_LIMIT: usize = 2;

/// Size of the track that is currently playing, or zero when nothing plays.
static CURRENT_FILE_SIZE: AtomicU64 = AtomicU64::new(0);

/// Explicit memory limit in bytes, or zero for the automatic track-size based
/// limit.
static CONFIGURED_LIMIT: AtomicU64 = AtomicU64::new(0);

/// Avoid clearing caches every few seconds while the process is above the
/// limit because of memory that is not ours to release (GTK, GStreamer, the
/// driver, font caches). One attempt every 20 seconds is enough.
static LAST_RECLAIM: Lazy<Mutex<Option<Instant>>> = Lazy::new(|| Mutex::new(None));
static WATCHDOG_STARTED: OnceCell<()> = OnceCell::new();

/// Cache keys associated with a song.
#[derive(Clone, Debug, Default)]
struct SongKeys {
    cover_uuid: Option<String>,
    thumbnails: Vec<PathBuf>,
}

impl SongKeys {
    fn from_song(song: &Song) -> Self {
        Self {
            cover_uuid: song.cover_uuid(),
            thumbnails: song.thumbnail_paths(),
        }
    }
}

struct RecentEntry {
    identity: String,
    song: glib::WeakRef<Song>,
    fallback_keys: SongKeys,
}

impl RecentEntry {
    fn new(song: &Song) -> Self {
        Self {
            identity: song_identity(song),
            song: song.downgrade(),
            fallback_keys: SongKeys::from_song(song),
        }
    }

    fn keys(&self) -> SongKeys {
        match self.song.upgrade() {
            Some(song) => {
                let live = SongKeys::from_song(&song);
                SongKeys {
                    cover_uuid: live
                        .cover_uuid
                        .or_else(|| self.fallback_keys.cover_uuid.clone()),
                    thumbnails: if live.thumbnails.is_empty() {
                        self.fallback_keys.thumbnails.clone()
                    } else {
                        live.thumbnails
                    },
                }
            }
            None => self.fallback_keys.clone(),
        }
    }
}

thread_local! {
    /// Weak references to the last two distinct played songs. The queue keeps
    /// its metadata; this list only controls which per-song artwork data and
    /// cache entries may stay in memory.
    static RECENT_PLAYED: RefCell<VecDeque<RecentEntry>> = RefCell::new(VecDeque::new());
}

fn song_identity(song: &Song) -> String {
    match song.uuid() {
        Some(uuid) => format!("u:{uuid}"),
        None => format!("f:{}", song.uri()),
    }
}

/// Clamps a memory limit in MiB. Zero means automatic mode; non-zero values
/// are limited to the supported range.
pub fn clamp_memory_limit_mib(limit_mib: u32) -> u32 {
    if limit_mib == 0 {
        0
    } else {
        limit_mib.clamp(utils::MEMORY_LIMIT_MIN_MB, utils::MEMORY_LIMIT_MAX_MB)
    }
}

fn configured_limit_bytes(limit_mib: u32) -> u64 {
    let clamped = clamp_memory_limit_mib(limit_mib);
    u64::from(clamped) * 1024 * 1024
}

/// Applies the user configured limit. Zero selects the automatic track-size
/// based limit.
pub fn set_configured_memory_limit_mib(limit_mib: u32) {
    let clamped = clamp_memory_limit_mib(limit_mib);
    let bytes = configured_limit_bytes(clamped);
    let previous = CONFIGURED_LIMIT.swap(bytes, Ordering::Relaxed);
    if previous != bytes {
        debug!(
            "Playback memory limit set to {}",
            if clamped == 0 {
                "automatic".to_string()
            } else {
                format!("{} MiB", clamped)
            }
        );
        enforce(true);
    }
}

pub fn set_current_playback_size(file_size: u64) {
    CURRENT_FILE_SIZE.store(file_size, Ordering::Relaxed);

    if file_size > 0 {
        // A new song is a good moment to check whether the previous queue
        // left more artwork in memory than the new budget allows.
        enforce_if_needed();
    }
}

/// Resolves the active playback budget. An explicit limit always applies,
/// regardless of the current track size; otherwise the automatic track-size
/// based limit is used.
fn resolve_playback_budget(configured_bytes: u64, current_file_size: u64) -> Option<u64> {
    if configured_bytes > 0 {
        Some(configured_bytes)
    } else if current_file_size == 0 {
        None
    } else {
        Some(utils::playback_memory_limit(current_file_size))
    }
}

/// Returns the current limit in bytes, or `None` when nothing is playing and
/// no explicit limit is configured.
pub fn playback_budget() -> Option<u64> {
    resolve_playback_budget(
        CONFIGURED_LIMIT.load(Ordering::Relaxed),
        CURRENT_FILE_SIZE.load(Ordering::Relaxed),
    )
}

/// Remembers the song that started playing. Older songs beyond the last two
/// distinct ones release their cached palette and cover data, and their cache
/// entries are dropped unless another recent song still uses them.
pub fn remember_played_song(song: &Song) {
    let identity = song_identity(song);

    RECENT_PLAYED.with(|recent| {
        let mut recent = recent.borrow_mut();

        if recent
            .back()
            .is_some_and(|entry| entry.identity == identity)
        {
            if let Some(entry) = recent.back_mut() {
                entry.song = song.downgrade();
                entry.fallback_keys = SongKeys::from_song(song);
            }
            return;
        }

        // Moving a previously played song to the front must not evict its
        // data; it simply becomes the most recent one again.
        if let Some(position) = recent.iter().position(|entry| entry.identity == identity) {
            recent.remove(position);
        }

        // Songs that were dropped from the queue cannot keep any per-song
        // state; release whatever shared cache entries only they referenced.
        let mut index = 0;
        while index < recent.len() {
            if recent[index].song.upgrade().is_none() {
                let dead = recent.remove(index).unwrap();
                evict_entry(dead, &recent);
            } else {
                index += 1;
            }
        }

        recent.push_back(RecentEntry::new(song));
        while recent.len() > RECENT_SONG_LIMIT {
            let old = recent.pop_front().unwrap();
            evict_entry(old, &recent);
        }
    });
}

/// Forgets a song that was removed from the queue, so it no longer occupies
/// one of the recent slots and its cached artwork is released. Cache entries
/// still used by the remaining recent songs are preserved.
pub fn forget_played_song(song: &Song) {
    let keys = SongKeys::from_song(song);
    let identity = song_identity(song);

    // The removed song will not return to the queue, so drop its palette and
    // temporary cover path immediately.
    song.clear_cached_data();

    RECENT_PLAYED.with(|recent| {
        let mut recent = recent.borrow_mut();
        let mut index = 0;
        while index < recent.len() {
            let matches_identity = recent[index].identity == identity;
            let matches_song = recent[index]
                .song
                .upgrade()
                .is_some_and(|other| other.equals(song));
            if matches_identity || matches_song {
                recent.remove(index);
            } else {
                index += 1;
            }
        }
        evict_keys(&keys, &recent);
    });
}

/// Clears the list of recently played songs when the queue is cleared, and
/// releases the per-song data and cache entries they still held.
pub fn forget_recent_songs() {
    let entries: Vec<RecentEntry> =
        RECENT_PLAYED.with(|recent| recent.borrow_mut().drain(..).collect());
    let remaining = VecDeque::new();
    for entry in entries {
        evict_entry(entry, &remaining);
    }
}

fn evict_entry(entry: RecentEntry, remaining: &VecDeque<RecentEntry>) {
    let keys = entry.keys();
    if let Some(song) = entry.song.upgrade() {
        song.clear_cached_data();
    }
    evict_keys(&keys, remaining);
}

fn evict_keys(keys: &SongKeys, remaining: &VecDeque<RecentEntry>) {
    let mut keep_cover_uuids: Vec<String> = Vec::new();
    let mut keep_thumbnails: Vec<PathBuf> = Vec::new();
    for entry in remaining {
        let other = entry.keys();
        if let Some(uuid) = other.cover_uuid {
            if !keep_cover_uuids.contains(&uuid) {
                keep_cover_uuids.push(uuid);
            }
        }
        for path in other.thumbnails {
            if !keep_thumbnails.contains(&path) {
                keep_thumbnails.push(path);
            }
        }
    }

    let mut released = false;
    if let Some(uuid) = &keys.cover_uuid {
        if !keep_cover_uuids.contains(uuid) {
            cover_cache::forget_cover(uuid);
            released = true;
        }
    }
    for path in &keys.thumbnails {
        if !keep_thumbnails.contains(path) {
            cover_cache::forget_thumbnail(path);
            released = true;
        }
    }
    if released {
        utils::release_unused_memory();
    }
}

#[cfg(target_os = "linux")]
fn process_rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    Some(resident_pages.saturating_mul(page_size as u64))
}

#[cfg(windows)]
fn process_rss_bytes() -> Option<u64> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        size: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        peak_paged_pool_usage: usize,
        paged_pool_usage: usize,
        peak_non_paged_pool_usage: usize,
        non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            size: u32,
        ) -> i32;
    }

    let mut counters = std::mem::MaybeUninit::<ProcessMemoryCounters>::zeroed();
    let size = std::mem::size_of::<ProcessMemoryCounters>() as u32;
    // The Win32 API fills the C layout on success for this pseudo-handle.
    unsafe {
        if K32GetProcessMemoryInfo(GetCurrentProcess(), counters.as_mut_ptr(), size) == 0 {
            return None;
        }
        Some(counters.assume_init().working_set_size as u64)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn process_rss_bytes() -> Option<u64> {
    None
}

/// Drops every artwork cache and returns the freed pages to the OS.
///
/// The periodic watchdog calls this only when the process is above its
/// playback budget. A playlist edit is an explicit moment at which the user
/// expects the removed songs (and, above all, their textures and palettes) to
/// stop occupying memory, so the window calls this directly after removals.
pub fn reclaim() {
    cover_cache::clear_thumbnail_cache();
    if let Ok(mut covers) = CoverCache::global().lock() {
        covers.clear();
    }
    Album::clear_cover_cache();
    utils::release_unused_memory();
}

/// Checks the current playback budget and releases cached artwork if the
/// process is above it.
pub fn enforce_if_needed() {
    enforce(false);
}

fn enforce(force: bool) {
    let Some(budget) = playback_budget() else {
        return;
    };
    let Some(rss) = process_rss_bytes() else {
        return;
    };
    if rss <= budget {
        return;
    }

    let now = Instant::now();
    if let Ok(mut last) = LAST_RECLAIM.lock() {
        if !force
            && last
                .map(|last| now.duration_since(last) < Duration::from_secs(20))
                .unwrap_or(false)
        {
            return;
        }
        *last = Some(now);
    } else {
        warn!("Unable to lock the playback memory guard");
        return;
    }

    debug!(
        "Playback memory is {} MiB, above the {} MiB budget; releasing cover caches",
        rss / (1024 * 1024),
        budget / (1024 * 1024)
    );
    reclaim();

    if let Some(after) = process_rss_bytes() {
        debug!(
            "Playback memory after reclaim: {} MiB",
            after / (1024 * 1024)
        );
    }
}

/// Starts the periodic memory check. Safe to call more than once.
pub fn start_watchdog() {
    if WATCHDOG_STARTED.set(()).is_err() {
        return;
    }

    glib::timeout_add_seconds_local(10, || {
        enforce_if_needed();
        ControlFlow::Continue
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gio;
    use gtk::prelude::FileExt;
    use std::{fs, io::Write, path::Path};

    fn write_wav(path: &Path) {
        let sample_rate = 8_000u32;
        let data_len = sample_rate * 2;
        let mut file = fs::File::create(path).unwrap();
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&sample_rate.to_le_bytes()).unwrap();
        file.write_all(&(sample_rate * 2).to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&data_len.to_le_bytes()).unwrap();
        file.write_all(&vec![0u8; data_len as usize]).unwrap();
    }

    #[cfg(test)]
    fn recent_identities() -> Vec<String> {
        RECENT_PLAYED.with(|recent| {
            recent
                .borrow()
                .iter()
                .map(|entry| entry.identity.clone())
                .collect()
        })
    }

    #[test]
    fn memory_limit_clamps_custom_values() {
        assert_eq!(clamp_memory_limit_mib(0), 0);
        assert_eq!(clamp_memory_limit_mib(1), utils::MEMORY_LIMIT_MIN_MB);
        assert_eq!(clamp_memory_limit_mib(64), 64);
        assert_eq!(clamp_memory_limit_mib(128), 128);
        assert_eq!(clamp_memory_limit_mib(u32::MAX), utils::MEMORY_LIMIT_MAX_MB);
        assert_eq!(configured_limit_bytes(192), 192u64 * 1024 * 1024);
        assert_eq!(configured_limit_bytes(0), 0);
    }

    #[test]
    fn explicit_budget_overrides_track_size_limit() {
        assert_eq!(resolve_playback_budget(0, 0), None);
        assert_eq!(
            resolve_playback_budget(0, 1024),
            Some(utils::playback_memory_limit(1024))
        );
        let explicit = 64 * 1024 * 1024;
        assert_eq!(resolve_playback_budget(explicit, 0), Some(explicit));
        // Even a huge track keeps the explicitly configured limit.
        assert_eq!(
            resolve_playback_budget(explicit, 200 * 1024 * 1024),
            Some(explicit)
        );
    }

    #[test]
    fn recent_tracking_keeps_last_two_songs_and_forgets_removed() {
        let mut dir = std::env::temp_dir();
        dir.push(format!("amberol-memory-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_song = |name: &str| {
            let path = dir.join(name);
            write_wav(&path);
            Song::from_uri(&gio::File::for_path(&path).uri()).unwrap()
        };
        let song_a = make_song("a.wav");
        let song_b = make_song("b.wav");
        let song_c = make_song("c.wav");
        let id_a = song_identity(&song_a);
        let id_b = song_identity(&song_b);
        let id_c = song_identity(&song_c);

        forget_recent_songs();
        remember_played_song(&song_a);
        remember_played_song(&song_b);
        remember_played_song(&song_b);
        assert_eq!(recent_identities(), vec![id_a.clone(), id_b.clone()]);

        remember_played_song(&song_c);
        assert_eq!(recent_identities(), vec![id_b.clone(), id_c.clone()]);

        // Replaying an older recent song moves it to the front without
        // evicting the other recent song.
        remember_played_song(&song_b);
        assert_eq!(recent_identities(), vec![id_c.clone(), id_b.clone()]);

        forget_played_song(&song_c);
        assert_eq!(recent_identities(), vec![id_b.clone()]);

        forget_recent_songs();
        assert!(recent_identities().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
