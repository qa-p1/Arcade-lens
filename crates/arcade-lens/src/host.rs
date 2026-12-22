//! The desktop [`Host`]: real clipboard, launching, terminals and files.
//!
//! Overlay-only services (pins, annotation, measure mode, window control)
//! belong to the overlay shell and are reported as unsupported here, so the
//! palette simply doesn't offer them.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use image::RgbaImage;
use lens_core::host::{Host, HostFeatures, OpenPathMode, SaveRequest};
use lens_core::{LensError, Result, Settings};

pub struct DesktopHost {
    settings: Settings,
    collections: PathBuf,
    features: HostFeatures,
    /// Long-lived processes own the clipboard themselves; short-lived ones
    /// (CLI runs, Wayland window processes) hand it to wl-copy/xclip so it
    /// survives process exit.
    long_lived: bool,
}

/// On Linux the program that set the clipboard serves it, and arboard stops
/// serving when its last `Clipboard` drops. Long-lived processes keep one.
#[cfg(target_os = "linux")]
static HELD_CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);

#[derive(Debug, PartialEq, Eq)]
enum ClipboardHelper {
    WlCopy,
    Xclip,
    /// The package that provides the helper this session needs.
    Missing(&'static str),
}

/// The program that keeps a short-lived process's copy alive after it exits.
fn clipboard_helper(wayland: bool, wl_copy: bool, xclip: bool) -> ClipboardHelper {
    match (wayland, wl_copy, xclip) {
        (true, true, _) => ClipboardHelper::WlCopy,
        (_, _, true) => ClipboardHelper::Xclip,
        (true, false, false) => ClipboardHelper::Missing("wl-clipboard"),
        (false, _, false) => ClipboardHelper::Missing("xclip"),
    }
}

fn clipboard_error(e: arboard::Error) -> LensError {
    LensError::Failed(format!("clipboard: {e}"))
}

/// The program `cmd` on PATH (with `.exe` on Windows): the one lookup Lens uses to decide what it can offer.
pub(crate) fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).flat_map(|d| [d.join(cmd), d.join(format!("{cmd}.exe"))]).find(|p| p.is_file())
}

fn spawn(program: &str, args: &[&str]) -> Result<()> {
    arcade_link::process::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(reap)
        .map_err(|e| LensError::Failed(format!("{program}: {e}")))
}

/// Lets a started program run on its own, and collects it when it ends: the background instance lives for days, and
/// each program it opened would otherwise stay in the process table until Lens quits.
fn reap(mut child: std::process::Child) {
    let _ = std::thread::Builder::new().name("lens-reap".into()).stack_size(64 * 1024).spawn(move || child.wait());
}

/// `path` as a `file://` address. Everything but unreserved characters is escaped, commas too: dbus-send splits its
/// arrays at them.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.as_os_str().as_encoded_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(*b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Shows a file selected in the file manager. Where none answers (a window manager without one that speaks
/// FileManager1), opens the folder instead.
#[cfg(not(any(windows, target_os = "macos")))]
fn reveal_linux(path: &Path, long_lived: bool) -> Result<()> {
    let uri = format!("array:string:{}", file_uri(path));
    let folder = path.parent().unwrap_or(path).to_string_lossy().into_owned();
    let mut call = arcade_link::process::command("dbus-send");
    call.args(["--session", "--print-reply", "--dest=org.freedesktop.FileManager1", "--type=method_call", "/org/freedesktop/FileManager1"])
        .args(["org.freedesktop.FileManager1.ShowItems", &uri, "string:"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut show = move || match call.status() {
        Ok(s) if s.success() => Ok(()),
        _ => open_default(&folder),
    };
    // Starting a file manager takes a while: only a process about to exit waits for the answer.
    if long_lived {
        std::thread::spawn(show);
        return Ok(());
    }
    show()
}

/// Single-quotes a string for POSIX shells.
#[cfg_attr(windows, allow(dead_code))]
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn expand_home(p: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home().join(rest),
        Err(_) => p.to_path_buf(),
    }
}

fn home() -> PathBuf {
    directories::UserDirs::new().map(|u| u.home_dir().to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

/// Picks `name`, or `name (2)`, `name (3)`… so nothing is ever overwritten.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_string(), format!(".{e}")),
        None => (name.to_string(), String::new()),
    };
    (2..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).expect("unbounded")
}

/// Terminal emulators and how to make each run `bash -c <script>`.
const TERMINALS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("konsole", &["-e"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("foot", &[]),
    ("xfce4-terminal", &["-x"]),
    ("tilix", &["-e"]),
    ("xterm", &["-e"]),
];

impl DesktopHost {
    pub fn new(settings: Settings, collections: PathBuf) -> Self {
        let mut f =
            HostFeatures::OPEN_URI | HostFeatures::OPEN_PATH | HostFeatures::SAVE_FILE | HostFeatures::EDITOR | HostFeatures::PERSIST | HostFeatures::DOWNLOAD;
        f |= HostFeatures::CLIPBOARD_TEXT | HostFeatures::CLIPBOARD_IMAGE | HostFeatures::CLIPBOARD_READ;
        if cfg!(any(target_os = "macos", windows)) || which("dbus-send").is_some() {
            f |= HostFeatures::REVEAL_PATH;
        }
        if cfg!(target_os = "macos") {
            f |= HostFeatures::QUICK_LOOK;
        }
        if cfg!(windows) || which("lp").is_some() {
            f |= HostFeatures::PRINT;
        }
        if settings.browser.as_deref().is_some_and(|b| private_flag(b).is_some()) {
            f |= HostFeatures::PRIVATE_BROWSING;
        }
        let host = Self { settings, collections, features: f, long_lived: false };
        let features = if host.terminal_program().is_some() { f | HostFeatures::TERMINAL } else { f };
        Self { features, ..host }
    }

    pub fn long_lived(mut self) -> Self {
        self.long_lived = true;
        self
    }

    fn terminal_program(&self) -> Option<(String, Vec<String>)> {
        if cfg!(any(target_os = "macos", windows)) {
            return Some((String::new(), vec![]));
        }
        if let Some(t) = self.settings.terminal.clone().or_else(|| std::env::var("TERMINAL").ok()) {
            let mut parts = t.split_whitespace().map(String::from);
            let program = parts.next()?;
            let mut args: Vec<String> = parts.collect();
            if args.is_empty() {
                let name = Path::new(&program).file_name()?.to_string_lossy().to_string();
                args = TERMINALS.iter().find(|(n, _)| *n == name).map(|(_, a)| a.iter().map(|s| s.to_string()).collect()).unwrap_or_else(|| vec!["-e".into()]);
            }
            return Some((program, args));
        }
        TERMINALS.iter().find(|(n, _)| which(n).is_some()).map(|(n, a)| (n.to_string(), a.iter().map(|s| s.to_string()).collect()))
    }

    fn save_dir(&self, requested: Option<PathBuf>) -> PathBuf {
        requested
            .map(|d| expand_home(&d))
            .or_else(|| self.settings.screenshot_dir.as_deref().map(expand_home))
            .or_else(|| directories::UserDirs::new().and_then(|u| u.picture_dir().map(|p| p.join("Arcade Lens"))))
            .unwrap_or_else(|| home().join("Arcade Lens"))
    }

    fn pipe_to(&self, program: &str, args: &[&str], bytes: &[u8]) -> Result<()> {
        let mut child = arcade_link::process::command(program).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        child.stdin.take().expect("piped").write_all(bytes)?;
        let status = child.wait()?;
        status.success().then_some(()).ok_or_else(|| LensError::Failed(format!("{program} exited with {status}")))
    }

    /// On Linux the clipboard belongs to a running process; a short-lived CLI
    /// would lose it on exit, so hand it to wl-copy/xclip when available.
    fn linux_clipboard(&self, mime: &str, bytes: &[u8]) -> Option<Result<()>> {
        if !cfg!(target_os = "linux") || self.long_lived {
            return None;
        }
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        Some(match clipboard_helper(wayland, which("wl-copy").is_some(), which("xclip").is_some()) {
            ClipboardHelper::WlCopy => self.pipe_to("wl-copy", &["--type", mime], bytes),
            ClipboardHelper::Xclip => self.pipe_to("xclip", &["-selection", "clipboard", "-t", mime, "-i"], bytes),
            // Without a helper the copy would vanish when this process exits,
            // after reporting success (LN-2): say what to install instead.
            ClipboardHelper::Missing(package) => Err(LensError::Failed(format!("Copying needs {package} on this system; install it and try again."))),
        })
    }

    fn with_clipboard<T>(&self, f: impl FnOnce(&mut arboard::Clipboard) -> std::result::Result<T, arboard::Error>) -> Result<T> {
        #[cfg(target_os = "linux")]
        if self.long_lived {
            let mut held = HELD_CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
            if held.is_none() {
                *held = Some(arboard::Clipboard::new().map_err(clipboard_error)?);
            }
            return f(held.as_mut().expect("just set")).map_err(clipboard_error);
        }
        arboard::Clipboard::new().and_then(|mut c| f(&mut c)).map_err(clipboard_error)
    }
}

fn private_flag(browser: &str) -> Option<&'static str> {
    let b = browser.to_ascii_lowercase();
    if b.contains("firefox") || b.contains("librewolf") {
        Some("--private-window")
    } else if b.contains("edge") {
        Some("--inprivate")
    } else if b.contains("chrom") || b.contains("brave") || b.contains("vivaldi") {
        Some("--incognito")
    } else {
        None
    }
}

pub(crate) fn open_default(target: &str) -> Result<()> {
    if cfg!(target_os = "macos") {
        spawn("open", &[target])
    } else if cfg!(windows) {
        spawn("rundll32", &["url.dll,FileProtocolHandler", target])
    } else {
        spawn("xdg-open", &[target])
    }
}

impl Host for DesktopHost {
    fn features(&self) -> HostFeatures {
        self.features
    }

    fn set_clipboard_text(&self, text: &str) -> Result<()> {
        if let Some(r) = self.linux_clipboard("text/plain;charset=utf-8", text.as_bytes()) {
            return r;
        }
        self.with_clipboard(|c| c.set_text(text))
    }

    fn set_clipboard_image(&self, image: &RgbaImage) -> Result<()> {
        let png = lens_actions::util::encode(image, lens_core::settings::ImageFormat::Png)?;
        if let Some(r) = self.linux_clipboard("image/png", &png) {
            return r;
        }
        let data = arboard::ImageData { width: image.width() as usize, height: image.height() as usize, bytes: image.as_raw().into() };
        self.with_clipboard(|c| c.set_image(data))
    }

    fn clipboard_text(&self) -> Result<String> {
        self.with_clipboard(|c| c.get_text())
    }

    fn open_uri(&self, uri: &str, private: bool) -> Result<()> {
        match (&self.settings.browser, private) {
            (Some(b), true) => {
                let flag = private_flag(b).ok_or_else(|| LensError::Unsupported("private browsing for this browser".into()))?;
                spawn(b, &[flag, uri])
            }
            (Some(b), false) if uri.starts_with("http") => spawn(b, &[uri]),
            _ => open_default(uri),
        }
    }

    fn open_path(&self, path: &Path, mode: OpenPathMode) -> Result<()> {
        let p = path.to_string_lossy();
        match mode {
            OpenPathMode::Default | OpenPathMode::ImageEditor => open_default(&p),
            OpenPathMode::Editor => match &self.settings.editor {
                Some(e) => spawn(e, &[&p]),
                None => open_default(&p),
            },
            #[cfg(windows)]
            OpenPathMode::Reveal => reveal_windows(path),
            #[cfg(target_os = "macos")]
            OpenPathMode::Reveal => spawn("open", &["-R", &p]),
            #[cfg(not(any(windows, target_os = "macos")))]
            OpenPathMode::Reveal => reveal_linux(path, self.long_lived),
            OpenPathMode::Terminal => self.terminal(Some(path), None, false),
            OpenPathMode::QuickLook if cfg!(target_os = "macos") => spawn("qlmanage", &["-p", &p]),
            OpenPathMode::QuickLook => Err(LensError::Unsupported("Quick Look".into())),
        }
    }

    fn terminal(&self, cwd: Option<&Path>, command: Option<&str>, execute: bool) -> Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            // PowerShell cannot pre-fill its prompt, so "paste" means: copy, then open.
            let mut args = vec!["-NoExit".to_string()];
            match (command, execute) {
                (Some(c), true) => args.extend(["-Command".into(), c.to_string()]),
                (Some(c), false) => {
                    self.set_clipboard_text(c)?;
                    self.notify("Command copied — paste it with Ctrl+V");
                }
                _ => {}
            }
            // Interactive terminal: allocate a real console instead of CREATE_NO_WINDOW.
            #[allow(clippy::disallowed_methods)]
            let mut cmd = std::process::Command::new("powershell");
            cmd.args(&args).creation_flags(CREATE_NEW_CONSOLE);
            if let Some(d) = cwd {
                cmd.current_dir(d);
            }
            cmd.spawn().map(reap).map_err(|e| LensError::Failed(e.to_string()))
        }
        #[cfg(not(windows))]
        {
            // bash's `read -e -i` pre-fills an editable prompt: the user sees the
            // exact command and nothing runs until they press Enter.
            let script = match (command, execute) {
                (Some(c), true) => format!("{c}; exec \"${{SHELL:-bash}}\""),
                (Some(c), false) => {
                    format!("read -r -e -i {} -p '$ ' __lens_cmd && history -s \"$__lens_cmd\" && eval \"$__lens_cmd\"; exec \"${{SHELL:-bash}}\"", sh_quote(c))
                }
                (None, _) => "exec \"${SHELL:-bash}\"".to_string(),
            };
            if cfg!(target_os = "macos") {
                let cd = cwd.map(|d| format!("cd {}; ", sh_quote(&d.to_string_lossy()))).unwrap_or_default();
                let full = format!("{cd}bash -c {}", sh_quote(&script));
                let apple = full.replace('\\', "\\\\").replace('"', "\\\"");
                return spawn(
                    "osascript",
                    &["-e", &format!("tell application \"Terminal\" to do script \"{apple}\""), "-e", "tell application \"Terminal\" to activate"],
                );
            }
            let (program, mut args) =
                self.terminal_program().ok_or_else(|| LensError::Unsupported("no terminal emulator found; set `terminal` in settings".into()))?;
            args.extend(["bash".into(), "-c".into(), script]);
            let mut cmd = arcade_link::process::command(&program);
            cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            if let Some(d) = cwd {
                cmd.current_dir(d);
            }
            cmd.spawn().map(reap).map_err(|e| LensError::Failed(format!("{program}: {e}")))
        }
    }

    fn save_file(&self, r: SaveRequest) -> Result<PathBuf> {
        let dir = self.save_dir(r.directory);
        fs::create_dir_all(&dir)?;
        let name: String = r.suggested_name.chars().map(|c| if "/\\:*?\"<>|".contains(c) { '-' } else { c }).collect();
        let path = unique_path(&dir, &name);
        // create_new: never overwrite, even if a file appeared since unique_path.
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        f.write_all(&r.bytes)?;
        Ok(path)
    }

    fn download(&self, url: &str) -> Result<PathBuf> {
        let bytes = crate::net::get_bytes(url, 512 * 1024 * 1024).map_err(|e| LensError::Failed(format!("download: {e}")))?;
        let name =
            url.split(['?', '#']).next().and_then(|u| u.rsplit('/').find(|s| !s.is_empty())).filter(|n| !n.contains(':')).unwrap_or("download").to_string();
        let dir = directories::UserDirs::new().and_then(|u| u.download_dir().map(Path::to_path_buf)).unwrap_or_else(home);
        self.save_file(SaveRequest { suggested_name: name, bytes, directory: Some(dir), mime: "application/octet-stream".into() })
    }

    fn print(&self, path: &Path) -> Result<()> {
        if cfg!(windows) {
            let script = format!("Start-Process -FilePath '{}' -Verb Print", path.display().to_string().replace('\'', "''"));
            return spawn("powershell", &["-NoProfile", "-Command", &script]);
        }
        let status = arcade_link::process::command("lp").arg(path).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
        status.success().then_some(()).ok_or_else(|| LensError::Failed("the print system rejected the job".into()))
    }

    fn persist(&self, collection: &str, entry: serde_json::Value) -> Result<()> {
        fs::create_dir_all(&self.collections)?;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(self.collections.join(format!("{collection}.jsonl")))?;
        writeln!(f, "{entry}")?;
        Ok(())
    }

    fn notify(&self, message: &str) {
        eprintln!("{message}");
    }
}

#[cfg(windows)]
fn reveal_windows(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let p = path.to_string_lossy().replace('"', "");
    arcade_link::process::command("explorer").raw_arg(format!("/select,\"{p}\"")).spawn().map(reap).map_err(|e| LensError::Failed(e.to_string()))
}

#[cfg(test)]
mod tests {

    /// LN-2: with no helper, a short-lived copy is an error that names the package.
    #[test]
    fn a_missing_clipboard_helper_is_named() {
        assert_eq!(clipboard_helper(true, true, false), ClipboardHelper::WlCopy);
        assert_eq!(clipboard_helper(true, false, true), ClipboardHelper::Xclip);
        assert_eq!(clipboard_helper(false, true, true), ClipboardHelper::Xclip);
        assert_eq!(clipboard_helper(false, false, false), ClipboardHelper::Missing("xclip"));
        assert_eq!(clipboard_helper(true, false, false), ClipboardHelper::Missing("wl-clipboard"));
    }

    use super::*;

    #[test]
    fn a_shown_file_is_a_valid_address() {
        assert_eq!(file_uri(Path::new("/home/a/Pictures/shot 1, #2 100%.png")), "file:///home/a/Pictures/shot%201%2C%20%232%20100%25.png");
        assert_eq!(file_uri(Path::new("/tmp/é.png")), "file:///tmp/%C3%A9.png");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_ended_is_collected() {
        let child = arcade_link::process::command("true").spawn().unwrap();
        let stat = format!("/proc/{}/stat", child.id());
        reap(child);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while Path::new(&stat).exists() {
            assert!(std::time::Instant::now() < end, "still in the process table");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    /// A name that comes from a plugin or a web address cannot put the file outside the folder it is saved in.
    #[test]
    fn saved_names_stay_in_the_folder() {
        let dir = std::env::temp_dir().join(format!("lens-host-names-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let host = DesktopHost::new(Settings::default(), dir.join("c"));
        for name in ["../../escape.png", "..\\..\\escape.png", "/etc/escape.png", "C:\\escape.png", "a/b/c.png"] {
            let path =
                host.save_file(SaveRequest { suggested_name: name.into(), bytes: vec![1], directory: Some(dir.clone()), mime: "image/png".into() }).unwrap();
            assert_eq!(path.parent().unwrap(), dir, "{name} was saved to {}", path.display());
        }
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn never_overwrites() {
        let dir = std::env::temp_dir().join(format!("lens-host-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let host = DesktopHost::new(Settings::default(), dir.join("c"));
        let req = || SaveRequest { suggested_name: "shot.png".into(), bytes: vec![1, 2, 3], directory: Some(dir.clone()), mime: "image/png".into() };
        let a = host.save_file(req()).unwrap();
        let b = host.save_file(req()).unwrap();
        assert_eq!(a.file_name().unwrap(), "shot.png");
        assert_eq!(b.file_name().unwrap(), "shot (2).png");
        fs::remove_dir_all(dir).ok();
    }

    // FS-2 (D15): `collections/*.jsonl` are append-only logs Lens never reads back, so a save adds one line
    // and an older Lens cannot lose or corrupt what a newer one wrote.
    #[test]
    fn saved_colours_and_palettes_are_appended_to_what_is_there() {
        let dir = crate::testdata::temp("collections");
        let collections = dir.join("collections");
        let colors = crate::testdata::install("collections/colors.jsonl", &collections.join("colors.jsonl"));
        let palettes = crate::testdata::install("collections/palettes.jsonl", &collections.join("palettes.jsonl"));
        // A line a newer Lens wrote, with a schema field and a shape this build does not know.
        let newer = b"{\"schema\":2,\"hex\":\"#010203\",\"alpha\":0.5}\n";
        fs::OpenOptions::new().append(true).open(collections.join("colors.jsonl")).unwrap().write_all(newer).unwrap();
        let host = DesktopHost::new(Settings::default(), collections.clone());
        host.persist("colors", serde_json::json!({ "hex": "#ABCDEF" })).unwrap();
        host.persist("palettes", serde_json::json!({ "colors": ["#000000", "#FFFFFF"] })).unwrap();
        let after = fs::read(collections.join("colors.jsonl")).unwrap();
        assert!(after.starts_with(&[colors.as_slice(), newer].concat()), "earlier lines are kept byte for byte");
        let last = String::from_utf8(after).unwrap().lines().last().unwrap().to_string();
        assert_eq!(last, r##"{"hex":"#ABCDEF"}"##, "a v1 line has no schema field, as 0.4.x wrote it");
        let after = fs::read_to_string(collections.join("palettes.jsonl")).unwrap();
        assert!(after.starts_with(std::str::from_utf8(&palettes).unwrap()));
        assert_eq!(after.lines().last().unwrap(), r##"{"colors":["#000000","#FFFFFF"]}"##);
        fs::remove_dir_all(dir).ok();
    }
}
