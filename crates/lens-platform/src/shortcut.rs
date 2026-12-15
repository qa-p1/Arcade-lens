//! Global activation shortcut: parsing, conflict detection, registration.

use std::str::FromStr;

use global_hotkey::hotkey::HotKey;
#[cfg(not(windows))]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

/// Normalizes user spellings (`Win`, `Meta`, `Cmd`, `Print`) and parses.
pub fn parse(s: &str) -> Result<HotKey, String> {
    let norm: Vec<String> = s
        .split('+')
        .map(|t| t.trim())
        .map(|t| match t.to_ascii_lowercase().as_str() {
            "win" | "meta" | "super" | "logo" | "cmd" | "command" => "Super".to_string(),
            "control" | "ctrl" => "Ctrl".into(),
            "option" | "alt" => "Alt".into(),
            "print" | "prtsc" | "printscreen" => "PrintScreen".into(),
            "esc" => "Escape".into(),
            _ => t.to_string(),
        })
        .collect();
    HotKey::from_str(&norm.join("+")).map_err(|e| format!("invalid shortcut \"{s}\": {e}"))
}

/// Shortcuts the operating system or desktop commonly owns. Lens never
/// claims these silently; the settings UI warns before using them.
const RESERVED: &[(&str, &str)] = &[
    ("Super+Shift+S", "Windows Snipping Tool"),
    ("PrintScreen", "the system screenshot tool"),
    ("Shift+PrintScreen", "the system screenshot tool"),
    ("Ctrl+PrintScreen", "the system screenshot tool"),
    ("Super+Shift+3", "macOS full-screen screenshot"),
    ("Super+Shift+4", "macOS region screenshot"),
    ("Super+Shift+5", "macOS screenshot toolbar"),
    ("Ctrl+Alt+L", "lock screen (GNOME/Ubuntu)"),
    ("Super+L", "lock screen"),
    ("Ctrl+Alt+Delete", "the system"),
    ("Ctrl+Alt+T", "open terminal (Ubuntu)"),
    ("Super+Space", "input source / Spotlight"),
    ("Ctrl+Space", "input method / Spotlight"),
    ("Alt+Tab", "window switching"),
    ("Super+Tab", "window switching"),
    ("Ctrl+C", "copy"),
    ("Ctrl+V", "paste"),
    ("Super+C", "copy (macOS)"),
    ("Super+V", "paste (macOS) / clipboard history (Windows)"),
];

/// Returns what a shortcut is known to conflict with, if anything.
pub fn known_conflict(s: &str) -> Option<&'static str> {
    let key = parse(s).ok()?;
    RESERVED.iter().find(|(r, _)| parse(r).ok() == Some(key)).map(|(_, what)| *what)
}

/// The activation shortcut, registered with the OS.
///
/// Windows: `RegisterHotKey` on a thread of its own that pumps messages, so the
/// shortcut fires whatever the caller's thread does (Lens's resident waits on a
/// channel and never pumps). Elsewhere: `global-hotkey`, created on the main
/// thread as macOS requires.
#[cfg(not(windows))]
pub struct Shortcuts {
    manager: GlobalHotKeyManager,
    current: Option<HotKey>,
}

#[cfg(not(windows))]
impl Shortcuts {
    /// Must be created on the main thread (required on macOS).
    pub fn new() -> Result<Self, String> {
        Ok(Self { manager: GlobalHotKeyManager::new().map_err(|e| e.to_string())?, current: None })
    }

    /// Replaces the activation shortcut. `None` disables it. On failure the
    /// previous shortcut stays active.
    pub fn set(&mut self, s: Option<&str>) -> Result<(), String> {
        let next = s.map(parse).transpose()?;
        if next == self.current {
            return Ok(());
        }
        if let Some(n) = next {
            self.manager.register(n).map_err(|e| match e {
                global_hotkey::Error::AlreadyRegistered(_) | global_hotkey::Error::FailedToRegister(_) => {
                    format!("{} is already used by another application", s.unwrap_or_default())
                }
                e => e.to_string(),
            })?;
        }
        if let Some(old) = self.current.take() {
            let _ = self.manager.unregister(old);
        }
        self.current = next;
        Ok(())
    }
}

/// Calls `f` whenever a registered shortcut is pressed (not released).
#[cfg(not(windows))]
pub fn on_pressed(f: impl Fn(u32) + Send + Sync + 'static) {
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state() == HotKeyState::Pressed {
            f(e.id());
        }
    }));
}

#[cfg(windows)]
pub use win::{on_pressed, Shortcuts};

#[cfg(windows)]
mod win {
    use std::sync::{Arc, Mutex};

    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT};
    use windows_sys::Win32::UI::WindowsAndMessaging::WM_HOTKEY;

    use crate::msgthread::MsgThread;

    type Handler = Arc<dyn Fn(u32) + Send + Sync>;
    static HANDLER: Mutex<Option<Handler>> = Mutex::new(None);

    pub struct Shortcuts {
        thread: MsgThread,
        current: Option<(u32, u32)>,
        /// The hotkey id in use (1 or 2; 0 for none): the next one registers under the other id, so the old
        /// shortcut stays until the new one is held.
        id: i32,
    }

    impl Shortcuts {
        pub fn new() -> Result<Self, String> {
            let thread = MsgThread::start(
                "lens-shortcut",
                Some(Box::new(|msg, id| {
                    if msg == WM_HOTKEY {
                        let handler = HANDLER.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(f) = handler {
                            f(id as u32);
                        }
                    }
                })),
            )?;
            Ok(Self { thread, current: None, id: 0 })
        }

        /// Replaces the activation shortcut. `None` disables it. On failure the
        /// previous shortcut stays active.
        pub fn set(&mut self, s: Option<&str>) -> Result<(), String> {
            let next = s.map(native).transpose()?;
            if next == self.current {
                return Ok(());
            }
            let old = self.id;
            let id = if old == 1 { 2 } else { 1 };
            let held = self
                .thread
                .run(move || {
                    // SAFETY: thread-bound registrations (no window) on the thread that pumps their WM_HOTKEY.
                    unsafe {
                        if let Some((mods, vk)) = next {
                            if RegisterHotKey(std::ptr::null_mut(), id, mods | MOD_NOREPEAT, vk) == 0 {
                                return false;
                            }
                        }
                        if old != 0 {
                            UnregisterHotKey(std::ptr::null_mut(), old);
                        }
                    }
                    true
                })
                .unwrap_or(false);
            if !held {
                return Err(format!("{} is already used by another application", s.unwrap_or_default()));
            }
            self.current = next;
            self.id = if next.is_some() { id } else { 0 };
            Ok(())
        }
    }

    impl Drop for Shortcuts {
        fn drop(&mut self) {
            let id = self.id;
            if id != 0 {
                // SAFETY: as in `set`; runs before the thread's quit message.
                self.thread.post(move || unsafe {
                    UnregisterHotKey(std::ptr::null_mut(), id);
                });
            }
        }
    }

    /// Calls `f` whenever a registered shortcut is pressed (`MOD_NOREPEAT`: once per press).
    pub fn on_pressed(f: impl Fn(u32) + Send + Sync + 'static) {
        *HANDLER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// `(MOD_*, virtual key)` for a shortcut in any spelling Lens accepts.
    pub(super) fn native(s: &str) -> Result<(u32, u32), String> {
        let spelled: Vec<&str> = s
            .split('+')
            .map(str::trim)
            .map(|t| match t.to_ascii_lowercase().as_str() {
                "print" | "prtsc" | "printscreen" | "print_screen" => "Print",
                _ => t,
            })
            .collect();
        let canonical = arcade_link::accelerator::normalize(&spelled.join("+")).map_err(|e| format!("invalid shortcut \"{s}\": {e}"))?;
        arcade_link::hotkeys::windows_native(&canonical).ok_or_else(|| format!("{s} can't be a global shortcut"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_and_conflicts() {
        assert_eq!(parse("ctrl+alt+shift+l").unwrap(), parse("Control+Option+Shift+L").unwrap());
        assert_eq!(parse("Win+Shift+S").unwrap(), parse("Super+Shift+S").unwrap());
        assert!(parse("Ctrl+").is_err());
        assert_eq!(known_conflict("Win+Shift+S"), Some("Windows Snipping Tool"));
        assert_eq!(known_conflict("Ctrl+Alt+L"), Some("lock screen (GNOME/Ubuntu)"));
        assert_eq!(known_conflict("Ctrl+Alt+Shift+L"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings() {
        assert_eq!(win::native("Ctrl+Alt+Shift+L"), Ok((2 | 1 | 4, 0x4C)));
        assert_eq!(win::native("Win+Shift+S"), Ok((8 | 4, 0x53)));
        assert_eq!(win::native("PrintScreen").map(|(_, vk)| vk), Ok(0x2C));
        assert!(win::native("Ctrl+").is_err());
    }
}
