//! Lens's sounds (Arcade Link SPEC §8.8): starting a selection, snapping to a
//! window, the capture, something found in it, an action finished, and nothing
//! found. Link's player applies every rule (off, volume, the OS's own sound
//! settings, bursts); Lens only says what happened.

use arcade_link::sound::{AppOverride, Sounds};
use lens_core::settings::SoundSetting;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

/// Lens's player, started on the first sound: the background instance (8 MB, SPEC §8 budgets) never
/// loads the sound library until a capture makes a sound.
#[derive(Clone)]
pub struct Player {
    cell: Arc<OnceLock<Sounds>>,
    app: Arc<Mutex<AppOverride>>,
    start: Arc<dyn Fn() -> Sounds + Send + Sync>,
}

impl Player {
    /// The player for Lens, through the system's sound output; it adds Lens to the Windows Sound panel
    /// when it starts.
    pub fn system(setting: &SoundSetting, data: PathBuf) -> Player {
        Player::new(
            setting,
            Arc::new(move || {
                let _ = arcade_link::sound::register(crate::link::ME, crate::link::NAME, &data);
                Sounds::start(crate::link::ME, &arcade_link::Locations::discover())
            }),
        )
    }

    pub fn new(setting: &SoundSetting, start: Arc<dyn Fn() -> Sounds + Send + Sync>) -> Player {
        Player { cell: Arc::new(OnceLock::new()), app: Arc::new(Mutex::new(app_override(setting))), start }
    }

    fn get(&self) -> &Sounds {
        self.cell.get_or_init(|| {
            let s = (self.start)();
            s.set_override(*self.app.lock().unwrap_or_else(|e| e.into_inner()));
            s
        })
    }

    fn play(&self, event_id: &str) {
        self.get().play(event_id);
    }

    #[cfg(test)]
    pub fn started(&self) -> bool {
        self.cell.get().is_some()
    }

    /// Waits until every sound asked for so far has been handed to the output (tests).
    #[cfg(test)]
    pub fn sync(&self) {
        if let Some(s) = self.cell.get() {
            s.sync();
        }
    }
}

/// The sounds of one selection, from its first drag to its action.
#[derive(Default)]
pub struct Moments {
    detected: bool,
    failed: bool,
}

impl Moments {
    /// A new selection starts (the first drag).
    pub fn arm(&mut self, p: &Player) {
        p.play("lens.arm");
    }

    /// A click picked a whole window.
    pub fn snap(&mut self, p: &Player) {
        p.play("lens.snap");
    }

    /// A region was captured and its analysis started.
    pub fn captured(&mut self, p: &Player) {
        self.detected = false;
        self.failed = false;
        p.play("lens.capture");
    }

    /// Findings arrived; the first in a selection is heard once.
    pub fn found(&mut self, p: &Player, count: usize) {
        if count > 0 && !self.detected {
            self.detected = true;
            p.play("lens.detect");
        }
    }

    /// The analysis finished with `count` findings in all.
    pub fn finished(&mut self, p: &Player, count: usize) {
        if count == 0 {
            self.nothing_found(p);
        }
    }

    /// Nothing usable was found (no findings, or no text for Capture text).
    pub fn nothing_found(&mut self, p: &Player) {
        if !self.failed {
            self.failed = true;
            p.play("lens.fail");
        }
    }

    /// An action finished.
    pub fn done(&mut self, p: &Player) {
        p.play("lens.done");
    }
}

/// Lens's own Sounds setting as Link reads it.
pub fn app_override(s: &SoundSetting) -> AppOverride {
    AppOverride { enabled: s.enabled, volume: s.volume.map(|v| v.min(100)), frequent: s.frequent }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcade_link::sound::testing::Recorder;
    use arcade_link::sound::{Options, OsGates};
    use std::time::{Duration, Instant};

    fn player(tag: &str, setting: &SoundSetting) -> (Recorder, Player, Arc<Mutex<u32>>) {
        let rec = Recorder::default();
        let starts = Arc::new(Mutex::new(0));
        let (r, n, tag) = (rec.clone(), starts.clone(), tag.to_string());
        let p = Player::new(
            setting,
            Arc::new(move || {
                *n.lock().unwrap() += 1;
                let dir = std::env::temp_dir().join(format!("lens-sounds-{tag}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                let options = Options { started: Instant::now() - Duration::from_secs(5), os: OsGates::default, ..Options::default() };
                Sounds::with("arcade.lens", &arcade_link::Locations::under(&dir), Box::new(r.clone()), options)
            }),
        );
        (rec, p, starts)
    }

    fn clips(rec: &Recorder) -> Vec<String> {
        rec.events().into_iter().map(|e| e.0).collect()
    }

    fn gap() {
        std::thread::sleep(Duration::from_millis(110));
    }

    #[test]
    fn capture_and_copy() {
        let (rec, p, _) = player("copy", &SoundSetting::default());
        let mut m = Moments::default();
        m.arm(&p);
        gap();
        m.snap(&p);
        gap();
        m.captured(&p);
        gap();
        m.found(&p, 2);
        m.found(&p, 1);
        gap();
        m.finished(&p, 3);
        m.done(&p);
        p.sync();
        assert_eq!(clips(&rec), ["arm", "tick", "capture", "detect", "success"]);
    }

    #[test]
    fn blank() {
        let (rec, p, _) = player("blank", &SoundSetting::default());
        let mut m = Moments::default();
        m.captured(&p);
        gap();
        m.found(&p, 0);
        m.finished(&p, 0);
        m.nothing_found(&p);
        p.sync();
        assert_eq!(clips(&rec), ["capture", "error"], "one sound for nothing found");
    }

    #[test]
    fn each_selection_detects_once() {
        let (rec, p, _) = player("again", &SoundSetting::default());
        let mut m = Moments::default();
        m.captured(&p);
        m.found(&p, 1);
        gap();
        m.captured(&p);
        m.found(&p, 1);
        p.sync();
        assert_eq!(clips(&rec), ["capture", "detect", "capture", "detect"]);
    }

    #[test]
    fn starts_on_the_first_sound_only() {
        let (rec, p, starts) = player("lazy", &SoundSetting { volume: Some(30), ..SoundSetting::default() });
        let mut m = Moments::default();
        m.found(&p, 0);
        m.finished(&p, 2);
        assert!(!p.started(), "nothing to hear leaves the sound library unloaded");
        m.captured(&p);
        p.sync();
        assert_eq!(*starts.lock().unwrap(), 1);
        let events = rec.events();
        assert_eq!(events.len(), 1);
        assert!((events[0].1 - 0.3).abs() < 0.05, "the setting applies to the started player: {}", events[0].1);
    }
}
