//! Arcade Link: Lens's presence among the other Arcade apps.
//!
//! The background instance writes Lens's manifest and listens on its
//! endpoint, on a thread started after the IPC listener, so startup never
//! waits for it. With "Connect with other Arcade apps" off, the manifest has
//! no actions and nothing listens.
//!
//! Exposed actions: `lens.capture` (select a region, get the pixels back),
//! `lens.capture_and_act` (the full Lens flow), `lens.analyze` (the palette
//! over an image), `lens.recognize` (headless recognition, also one-shot)
//! and `lens.pin`. Interactive actions are handed to the GUI through
//! [`set_gui`]; each display mode (one process on X11/Windows/macOS, window
//! processes on Wayland) installs its own way of showing them.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use arcade_link::server::{Handler, InvokeContext, Reply};
use arcade_link::{ids, Action, Content, Handoff, InvokeRequest, InvokeResult, LinkError, Locations, Manifest, Presence};
use image::RgbaImage;
use lens_core::cancel::CancelToken;
use lens_core::geometry::Rect;
use lens_core::{Finding, Selection, Settings};
use serde_json::{json, Value};

use crate::config::Paths;
use crate::gui::runtime::Runtime;

pub const ME: &str = ids::LENS;
pub const NAME: &str = "Arcade Lens";
/// The OS identifier (STANDARD §10): desktop file, Wayland app_id / X11
/// WM_CLASS, bundle id and Windows AppUserModelID.
pub const OS_ID: &str = "dev.arcade.Lens";

static ACTIVITY: std::sync::Mutex<Vec<(i64, String)>> = std::sync::Mutex::new(Vec::new());

/// Records one Link exchange for Settings › Connected apps › Recent activity:
/// which app and which action, never the content.
pub fn note_activity(line: impl Into<String>) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let mut log = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
    log.push((now, line.into()));
    let excess = log.len().saturating_sub(50);
    log.drain(..excess);
}

/// This session's Link activity, oldest first: (Unix ms, line).
pub fn recent_activity() -> Vec<(i64, String)> {
    ACTIVITY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
/// Release artifacts embed the published version, including the nightly suffix.
pub const VERSION: &str = match option_env!("ARCADE_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// The manifest for these settings (also printed by `--arcade-manifest`).
pub fn manifest(settings: &Settings) -> Manifest {
    let mut m = Manifest::new(ids::LENS, VERSION, &arcade_link::manifest::current_executable());
    m.launch.background = vec!["--background".into()];
    m.launch.invoke = Some(vec![arcade_link::oneshot::FLAG.into()]);
    // A cleared shortcut stays listed with no keys (SPEC 8.5), so Tools still offers to set it.
    let accelerator = settings.activation_shortcut.as_deref().and_then(|s| arcade_link::accelerator::normalize(s).ok()).unwrap_or_default();
    m.shortcuts.push(arcade_link::manifest::Shortcut { id: "capture".into(), accelerator });
    m.settings.link_enabled = settings.link.enabled;
    m.actions = actions();
    m
}

/// Full cached manifest document used by Link and `--arcade-manifest`.
pub fn document(settings: &Settings, paths: &Paths) -> arcade_link::manifest::ManifestDocument {
    use arcade_link::manifest::{Docs, EventInfo, ManifestAdditions, ManifestDocument};
    ManifestDocument {
        manifest: manifest(settings),
        additions: ManifestAdditions {
            menu: crate::app::hub::menu_items(),
            events: vec![
                EventInfo { id: TEXT_CAPTURED.into(), title: "Lens captures text".into(), gives: Some("text/plain".into()) },
                EventInfo { id: SHORTCUT_USED.into(), title: "Arcade Lens shortcut pressed".into(), gives: None },
            ],
            logs: Some(paths.data.join("logs").to_string_lossy().into_owned()),
            docs: Some(Docs { version: env!("CARGO_PKG_VERSION").into() }),
            install: Some(crate::app::installer::method()),
            ..Default::default()
        },
    }
}

/// The actions Lens exposes: its own five, then one per thing it can find (`lens.recognize:<recognizer>`).
pub fn actions() -> Vec<Action> {
    let mut out = vec![
        Action::new("lens.capture", "Select a region on screen", "capture").produces(&["file/image", "screen/region"]).effects(&["opens-ui"]).interactive(true),
        Action::new("lens.capture_and_act", "Arcade Lens", "capture").effects(&["opens-ui"]).interactive(true),
        Action::new("lens.analyze", "Analyze with Lens", "analyze").accepts(&["file/image"]).effects(&["opens-ui"]).interactive(true),
        Action::new("lens.recognize", "Recognize text and codes", "recognize")
            .accepts(&["file/image", "text/plain"])
            .produces(&["structured/findings", "text/plain"]),
        Action::new("lens.pin", "Pin", "pin").accepts(&["file/image"]).effects(&["opens-ui"]).interactive(true),
    ];
    out.extend(RECOGNIZE.iter().map(recognize_action));
    // Windows and macOS read text with the system's engine; Linux needs Tesseract (a missing one is offered as an
    // install, never as a broken entry).
    if cfg!(target_os = "linux") {
        if let Some(read) = out.iter_mut().find(|a| a.id == format!("{RECOGNIZE_ONE}core.ocr")) {
            read.requires = vec!["engine:tesseract".into()];
            if arcade_link::engines::find_tesseract().is_none() {
                read.available = false;
                read.reason = Some("Tesseract isn't installed".into());
            }
        }
    }
    out
}

/// The prefix of one recognizer's own action.
pub const RECOGNIZE_ONE: &str = "lens.recognize:";

/// What Lens can find, as other apps offer it. `image_only` recognizers read pixels; the rest read text, so on an
/// image Lens reads its text first. `job` is shared with other apps that do the same thing (Box's OCR and QR reader).
struct Recognize {
    id: &'static str,
    title: &'static str,
    image_only: bool,
    job: Option<&'static str>,
    rank: u8,
    keywords: &'static [&'static str],
}

const RECOGNIZE: &[Recognize] = &[
    Recognize { id: "core.ocr", title: "Read text", image_only: true, job: Some("image.read-text"), rank: 70, keywords: &["ocr", "copy text", "extract text"] },
    Recognize {
        id: "core.codes",
        title: "Scan QR codes and barcodes",
        image_only: true,
        job: Some("image.read-code"),
        rank: 70,
        keywords: &["qr", "barcode", "scan"],
    },
    Recognize { id: "core.palette", title: "Pick colours", image_only: true, job: None, rank: 45, keywords: &["palette", "colour", "color", "hex"] },
    Recognize { id: "core.text.url", title: "Find links", image_only: false, job: None, rank: 50, keywords: &["url", "web address"] },
    Recognize {
        id: "core.text.contact",
        title: "Find emails and phone numbers",
        image_only: false,
        job: None,
        rank: 50,
        keywords: &["email", "phone", "contact"],
    },
    Recognize { id: "core.text.datetime", title: "Find dates and times", image_only: false, job: None, rank: 45, keywords: &["date", "time", "calendar"] },
    Recognize { id: "core.text.address", title: "Find addresses", image_only: false, job: None, rank: 45, keywords: &["address", "map"] },
    Recognize { id: "core.text.money", title: "Find amounts of money", image_only: false, job: None, rank: 40, keywords: &["currency", "price", "convert"] },
    Recognize { id: "core.text.units", title: "Find quantities and units", image_only: false, job: None, rank: 40, keywords: &["units", "convert", "measure"] },
    Recognize { id: "core.text.table", title: "Read a table", image_only: false, job: None, rank: 45, keywords: &["table", "csv", "spreadsheet"] },
    Recognize { id: "core.text.geo", title: "Find coordinates", image_only: false, job: None, rank: 35, keywords: &["gps", "location", "latitude"] },
    Recognize { id: "core.text.network", title: "Find IP addresses and domains", image_only: false, job: None, rank: 35, keywords: &["ip", "domain", "host"] },
    Recognize { id: "core.text.ids", title: "Find hashes and IDs", image_only: false, job: None, rank: 35, keywords: &["hash", "uuid", "checksum"] },
    Recognize { id: "core.text.path", title: "Find file paths", image_only: false, job: None, rank: 35, keywords: &["path", "folder", "file"] },
    Recognize { id: "core.text.code", title: "Find code", image_only: false, job: None, rank: 35, keywords: &["code", "snippet", "programming"] },
    Recognize { id: "core.text.command", title: "Find commands", image_only: false, job: None, rank: 35, keywords: &["command", "terminal", "shell"] },
    Recognize { id: "core.text.error", title: "Find error messages", image_only: false, job: None, rank: 35, keywords: &["error", "stack trace", "exception"] },
];

fn recognize_action(r: &Recognize) -> Action {
    let accepts: &[&str] = if r.image_only { &["file/image"] } else { &["file/image", "text/plain"] };
    let mut a = Action::new(&format!("{RECOGNIZE_ONE}{}", r.id), r.title, "recognize").accepts(accepts).produces(&["structured/findings", "text/plain"]);
    a.group = Some("Recognize".into());
    a.job = r.job.map(str::to_owned);
    a.keywords = r.keywords.iter().map(|k| k.to_string()).collect();
    a.rank = accepts.iter().map(|t| (t.to_string(), r.rank)).collect();
    // Findings are shown, never saved.
    a.output = Some(arcade_link::manifest::output::NONE.into());
    a.one_click = true;
    a
}

/// A recognizer's own action as the `lens.recognize` request it stands for (`options.recognizers`).
fn recognize_request(request: InvokeRequest) -> InvokeRequest {
    let Some(id) = request.action.strip_prefix(RECOGNIZE_ONE).map(str::to_owned) else { return request };
    let mut options = request.options.as_object().cloned().unwrap_or_default();
    options.insert("recognizers".into(), json!([id]));
    InvokeRequest { action: "lens.recognize".into(), options: Value::Object(options), ..request }
}

/// What the user selected for `lens.capture`.
pub struct Captured {
    pub image: RgbaImage,
    /// Physical pixels, virtual-desktop space.
    pub rect: Rect,
    pub monitor: Option<String>,
}

type CaptureSender = Mutex<Option<Sender<Captured>>>;

/// The GUI owns the selection sender; a job cancellation can release it
/// even before the GUI processes its queued request.
#[derive(Clone, Debug)]
pub struct CaptureReply(Arc<CaptureSender>);

impl CaptureReply {
    fn new(sender: Sender<Captured>) -> Self {
        Self(Arc::new(Mutex::new(Some(sender))))
    }

    fn cancellation(&self) -> CaptureCancel {
        CaptureCancel(Arc::downgrade(&self.0))
    }

    pub fn is_pending(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    pub fn deliver(self, captured: Captured) {
        if let Some(sender) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = sender.send(captured);
        }
    }
}

/// A weak reference keeps cancellation from retaining the selection sender
/// after the user closes the picker. Its identity scopes GUI dismissal to
/// this capture, so a late cancellation cannot close a newer overlay.
#[derive(Clone, Debug)]
pub struct CaptureCancel(Weak<CaptureSender>);

impl CaptureCancel {
    fn release(&self) {
        if let Some(sender) = self.0.upgrade() {
            sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    pub fn matches(&self, target: &PickTarget) -> bool {
        matches!(target, PickTarget::Reply(reply) if self.0.ptr_eq(&Arc::downgrade(&reply.0)))
    }
}

/// Where a capture's result goes: back to the waiting job (one process), or
/// a file (a Wayland window process, which then exits).
#[derive(Clone, Debug)]
pub enum PickTarget {
    Reply(CaptureReply),
    File(PathBuf),
}

impl PickTarget {
    pub fn is_pending(&self) -> bool {
        match self {
            Self::Reply(reply) => reply.is_pending(),
            Self::File(_) => true,
        }
    }

    /// Delivers the selection. For a file target, writes `<file>` (PNG) and
    /// `<file>.json` (`{rect, monitor}`).
    pub fn deliver(self, captured: Captured) {
        match self {
            PickTarget::Reply(reply) => reply.deliver(captured),
            PickTarget::File(path) => {
                let meta = json!({ "rect": captured.rect, "monitor": captured.monitor });
                if captured.image.save(&path).is_ok() {
                    let _ = std::fs::write(path.with_extension("png.json"), meta.to_string());
                }
            }
        }
    }
}

/// What `lens.capture_and_act` opens: the palette, or one tool directly
/// (`options.mode`: `palette`, `measure`, `pin`, `color`, `text`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    Palette,
    Measure,
    Pin,
    Color,
    /// Select, then copy the recognized text (tray "Capture text").
    Text,
}

impl CaptureMode {
    pub fn parse(hint: Option<&str>) -> Result<Self, LinkError> {
        match hint {
            None | Some("palette") => Ok(Self::Palette),
            Some("measure") => Ok(Self::Measure),
            Some("pin") => Ok(Self::Pin),
            Some("color") => Ok(Self::Color),
            Some("text") => Ok(Self::Text),
            Some(_) => Err(LinkError::unsupported("Unknown Lens capture mode")),
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Palette => "palette",
            Self::Measure => "measure",
            Self::Pin => "pin",
            Self::Color => "color",
            Self::Text => "text",
        }
    }
}

/// An interactive request for the GUI.
#[derive(Clone, Debug)]
pub enum GuiRequest {
    Capture { target: PickTarget, mode: CaptureMode, act: bool },
    CancelCapture(CaptureCancel),
    // Own decoded pixels before acknowledging the caller: its handoff can
    // disappear as soon as our job finishes, before the GUI drains its queue.
    Analyze(Arc<RgbaImage>),
    Pin(Arc<RgbaImage>),
}

type Gui = Box<dyn Fn(GuiRequest) -> bool + Send + Sync>;

fn gui() -> &'static Mutex<Option<Gui>> {
    static GUI: OnceLock<Mutex<Option<Gui>>> = OnceLock::new();
    GUI.get_or_init(|| Mutex::new(None))
}

/// Installs how this process shows interactive requests.
pub fn set_gui(f: impl Fn(GuiRequest) -> bool + Send + Sync + 'static) {
    *gui().lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

fn show(request: GuiRequest) -> Result<(), LinkError> {
    let g = gui().lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        Some(f) if f(request) => Ok(()),
        Some(_) => Err(LinkError::unavailable("Arcade Lens couldn't open its window")),
        None => Err(LinkError::new(arcade_link::ErrorCode::NotRunning, "one-shot mode has no window")),
    }
}

fn image_path(request: &InvokeRequest) -> Result<PathBuf, LinkError> {
    let input = request
        .inputs
        .iter()
        .find(|c| arcade_link::content::type_matches("file/image", &c.kind))
        .ok_or_else(|| LinkError::unsupported("Arcade Lens needs an image"))?;
    let path = PathBuf::from(input.path.clone().unwrap_or_default());
    if !path.is_file() {
        return Err(LinkError::unsupported(format!("{} isn't a readable image", path.display())));
    }
    Ok(path)
}

fn gui_image(request: &InvokeRequest) -> Result<Arc<RgbaImage>, LinkError> {
    let path = image_path(request)?;
    image::open(&path).map(|image| Arc::new(image.to_rgba8())).map_err(|e| LinkError::unsupported(format!("{}: {e}", path.display())))
}

/// Text form of a finding for other apps (no image payloads).
fn finding_json(f: &Finding) -> Value {
    json!({
        "capability": f.capability.as_str(),
        "text": f.value.as_text(),
        "summary": f.summary(),
        "confidence": f.confidence,
        "recognizer": f.recognizer,
        "details": f.details.iter().map(|(k, v)| json!({ "label": k, "value": v })).collect::<Vec<_>>(),
    })
}

/// Recognition completes on independent workers. Wire order follows confidence,
/// then stable content/provenance, never the order workers finished or their IDs.
fn ordered_findings(findings: &[Finding]) -> Vec<&Finding> {
    let mut result: Vec<_> = findings.iter().filter(|f| f.recognizer != "core.input" && !matches!(f.capability.as_str(), "region" | "image")).collect();
    result.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.capability.cmp(&b.capability))
            .then_with(|| a.recognizer.cmp(&b.recognizer))
            .then_with(|| a.value.as_text().cmp(&b.value.as_text()))
            .then_with(|| a.summary().cmp(&b.summary()))
            .then_with(|| a.details.cmp(&b.details))
    });
    result
}

/// The headless runtime, kept between requests.
static RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);

/// Settings changed: the next request loads them again. A running one finishes with what it started with.
fn forget_runtime() {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// Lens's runtime for headless recognition, loaded on first use (the OCR
/// model load is paid only when someone asks).
fn runtime(paths: &Paths) -> Result<Arc<Runtime>, LinkError> {
    let mut rt = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    // Without an engine, look again: one may have been installed since.
    if let Some(r) = rt.as_ref().filter(|r| r.ocr_name != crate::gui::runtime::OCR_MISSING) {
        return Ok(r.clone());
    }
    let r = Arc::new(Runtime::headless(paths.clone()).map_err(LinkError::internal)?);
    *rt = Some(r.clone());
    Ok(r)
}

/// `lens.recognize`: runs Lens's recognizers on an image or text. With
/// `options.ocrOnly`, only OCR runs (what Arcade Box's OCR provider needs).
pub fn recognize(paths: &Paths, request: &InvokeRequest, cancel: CancelToken) -> Result<InvokeResult, LinkError> {
    let rt = runtime(paths)?;
    let ocr_only = request.options.get("ocrOnly").and_then(Value::as_bool).unwrap_or(false);
    // Only these recognizers' findings (`lens.recognize:<id>`); text recognizers on an image read its text first.
    let chosen: Option<Vec<String>> = if ocr_only {
        Some(vec!["core.ocr".into()])
    } else {
        request.options.get("recognizers").and_then(Value::as_array).map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_owned).collect())
    };
    let mut settings = (*rt.settings).clone();
    if let Some(chosen) = &chosen {
        settings.disabled_recognizers =
            rt.registry.recognizers().iter().map(|r| r.descriptor().id).filter(|id| !chosen.contains(id) && id != "core.ocr").collect();
        if chosen.iter().all(|id| RECOGNIZE.iter().any(|r| r.id == id && r.image_only && r.id != "core.ocr")) {
            settings.disabled_recognizers.push("core.ocr".into());
        }
    }
    let engine = lens_core::Engine::new(rt.registry.clone(), Arc::new(lens_core::recognizer::LocalEnvironment), Arc::new(settings));
    let text_input = request.inputs.iter().find(|c| arcade_link::content::family(&c.kind) == "text");
    let report = match text_input {
        Some(c) => {
            let text = arcade_link::handoff::read_text(c).map_err(|e| LinkError::unsupported(e.to_string()))?;
            engine.analyze_text_blocking(&text, cancel)
        }
        None => {
            let path = image_path(request)?;
            let img = image::open(&path).map_err(|e| LinkError::unsupported(format!("{}: {e}", path.display())))?.to_rgba8();
            engine.analyze_blocking(Selection::from_image(img), cancel)
        }
    };
    // The caller's own input (the image, or its text) isn't a finding.
    let mut findings = ordered_findings(&report.findings);
    if let Some(chosen) = &chosen {
        findings.retain(|f| chosen.contains(&f.recognizer));
    }
    let ocr_text: Vec<String> = findings
        .iter()
        .filter(|f| f.recognizer == "core.ocr" && f.capability.as_str() == "text")
        .filter_map(|f| f.value.as_text().map(|t| t.into_owned()))
        .collect();
    let mut outputs = vec![Content::structured("findings", Value::Array(findings.iter().map(|f| finding_json(f)).collect()))];
    if !ocr_text.is_empty() {
        outputs.insert(0, Content::plain(ocr_text.join("\n")));
    }
    let message = match findings.len() {
        0 => "Nothing recognized".to_string(),
        1 => "1 finding".to_string(),
        n => format!("{n} findings"),
    };
    Ok(InvokeResult { outputs, message: Some(message), data: Some(json!({ "ocrEngine": rt.ocr_name })) })
}

struct LensHandler {
    paths: Paths,
    background: bool,
}

fn tray_state_slot() -> &'static Mutex<arcade_link::trayhost::TrayState> {
    static STATE: OnceLock<Mutex<arcade_link::trayhost::TrayState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(arcade_link::trayhost::TrayState::None))
}

pub fn set_tray_state(state: arcade_link::trayhost::TrayState) {
    *tray_state_slot().lock().unwrap_or_else(|e| e.into_inner()) = state;
}

fn tray_state_name() -> &'static str {
    match *tray_state_slot().lock().unwrap_or_else(|e| e.into_inner()) {
        arcade_link::trayhost::TrayState::Own => "own",
        arcade_link::trayhost::TrayState::Hosted => "hosted",
        arcade_link::trayhost::TrayState::None => "none",
    }
}

fn ipc_command(paths: &Paths, command: &str) -> Result<String, LinkError> {
    lens_platform::ipc::send(&paths.endpoint(), command).map_err(|e| LinkError::unavailable(e.to_string()))
}

impl Handler for LensHandler {
    fn status(&self) -> Value {
        json!({
            "mode": if self.background { "background" } else { "foreground" },
            "tray": tray_state_name(),
            "firstFrameMs": crate::perf::json(),
        })
    }

    fn methods(&self) -> Vec<String> {
        crate::app::hub::methods()
    }

    fn settings(&self) -> Result<(), LinkError> {
        self.activate()
    }

    fn restart(&self, mode: &str) -> Result<(), LinkError> {
        if !matches!(mode, "normal" | "force") {
            return Err(LinkError::denied("unknown restart mode"));
        }
        if ipc_command(&self.paths, "restart").is_ok() {
            return Ok(());
        }
        let executable = crate::app::installer::current_executable(&self.paths).map_err(|e| LinkError::unavailable(e.to_string()))?;
        arcade_link::process::command(executable).arg("--restarting").spawn().map_err(|e| LinkError::unavailable(e.to_string()))?;
        Ok(())
    }

    fn menu(&self) -> Result<Vec<arcade_link::manifest::MenuItem>, LinkError> {
        Ok(crate::app::hub::menu_items())
    }

    fn menu_invoke(&self, id: &str) -> Result<(), LinkError> {
        let command = match id {
            crate::app::hub::CAPTURE_MENU => "capture",
            crate::app::hub::CAPTURE_TEXT_MENU => "capture-text",
            crate::app::hub::PICK_COLOR_MENU => "pick-color",
            _ => return Err(LinkError::denied("unknown Lens menu item")),
        };
        ipc_command(&self.paths, command).map(|_| ())
    }

    fn shortcuts_set(&self, id: &str, accelerator: &str) -> Result<arcade_link::app::ShortcutSetResult, LinkError> {
        if id != "capture" {
            return Err(LinkError::denied("unknown Lens global shortcut"));
        }
        let command = serde_json::to_string(&json!({ "accelerator": accelerator })).map_err(|e| LinkError::internal(e.to_string()))?;
        crate::app::hub::decode_reply(&ipc_command(&self.paths, &format!("shortcut-set {command}"))?)
    }

    fn settings_export(&self) -> Result<Vec<Content>, LinkError> {
        let settings = crate::config::load_settings(&self.paths).map_err(LinkError::unavailable)?;
        crate::app::portable_settings::export_file(&Locations::discover(), &settings)
    }

    fn settings_import(&self, inputs: &[Content]) -> Result<arcade_link::app::ImportResult, LinkError> {
        let encoded = serde_json::to_string(inputs).map_err(|e| LinkError::internal(e.to_string()))?;
        crate::app::hub::decode_reply(&ipc_command(&self.paths, &format!("settings-import {encoded}"))?)
    }

    fn describe(&self) -> Vec<Action> {
        actions()
    }

    fn invoke(&self, request: InvokeRequest, ctx: &InvokeContext) -> Result<Reply, LinkError> {
        note_activity(format!("{} used {}", arcade_link::manifest::app_name(&request.context.source), request.action));
        let request = recognize_request(request);
        match request.action.as_str() {
            "lens.recognize" => {
                let job = ctx.start_job();
                let ticket = job.ticket();
                let paths = self.paths.clone();
                let cancel = CancelToken::new();
                let token = cancel.clone();
                job.on_cancel(move || token.cancel());
                std::thread::spawn(move || {
                    job.progress(None, "Recognizing");
                    job.finish(recognize(&paths, &request, cancel));
                });
                Ok(Reply::Job(ticket))
            }
            "lens.capture" | "lens.capture_and_act" => {
                let act = request.action == "lens.capture_and_act";
                if act {
                    let mode = CaptureMode::parse(request.options.get("mode").and_then(Value::as_str))?;
                    show(GuiRequest::Capture { target: PickTarget::Reply(CaptureReply::new(mpsc::channel().0)), mode, act: true })?;
                    return Ok(Reply::Done(InvokeResult::message("Arcade Lens is open")));
                }
                let (tx, rx) = mpsc::channel();
                let reply = CaptureReply::new(tx);
                let cancel = reply.cancellation();
                show(GuiRequest::Capture { target: PickTarget::Reply(reply), mode: CaptureMode::Palette, act: false })?;
                let job = ctx.start_job();
                let ticket = job.ticket();
                job.on_cancel(move || {
                    // Wake the worker immediately, independently of GUI frame
                    // timing. Job::finish maps this to Cancelled on the wire.
                    cancel.release();
                    let _ = show(GuiRequest::CancelCapture(cancel));
                });
                std::thread::spawn(move || {
                    // The overlay drops the sender if the user closes it.
                    let result = match rx.recv() {
                        Ok(c) => captured_to_link(c),
                        Err(_) => Err(LinkError::denied(arcade_link::error::reason::USER_CANCELLED)),
                    };
                    job.finish(result);
                });
                Ok(Reply::Job(ticket))
            }
            "lens.analyze" => {
                show(GuiRequest::Analyze(gui_image(&request)?))?;
                Ok(Reply::Done(InvokeResult::message("Opened in Arcade Lens")))
            }
            "lens.pin" => {
                show(GuiRequest::Pin(gui_image(&request)?))?;
                Ok(Reply::Done(InvokeResult::message("Pinned")))
            }
            other => Err(LinkError::unavailable(format!("Arcade Lens has no action {other}"))),
        }
    }

    fn activate(&self) -> Result<(), LinkError> {
        if ipc_command(&self.paths, "settings").is_err() {
            let exe = crate::app::installer::current_executable(&self.paths).map_err(|e| LinkError::unavailable(e.to_string()))?;
            arcade_link::process::command(exe).arg("--settings").spawn().map_err(|e| LinkError::unavailable(e.to_string()))?;
        }
        Ok(())
    }

    fn quit(&self) -> Result<(), LinkError> {
        let _ = lens_platform::ipc::send(&self.paths.endpoint(), "quit");
        Ok(())
    }
}

/// The selection as Link values: a PNG handoff file and its screen rectangle.
pub fn captured_to_link(c: Captured) -> Result<InvokeResult, LinkError> {
    let mut png = Vec::new();
    c.image.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| LinkError::internal(e.to_string()))?;
    let handoff = Handoff::create(&Locations::discover(), ids::LENS).map_err(|e| LinkError::internal(e.to_string()))?;
    let file = handoff.file("region.png", &png).map_err(|e| LinkError::internal(e.to_string()))?;
    // The caller reads the file after this job ends; the 24-hour cleanup removes it.
    handoff.keep();
    let region = Content::structured("region", json!({ "rect": c.rect, "monitor": c.monitor }));
    let mut region = region;
    region.kind = "screen/region".into();
    Ok(InvokeResult::outputs(vec![file, region], format!("{} × {} px", c.rect.width, c.rect.height)))
}

/// Reads a capture written by a Wayland window process (`--link-out`).
pub fn read_captured_file(path: &Path) -> Option<Captured> {
    let image = image::open(path).ok()?.to_rgba8();
    let meta: Value = std::fs::read_to_string(path.with_extension("png.json")).ok().and_then(|t| serde_json::from_str(&t).ok())?;
    Some(Captured {
        image,
        rect: serde_json::from_value(meta.get("rect")?.clone()).ok()?,
        monitor: meta.get("monitor").and_then(Value::as_str).map(String::from),
    })
}

/// `--arcade-invoke`: serves one request from stdin without any window.
pub fn serve_oneshot() -> i32 {
    arcade_link::oneshot::serve(&LensHandler { paths: Paths::discover(), background: false })
}

static PRESENCE: OnceLock<Mutex<Option<Arc<Presence>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Arc<Presence>>> {
    PRESENCE.get_or_init(|| Mutex::new(None))
}

/// Starts Lens's presence on a background thread.
pub fn start(settings: &Settings, background: bool) {
    let paths = Paths::discover();
    let document = document(settings, &paths);
    std::thread::Builder::new()
        .name("lens-link".into())
        .spawn(move || {
            let p = Presence::start_document(Locations::discover(), document, Arc::new(LensHandler { paths, background }));
            if let Some(e) = p.last_error() {
                crate::lens_debug!("arcade link: {e}");
            }
            *slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(p));
        })
        .ok();
}

/// Lens's event when Capture text reads text from the screen: `{text}`. Box's Flows can start on it.
pub const TEXT_CAPTURED: &str = "text.captured";

/// Tells apps following Lens (Box's Flows) that something happened. Nothing is sent while the Link is off or
/// nothing listens.
/// A capture window on Wayland is its own process without a Link connection: it hands the event to the background
/// instance, which publishes it.
pub fn publish_event(event: &str, data: Value) {
    let p = slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    match p {
        Some(p) => p.publish_event(event, data),
        None => {
            let line = format!("{EVENT_COMMAND}{}", json!({ "event": event, "data": data }));
            std::thread::spawn(move || lens_platform::ipc::send(&Paths::discover().endpoint(), &line));
        }
    }
}

/// Suite event: Lens's own global shortcut fired (`{text: "capture"}`, the shortcut's id). Tools' tour uses it.
pub const SHORTCUT_USED: &str = "shortcut.used";

/// Sends [`SHORTCUT_USED`] from the background instance, which owns the shortcut. Nothing is sent while the Link
/// is off or nothing listens.
pub fn publish_shortcut_used() {
    if let Some(p) = slot().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        std::thread::spawn(move || p.publish_event(SHORTCUT_USED, json!({ "text": "capture" })));
    }
}

/// The IPC command a capture window sends with its event.
pub const EVENT_COMMAND: &str = "event ";

/// Publishes an event a capture window handed over; never hands it on again. False for a malformed one.
pub fn publish_forwarded(line: &str) -> bool {
    let Ok(message) = serde_json::from_str::<Value>(line) else { return false };
    let Some(event) = message["event"].as_str().filter(|e| *e == TEXT_CAPTURED) else { return false };
    if let Some(p) = slot().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        p.publish_event(event, message["data"].clone());
    }
    true
}

/// Rewrites the manifest after a settings change (shortcut, the Link switch).
pub fn refresh(settings: &Settings) {
    forget_runtime();
    let paths = Paths::discover();
    let doc = document(settings, &paths);
    let p = slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(p) = p {
        std::thread::spawn(move || p.update_document(doc));
    }
}

/// Publishes a settings change synchronously and verifies the resulting file.
/// `Presence::update_document` intentionally returns no status.
pub fn publish_settings(settings: &Settings, paths: &Paths) -> Result<(), LinkError> {
    forget_runtime();
    let document = document(settings, paths);
    if let Some(p) = slot().lock().unwrap_or_else(|e| e.into_inner()).clone() {
        p.update_document(document.clone());
    } else {
        arcade_link::manifest::write_document(&Locations::discover(), &document).map_err(crate::app::portable_settings::io_error)?;
    }
    let text = std::fs::read_to_string(Locations::discover().manifest(ME)).map_err(crate::app::portable_settings::io_error)?;
    let mut written = arcade_link::manifest::ManifestDocument::from_json(&text).map_err(LinkError::unavailable)?;
    written.manifest.written_at = document.manifest.written_at.clone();
    if written != document {
        return Err(LinkError::unavailable("couldn't publish Lens settings in the manifest"));
    }
    Ok(())
}

/// Stops listening and removes the endpoint file (the manifest stays).
pub fn stop() {
    if let Some(p) = slot().lock().unwrap_or_else(|e| e.into_inner()).take() {
        p.stop();
    }
}

/// An image shown as Lens's frozen overlay (`lens.analyze`): `image`
/// fitted and centered on a dark canvas the size of `monitor`, plus the
/// image's rectangle on that canvas (selected for the user).
pub fn analyze_canvas(image: &RgbaImage, monitor: &lens_core::geometry::MonitorInfo) -> (RgbaImage, Rect) {
    let (mw, mh) = (monitor.rect.width.max(1), monitor.rect.height.max(1));
    let scale = (f64::from(mw) * 0.9 / f64::from(image.width().max(1))).min(f64::from(mh) * 0.9 / f64::from(image.height().max(1))).min(1.0);
    let (w, h) = (((f64::from(image.width()) * scale) as u32).max(1), ((f64::from(image.height()) * scale) as u32).max(1));
    let fitted = if scale < 1.0 { image::imageops::resize(image, w, h, image::imageops::FilterType::Triangle) } else { image.clone() };
    let mut canvas = RgbaImage::from_pixel(mw, mh, image::Rgba([18, 18, 22, 255]));
    let (x, y) = ((mw - w) / 2, (mh - h) / 2);
    image::imageops::overlay(&mut canvas, &fitted, i64::from(x), i64::from(y));
    (canvas, Rect::new(x as i32, y as i32, w, h))
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_known_events_are_published_for_a_capture_window() {
        assert!(publish_forwarded(r#"{"event":"text.captured","data":{"text":"hi"}}"#));
        assert!(!publish_forwarded(r#"{"event":"anything","data":{}}"#));
        assert!(!publish_forwarded("not json"));
    }

    #[test]
    fn platform_identity_matches_the_app() {
        assert_eq!(lens_platform::autostart::OS_ID, OS_ID);
        assert_eq!(lens_platform::autostart::TAGLINE, crate::gui::settings_view::TAGLINE);
    }

    use super::*;

    #[test]
    fn capture_job_cancel_releases_the_picker_before_the_gui_drains_its_queue() {
        use arcade_link::client::Client;
        use arcade_link::server::{Server, ServerConfig};
        use arcade_link::wire::{JobDone, PeerInfo};
        use std::time::Duration;

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                *gui().lock().unwrap_or_else(|e| e.into_inner()) = None;
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
        let dir = std::env::temp_dir().join(format!("lens-capture-cancel-{}", std::process::id()));
        let _cleanup = Cleanup(dir.clone());
        let locations = Locations::under(&dir);
        let handler = LensHandler { paths: Paths { config: dir.join("config"), data: dir.join("data") }, background: true };
        let (tx, requests) = mpsc::channel();
        set_gui(move |request| tx.send(request).is_ok());
        let server =
            Server::start(ServerConfig { app: PeerInfo { id: ids::LENS.into(), version: "test".into() }, locations: locations.clone() }, Arc::new(handler))
                .unwrap();
        // A Windows named pipe can miss the first connect deadline on a busy CI runner.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut client = loop {
            match Client::connect(&locations, ids::LENS, &PeerInfo { id: ids::BOX.into(), version: "test".into() }) {
                Ok(client) => break client,
                Err(error) if std::time::Instant::now() < deadline && error.code == arcade_link::ErrorCode::Timeout => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(error) => panic!("connect: {error:?}"),
            }
        };
        let start = |client: &mut Client| {
            client.call("invoke", serde_json::to_value(InvokeRequest::new("lens.capture", ids::BOX)).unwrap()).unwrap()["job"].as_str().unwrap().to_owned()
        };
        let done = |client: &mut Client| -> JobDone {
            let event = client.next_notification(Some(Duration::from_secs(1))).unwrap();
            assert_eq!(event.method.as_deref(), Some("job.done"));
            serde_json::from_value(event.params().clone()).unwrap()
        };

        let job = start(&mut client);
        client.call("job.cancel", json!({ "job": job })).unwrap();
        let cancelled = done(&mut client);
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.error.unwrap().code, arcade_link::ErrorCode::Cancelled);
        // No GUI processing is needed for job.done. The queued capture is
        // already inert, and a targeted dismissal follows it.
        let GuiRequest::Capture { target, .. } = requests.recv_timeout(Duration::from_secs(1)).unwrap() else { panic!("capture request") };
        assert!(!target.is_pending());
        let GuiRequest::CancelCapture(cancel) = requests.recv_timeout(Duration::from_secs(1)).unwrap() else { panic!("capture dismissal") };
        assert!(cancel.matches(&target));

        let next = start(&mut client);
        let GuiRequest::Capture { target: next_target, .. } = requests.recv_timeout(Duration::from_secs(1)).unwrap() else { panic!("next capture") };
        assert!(next_target.is_pending());
        assert!(!cancel.matches(&next_target), "a late cancellation must not dismiss a newer picker");
        // User Escape drops the GUI's sender. A registered cancellation
        // callback must not keep that sender alive and hang the next job.
        drop(next_target);
        let dismissed = done(&mut client);
        assert_eq!(dismissed.job, next);
        assert_eq!(dismissed.status, "error");
        let error = dismissed.error.unwrap();
        assert_eq!(error.code, arcade_link::ErrorCode::Denied);
        assert_eq!(error.reason.as_deref(), Some(arcade_link::error::reason::USER_CANCELLED));
        drop(client);
        drop(server);
    }

    #[test]
    fn queued_images_survive_the_creators_handoff_cleanup() {
        let dir = std::env::temp_dir().join(format!("lens-gui-image-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("input.png");
        let pixels = RgbaImage::from_pixel(32, 24, image::Rgba([201, 40, 70, 255]));
        for action in ["lens.pin", "lens.analyze"] {
            pixels.save(&path).unwrap();
            let request = InvokeRequest::new(action, "arcade.test").input(Content::file(&path));
            let image = gui_image(&request).unwrap();
            let queued = if action == "lens.pin" { GuiRequest::Pin(image) } else { GuiRequest::Analyze(image) };
            std::fs::remove_file(&path).unwrap();
            match queued {
                GuiRequest::Pin(image) | GuiRequest::Analyze(image) => assert_eq!(*image, pixels),
                _ => unreachable!(),
            }
        }
        std::fs::write(&path, b"not an image").unwrap();
        let request = InvokeRequest::new("lens.pin", "arcade.test").input(Content::file(&path));
        assert!(gui_image(&request).is_err(), "invalid pixels must fail before acknowledging success");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_mode_hints_are_explicit() {
        assert_eq!(CaptureMode::parse(None).unwrap(), CaptureMode::Palette);
        for mode in [CaptureMode::Palette, CaptureMode::Measure, CaptureMode::Pin, CaptureMode::Color] {
            assert_eq!(CaptureMode::parse(Some(mode.hint())).unwrap(), mode);
        }
        assert!(CaptureMode::parse(Some("unknown")).is_err());
    }

    #[test]
    fn status_reports_how_the_instance_was_started() {
        let paths = Paths { config: "unused-config".into(), data: "unused-data".into() };
        for (background, mode) in [(true, "background"), (false, "foreground")] {
            let handler = LensHandler { paths: paths.clone(), background };
            let status = handler.status();
            assert_eq!(status["mode"], json!(mode));
            assert_eq!(status["tray"], json!(tray_state_name()));
            assert!(
                crate::perf::FirstFrameStats::new().to_json().as_object().unwrap().keys().all(|k| status["firstFrameMs"].get(k).is_some()),
                "PERF-3: firstFrameMs"
            );
        }
    }

    #[test]
    fn wire_findings_are_independent_of_worker_completion_order() {
        let finding = |id, capability, text, confidence, recognizer: &str| Finding {
            id: lens_core::finding::FindingId(id),
            capability,
            value: lens_core::Value::text(text),
            confidence,
            recognizer: recognizer.into(),
            derived_from: None,
            span: None,
            details: vec![],
        };
        let mut findings = vec![
            finding(1, lens_core::caps::COLOR, "red", 0.8, "core.color"),
            finding(2, lens_core::caps::UI_ELEMENT, "panel", 0.95, "core.inspect"),
            finding(3, lens_core::caps::TEXT, "z", 0.8, "core.ocr"),
            finding(4, lens_core::caps::TEXT, "a", 0.8, "core.ocr"),
            finding(5, lens_core::caps::TEXT, "input", 1.0, "core.input"),
        ];
        let expected: Vec<_> = ordered_findings(&findings).into_iter().map(finding_json).collect();
        assert_eq!(expected.iter().map(|f| f["text"].as_str().unwrap()).collect::<Vec<_>>(), ["panel", "red", "a", "z"]);
        for _ in 0..findings.len() {
            findings.rotate_left(1);
            // IDs also depend on scheduling, and must never be tiebreakers.
            for (i, f) in findings.iter_mut().enumerate() {
                f.id = lens_core::finding::FindingId(i as u32);
            }
            assert_eq!(ordered_findings(&findings).into_iter().map(finding_json).collect::<Vec<_>>(), expected);
        }
        findings.reverse();
        assert_eq!(ordered_findings(&findings).into_iter().map(finding_json).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_cleared_capture_shortcut_stays_listed_with_no_keys() {
        let shortcut = |settings: &Settings| manifest(settings).shortcuts.into_iter().map(|s| (s.id, s.accelerator)).collect::<Vec<_>>();
        assert_eq!(shortcut(&Settings::default()), [("capture".to_string(), "Ctrl+Alt+Shift+L".to_string())]);
        assert_eq!(shortcut(&Settings { activation_shortcut: None, ..Settings::default() }), [("capture".to_string(), String::new())]);
    }

    #[test]
    fn manifest_lists_its_actions_and_one_per_recognizer() {
        let m = manifest(&Settings::default());
        assert_eq!(m.version, VERSION);
        let ids: Vec<&str> = m.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids[..5], ["lens.capture", "lens.capture_and_act", "lens.analyze", "lens.recognize", "lens.pin"]);
        assert_eq!(ids.len(), 5 + RECOGNIZE.len());
        // Every published recognizer exists in Lens's registry.
        let mut registry = lens_core::Registry::new();
        registry.register_plugin(lens_core::registry::PluginManifest::first_party("core", "Core"), |r| lens_recognizers::register_builtins(r, None)).unwrap();
        let known: Vec<String> = registry.recognizers().iter().map(|r| r.descriptor().id).collect();
        // OCR registers only with an engine (`ocr::OcrRecognizer`, id `core.ocr`).
        for r in RECOGNIZE.iter().filter(|r| r.id != "core.ocr") {
            assert!(known.iter().any(|k| k == r.id), "{} is not a Lens recognizer", r.id);
        }
        let read = m.action("lens.recognize:core.ocr").unwrap();
        assert_eq!(read.title, "Read text");
        assert_eq!(read.job.as_deref(), Some("image.read-text"));
        assert!(read.is_one_click() && read.accepts == ["file/image"]);
        if cfg!(target_os = "linux") {
            assert_eq!(read.requires, ["engine:tesseract"]);
        }
        assert_eq!(read.rank_for("file/image"), 70);
        let links = m.action("lens.recognize:core.text.url").unwrap();
        assert_eq!(links.accepts, ["file/image", "text/plain"]);
        assert_eq!(links.output.as_deref(), Some("none"));
        assert!(m.action("lens.recognize").is_some_and(|a| !a.interactive));
        assert_eq!(m.launch.invoke.as_deref(), Some(&["--arcade-invoke".to_string()][..]));
    }

    #[test]
    fn recognize_text_finds_urls() {
        let dir = std::env::temp_dir().join(format!("lens-link-test-{}", std::process::id()));
        let paths = Paths { config: dir.join("c"), data: dir.join("d") };
        let req = InvokeRequest::new("lens.recognize", "t").input(Content::plain("see https://example.com/docs or mail me@example.com"));
        let r = recognize(&paths, &req, CancelToken::new()).unwrap();
        let findings = r.outputs.iter().find(|c| c.kind == "structured/findings").unwrap().data.clone().unwrap();
        let caps: Vec<&str> = findings.as_array().unwrap().iter().filter_map(|f| f["capability"].as_str()).collect();
        assert!(caps.contains(&"url"), "{caps:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_recognizers_own_action_returns_only_its_findings() {
        let dir = std::env::temp_dir().join(format!("lens-link-one-{}", std::process::id()));
        let paths = Paths { config: dir.join("c"), data: dir.join("d") };
        let req = recognize_request(
            InvokeRequest::new("lens.recognize:core.text.url", "t").input(Content::plain("see https://example.com/docs or mail me@example.com")),
        );
        assert_eq!(req.action, "lens.recognize");
        assert_eq!(req.options["recognizers"], json!(["core.text.url"]));
        let r = recognize(&paths, &req, CancelToken::new()).unwrap();
        let findings = r.outputs.iter().find(|c| c.kind == "structured/findings").unwrap().data.clone().unwrap();
        let caps: Vec<&str> = findings.as_array().unwrap().iter().filter_map(|f| f["capability"].as_str()).collect();
        assert!(caps.contains(&"url"), "{caps:?}");
        assert!(!caps.contains(&"email"), "{caps:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn analyze_canvas_fits_large_images() {
        let monitor = lens_core::geometry::MonitorInfo {
            id: "m".into(),
            name: "m".into(),
            rect: Rect::new(0, 0, 1000, 800),
            scale_factor: 1.0,
            refresh_rate_hz: None,
            is_primary: true,
        };
        let (canvas, rect) = analyze_canvas(&RgbaImage::new(4000, 1000), &monitor);
        assert_eq!((canvas.width(), canvas.height()), (1000, 800));
        assert!(rect.width <= 900 && rect.x >= 0 && rect.y > 0);
    }
}
