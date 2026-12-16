// SPDX-License-Identifier: GPL-2.0-only
//! The per-session marker that says a game with no telemetry is running
//! and wants its own sound played through the wheel.
//!
//! Every other session here starts because telemetry arrived. A game that
//! sends none gives the daemon nothing to notice, so the launcher says so
//! instead: it writes `audio.<its pid>` beside the stream lease
//! ([`crate::lease::dir`]) while such a game runs and removes it when the
//! game exits. While a marker is live the daemon runs a session under
//! [`GAME_ID`] whose only layer is the game's sound
//! ([`crate::effects::Mixer::game_audio_only`]).
//!
//! The pid is in the name so that a marker outliving its launcher (a
//! crash, a kill) stops counting when the launcher is gone. A stale one
//! would otherwise keep the machine's audio output recorded, and played
//! through the rim, for as long as the daemon ran.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The per-game id of an audio session, for `game.<id>.enabled` and
/// `game.<id>.intensity`.
pub const GAME_ID: &str = "game-audio";

/// How often the markers are looked at. A session that starts or stops is
/// noticed this much late, which nobody waiting for a game to load feels.
const CHECK_EVERY: Duration = Duration::from_millis(250);

/// `dir/audio.<pid>`.
pub fn marker_path_in(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("audio.{pid}"))
}

/// Whether `dir` holds a marker whose launcher is still running, going by
/// the process table at `proc`.
pub fn any_live_in(dir: &Path, proc: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_prefix("audio.")
                .and_then(|pid| pid.parse::<u32>().ok())
                .is_some_and(|pid| proc.join(pid.to_string()).exists())
        })
    })
}

/// [`any_live_in`], looked at no more often than [`CHECK_EVERY`].
pub struct Watcher {
    dir: PathBuf,
    checked: Option<Instant>,
    live: bool,
}

impl Watcher {
    pub fn new(dir: PathBuf) -> Self {
        Watcher { dir, checked: None, live: false }
    }

    pub fn live(&mut self, now: Instant) -> bool {
        if self.checked.map_or(true, |t| now.duration_since(t) >= CHECK_EVERY) {
            self.checked = Some(now);
            self.live = any_live_in(&self.dir, Path::new("/proc"));
        }
        self.live
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("logi-audio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_marker_counts_only_while_its_launcher_runs() {
        let dir = tempdir("live");
        let proc = tempdir("proc");
        std::fs::create_dir(proc.join("100")).unwrap();
        assert!(!any_live_in(&dir, &proc), "empty directory");

        std::fs::write(dir.join("lease"), b"").unwrap();
        std::fs::write(dir.join("native.acc"), b"").unwrap();
        std::fs::write(dir.join("audio."), b"").unwrap();
        std::fs::write(dir.join("audio.x"), b"").unwrap();
        assert!(!any_live_in(&dir, &proc), "nothing here is an audio session");

        std::fs::write(marker_path_in(&dir, 200), b"").unwrap();
        assert!(!any_live_in(&dir, &proc), "its launcher is gone");

        std::fs::write(marker_path_in(&dir, 100), b"").unwrap();
        assert!(any_live_in(&dir, &proc));

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!any_live_in(&dir, &proc), "a missing directory is no marker");
        std::fs::remove_dir_all(&proc).unwrap();
    }

    #[test]
    fn this_process_is_in_the_real_process_table() {
        let dir = tempdir("self");
        std::fs::write(marker_path_in(&dir, std::process::id()), b"").unwrap();
        assert!(any_live_in(&dir, Path::new("/proc")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_watcher_looks_again_only_after_a_while() {
        let dir = tempdir("watch");
        let mut watcher = Watcher::new(dir.clone());
        let start = Instant::now();
        assert!(!watcher.live(start));
        std::fs::write(marker_path_in(&dir, std::process::id()), b"").unwrap();
        assert!(!watcher.live(start + CHECK_EVERY / 2), "not looked at yet");
        assert!(watcher.live(start + CHECK_EVERY));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(watcher.live(start + CHECK_EVERY * 3 / 2));
        assert!(!watcher.live(start + CHECK_EVERY * 2));
    }
}
