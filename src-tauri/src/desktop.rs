//! Desktop integration: tray icon, the quick-entry window and its global shortcut, and the main
//! window's title bar.

use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::chatgpt_auth;

pub const QUICK: &str = "quick";
/// Main window events: `tray://new-chat`, `quick://prompt` (payload: the text),
/// `notification://open` (payload: the `open` extra of the clicked notification).
pub const EV_NEW_CHAT: &str = "tray://new-chat";
/// Opens the Scheduled page in the local window (tray item; see `scheduler::EV_CHANGED`).
pub const EV_SCHEDULED_OPEN: &str = "scheduled://open";
pub const EV_QUICK_PROMPT: &str = "quick://prompt";
pub const EV_NOTIFICATION_OPEN: &str = "notification://open";
pub const EV_DEEP_LINK_SESSION: &str = "deep-link://session";

/// Queues a cold-start (or pre-mount) deep-link session ID until the window's React tree
/// registers its `deep-link://session` listener and calls `take_pending_deep_link`.
#[derive(Default)]
struct PendingDeepLink {
    inner: Mutex<PendingDeepLinkInner>,
}

#[derive(Default)]
struct PendingDeepLinkInner {
    pending: Option<String>,
    ready: bool,
}

#[tauri::command]
fn take_pending_deep_link(pending: tauri::State<'_, PendingDeepLink>) -> Option<String> {
    let mut g = pending.inner.lock().unwrap_or_else(|e| e.into_inner());
    g.ready = true;
    g.pending.take()
}

/// Decides whether an incoming deep link should emit immediately to an already-ready window or
/// queue for cold-start pickup. Returns the target window label when an immediate emit should run.
fn queue_or_emit_deep_link<R: tauri::Runtime>(
    app: &AppHandle<R>,
    session_id: &str,
) -> Option<String> {
    let target = active_normal_window(app).map(|w| w.label().to_owned());
    let pending = app.state::<PendingDeepLink>();
    let mut g = pending.inner.lock().unwrap_or_else(|e| e.into_inner());
    if g.ready
        && let Some(label) = target
    {
        return Some(label);
    }
    if target.is_none() {
        g.ready = false;
    }
    g.pending = Some(session_id.to_owned());
    None
}

fn handle_deep_link_urls(app: &AppHandle, urls: &[url::Url]) {
    let Some(session_id) = urls.iter().filter_map(crate::deep_link::parse_session_url).last() else {
        for u in urls {
            tracing::debug!("ignoring unrecognized deep-link URL: {u}");
        }
        return;
    };
    show_main(app);
    if let Some(label) = queue_or_emit_deep_link(app, &session_id) {
        let _ = app.emit_to(label, EV_DEEP_LINK_SESSION, session_id);
    }
}

/// Where the main window was when the tray hid it. The window manager treats a window that is
/// shown again like a new one and places it by its own policy (KWin centers it), so put it back.
static MAIN_HIDDEN_AT: Mutex<Option<tauri::PhysicalPosition<i32>>> = Mutex::new(None);

/// Label of the last-focused normal (non-quick) window.
static LAST_FOCUSED_LABEL: Mutex<Option<String>> = Mutex::new(None);

pub fn record_window_focused(label: &str) {
    if label != QUICK {
        if let Ok(mut last) = LAST_FOCUSED_LABEL.lock() {
            *last = Some(label.to_string());
        }
    }
}

pub fn active_normal_window<R: tauri::Runtime>(app: &AppHandle<R>) -> Option<tauri::WebviewWindow<R>> {
    let last = LAST_FOCUSED_LABEL.lock().ok().and_then(|l| l.clone());
    if let Some(lbl) = last {
        if let Some(w) = app.get_webview_window(&lbl) {
            return Some(w);
        }
    }
    app.get_webview_window("main").or_else(|| {
        app.webview_windows()
            .into_iter()
            .find(|(k, _)| k != QUICK)
            .map(|(_, w)| w)
    })
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = active_normal_window(app) {
        let _ = w.unminimize();
        if let Some(pos) = MAIN_HIDDEN_AT.lock().ok().and_then(|mut p| p.take())
            && !w.is_visible().unwrap_or(true)
            && !w.is_maximized().unwrap_or(false)
        {
            let _ = w.set_position(pos);
        }
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    // No window left: spawn a new one asynchronously.
    let h = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = new_window(h).await;
    });
}

/// When the main window last lost focus. Some panels take focus on a tray click, so the window
/// is already unfocused when the click arrives; a blur just before the click still counts.
static MAIN_BLURRED_AT: Mutex<Option<Instant>> = Mutex::new(None);
const BLUR_GRACE: Duration = Duration::from_millis(500);

fn main_recently_focused() -> bool {
    MAIN_BLURRED_AT.lock().ok().and_then(|t| *t).is_some_and(|t| t.elapsed() < BLUR_GRACE)
}

/// Tray icon left click: hide the main window when it is in front, otherwise bring it forward
/// (from hidden, minimized or behind other windows).
pub fn toggle_main(app: &AppHandle) {
    let target = active_normal_window(app);
    let Some(w) = target else {
        let h = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = new_window(h).await;
        });
        return;
    };
    let in_front = w.is_visible().unwrap_or(false)
        && !w.is_minimized().unwrap_or(false)
        && (w.is_focused().unwrap_or(false) || main_recently_focused());
    if in_front {
        if let (Ok(pos), Ok(mut saved)) = (w.outer_position(), MAIN_HIDDEN_AT.lock()) {
            *saved = Some(pos);
        }
        let _ = w.hide();
    } else {
        show_main(app);
    }
}

/// `title_bar` preference: "system" keeps the window manager's title bar; "app" removes it and
/// the UI draws its own window controls.
pub fn apply_title_bar(app: &AppHandle, title_bar: &str) {
    let app_drawn = title_bar == "app";
    for (label, w) in app.webview_windows() {
        if label == QUICK {
            continue;
        }
        if let Err(e) = w.set_decorations(!app_drawn) {
            tracing::warn!("title bar on {label}: {e:#}");
        }
        // tao's macOS `set_decorations(false)` sets the style mask to Borderless|Resizable and
        // drops Miniaturizable (create-time undecorated windows still include it). Without that
        // mask, NSWindow::miniaturize no-ops — restore it so app-drawn Minimize works.
        if app_drawn {
            if let Err(e) = w.set_minimizable(true) {
                tracing::warn!("title bar on {label}: {e:#}");
            }
        }
        #[cfg(target_os = "linux")]
        {
            let win = w.clone();
            if let Err(e) = w.run_on_main_thread(move || announce_wayland_decorations(&win, app_drawn)) {
                tracing::warn!("title bar on {label}: {e:#}");
            }
        }
    }
}

/// Wayland compositors with server-side decorations (KWin) keep drawing their title bar unless
/// the window says it decorates itself. GTK only says so when a window is first shown, so
/// `set_decorations` alone changes nothing there; tell the compositor directly, which also
/// works on a window that is already open. X11 and GNOME follow `set_decorations` on their own.
#[cfg(target_os = "linux")]
fn announce_wayland_decorations(w: &tauri::WebviewWindow, app_drawn: bool) {
    use gtk::glib::object::ObjectExt;
    use gtk::glib::translate::ToGlibPtr;
    use gtk::prelude::WidgetExt;

    let Ok(gtk_window) = w.gtk_window() else {
        return;
    };
    let Some(gdk_window) = gtk_window.window() else {
        return;
    };
    if gdk_window.type_().name() != "GdkWaylandWindow" {
        return;
    }
    let ptr: *mut gtk::gdk::ffi::GdkWindow = gdk_window.to_glib_none().0;
    // SAFETY: `ptr` is a live GdkWaylandWindow (type checked above), borrowed for the call,
    // on the main thread.
    unsafe {
        if app_drawn {
            gdk_wayland_sys::gdk_wayland_window_announce_csd(ptr.cast());
        } else {
            gdk_wayland_sys::gdk_wayland_window_announce_ssd(ptr.cast());
        }
    }
}

pub fn toggle_quick(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(QUICK) {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            let _ = w.center();
            let _ = w.show();
            let _ = w.set_focus();
        }
        return;
    }
    let built = WebviewWindowBuilder::new(app, QUICK, WebviewUrl::App("index.html?quick=1".into()))
        .title("Patchbay")
        .inner_size(640.0, 132.0)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .center()
        .focused(true)
        .build();
    if let Err(e) = built {
        tracing::warn!("quick entry window: {e}");
    }
}

pub fn hide_quick(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(QUICK) {
        let _ = w.hide();
    }
}

/// Register the saved quick-entry shortcut at startup: through the GlobalShortcuts portal on a
/// Wayland session, else (or when the portal is unavailable) through the plugin.
fn init_quick_shortcut(app: &AppHandle, accel: &str) {
    #[cfg(target_os = "linux")]
    if crate::portal_shortcuts::wayland_session() {
        crate::portal_shortcuts::start(app.clone(), accel, register_quick_shortcut);
        return;
    }
    register_quick_shortcut(app, accel);
}

fn register_quick_shortcut(app: &AppHandle, accel: &str) {
    if let Err(e) = set_quick_shortcut(app, accel) {
        tracing::warn!("quick entry shortcut: {e:#}");
    }
}

/// Replace the global quick-entry shortcut. Empty disables it. On a Wayland session the
/// GlobalShortcuts portal handles it when available (see `portal_shortcuts`).
pub fn set_quick_shortcut(app: &AppHandle, accel: &str) -> Result<()> {
    let accel = accel.trim();
    let next = if accel.is_empty() {
        None
    } else {
        Some(Shortcut::from_str(accel).map_err(|e| anyhow!("invalid shortcut {accel}: {e}"))?)
    };
    #[cfg(target_os = "linux")]
    if crate::portal_shortcuts::update(accel) {
        return Ok(());
    }
    let gs = app.global_shortcut();
    gs.unregister_all().map_err(|e| anyhow!("{e}"))?;
    if let Some(s) = next {
        gs.on_shortcut(s, |app, _s, ev| {
            if ev.state == ShortcutState::Pressed {
                toggle_quick(app);
            }
        })
        .map_err(|e| anyhow!("could not register {accel}: {e}"))?;
    }
    Ok(())
}

pub fn validate_shortcut(accel: &str) -> std::result::Result<(), String> {
    let accel = accel.trim();
    if accel.is_empty() {
        return Ok(());
    }
    Shortcut::from_str(accel).map(|_| ()).map_err(|e| format!("invalid shortcut {accel}: {e}"))
}

pub fn build_tray(app: &AppHandle) -> Result<()> {
    let show = MenuItem::with_id(app, "show", "Show Patchbay", true, None::<&str>)?;
    let new_win = MenuItem::with_id(app, "new-window", "New window", true, None::<&str>)?;
    let new_chat = MenuItem::with_id(app, "new-chat", "New chat", true, None::<&str>)?;
    let scheduled = MenuItem::with_id(app, "scheduled", "Scheduled tasks…", true, None::<&str>)?;
    let quick = MenuItem::with_id(app, "quick", "Quick entry…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &new_win, &new_chat, &scheduled, &quick, &sep, &quit])?;
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Patchbay")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "show" => show_main(app),
            "new-window" => {
                let h = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = new_window(h).await;
                });
            }
            "new-chat" => {
                show_main(app);
                if let Some(target) = active_normal_window(app) {
                    let _ = app.emit_to(target.label(), EV_NEW_CHAT, ());
                }
            }
            "scheduled" => {
                show_main(app);
                if let Some(target) = active_normal_window(app) {
                    let _ = app.emit_to(target.label(), EV_SCHEDULED_OPEN, ());
                }
            }
            "quick" => toggle_quick(app),
            "quit" => begin_quit(app, QuitAfter::Exit),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                toggle_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

/// `DesktopHooks` for the native app.
struct Hooks(AppHandle);

impl crate::DesktopHooks for Hooks {
    fn validate_shortcut(&self, accel: &str) -> std::result::Result<(), String> {
        validate_shortcut(accel)
    }

    fn set_quick_shortcut(&self, accel: &str) -> Result<()> {
        set_quick_shortcut(&self.0, accel)
    }

    fn apply_title_bar(&self, title_bar: &str) {
        apply_title_bar(&self.0, title_bar)
    }
}

// ---------------- desktop-only commands ----------------

static WINDOW_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Open a new desktop window of the app.
#[tauri::command]
pub async fn new_window(app: AppHandle) -> crate::CmdResult<()> {
    let id = format!("win-{}", WINDOW_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let mut builder = WebviewWindowBuilder::new(&app, &id, WebviewUrl::App("index.html".into()))
        .title("Patchbay")
        .inner_size(1280.0, 820.0)
        .min_inner_size(760.0, 500.0);

    #[cfg(target_os = "linux")]
    {
        builder = builder.transparent(true);
    }

    let title_bar = app
        .try_state::<crate::AppState>()
        .map(|s| crate::prefs::load(&s.db).title_bar)
        .or_else(|| app.try_state::<crate::daemon_link::DaemonLink>().map(|l| l.startup_prefs().0))
        .unwrap_or_else(|| "app".into());
    let app_drawn = title_bar == "app";
    builder = builder.decorations(!app_drawn);

    let win = builder.build()?;
    #[cfg(target_os = "linux")]
    {
        let w = win.clone();
        let _ = win.run_on_main_thread(move || announce_wayland_decorations(&w, app_drawn));
    }
    let _ = win.show();
    let _ = win.set_focus();
    record_window_focused(&id);
    Ok(())
}

/// From the quick-entry window: hand the text to the main window as a new chat.
#[tauri::command]
fn quick_submit(app: AppHandle, text: String) -> crate::CmdResult<()> {
    hide_quick(&app);
    show_main(&app);
    if let Some(target) = active_normal_window(&app) {
        let _ = app.emit_to(target.label(), EV_QUICK_PROMPT, text);
    }
    Ok(())
}

#[tauri::command]
fn quick_dismiss(app: AppHandle) {
    hide_quick(&app);
}

/// Write a user-chosen export (the path comes from the native save dialog).
#[tauri::command]
fn write_text_file(path: String, contents: String) -> crate::CmdResult<()> {
    Ok(std::fs::write(&path, contents)?)
}

// ---------------- file links ----------------

/// A path as an agent wrote it, made absolute: `~/…` against home, relative ones against the
/// session's folder. Relative paths without a folder to resolve them against give `None`.
fn resolve_mentioned(path: &str, cwd: Option<&str>) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(path);
    if let Some(rest) = path.strip_prefix("~/") {
        return crate::code::agents::home_dir().map(|h| h.join(rest));
    }
    if p.is_absolute() {
        return Some(p.to_path_buf());
    }
    cwd.filter(|c| !c.is_empty()).map(|c| std::path::Path::new(c).join(p))
}

/// Something the OS would run rather than show: an executable file, a Windows script or
/// installer, or a macOS app bundle. Agents write these too, so a click reveals them instead.
/// Also a file that makes Windows connect to a share or host NAMED IN ITS CONTENT when it is opened
/// (the same credential theft as a UNC path, through the file instead: `SHARE_CONNECTING`).
fn runs_when_opened(p: &std::path::Path, meta: &std::fs::Metadata) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if meta.is_dir() {
        return ext == "app";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return true;
        }
    }
    matches!(
        ext.as_str(),
        "exe" | "bat" | "cmd" | "com" | "ps1" | "vbs" | "vbe" | "js" | "jse" | "wsf" | "wsh" | "msi" | "msc"
            | "scr" | "lnk" | "url" | "hta" | "cpl" | "reg" | "desktop" | "command" | "jar"
    ) || SHARE_CONNECTING.contains(&ext.as_str())
}

/// Extensions whose file names a share or host inside it, which the default app or the shell then
/// connects to, sending the user's credentials (the forced-authentication set, `ntlm_theft`):
/// `search-ms` (the location it opens),
/// `theme` / `themepack` (wallpaper and style paths), `rdp` (the host), `application` / `appref-ms`
/// (ClickOnce: fetches and runs from a URL), `jnlp` (Java Web Start, same), and the playlists
/// `m3u` / `m3u8` / `asx` / `wax` / `wvx` / `wmx` (entries the player fetches). Revealed, not opened.
const SHARE_CONNECTING: &[&str] = &[
    "search-ms", "theme", "themepack", "rdp", "application", "appref-ms", "jnlp", "m3u", "m3u8", "asx", "wax", "wvx", "wmx",
];

/// Files whose icon the shell fetches when it merely DRAWS the folder holding them, so even revealing
/// one can make Windows connect to the share the file names: `lnk`, `url`, `scf` (IconFile),
/// `library-ms`, `searchconnector-ms`. A click copies the path instead of opening or revealing.
const COPY_ONLY: &[&str] = &["lnk", "url", "scf", "library-ms", "searchconnector-ms"];

/// Whether `p` (the resolved path) is one of [`COPY_ONLY`], by extension, case-insensitively.
fn copy_only(p: &std::path::Path) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    COPY_ONLY.contains(&ext.as_str())
}

/// Whether a path mentioned in a session's transcript exists on this computer, so the view only
/// links what a click can open.
#[tauri::command]
fn local_path_exists(path: String, cwd: Option<String>) -> bool {
    path_exists_with(&path, cwd.as_deref(), |p| p.exists())
}

/// [`local_path_exists`] with the existence probe handed in. A network location or device path is
/// NEVER probed: `exists` on a UNC path makes Windows connect to it, and this runs for every path any
/// agent's transcript mentions, with no click (text from a web page that an agent echoes is enough).
/// The lexical check comes first, on the text as written and on the resolved path; such a path reads
/// as existing so its link is drawn, and a click copies the path (`open_local_path`).
fn path_exists_with(path: &str, cwd: Option<&str>, exists: impl Fn(&std::path::Path) -> bool) -> bool {
    let home = std::path::Path::new(cwd.unwrap_or(""));
    if patchbay_agent::foreign_target(home, std::path::Path::new(path)) {
        return true;
    }
    match resolve_mentioned(path, cwd) {
        Some(p) if patchbay_agent::foreign_target(home, &p) => true,
        Some(p) => exists(&p),
        None => false,
    }
}

/// What a click on a mentioned path does first.
#[derive(Debug, PartialEq)]
enum ClickPlan {
    /// A path on this computer: look at it (it may run) and open it.
    Open(std::path::PathBuf),
    /// Another machine's share or a device path (the text as written): never opened from the app.
    /// Looking at a UNC path makes Windows connect to it and send it the user's credentials, and no
    /// dialog can ask safely (which key an Esc, an Enter or a close presses is the OS's to decide), so
    /// the path is copied for the user to paste into the file manager themselves.
    Copy(String),
}

/// Decide what a click does, with no call that follows a link: the raw text and the resolved path
/// are both judged, so `\\host` alone (not absolute, so joined to the folder) is still caught, and so
/// is a link in the folder whose target is another machine's share (`foreign_target`, which reads
/// links but never opens through them; the same check that decides whether the link is drawn).
fn plan_open(path: &str, cwd: Option<&str>) -> Option<ClickPlan> {
    plan_open_with(path, cwd, &patchbay_agent::OsLinks)
}

/// [`plan_open`] with the link reader handed in, so a test can see what is asked of the filesystem.
fn plan_open_with(path: &str, cwd: Option<&str>, links: &dyn patchbay_agent::LinkReader) -> Option<ClickPlan> {
    let home = std::path::Path::new(cwd.unwrap_or(""));
    // The raw text first: `\??\UNC\...` is not "absolute" to std, so it may not resolve at all.
    if patchbay_agent::foreign_target_with(home, std::path::Path::new(path), links) {
        return Some(ClickPlan::Copy(path.to_string()));
    }
    let p = resolve_mentioned(path, cwd)?;
    if patchbay_agent::foreign_target_with(home, &p, links) {
        return Some(ClickPlan::Copy(path.to_string()));
    }
    // Resolve the links ONCE and open what that gave, not the path that was judged: an opener that
    // follows links would otherwise follow whatever the link points at by then (a link flipped to
    // another machine's share between this check and the open). The resolved path is judged again,
    // and its extension is what `runs_when_opened` sees, not the link's name. A share found on the
    // way gives `None` before it is touched. Residual: a folder on the path swapped for a link after
    // this returns is still followed by the opener (needs write access to that folder).
    Some(match patchbay_agent::resolve_for_open(&p) {
        Some(real) if copy_only(&real) => ClickPlan::Copy(path.to_string()),
        Some(real) if !patchbay_agent::foreign_target_with(home, &real, links) => ClickPlan::Open(opener_path(real)),
        _ => ClickPlan::Copy(path.to_string()),
    })
}

/// A resolved path in the form the shell opens reliably: canonicalizing on Windows gives `\\?\C:\x`, which
/// ShellExecute and the folder-reveal call handle badly, so a verbatim DRIVE path goes back to `C:\x`
/// (when it is short enough to need no verbatim form). `\\?\UNC\...` and every other shape stay as they
/// are. Judged first, in the verbatim form; the plain form names the same file.
fn opener_path(p: std::path::PathBuf) -> std::path::PathBuf {
    let text = p.to_string_lossy();
    let Some(rest) = text.strip_prefix(r"\\?\") else { return p };
    let b = rest.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    // Win32 normalizes a plain path (trailing dots and spaces dropped, device names like `NUL`), a
    // verbatim one it does not: strip only when no component would change, so the plain form names
    // the same file and `runs_when_opened` judged that file.
    let invariant = rest.get(3..).unwrap_or("").split('\\').all(|c| {
        let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
        !device && !c.ends_with('.') && !c.ends_with(' ')
    });
    if drive && invariant && rest.len() < 260 { std::path::PathBuf::from(rest) } else { p }
}

/// What a click did, for the toast the page shows.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ClickDone {
    Opened,
    Copied,
}

/// The two effects a click can have, so a test can see which one ran.
trait ClickOps {
    /// Put the text on the clipboard.
    fn copy(&mut self, text: &str) -> anyhow::Result<()>;
    /// Look at the path (it may run) and open it, or reveal it in the file manager.
    fn open(&mut self, p: &std::path::Path) -> anyhow::Result<()>;
    /// Whether the folder the file manager would draw for `open(p)` holds a file that makes Windows
    /// connect to another machine (`folder_scan`); the click then copies instead. Nothing is refused
    /// by default, so only Windows' real click asks.
    fn folder_refused(&mut self, _p: &std::path::Path) -> bool {
        false
    }
    /// Whether the folder `dir`, as the file manager would draw it, is refused (the scan
    /// `folder_refused` asks, for a folder already known).
    fn dir_refused(&mut self, _dir: &std::path::Path) -> bool {
        false
    }
    /// Show `p` selected in its folder in the file manager.
    fn reveal(&mut self, p: &std::path::Path) -> anyhow::Result<()>;
}

/// The folder the file manager draws when `p` is opened or revealed: `p` itself when it is a folder,
/// the folder holding it when it is revealed instead of opened (`runs_when_opened`), and none when a
/// plain file goes to its default app and no folder is drawn.
fn rendered_folder(p: &std::path::Path, meta: &std::fs::Metadata) -> Option<std::path::PathBuf> {
    if meta.is_dir() {
        Some(p.to_path_buf())
    } else if runs_when_opened(p, meta) {
        p.parent().map(std::path::Path::to_path_buf)
    } else {
        None
    }
}

/// The click: a network location or device path is copied as written (no filesystem or network
/// call, nothing opened), anything on this computer is opened as before.
fn click(path: &str, cwd: Option<&str>, ops: &mut impl ClickOps) -> anyhow::Result<ClickDone> {
    match plan_open(path, cwd).ok_or_else(|| anyhow!("{path} is relative and has no folder"))? {
        ClickPlan::Open(p) => {
            // Explorer draws the whole folder, and a planted file in it can name a share: copy instead.
            if ops.folder_refused(&p) {
                ops.copy(path)?;
                return Ok(ClickDone::Copied);
            }
            ops.open(&p)?;
            Ok(ClickDone::Opened)
        }
        ClickPlan::Copy(text) => {
            ops.copy(&text)?;
            Ok(ClickDone::Copied)
        }
    }
}

/// Show a path in the file manager (the folder holding it is what gets drawn). Decided exactly as a
/// click is: the same plan (`plan_open`: a network location, or a file of a copy-only type once its
/// links are followed, is copied as written), then the same scan, asked about the PARENT folder. A
/// path with no parent (a drive root, `/`) is copied: there is no folder to scan or to show it in.
fn reveal(path: &str, cwd: Option<&str>, ops: &mut impl ClickOps) -> anyhow::Result<ClickDone> {
    match plan_open(path, cwd).ok_or_else(|| anyhow!("{path} is relative and has no folder"))? {
        ClickPlan::Open(p) => match p.parent().filter(|d| !d.as_os_str().is_empty()) {
            Some(dir) if !ops.dir_refused(dir) => {
                ops.reveal(&p)?;
                Ok(ClickDone::Opened)
            }
            _ => {
                ops.copy(path)?;
                Ok(ClickDone::Copied)
            }
        },
        ClickPlan::Copy(text) => {
            ops.copy(&text)?;
            Ok(ClickDone::Copied)
        }
    }
}

struct RealClick<'a>(&'a tauri::AppHandle);

impl ClickOps for RealClick<'_> {
    fn copy(&mut self, text: &str) -> anyhow::Result<()> {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        self.0.clipboard().write_text(text.to_string())?;
        Ok(())
    }

    fn folder_refused(&mut self, p: &std::path::Path) -> bool {
        if !cfg!(windows) {
            return false;
        }
        // No metadata: `open` fails the same way next, so nothing is drawn.
        let Some(dir) = std::fs::metadata(p).ok().and_then(|m| rendered_folder(p, &m)) else { return false };
        self.dir_refused(&dir)
    }

    fn dir_refused(&mut self, dir: &std::path::Path) -> bool {
        if !cfg!(windows) {
            return false;
        }
        match crate::folder_scan::refuse_reason(dir) {
            Some(why) => {
                tracing::warn!("not revealing: {why}");
                true
            }
            None => false,
        }
    }

    fn reveal(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
        tauri_plugin_opener::reveal_item_in_dir(p)?;
        Ok(())
    }

    fn open(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
        let meta = std::fs::metadata(p).map_err(|e| anyhow!("{}: {e}", p.display()))?;
        if runs_when_opened(p, &meta) {
            tauri_plugin_opener::reveal_item_in_dir(p)?;
        } else {
            tauri_plugin_opener::open_path(p, None::<&str>)?;
        }
        Ok(())
    }
}

/// Open a mentioned file or folder in the OS's default app. Anything that would run is shown in
/// the file manager instead. A network location or device path is copied to the clipboard instead
/// (`Copied`), never opened.
#[tauri::command]
async fn open_local_path(app: tauri::AppHandle, path: String, cwd: Option<String>) -> crate::CmdResult<ClickDone> {
    Ok(click(&path, cwd.as_deref(), &mut RealClick(&app))?)
}

/// Show a mentioned file or folder in the file manager (the folder holding it is drawn). The same rules
/// as a click: a network location, a copy-only type or a folder the scan refuses is copied to the
/// clipboard instead (`Copied`), never revealed. The only way the app reveals a path.
#[tauri::command]
async fn reveal_local_path(app: tauri::AppHandle, path: String, cwd: Option<String>) -> crate::CmdResult<ClickDone> {
    Ok(reveal(&path, cwd.as_deref(), &mut RealClick(&app))?)
}

// ---------------- updates ----------------

/// A newer release, found by `update_check` and kept until `update_install` applies it.
#[derive(Default)]
struct PendingUpdate(tokio::sync::Mutex<Option<tauri_plugin_updater::Update>>);

#[derive(serde::Serialize)]
struct UpdateInfo {
    version: String,
    notes: Option<String>,
}

/// Offer a release only when it is strictly newer than the running build — never an equal or
/// older one (pb-20261205-09). Same rule as the updater's default; pinned here so a config or
/// plugin change cannot turn it into a downgrade offer.
fn is_upgrade<V: PartialOrd>(current: &V, remote: &V) -> bool {
    remote > current
}

/// False for builds that update through a package manager (.deb, .rpm, Arch): their check finds
/// nothing, which the UI must not report as "up to date".
fn can_self_update() -> bool {
    !(cfg!(target_os = "linux") && std::env::var_os("APPIMAGE").is_none())
}

#[tauri::command]
fn update_supported() -> bool {
    can_self_update()
}

/// Ask the release feed (`plugins.updater` in tauri.conf.json) for a newer version. Only builds
/// that can replace themselves look: the macOS app, the Windows installers and the AppImage.
/// .deb, .rpm and Arch installs update through their package manager.
#[tauri::command]
async fn update_check(
    app: AppHandle,
    pending: tauri::State<'_, PendingUpdate>,
) -> crate::CmdResult<Option<UpdateInfo>> {
    use tauri_plugin_updater::UpdaterExt;
    if !can_self_update() {
        return Ok(None);
    }
    let update = app
        .updater_builder()
        .version_comparator(|current, remote| is_upgrade(&current, &remote.version))
        .build()?
        .check()
        .await?;
    let info = update.as_ref().map(|u| UpdateInfo { version: u.version.clone(), notes: u.body.clone() });
    *pending.0.lock().await = update;
    Ok(info)
}

/// Download and install the update `update_check` found, then restart into it. The Windows
/// installer exits the app itself.
#[tauri::command]
async fn update_install(app: AppHandle, pending: tauri::State<'_, PendingUpdate>) -> crate::CmdResult<()> {
    let update = pending.0.lock().await.take().ok_or_else(|| anyhow!("no update to install"))?;
    update.download_and_install(|_, _| {}, || {}).await?;
    // pb-20261111-22: the updater restart goes through the same wait offer — the gate calls
    // request_restart only when the list is empty (or Quit now was chosen).
    begin_quit(&app, QuitAfter::Restart);
    Ok(())
}

/// Voices of the operating system on this computer. Empty when it has none.
#[tauri::command]
fn list_native_voices() -> Vec<crate::speech::NativeVoice> {
    crate::speech::list_native_voices()
}

/// Speak on this computer's speakers. The browser UI never calls this.
/// Blocking on a worker so Stop can kill the process while a sentence is still playing.
#[tauri::command]
async fn speak_native(text: String, voice: String, rate: String) -> crate::CmdResult<()> {
    let joined = tauri::async_runtime::spawn_blocking(move || crate::speech::speak_native(&text, &voice, &rate)).await;
    match joined {
        Ok(r) => Ok(r?),
        Err(e) => Err(crate::CmdError(e.to_string())),
    }
}

#[tauri::command]
fn stop_native() {
    crate::speech::stop_native();
}

/// Serve an invoke from the window. Shared commands go through `api::call`, the same dispatcher
/// the daemon's web clients use; the rest are the desktop-only commands above.
/// What a finished quit does once the wait list empties (pb-20261111-22).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QuitAfter {
    Exit,
    Restart,
}

/// The one gate every quit path funnels through: the pending action, whether the wait dialog
/// is on screen, and a latch so our own exit/restart never re-enters the gate.
#[derive(Default)]
pub struct QuitFlow {
    inner: Mutex<QuitFlowInner>,
}

#[derive(Default)]
struct QuitFlowInner {
    after: Option<QuitAfter>,
    showing: bool,
    performing: bool,
}

/// The decision every quit path makes. Attached (no AppState of its own) quits at once — the
/// daemon keeps working, there is nothing to wait for (no false wait). The standalone owner
/// offers the wait dialog while turns are actually running; with nothing running there is
/// nothing to wait for either. A quit already under way is ignored; a quit while the dialog
/// is already up RE-EMITS (re-raised window, fresh event) instead of being swallowed, so a
/// second Quit can never be a dead button.
#[derive(PartialEq, Eq, Debug)]
enum QuitPlan {
    GoNow,
    ShowWait,
    Ignore,
}

fn plan_quit(owns_state: bool, active_turns: usize, performing: bool) -> QuitPlan {
    if performing {
        QuitPlan::Ignore
    } else if owns_state && active_turns > 0 {
        QuitPlan::ShowWait
    } else {
        QuitPlan::GoNow
    }
}

/// Whether a destroyed window may reset the quit gate: ONLY when no normal window remains
/// (the dialog has nowhere to live). Closing a second window while the dialog is up in the
/// first must not silently drop the pending quit (pb-20261111-22 round 3) — with a window
/// left, the dialog continues there (every window polls `quit_wait_status`) or the next Quit
/// re-raises it.
fn destroyed_resets_gate(remaining_normal: usize) -> bool {
    remaining_normal == 0
}

/// What `quit_wait_status` reports as "showing": a wait only counts while a quit is actually
/// pending — a status response that raced a Keep-open cancel (showing, no `after`) must not
/// re-open the dialog and proceed into an exit (pb-20261111-22 round 3).
fn quit_status_pending(showing: bool, after: Option<QuitAfter>) -> bool {
    showing && after.is_some()
}

/// Every quit path calls this: tray Quit, the last window's close, macOS's terminate hook
/// (Cmd-Q, the app menu's Quit, the Dock's Quit, logout), ExitRequested (other platforms, and
/// our own exit/restart), and the updater's restart (gated before `request_restart`).
fn begin_quit(app: &AppHandle, after: QuitAfter) {
    let state = app.try_state::<crate::AppState>();
    let active = state.as_ref().map(|s| crate::scheduler::cut_off_by_quit(s).len()).unwrap_or(0);
    let flow = app.state::<QuitFlow>();
    let plan = {
        let g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        plan_quit(state.is_some(), active, g.performing)
    };
    match plan {
        QuitPlan::Ignore => {}
        QuitPlan::GoNow => perform_quit(app, after),
        QuitPlan::ShowWait => {
            if active_normal_window(app).is_some() {
                {
                    let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.after = Some(after);
                    g.showing = true;
                }
                // Raise/unminimize/show/focus FIRST (the house routine: it also restores a
                // hidden-to-tray window and spawns one if none is left), so a hidden, minimized
                // or other-Space window can never make Quit look dead while showing sticks.
                show_main(app);
                if let Some(w) = active_normal_window(app) {
                    let _ = w.emit("quit://wait", ());
                }
            } else {
                // No window to ask in: nothing can show the dialog, so go now.
                perform_quit(app, after);
            }
        }
    }
}

/// Carry out a decided quit: latch first (our own ExitRequested must not re-enter the gate),
/// then exit or restart. `RunEvent::Exit` still runs `state.shutdown()` on the way out, so a
/// clean wait leaves no flags and Quit now leaves them set (the shutdown guard).
fn finish_quit(app: &AppHandle, after: QuitAfter) {
    match after {
        QuitAfter::Exit => app.exit(0),
        QuitAfter::Restart => app.request_restart(),
    }
}

fn perform_quit(app: &AppHandle, after: QuitAfter) {
    {
        let flow = app.state::<QuitFlow>();
        let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.performing {
            return;
        }
        g.performing = true;
        g.showing = false;
        g.after = None;
    }
    let Some(state) = app.try_state::<crate::AppState>().map(|s| s.inner().clone()) else {
        // Attached: no AppState here — the daemon owns its queues, nothing of ours to tell.
        finish_quit(app, after);
        return;
    };
    // Tell the senders of queued peer messages BEFORE the loops die with the app, bounded
    // (pb-20261107-30): the drains are FIFO ahead of the stop_all that shutdown() runs after
    // this task's finish, so a notice-woken sender is covered (no orphans) and a hung
    // notice can never keep the quit from happening.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        crate::tell_queued_senders_then(&state, move || finish_quit(&app, after)).await;
    });
}

/// The one AppHandle for the AppKit terminate hook: an Objective-C method gets no context
/// argument, so the handle is kept here from installation on (main thread only).
#[cfg(target_os = "macos")]
static TERMINATE_APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

/// NSApplicationTerminateReply (NSUInteger) values from AppKit.
#[cfg(target_os = "macos")]
const TERMINATE_CANCEL: usize = 0;

/// The terminate hook's decision, split out so a test can prove it runs the quit gate and then
/// cancels AppKit's own termination. Cancel is always right: `begin_quit` either shows the wait
/// dialog or exits through `app.exit`, so AppKit must never terminate behind its back.
#[cfg(target_os = "macos")]
fn terminate_reply(quit: impl FnOnce()) -> usize {
    quit();
    TERMINATE_CANCEL
}

/// NSApplication's terminate: asks its delegate this before quitting. tao implements no
/// `applicationShouldTerminate:`, so without this hook Cmd-Q ended the process directly and
/// never reached `begin_quit` (pb-20261114-01).
#[cfg(target_os = "macos")]
unsafe extern "C-unwind" fn application_should_terminate(
    _: *mut objc2::runtime::AnyObject,
    _: objc2::runtime::Sel,
    _: *mut objc2::runtime::AnyObject,
) -> usize {
    std::panic::catch_unwind(|| {
        terminate_reply(|| {
            if let Some(app) = TERMINATE_APP.get() {
                begin_quit(app, QuitAfter::Exit);
            }
        })
    })
    .unwrap_or(TERMINATE_CANCEL)
}

/// SIGTERM / SIGHUP (kill, logout, a closed launching terminal) used to end the app with no
/// shutdown, leaking every agent and MCP child (pb-20261212-06). They now run the same quit as the
/// menu, without the wait dialog: a signal is not a question. SIGKILL cannot be caught; the next
/// start's registry sweep covers it.
#[cfg(unix)]
fn install_signal_quit(app: &AppHandle) {
    use tokio::signal::unix::{SignalKind, signal};
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let (Ok(mut term), Ok(mut hup)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            tracing::warn!("cannot install SIGTERM/SIGHUP handlers");
            return;
        };
        tokio::select! { _ = term.recv() => {}, _ = hup.recv() => {} }
        tracing::info!("termination signal: quitting");
        perform_quit(&app, QuitAfter::Exit);
    });
}
#[cfg(not(unix))]
fn install_signal_quit(_: &AppHandle) {}

/// Install the terminate hook on the running NSApplication's delegate class (macOS only, once,
/// from setup): every terminate: path then funnels into `begin_quit`.
#[cfg(target_os = "macos")]
fn install_terminate_hook(app: &AppHandle) {
    use objc2::runtime::{AnyObject, Sel};
    let _ = TERMINATE_APP.set(app.clone());
    unsafe {
        let nsapp: *mut AnyObject = objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        let delegate: *mut AnyObject =
            if nsapp.is_null() { std::ptr::null_mut() } else { objc2::msg_send![nsapp, delegate] };
        if delegate.is_null() {
            tracing::warn!("terminate hook: NSApplication has no delegate; Cmd-Q bypasses the quit wait");
            return;
        }
        let imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
            objc2::runtime::Imp,
        >(application_should_terminate);
        let added = objc2::ffi::class_addMethod(
            (*delegate).class() as *const _ as *mut _,
            Sel::register(c"applicationShouldTerminate:"),
            imp,
            c"Q@:@".as_ptr(),
        );
        if added.is_false() {
            tracing::warn!("terminate hook: applicationShouldTerminate: is already implemented");
        }
    }
}

/// The wait dialog's "Quit now" (and its auto-quit when the list empties): carry out the
/// pending quit. Quit now is today's stop_all behaviour — flags stay set, the relaunch offers
/// those sessions (the shutdown guard keeps stop_all's death throes from clearing them).
#[tauri::command]
fn quit_proceed(app: AppHandle) {
    let flow = app.state::<QuitFlow>();
    let after = flow.inner.lock().unwrap_or_else(|e| e.into_inner()).after;
    // No pending quit (a Keep-open cancel won a race with an in-flight status response):
    // proceeding must be a no-op, never an exit the user cancelled (pb-20261111-22 round 3).
    let Some(after) = after else { return };
    perform_quit(&app, after);
}

/// What the wait dialog needs to (re)draw itself after a reload, a second window, or a poll:
/// whether a quit is waiting, and the sessions still working FROM THE BACKEND'S OWN VIEW —
/// the frontend must not guess the list (a stale store could auto-quit an empty one).
#[tauri::command]
fn quit_wait_status(app: AppHandle) -> serde_json::Value {
    let (showing, after) = {
        let flow = app.state::<QuitFlow>();
        let g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        (g.showing, g.after)
    };
    // A wait only counts while a quit is pending (see quit_status_pending): a stale response
    // from before a Keep-open cancel must not re-open the dialog. And with no wait pending
    // there is nothing to list — no busy_sessions walk at all (poll cost).
    let showing = quit_status_pending(showing, after);
    if !showing {
        return serde_json::json!({ "showing": false, "active": [] });
    }
    let active: Vec<serde_json::Value> = app
        .try_state::<crate::AppState>()
        .map(|s| {
            crate::scheduler::cut_off_by_quit(&s)
                .into_iter()
                .map(|id| {
                    let title = s
                        .db
                        .get_code_session(&id)
                        .ok()
                        .flatten()
                        .map(|c| c.title)
                        .unwrap_or_else(|| id.clone());
                    let waiting = crate::waiting_on_person(&s, &id);
                    serde_json::json!({ "id": id, "title": title, "waiting": waiting })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({ "showing": showing, "active": active })
}

/// The wait dialog's "Keep Patchbay open": drop the pending quit; no flag is touched.
#[tauri::command]
fn quit_cancel(app: AppHandle) {
    {
        let flow = app.state::<QuitFlow>();
        let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.performing {
            return;
        }
        g.showing = false;
        g.after = None;
    }
    // Anything the quit flow parked while it was up (a pending update's installing flag)
    // resets here: cancelling must leave every button retryable (pb-20261111-22).
    let _ = app.emit("quit://cancelled", ());
}

// ---------------- ChatGPT plan sign-in (pb-20261121-04, PR C) ----------------
//
// Every command here is a desktop-only `#[tauri::command]`, registered in `invoke_handler` below and NOT in
// `crate::api::COMMANDS`: no web, socket, phone, mesh or daemon path can reach a sign-in, sign-out, status or
// model list. They never run inside `api::call`, so the B2 caller task_local is unset there; that is fine
// because none of them prompts a session.

/// One ChatGPT sign-in at a time per data folder (A6): a second begin cancels the first listener.
#[derive(Default)]
struct ChatGptLogin {
    inner: Mutex<Option<ActiveSignIn>>,
}

struct ActiveSignIn {
    id: u64,
    provider_id: String,
    cancel: tokio_util::sync::CancellationToken,
    /// The waiting command holds the sender: dropping it tells a new begin the listener is closed.
    ended_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// The next begin waits on this.
    ended_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Taken by the waiting command. `None` while a wait holds it.
    sign_in: Option<chatgpt_auth::SignIn>,
    /// The registration this flow began with: the wait refuses if the provider changed it meanwhile.
    registration: String,
    auth: std::sync::Arc<dyn crate::chatgpt_fence::AccessToken>,
}

fn next_sign_in_id() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

const NOT_CHATGPT_PROVIDER: &str =
    "This provider does not use a ChatGPT sign-in. Choose ChatGPT subscription as its login first.";

/// A sign-in that finished after its provider was deleted or re-pointed: it is ended, not saved.
const PROVIDER_REMOVED_DURING_SIGN_IN: &str =
    "This provider was removed while you were signing in. The sign-in was ended; nothing was saved for it.";

/// The provider, if it is a ChatGPT sign-in provider of this data folder. The webview passes only this id.
fn chatgpt_provider(db: &crate::db::Db, provider_id: &str) -> Result<crate::db::Provider, String> {
    let (p, _) = db.get_provider(provider_id).map_err(|e| e.to_string())?.ok_or_else(|| "provider not found".to_owned())?;
    if p.auth_mode != crate::db::AuthMode::ChatgptLogin {
        return Err(NOT_CHATGPT_PROVIDER.to_owned());
    }
    Ok(p)
}

/// The shared per-registration `Auth` (one instance per data folder), or the not-signed-in text.
async fn chatgpt_auth(state: &crate::AppState, provider_id: &str) -> Result<std::sync::Arc<dyn crate::chatgpt_fence::AccessToken>, String> {
    let registration = state
        .db
        .chatgpt_registration(provider_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| chatgpt_auth::AuthError::NotSignedIn.to_string())?;
    crate::chatgpt_fence::registry(&state.data_dir).auth_for(&registration, &state.data_dir).await.map_err(|e| e.to_string())
}

#[derive(serde::Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ChatGptStatus {
    provider_id: String,
    /// False for a row synced from another computer (or never signed in here): "Not signed in on this computer".
    registration: bool,
    signed_in: bool,
}

async fn chatgpt_status_for(state: &crate::AppState, provider_id: &str) -> Result<ChatGptStatus, String> {
    chatgpt_provider(&state.db, provider_id)?;
    if state.db.chatgpt_registration(provider_id).map_err(|e| e.to_string())?.is_none() {
        return Ok(ChatGptStatus { provider_id: provider_id.to_owned(), registration: false, signed_in: false });
    }
    let auth = chatgpt_auth(state, provider_id).await?;
    Ok(ChatGptStatus { provider_id: provider_id.to_owned(), registration: true, signed_in: auth.is_signed_in() })
}

/// Start a sign-in and return the browser URL to open (status only crosses to the webview).
async fn chatgpt_sign_in_begin_for(
    state: &crate::AppState,
    flow: &ChatGptLogin,
    provider_id: &str,
) -> Result<(ChatGptStatus, String), String> {
    chatgpt_provider(&state.db, provider_id)?;
    // A row from another computer has no registration here: the first sign-in makes one, locally only.
    let registration = match state.db.chatgpt_registration(provider_id).map_err(|e| e.to_string())? {
        Some(r) => r,
        None => {
            let r = chatgpt_auth::new_registration_id();
            state.db.set_chatgpt_registration(provider_id, Some(&r)).map_err(|e| e.to_string())?;
            r
        }
    };
    // A6: the previous flow's listener is closed before a new one starts.
    let old = flow.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut old) = old {
        old.cancel.cancel();
        old.sign_in.take();
        // No wait took the sender: it drops here and the receiver resolves at once.
        old.ended_tx.take();
        if let Some(ended) = old.ended_rx.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), ended).await;
        }
    }
    let host = chatgpt_auth::host_id(&state.data_dir).map_err(|e| e.to_string())?;
    // The Auth of the registration THIS flow captured: a second begin must not make the later registration
    // win, or the completion would sign out the only valid sign-in.
    let auth = crate::chatgpt_fence::registry(&state.data_dir).auth_for(&registration, &state.data_dir).await.map_err(|e| e.to_string())?;
    let sign_in = auth.begin_sign_in(&host).await.map_err(|e| e.to_string())?;
    let url = sign_in.url.clone();
    let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
    *flow.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveSignIn {
        id: next_sign_in_id(),
        provider_id: provider_id.to_owned(),
        cancel: Default::default(),
        ended_tx: Some(ended_tx),
        ended_rx: Some(ended_rx),
        sign_in: Some(sign_in),
        registration,
        auth,
    });
    Ok((ChatGptStatus { provider_id: provider_id.to_owned(), registration: true, signed_in: false }, url))
}

/// Wait for the browser callback and finish the sign-in. Returns status only: no token, code, state or verifier.
async fn chatgpt_sign_in_wait_for(db: &crate::db::Db, flow: &ChatGptLogin, provider_id: &str) -> Result<ChatGptStatus, String> {
    let (id, cancel, sign_in, auth, ended, registration) = {
        let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        let a = g.as_mut().ok_or_else(|| "No ChatGPT sign-in is waiting. Start one first.".to_owned())?;
        if a.provider_id != provider_id {
            return Err("This ChatGPT sign-in belongs to another provider.".to_owned());
        }
        let sign_in = a.sign_in.take().ok_or_else(|| "This ChatGPT sign-in is already being completed.".to_owned())?;
        (a.id, a.cancel.clone(), sign_in, a.auth.clone(), a.ended_tx.take(), a.registration.clone())
    };
    let waited = tokio::select! {
        r = sign_in.wait() => Some(r),
        _ = cancel.cancelled() => None,
    };
    let outcome = match waited {
        Some(Ok(cb)) => auth.complete_sign_in(&sign_in, cb).await.map_err(|e| e.to_string()),
        Some(Err(e)) => Err(e.to_string()),
        // Cancelled by the user, a new begin or a closing window: PR A's own text for a declined sign-in.
        None => Err(chatgpt_auth::AuthError::Declined.to_string()),
    };
    drop(sign_in);
    drop(ended);
    {
        let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|a| a.id == id) {
            *g = None;
        }
    }
    outcome?;
    // The provider may have been deleted or re-pointed while the browser was open: the new sign-in is ended at
    // once rather than saved for a row that no longer owns it.
    let still_ours = db.get_provider(provider_id).ok().flatten().is_some_and(|p| p.0.auth_mode == crate::db::AuthMode::ChatgptLogin)
        && db.chatgpt_registration(provider_id).ok().flatten().as_deref() == Some(registration.as_str());
    if !still_ours {
        let out = auth.sign_out().await;
        if out.unconfirmed > 0 || out.local_failure.is_some() {
            return Err(format!("This provider was removed while you were signing in. {}", out.message()));
        }
        return Err(PROVIDER_REMOVED_DURING_SIGN_IN.to_owned());
    }
    Ok(ChatGptStatus { provider_id: provider_id.to_owned(), registration: true, signed_in: auth.is_signed_in() })
}

fn chatgpt_sign_in_cancel_for(flow: &ChatGptLogin) {
    let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(a) = g.as_mut() {
        a.cancel.cancel();
        // No waiting command holds the sign-in: drop the listener now (a wait does it when it returns).
        if a.sign_in.is_some() {
            a.sign_in.take();
            a.ended_tx.take();
            *g = None;
        }
    }
}

async fn chatgpt_sign_out_for(state: &crate::AppState, provider_id: &str) -> Result<String, String> {
    chatgpt_provider(&state.db, provider_id)?;
    if state.db.chatgpt_registration(provider_id).map_err(|e| e.to_string())?.is_none() {
        return Err(chatgpt_auth::AuthError::NotSignedIn.to_string());
    }
    let auth = chatgpt_auth(state, provider_id).await?;
    Ok(auth.sign_out().await.message())
}

/// List the plan's models: ids and display names only, never a token. Desktop-only and sessionless.
async fn chatgpt_discover_models_for(state: &crate::AppState, provider_id: &str) -> Result<Vec<crate::providers::DiscoveredModel>, String> {
    let provider = chatgpt_provider(&state.db, provider_id)?;
    let registry = crate::chatgpt_fence::registry(&state.data_dir);
    let bearer = crate::chatgpt_fence::chatgpt_bearer_for_discovery(&registry, &state.db, &state.data_dir, provider_id).await?;
    let mut cfg = patchbay_llm::Config::new(crate::providers::wire_format(&provider.kind), provider.base_url.clone(), "model-list".to_owned());
    cfg.max_retries = 0;
    let client = patchbay_llm::ChatgptClient::new(&cfg).map_err(|e| e.message)?;
    let models = client.list_models(&bearer, &tokio_util::sync::CancellationToken::new()).await.map_err(|e| e.message)?;
    Ok(models.into_iter().map(|m| crate::providers::DiscoveredModel { id: m.slug, display_name: m.display_name, context_window: None }).collect())
}

/// A3/A8: a different account gets a NEW provider row with its own registration. The old row, its keychain
/// item and its sessions are untouched; nothing is switched in place.
fn chatgpt_other_account(db: &crate::db::Db, provider_id: &str) -> Result<crate::db::Provider, String> {
    let old = chatgpt_provider(db, provider_id)?;
    let id = crate::new_id();
    let registration = chatgpt_auth::new_registration_id();
    let p = crate::db::Provider {
        id: id.clone(),
        name: old.name,
        kind: old.kind,
        base_url: old.base_url,
        has_key: false,
        auth_mode: crate::db::AuthMode::ChatgptLogin,
        claude_config_dir: None,
        grok_home: None,
        gemini_home: None,
        anthropic_config_dir: None,
        anthropic_profile: None,
    };
    db.upsert_provider(&p, None).map_err(|e| e.to_string())?;
    db.set_chatgpt_registration(&id, Some(&registration)).map_err(|e| e.to_string())?;
    Ok(p)
}

#[tauri::command]
async fn chatgpt_status(state: tauri::State<'_, crate::AppState>, provider_id: String) -> Result<ChatGptStatus, String> {
    chatgpt_status_for(&state, &provider_id).await
}

#[tauri::command]
async fn chatgpt_sign_in_begin(
    app: AppHandle,
    state: tauri::State<'_, crate::AppState>,
    flow: tauri::State<'_, ChatGptLogin>,
    provider_id: String,
) -> Result<ChatGptStatus, String> {
    let (status, url) = chatgpt_sign_in_begin_for(&state, &flow, &provider_id).await?;
    // Opened here, so the authorization URL (which carries the state) never crosses to the webview.
    if tauri_plugin_opener::OpenerExt::opener(&app).open_url(url, None::<&str>).is_err() {
        chatgpt_sign_in_cancel_for(&flow);
        // No URL or OS error text here: either could carry the state.
        return Err("Could not open the browser for the ChatGPT sign-in. Try again.".to_owned());
    }
    Ok(status)
}

#[tauri::command]
async fn chatgpt_sign_in_wait(
    state: tauri::State<'_, crate::AppState>,
    flow: tauri::State<'_, ChatGptLogin>,
    provider_id: String,
) -> Result<ChatGptStatus, String> {
    chatgpt_sign_in_wait_for(&state.db, &flow, &provider_id).await
}

#[tauri::command]
fn chatgpt_sign_in_cancel(flow: tauri::State<'_, ChatGptLogin>) {
    chatgpt_sign_in_cancel_for(&flow);
}

#[tauri::command]
async fn chatgpt_sign_out(state: tauri::State<'_, crate::AppState>, provider_id: String) -> Result<String, String> {
    chatgpt_sign_out_for(&state, &provider_id).await
}

#[tauri::command]
async fn chatgpt_discover_models(state: tauri::State<'_, crate::AppState>, provider_id: String) -> Result<Vec<crate::providers::DiscoveredModel>, String> {
    chatgpt_discover_models_for(&state, &provider_id).await
}

#[tauri::command]
async fn chatgpt_use_other_account(state: tauri::State<'_, crate::AppState>, provider_id: String) -> Result<crate::db::Provider, String> {
    chatgpt_other_account(&state.db, &provider_id)
}

fn invoke_handler() -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
    let desktop_only: Box<dyn Fn(tauri::ipc::Invoke) -> bool + Send + Sync> =
        Box::new(tauri::generate_handler![
            new_window,
            quick_submit,
            quick_dismiss,
            write_text_file,
            local_path_exists,
            open_local_path,
            reveal_local_path,
            update_check,
            update_supported,
            update_install,
            quit_proceed,
            quit_cancel,
            quit_wait_status,
            list_native_voices,
            speak_native,
            stop_native,
            take_pending_deep_link,
            chatgpt_status,
            chatgpt_sign_in_begin,
            chatgpt_sign_in_wait,
            chatgpt_sign_in_cancel,
            chatgpt_sign_out,
            chatgpt_discover_models,
            chatgpt_use_other_account
        ]);
    move |invoke| {
        if crate::api::COMMANDS.contains(&invoke.message.command()) {
            dispatch(invoke);
            true
        } else {
            desktop_only(invoke)
        }
    }
}

/// Run a shared command for the window, answering through the invoke's resolver: on this app's
/// own backend, or on the patchbayd it attached to (see daemon_link.rs).
fn dispatch<R: tauri::Runtime>(invoke: tauri::ipc::Invoke<R>) {
    let cmd = invoke.message.command().to_owned();
    let webview = invoke.message.webview();
    let state = webview.try_state::<crate::AppState>().map(|s| s.inner().clone());
    let link = crate::daemon_link::attached(&webview);
    let args = match invoke.message.payload() {
        tauri::ipc::InvokeBody::Json(v) => v.clone(),
        tauri::ipc::InvokeBody::Raw(_) => serde_json::Value::Null,
    };
    let chans: crate::api::ChanFactory = std::sync::Arc::new(move |id: &str| {
        let id: tauri::ipc::JavaScriptChannelId = id.parse().ok()?;
        let ch = id.channel_on::<_, serde_json::Value>(webview.clone());
        Some(std::sync::Arc::new(move |v| ch.send(v).is_ok()) as crate::api::ChanSend)
    });
    let resolver = invoke.resolver;
    tauri::async_runtime::spawn(async move {
        let r = match (state, link) {
            (Some(state), _) => crate::api::call(&state, crate::api::Caller::Desktop, &cmd, args, &chans).await.map_err(|e| e.0),
            (None, Some(link)) if cmd == "set_preferences" => link.set_preferences(args, &chans).await,
            (None, Some(link)) => link.call(&cmd, args, &chans).await,
            (None, None) => Err("Patchbay is still starting".to_owned()),
        };
        match r {
            Ok(v) => resolver.resolve(v),
            Err(e) => resolver.reject(e),
        }
    });
}

/// Start this app's backend: its own on the data folder, or the patchbayd that already holds the
/// folder. Returns the saved title bar and quick-entry shortcut, or what to tell the user.
fn start_backend(app: &AppHandle, data_dir: std::path::PathBuf) -> std::result::Result<(String, String), String> {
    if crate::lock_data_dir(&data_dir).map_err(|e| format!("{e:#}"))? {
        let emit: crate::mesh::node::UiSink = {
            let h = app.clone();
            std::sync::Arc::new(move |name: &str, payload: serde_json::Value| {
                let _ = h.emit(name, payload);
            })
        };
        // One events channel feeds both the local socket and browsers paired under Settings →
        // Browser access.
        let (state, events) = open_owned(data_dir, emit, std::sync::Arc::new(Hooks(app.clone())))
            .map_err(|e| format!("{e:#}"))?;
        let resolver = app.asset_resolver();
        state.browser.attach(
            events,
            std::sync::Arc::new(move |path: &str| {
                resolver.get(path.to_owned()).map(|a| (a.bytes, a.mime_type))
            }),
        );
        state.browser.apply(&state);
        let p = crate::prefs::load(&state.db);
        app.manage(state);
        return Ok((p.title_bar, p.quick_entry_shortcut));
    }
    match crate::daemon_link::DaemonLink::attach(app, data_dir.clone()) {
        Ok(link) => {
            tracing::info!("attached to the patchbayd running on {}", data_dir.display());
            let prefs = link.startup_prefs();
            app.manage(link);
            Ok(prefs)
        }
        Err(crate::ipc::client::AttachError::Unreachable(_)) => Err(crate::data_dir_busy(&data_dir)),
        Err(e @ crate::ipc::client::AttachError::AppOwned) => Err(e.to_string()),
        Err(e) => Err(format!("{}\n\n{e}", crate::data_dir_busy(&data_dir))),
    }
}

/// Open the data folder this app has locked, and serve the local socket on it as patchbayd does
/// (ipc.rs), so local command-line tools can command a desktop-only Patchbay. `ui` gets the app
/// events, and so does every client on the socket.
fn open_owned(
    data_dir: std::path::PathBuf,
    ui: crate::mesh::node::UiSink,
    hooks: std::sync::Arc<dyn crate::DesktopHooks>,
) -> Result<(crate::AppState, crate::ipc::server::Events)> {
    use crate::ipc::server;
    let events: server::Events = tokio::sync::broadcast::channel(4096).0;
    let to_socket = server::ui_sink(events.clone());
    let attached = events.clone();
    let emit: crate::mesh::node::UiSink = std::sync::Arc::new(move |name: &str, payload: serde_json::Value| {
        // Most of the time no client is attached: skip serializing for nobody.
        if attached.receiver_count() > 0 {
            to_socket(name, payload.clone());
        }
        ui(name, payload)
    });
    let state = crate::open_locked_state(data_dir.clone(), emit)?;
    // Before the server starts: its ready frame tells clients an app owns the folder.
    let _ = state.desktop.set(hooks);
    // Tauri's setup runs outside the async runtime; the listener needs one.
    let rt;
    let _guard = match tokio::runtime::Handle::try_current() {
        Ok(_) => None,
        Err(_) => {
            rt = tauri::async_runtime::handle();
            Some(rt.inner().enter())
        }
    };
    // Only the desktop app runs scheduled tasks; `patchbayd` never starts this.
    #[cfg(not(test))]
    crate::scheduler::spawn_loop(state.clone());
    if let Err(e) = server::start(state.clone(), events.clone(), &data_dir) {
        tracing::warn!("local command-line tools can't reach this app: {e:#}");
    }
    Ok((state, events))
}

/// GDK backends to try, in order, when `GDK_BACKEND` is not set. X11 comes first so a Wayland
/// session runs the app on XWayland. Native Wayland lets the compositor refuse to raise the
/// window on a tray click (no xdg-activation token reaches us), places the window anew each
/// time it is shown again, and ignores the quick-entry window's centering, always-on-top and
/// skip-taskbar. Under XWayland all of these work. Unlike setting `GDK_BACKEND`, this does not
/// leak into child processes (terminals, agents), and a user's `GDK_BACKEND=wayland` still wins.
#[cfg(target_os = "linux")]
const GDK_BACKENDS: &str = "x11,wayland,*";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Must run before GTK opens its display, which happens when the Tauri app is built.
    #[cfg(target_os = "linux")]
    gtk::gdk::set_allowed_backends(GDK_BACKENDS);
    crate::init_tracing();
    crate::fd_limit::raise_at_startup();

    #[cfg_attr(target_os = "macos", allow(unused_mut))]
    let mut builder = tauri::Builder::default();
    // Register single-instance first on Linux/Windows so deep-link launches forward to the
    // running desktop app (whether standalone or attached to patchbayd) instead of spawning a
    // second window. macOS routes openURLs natively via LaunchServices without a /tmp socket.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_deep_link::init())
        .manage(PendingUpdate::default())
        .manage(PendingDeepLink::default())
        .manage(QuitFlow::default())
        .manage(ChatGptLogin::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let data_dir = app.path().app_data_dir()?;
            crate::panic_log::set_dir(&data_dir);
            // The patched tao catches AppKit's NSExceptions in sendEvent: and logs them here
            // instead of aborting (macOS 27's text-selection affordance assertion).
            #[cfg(target_os = "macos")]
            tao::platform::macos::exception::set_handler(crate::panic_log::record_exception);
            let (title_bar, quick_entry_shortcut) = match start_backend(&handle, data_dir) {
                Ok(p) => p,
                Err(message) => {
                    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
                    tracing::error!("Patchbay can't start: {message}");
                    app.dialog()
                        .message(message)
                        .title("Patchbay can't start")
                        .kind(MessageDialogKind::Error)
                        .blocking_show();
                    #[cfg(any(target_os = "linux", target_os = "windows"))]
                    tauri_plugin_single_instance::destroy(&handle);
                    std::process::exit(1);
                }
            };
            // A tray needs a StatusNotifier host on Linux; never let its absence stop the app.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_tray(&handle))) {
                Ok(Err(e)) => tracing::warn!("tray icon unavailable: {e:#}"),
                Err(_) => tracing::warn!("tray icon unavailable"),
                Ok(Ok(())) => {}
            }
            // Cmd-Q and the app menu's Quit end in AppKit's terminate:, which tao does not
            // route through ExitRequested; this hook sends them to the quit gate too.
            #[cfg(target_os = "macos")]
            install_terminate_hook(&handle);
            install_signal_quit(&handle);
            // A click on one of our notifications raises the window and opens what it was about.
            {
                use tauri_plugin_notification::NotificationExt;
                let h = handle.clone();
                let _ = app.notification().on_action(move |a| {
                    if a.action_id() != "tap" {
                        return;
                    }
                    show_main(&h);
                    if let Some(open) = a.notification().and_then(|n| n.extra().get("open")) {
                        if let Some(target) = active_normal_window(&h) {
                            let _ = h.emit_to(target.label(), EV_NOTIFICATION_OPEN, open.clone());
                        }
                    }
                });
            }
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                #[cfg(target_os = "linux")]
                if std::env::var_os("APPIMAGE").is_some()
                    && let Err(e) = app.deep_link().register_all()
                {
                    tracing::warn!("deep-link register_all: {e:#}");
                }
                let h = handle.clone();
                app.deep_link().on_open_url(move |event| {
                    handle_deep_link_urls(&h, &event.urls());
                });
                match app.deep_link().get_current() {
                    Ok(Some(urls)) if !urls.is_empty() => handle_deep_link_urls(&handle, &urls),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("deep-link get_current: {e:#}"),
                }
            }
            if title_bar != "system" {
                apply_title_bar(&handle, &title_bar);
            }
            init_quick_shortcut(&handle, &quick_entry_shortcut);
            Ok(())
        })
        .on_window_event(|w, ev| {
            // The last normal window asks the quit gate instead of dying at once: a wait
            // dialog while turns run, an immediate quit otherwise (pb-20261111-22). Other
            // windows still close freely; a quit already under way lets closes through.
            if w.label() != QUICK && matches!(ev, tauri::WindowEvent::CloseRequested { .. }) {
                let app = w.app_handle();
                let others = app
                    .webview_windows()
                    .into_iter()
                    .filter(|(label, _)| *label != QUICK && *label != w.label())
                    .count();
                let performing = app
                    .state::<QuitFlow>()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .performing;
                if others == 0 && !performing {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = ev {
                        api.prevent_close();
                    }
                    begin_quit(app, QuitAfter::Exit);
                }
            }
            // The hidden quick-entry window must not keep the app alive after normal windows close.
            if w.label() != QUICK && matches!(ev, tauri::WindowEvent::Destroyed) {
                // A closing window tears down a waiting ChatGPT sign-in listener (A6).
                if let Some(flow) = w.app_handle().try_state::<ChatGptLogin>() {
                    chatgpt_sign_in_cancel_for(&flow);
                }
                let remaining = w
                    .app_handle()
                    .webview_windows()
                    .into_iter()
                    .filter(|(label, _)| label != QUICK && label != w.label())
                    .count();
                // Reset the gate ONLY when no normal window remains (pb-20261111-22 round 3):
                // closing a second window while the dialog lives in the first must not drop
                // the pending quit. With a window left the dialog continues there, and the
                // next Quit re-raises it anyway.
                if destroyed_resets_gate(remaining) {
                    if let Some(flow) = w.app_handle().try_state::<QuitFlow>() {
                        let mut g = flow.inner.lock().unwrap_or_else(|e| e.into_inner());
                        g.showing = false;
                    }
                }
                if remaining == 0 {
                    w.app_handle().exit(0);
                }
            }
            if w.label() != QUICK
                && let tauri::WindowEvent::Focused(focused) = ev
            {
                if *focused {
                    record_window_focused(w.label());
                }
                if let Ok(mut t) = MAIN_BLURRED_AT.lock() {
                    *t = (!focused).then(Instant::now);
                }
            }
        })
        .invoke_handler(invoke_handler())
        .build(tauri::generate_context!())
        .expect("error while building Patchbay")
        .run(|app, event| match event {
            // Our own exit/restart, and on non-macOS the platform's quit request, pass through
            // here. On macOS Cmd-Q and the app menu's Quit never arrive: AppKit terminate: goes
            // through the applicationShouldTerminate: hook instead (install_terminate_hook).
            // Attached (no AppState): let it quit — the daemon keeps working, nothing to wait
            // for. Standalone: offer the wait dialog first (pb-20261111-22). Our own performed
            // quit/restart passes straight through (the latch above).
            tauri::RunEvent::ExitRequested { api, .. } => {
                let performing = app
                    .state::<QuitFlow>()
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .performing;
                if !performing && app.try_state::<crate::AppState>().is_some() {
                    api.prevent_exit();
                    begin_quit(app, QuitAfter::Exit);
                }
            }
            tauri::RunEvent::Exit => {
                if let Some(state) = app.try_state::<crate::AppState>() {
                    crate::ipc::server::cleanup(&state.data_dir);
                    state.shutdown();
                }
            }
            _ => {}
        });
}

/// The window's IPC path, on Tauri's mock runtime: `cargo test --lib --features ipc-test`.
#[cfg(all(test, feature = "ipc-test"))]
mod ipc_tests {
    use serde_json::{Value, json};
    use tauri::Manager;
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
    use tauri::webview::InvokeRequest;

    fn invoke(w: &tauri::WebviewWindow<tauri::test::MockRuntime>, cmd: &str, args: Value) -> Result<Value, Value> {
        let req = InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            // The app's own origin: Windows serves it from http://tauri.localhost, elsewhere it is tauri://localhost.
            // Any other origin is remote and the call is refused with "Plugin not found".
            url: (if cfg!(windows) { "http://tauri.localhost" } else { "tauri://localhost" }).parse().unwrap(),
            body: InvokeBody::Json(args),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        };
        get_ipc_response(w, req).map(|b| b.deserialize::<Value>().unwrap())
    }

    #[test]
    fn window_commands_go_through_the_dispatcher() {
        let dir = crate::test_support::TestDir::new("pb", "ipc");
        let app = mock_builder()
            .invoke_handler(|i| {
                super::dispatch(i);
                true
            })
            .build(mock_context(noop_assets()))
            .unwrap();
        let emit: crate::mesh::node::UiSink = std::sync::Arc::new(|_: &str, _: Value| {});
        app.manage(crate::open_state(dir.to_path_buf(), emit).unwrap());
        let w = tauri::WebviewWindowBuilder::new(&app, "main", Default::default()).build().unwrap();

        let p = invoke(&w, "save_prompt", json!({ "name": "Greet", "content": "Say hi" })).unwrap();
        assert_eq!(p["name"], "Greet");
        let list = invoke(&w, "list_prompts", json!({})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        let err = invoke(&w, "list_messages", json!({})).unwrap_err();
        assert!(err.as_str().unwrap().contains("conversationId"), "{err}");
        let err = invoke(&w, "save_prompt", json!({ "name": " ", "content": "" })).unwrap_err();
        assert_eq!(err, "name is required");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deep_link_queues_cold_start_and_emits_when_ready() {
        let app = mock_builder()
            .manage(super::PendingDeepLink::default())
            .invoke_handler(tauri::generate_handler![super::take_pending_deep_link])
            .build(mock_context(noop_assets()))
            .unwrap();
        let w = tauri::WebviewWindowBuilder::new(&app, "main", Default::default()).build().unwrap();

        let id1 = "00000000-0000-4000-8000-000000000001";
        let id2 = "00000000-0000-4000-8000-000000000002";
        let handle = app.handle();

        // Before the frontend mounts, a cold-start deep link queues in PendingDeepLink.
        assert_eq!(super::queue_or_emit_deep_link(handle, id1), None);
        // Invalid URLs do not overwrite or parse.
        assert_eq!(crate::deep_link::parse_session_str("patchbay://unknown/nope"), None);

        // Frontend mounts and drains PendingDeepLink via IPC command.
        let got = invoke(&w, "take_pending_deep_link", json!({})).unwrap();
        assert_eq!(got, json!(id1));
        assert_eq!(invoke(&w, "take_pending_deep_link", json!({})).unwrap(), Value::Null);

        // Once ready, subsequent already-running deep links emit directly to the active window.
        assert_eq!(super::queue_or_emit_deep_link(handle, id2).as_deref(), Some("main"));
    }
}

#[cfg(test)]
mod update_tests {
    use super::is_upgrade;

    #[test]
    fn only_a_strictly_newer_release_is_offered() {
        // (major, minor, patch) orders like the versions the updater compares.
        assert!(is_upgrade(&(0, 30, 0), &(0, 30, 1)));
        assert!(is_upgrade(&(0, 29, 9), &(0, 30, 0)));
        assert!(!is_upgrade(&(0, 30, 0), &(0, 30, 0)), "same version offered");
        assert!(!is_upgrade(&(0, 30, 1), &(0, 30, 0)), "downgrade offered");
        assert!(!is_upgrade(&(1, 0, 0), &(0, 99, 99)), "downgrade offered");
    }
}

#[cfg(test)]
mod file_link_tests {
    use super::*;

    #[test]
    fn resolves_mentioned_paths() {
        // Absolute means the platform's own form: a drive letter on Windows, a leading slash elsewhere.
        // Nothing here touches the filesystem, so the paths need not exist.
        let (hosts, abs, cwd) = if cfg!(windows) {
            (r"C:\Windows\System32\drivers\etc\hosts", r"C:\abs\x.md", r"C:\w\proj")
        } else {
            ("/etc/hosts", "/abs/x.md", "/w/proj")
        };
        assert_eq!(resolve_mentioned(hosts, None), Some(hosts.into()));
        assert_eq!(resolve_mentioned("re/SPEC.md", Some(cwd)), Some(std::path::Path::new(cwd).join("re/SPEC.md")));
        assert_eq!(resolve_mentioned(abs, Some(cwd)), Some(abs.into()));
        assert_eq!(resolve_mentioned("re/SPEC.md", None), None);
        assert_eq!(resolve_mentioned("re/SPEC.md", Some("")), None);
        if let Some(home) = crate::code::agents::home_dir() {
            assert_eq!(resolve_mentioned("~/notes.md", None), Some(home.join("notes.md")));
        }
    }

    /// What a reveal does, for the mocked tests: nothing touches the clipboard, the opener or a scan.
    #[derive(Default)]
    struct RevealMock {
        refuse: bool,
        asked: Vec<std::path::PathBuf>,
        copied: Vec<String>,
        revealed: Vec<std::path::PathBuf>,
    }
    impl ClickOps for RevealMock {
        fn copy(&mut self, text: &str) -> anyhow::Result<()> {
            self.copied.push(text.to_string());
            Ok(())
        }
        fn open(&mut self, _p: &std::path::Path) -> anyhow::Result<()> {
            panic!("a reveal never opens")
        }
        fn dir_refused(&mut self, dir: &std::path::Path) -> bool {
            self.asked.push(dir.to_path_buf());
            self.refuse
        }
        fn reveal(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
            self.revealed.push(p.to_path_buf());
            Ok(())
        }
    }

    fn reveal_dir(tag: &str) -> (crate::test_support::TestDir, std::path::PathBuf) {
        let dir = crate::test_support::TestDir::new("pb", &format!("reveal-{tag}"));
        // The form the product asks about: canonicalized, then a verbatim drive path (`\\?\C:\x`, Windows)
        // back to the plain one, as `plan_open` hands it on.
        let path = opener_path(dir.canonicalize().unwrap());
        (dir, path)
    }

    /// pb-20261205-16: revealing a path asks the same scan about the folder HOLDING it (the one the file
    /// manager draws), and a refused folder gets the path copied as written, nothing revealed.
    #[test]
    fn a_reveal_asks_about_the_parent_and_a_refused_one_is_copied_never_revealed() {
        let (_guard, dir) = reveal_dir("parent");
        let sub = dir.join("session-folder");
        std::fs::create_dir_all(&sub).unwrap();
        let text = sub.display().to_string();

        let mut ops = RevealMock { refuse: true, ..RevealMock::default() };
        assert_eq!(reveal(&text, None, &mut ops).unwrap(), ClickDone::Copied);
        assert_eq!(ops.asked, vec![dir.clone()], "asked about the PARENT of the path, not the path");
        assert_eq!((ops.copied.as_slice(), ops.revealed.len()), (&[text.clone()][..], 0), "copied as written, nothing revealed");

        let mut ops = RevealMock::default();
        assert_eq!(reveal(&text, None, &mut ops).unwrap(), ClickDone::Opened);
        assert_eq!(ops.revealed, vec![sub.clone()], "a clean parent reveals the path");
        assert!(ops.copied.is_empty());
        assert_eq!(ops.asked, vec![dir]);
    }

    /// pb-20261205-16 (advisor): a file of a copy-only type is copied by a reveal even when its parent is
    /// clean, whatever the case of its extension: the shell fetches its icon when it draws the folder.
    #[test]
    fn a_reveal_of_a_copy_only_file_copies_even_with_a_clean_parent() {
        let (_guard, dir) = reveal_dir("copyonly");
        for name in ["a.lnk", "a.url", "a.scf", "a.library-ms", "a.searchconnector-ms", "B.LNK", "c.Url"] {
            let file = dir.join(name);
            std::fs::write(&file, "x").unwrap();
            let text = file.display().to_string();
            let mut ops = RevealMock::default();
            assert_eq!(reveal(&text, None, &mut ops).unwrap(), ClickDone::Copied, "{name}");
            assert_eq!((ops.copied.as_slice(), ops.revealed.len()), (&[text][..], 0), "{name}");
            assert!(ops.asked.is_empty(), "{name}: decided before any scan");
        }
        let plain = dir.join("notes.txt");
        std::fs::write(&plain, "x").unwrap();
        let mut ops = RevealMock::default();
        assert_eq!(reveal(&plain.display().to_string(), None, &mut ops).unwrap(), ClickDone::Opened, "an ordinary file is revealed");
    }

    /// pb-20261205-16 (advisor): a path with no parent (a drive root, `/`) is copied: no folder to scan or
    /// to show it in.
    #[test]
    fn a_reveal_of_a_path_with_no_parent_is_copied() {
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        let mut ops = RevealMock::default();
        assert_eq!(reveal(root, None, &mut ops).unwrap(), ClickDone::Copied);
        assert_eq!((ops.copied.as_slice(), ops.revealed.len(), ops.asked.len()), (&[root.to_string()][..], 0, 0));
    }

    /// pb-20261205-16: a network location is copied by a reveal as by a click, with no scan and nothing
    /// revealed. WINDOWS ONLY: only Windows reads a UNC path as another machine.
    #[test]
    fn a_reveal_of_a_network_location_is_copied() {
        if !cfg!(windows) {
            return;
        }
        for spelling in [r"\\203.0.113.1\s\x.txt", "//203.0.113.1/s/x.txt", r"\\?\UNC\203.0.113.1\s\x"] {
            let mut ops = RevealMock::default();
            assert_eq!(reveal(spelling, None, &mut ops).unwrap(), ClickDone::Copied, "{spelling}");
            assert_eq!((ops.copied.as_slice(), ops.revealed.len(), ops.asked.len()), (&[spelling.to_string()][..], 0, 0), "{spelling}");
        }
    }

    /// A folder that holds a planted file naming a share is not drawn: the click copies the path as
    /// written and hands nothing to the opener. The refusal is mocked here (`folder_scan` has its own
    /// tests); `rendered_folder` says which folder a click would make the file manager draw.
    #[test]
    fn a_refused_folder_is_copied_never_opened_and_the_drawn_folder_is_the_right_one() {
        #[derive(Default)]
        struct Mock {
            refuse: bool,
            asked: Vec<std::path::PathBuf>,
            copied: Vec<String>,
            opened: Vec<std::path::PathBuf>,
        }
        impl ClickOps for Mock {
            fn copy(&mut self, text: &str) -> anyhow::Result<()> {
                self.copied.push(text.to_string());
                Ok(())
            }
            fn reveal(&mut self, _p: &std::path::Path) -> anyhow::Result<()> {
                panic!("a click never reveals")
            }
            fn open(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
                self.opened.push(p.to_path_buf());
                Ok(())
            }
            fn folder_refused(&mut self, p: &std::path::Path) -> bool {
                self.asked.push(p.to_path_buf());
                self.refuse
            }
        }
        let dir = crate::test_support::TestDir::new("pb", "click-folder");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let text = file.display().to_string();

        let mut ops = Mock { refuse: true, ..Mock::default() };
        assert_eq!(click(&text, None, &mut ops).unwrap(), ClickDone::Copied);
        assert_eq!((ops.copied.as_slice(), ops.opened.len()), (&[text.clone()][..], 0), "copied as written, nothing opened");
        assert_eq!(ops.asked.len(), 1, "asked once, about the path that would be opened");

        let mut ops = Mock::default();
        assert_eq!(click(&text, None, &mut ops).unwrap(), ClickDone::Opened);
        assert!(ops.copied.is_empty() && ops.opened.len() == 1);

        // Which folder is drawn: a folder is, a file revealed instead of opened is (its parent), a plain file is not.
        let meta = |p: &std::path::Path| std::fs::metadata(p).unwrap();
        assert_eq!(rendered_folder(&dir, &meta(&dir)), Some(dir.to_path_buf()));
        assert_eq!(rendered_folder(&file, &meta(&file)), None, "a text file opens in its app, no folder is drawn");
        let exe = dir.join("run.exe");
        std::fs::write(&exe, "x").unwrap();
        assert_eq!(rendered_folder(&exe, &meta(&exe)), Some(dir.to_path_buf()), "revealed, so its folder is drawn");
    }

    /// A network location in an agent's text is not looked at to draw its link, and a click on it
    /// does not open it: it is copied (the text as written), with no filesystem call and nothing
    /// handed to the opener. All three effects are mocked here. Decided on the text, so nothing can
    /// connect (203.0.113.1 is a documentation address nobody answers: a connection attempt would
    /// take far more than a second). Windows only for the foreign half; type-checked everywhere.
    #[test]
    fn a_network_location_is_copied_never_opened_or_looked_at() {
        #[derive(Default)]
        struct Mock {
            copied: Vec<String>,
            opened: Vec<std::path::PathBuf>,
        }
        impl ClickOps for Mock {
            fn copy(&mut self, text: &str) -> anyhow::Result<()> {
                self.copied.push(text.to_string());
                Ok(())
            }
            fn reveal(&mut self, _p: &std::path::Path) -> anyhow::Result<()> {
                panic!("a click never reveals")
            }
            fn open(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
                self.opened.push(p.to_path_buf());
                Ok(())
            }
        }
        if cfg!(windows) {
            let started = std::time::Instant::now();
            for spelling in [
                r"\\203.0.113.1\s\x.txt",
                "//203.0.113.1/s/x.txt",
                r"\/203.0.113.1/s/x",
                r"\??\UNC\203.0.113.1\s\x",
                r"\\?\UNC\203.0.113.1\s\x",
                r"\\.\UNC\203.0.113.1\s\x",
                r"\\.\PhysicalDrive0",
                r"\\203.0.113.1",
                r"\\localhost\C$\Users\x",
            ] {
                for cwd in [None, Some(r"C:\Users\x\proj")] {
                    let mut ops = Mock::default();
                    assert_eq!(click(spelling, cwd, &mut ops).unwrap(), ClickDone::Copied, "{spelling} was not copied");
                    assert_eq!(ops.copied, vec![spelling.to_string()], "the clipboard gets the text as written: {spelling}");
                    assert!(ops.opened.is_empty(), "{spelling} was handed to the opener");
                }
                // Rendering: the existence probe is mocked and must NEVER be called for any spelling.
                let probes = std::cell::Cell::new(0);
                for cwd in [None, Some(r"C:\Users\x\proj")] {
                    assert!(path_exists_with(spelling, cwd, |_| { probes.set(probes.get() + 1); false }), "the link is drawn: {spelling}");
                }
                assert_eq!(probes.get(), 0, "rendering {spelling} probed the filesystem");
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(1), "deciding took {:?}: a network attempt", started.elapsed());
        }
        // Everywhere: a path on this computer is probed and found as before (the control for the 0 above).
        let probes = std::cell::Cell::new(0);
        let here = std::env::temp_dir().join("a-local-file.txt");
        assert!(!path_exists_with(&here.display().to_string(), None, |_| { probes.set(probes.get() + 1); false }));
        assert_eq!(probes.get(), 1, "a local path is probed");
        // Everywhere: a path on this computer is opened as before, and nothing is copied.
        let mut ops = Mock::default();
        assert_eq!(click(&here.display().to_string(), None, &mut ops).unwrap(), ClickDone::Opened);
        // The opener gets the resolved (canonical) form of the path.
        assert_eq!(ops.opened, vec![opener_path(patchbay_agent::resolve_for_open(&here).unwrap())]);
        assert!(ops.copied.is_empty());
        // A relative path inside the folder opens as before too.
        let mut ops = Mock::default();
        let dir = std::env::temp_dir();
        assert_eq!(click("sub/a.txt", Some(&dir.display().to_string()), &mut ops).unwrap(), ClickDone::Opened);
        assert_eq!(ops.opened, vec![opener_path(patchbay_agent::resolve_for_open(&dir.join("sub/a.txt")).unwrap())]);
        assert!(ops.copied.is_empty());
    }

    /// A mentioned path that goes through a link in the folder to another machine's share is drawn as a
    /// link without a probe: `exists` follows the link and connects to the share, for every path a
    /// transcript mentions, with no click. The probe handed in is the real `exists`, counted.
    #[test]
    #[cfg(windows)]
    fn a_mention_behind_a_link_to_a_share_is_drawn_without_a_probe() {
        let dir = crate::test_support::TestDir::new("pb", "mention");
        // `PB_E2E_LINK`: a link made earlier by whoever watches the network, so the OS's own reaction to
        // creating a link to a share is over before the call under test (its folder is then the project).
        let pre = std::env::var("PB_E2E_LINK").ok().map(std::path::PathBuf::from);
        let proj = pre.as_ref().and_then(|l| l.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| dir.join("proj"));
        std::fs::create_dir_all(&proj).unwrap();
        let link = pre.clone().unwrap_or_else(|| proj.join("to_share"));
        if pre.is_none() {
            let share = std::env::var("PB_E2E_SHARE").unwrap_or_else(|_| r"\\192.0.2.1\share".into());
            if let Err(e) = std::os::windows::fs::symlink_dir(&share, &link) {
                eprintln!("skipped: cannot create a directory symlink here ({e})");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        let cwd = proj.to_string_lossy().into_owned();
        let probes = std::cell::Cell::new(0);
        let started = std::time::Instant::now();
        for mention in ["to_share/a.png".to_owned(), r"to_share\deep\a.png".to_owned(), link.join("a.png").to_string_lossy().into_owned()] {
            assert!(path_exists_with(&mention, Some(&cwd), |p| { probes.set(probes.get() + 1); p.exists() }), "the link is drawn: {mention}");
        }
        assert_eq!(probes.get(), 0, "a mention behind a link to a share was probed");
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "deciding took {:?}: a network attempt", started.elapsed());
        if pre.is_none() {
            let _ = std::fs::remove_dir(&link);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A link in the project whose target is another machine's share is copied, never opened: the
    /// click used to judge only the text, so the link read as local and `open` followed it, which
    /// connects to the share and sends the user's credentials. The reader is a recording stand-in
    /// (no real link is made, nothing is connected to; 203.0.113.1 is a documentation address).
    /// The link walk is Windows-only, so the Copy half is asserted there; elsewhere the same call
    /// must still plan an open (the control).
    #[test]
    fn a_link_to_a_share_is_copied_not_opened() {
        struct Links(std::cell::RefCell<Vec<std::path::PathBuf>>, std::path::PathBuf, std::path::PathBuf);
        impl patchbay_agent::LinkReader for Links {
            fn link_target(&self, p: &std::path::Path) -> Option<std::path::PathBuf> {
                self.0.borrow_mut().push(p.to_path_buf());
                (p == self.1).then(|| self.2.clone())
            }
        }
        let proj = if cfg!(windows) { std::path::PathBuf::from(r"C:\Users\x\proj") } else { std::env::temp_dir().join("proj") };
        let link = proj.join("to_share");
        let links = Links(Default::default(), link.clone(), std::path::PathBuf::from(r"\\203.0.113.1\share"));
        let cwd = proj.to_string_lossy().into_owned();
        for mention in ["to_share/a.png".to_string(), link.join("a.png").to_string_lossy().into_owned()] {
            let plan = plan_open_with(&mention, Some(&cwd), &links).unwrap();
            if cfg!(windows) {
                assert_eq!(plan, ClickPlan::Copy(mention.clone()), "a click on {mention} must copy, not open");
            } else {
                assert!(matches!(plan, ClickPlan::Open(_)), "control: {mention} is local off Windows");
            }
        }
        assert!(links.0.borrow().iter().all(|p| !p.starts_with(r"\\203.0.113.1")), "the share itself was asked about");
        // A share written out is decided from its text alone, whatever the case or slash: the
        // reader is never asked, so nothing is stat'ed on the way.
        let asked = links.0.borrow().len();
        for unc in [r"\\EXAMPLE.TEST\Share\a.png", "//example.test/share/a.png", r"\\Example.Test\SHARE"] {
            let plan = plan_open_with(unc, Some(&cwd), &links).unwrap();
            if cfg!(windows) {
                assert_eq!(plan, ClickPlan::Copy(unc.to_string()), "{unc} must copy");
            }
        }
        assert_eq!(links.0.borrow().len(), asked, "a share written out was looked at");
    }

    /// A network URL in an agent's text. On Windows it is copied as written, never opened (`foreign_location`
    /// knows it, so no filesystem call is made). Elsewhere nothing changes, and this pins that the opener
    /// is never handed a URL: the text is a relative name joined to the project folder (a path that does
    /// not exist, so nothing remote happens), or with no folder there is nothing to open. Hosts are
    /// documentation addresses.
    #[test]
    fn a_network_url_is_copied_or_never_reaches_the_opener() {
        #[derive(Default)]
        struct Mock {
            copied: Vec<String>,
            opened: Vec<std::path::PathBuf>,
        }
        impl ClickOps for Mock {
            fn copy(&mut self, text: &str) -> anyhow::Result<()> {
                self.copied.push(text.to_string());
                Ok(())
            }
            fn reveal(&mut self, _p: &std::path::Path) -> anyhow::Result<()> {
                panic!("a click never reveals")
            }
            fn open(&mut self, p: &std::path::Path) -> anyhow::Result<()> {
                self.opened.push(p.to_path_buf());
                Ok(())
            }
        }
        let proj = crate::test_support::TestDir::new("pb", "url-proj");
        let cwd = proj.to_string_lossy().into_owned();
        for url in [
            "smb://203.0.113.1/share/a.png",
            "SMB://203.0.113.1/share",
            "file://203.0.113.1/share/a.png",
            "file://example.test:445/share",
            "file:////203.0.113.1/share/a.png",
        ] {
            for cwd in [None, Some(cwd.as_str())] {
                let mut ops = Mock::default();
                let done = click(url, cwd, &mut ops);
                if cfg!(windows) {
                    assert_eq!(done.unwrap(), ClickDone::Copied, "{url} must copy");
                    assert_eq!(ops.copied, vec![url.to_string()]);
                    assert!(ops.opened.is_empty(), "{url} was handed to the opener");
                } else {
                    // Not copied is fine; what must never happen is the opener getting the URL.
                    for p in &ops.opened {
                        let proj_real = opener_path(patchbay_agent::resolve_for_open(&proj).unwrap());
                        assert!(p.starts_with(&proj_real), "{url} opened outside the project: {}", p.display());
                        let text = p.to_string_lossy().to_ascii_lowercase();
                        assert!(!text.starts_with("smb:") && !text.starts_with("file:"), "{url} reached the opener as a URL: {text}");
                        assert!(!p.exists(), "{url} opened an existing path: {}", p.display());
                    }
                    if cwd.is_none() {
                        assert!(done.is_err() && ops.opened.is_empty(), "{url} with no folder must not open anything");
                    }
                }
            }
        }
        // This computer's own file URLs are not network locations (the control).
        let mut ops = Mock::default();
        let _ = click("file:///x", Some(&cwd), &mut ops);
        assert!(ops.copied.is_empty());
    }

    #[test]
    fn executables_are_revealed_not_opened() {
        let dir = std::env::temp_dir().join(format!("patchbay-file-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Thing.app")).unwrap();
        let doc = dir.join("notes.md");
        let bat = dir.join("run.bat");
        std::fs::write(&doc, "hi").unwrap();
        std::fs::write(&bat, "echo").unwrap();
        let runs = |p: &std::path::Path| runs_when_opened(p, &std::fs::metadata(p).unwrap());
        assert!(!runs(&doc));
        assert!(!runs(&dir));
        assert!(runs(&bat));
        assert!(runs(&dir.join("Thing.app")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sh = dir.join("go.sh");
            std::fs::write(&sh, "#!/bin/sh").unwrap();
            std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(runs(&sh));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// pb-20261117-13: files the shell fetches an icon for when it draws their folder are copied, never
    /// opened and not even revealed (the folder view alone can connect); this includes a link whose
    /// TARGET is one, and `.lnk` / `.url`, which used to be revealed.
    #[test]
    fn icon_fetching_files_are_copied_not_opened_or_revealed() {
        let dir = std::env::temp_dir().join(format!("patchbay-copy-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        for name in ["a.scf", "a.library-ms", "a.searchConnector-ms", "a.lnk", "a.url", "UPPER.LNK", "Mixed.Library-MS"] {
            std::fs::write(dir.join(name), "x").unwrap();
            assert_eq!(plan_open(name, Some(&cwd)), Some(ClickPlan::Copy(name.to_string())), "{name}");
        }
        // Neighbours keep their action: a theme is revealed (still an Open plan, judged by `runs_when_opened`).
        std::fs::write(dir.join("a.theme"), "x").unwrap();
        assert!(matches!(plan_open("a.theme", Some(&cwd)), Some(ClickPlan::Open(_))));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("a.scf"), dir.join("notes.txt")).unwrap();
            assert_eq!(plan_open("notes.txt", Some(&cwd)), Some(ClickPlan::Copy("notes.txt".into())), "a link to a .scf");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// pb-20261117-13: only a short verbatim drive path is turned back into a plain one.
    #[test]
    fn the_opener_gets_a_plain_drive_path_not_a_verbatim_one() {
        let p = |s: &str| std::path::PathBuf::from(s);
        assert_eq!(opener_path(p(r"\\?\C:\Users\x\a.txt")), p(r"C:\Users\x\a.txt"));
        assert_eq!(opener_path(p(r"\\?\d:\a")), p(r"d:\a"));
        // Not a drive path, or too long for the plain form: unchanged.
        assert_eq!(opener_path(p(r"\\?\UNC\h\s\a")), p(r"\\?\UNC\h\s\a"));
        assert_eq!(opener_path(p(r"\\?\Volume{1}\a")), p(r"\\?\Volume{1}\a"));
        assert_eq!(opener_path(p(r"C:\a")), p(r"C:\a"));
        assert_eq!(opener_path(p("/tmp/a")), p("/tmp/a"));
        // A component the Win32 spelling would change stays verbatim.
        for odd in [r"\\?\C:\x\a.scf.", r"\\?\C:\x\a ", r"\\?\C:\x\NUL", r"\\?\C:\x\nul.txt", r"\\?\C:\x\COM1", r"\\?\C:\x.\a"] {
            assert_eq!(opener_path(p(odd)), p(odd), "{odd}");
        }
        assert_eq!(opener_path(p(r"\\?\C:\x\com10\a")), p(r"C:\x\com10\a"));
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(opener_path(p(&long)), p(&long));
    }

    /// pb-20261117-13: a file whose content names a share or host reaches the opener only as a reveal.
    #[test]
    fn share_connecting_files_are_revealed_not_opened() {
        let dir = std::env::temp_dir().join(format!("patchbay-share-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runs = |name: &str| {
            let f = dir.join(name);
            std::fs::write(&f, "x").unwrap();
            runs_when_opened(&f, &std::fs::metadata(&f).unwrap())
        };
        for name in [
            "a.search-ms", "a.theme", "a.themepack", "a.rdp", "a.application", "a.appref-ms", "a.jnlp", "a.m3u", "a.m3u8",
            "a.asx", "a.wax", "a.wvx", "a.wmx", "UPPER.THEME", "Mixed.Search-MS",
        ] {
            assert!(runs(name), "{name} must be revealed, not opened");
        }
        // Not in the set: a plain document, text and a playlist-lookalike name.
        for name in ["notes.md", "a.txt", "desktop.ini", "scf", "a.scfx", "a.theme.txt"] {
            assert!(!runs(name), "{name} opens as before");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// pb-20261117-13: the opener gets the path with every link resolved once, not the path that was
    /// judged, and the file it names is what `runs_when_opened` sees. A link flipped between two
    /// local folders is followed at plan time each way.
    #[cfg(unix)]
    #[test]
    fn a_click_opens_the_resolved_path_not_the_link() {
        let dir = std::env::temp_dir().join(format!("patchbay-click-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = |n: &str| std::fs::canonicalize(dir.join(n)).unwrap();
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("a/t.theme"), "x").unwrap();
        std::fs::write(dir.join("b/t.theme"), "y").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        // A harmless-looking name whose target is a share-connecting file: judged by the TARGET.
        std::os::unix::fs::symlink(dir.join("a/t.theme"), dir.join("notes.txt")).unwrap();
        let Some(ClickPlan::Open(p)) = plan_open("notes.txt", Some(&cwd)) else { panic!("not an open") };
        assert_eq!(p, real("a").join("t.theme"));
        assert!(runs_when_opened(&p, &std::fs::metadata(&p).unwrap()), "the target decides, not the link name");
        // Flip a link folder between two local folders: each plan follows where it points now.
        std::os::unix::fs::symlink(dir.join("a"), dir.join("flip")).unwrap();
        assert_eq!(plan_open("flip/t.theme", Some(&cwd)), Some(ClickPlan::Open(real("a").join("t.theme"))));
        std::fs::remove_file(dir.join("flip")).unwrap();
        std::os::unix::fs::symlink(dir.join("b"), dir.join("flip")).unwrap();
        assert_eq!(plan_open("flip/t.theme", Some(&cwd)), Some(ClickPlan::Open(real("b").join("t.theme"))));
        // A plain file opens as itself (canonical form).
        assert_eq!(plan_open("a/t.theme", Some(&cwd)), Some(ClickPlan::Open(real("a").join("t.theme"))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// pb-20261117-13, Windows only (needs symlink rights; skipped without them): a link flipped
    /// between a local folder and another machine's share. The share is never opened or probed (the
    /// host does not exist); the path is copied, and flipping back opens the local folder.
    #[cfg(windows)]
    #[test]
    fn a_link_flipped_to_a_share_is_copied_and_back_is_opened() {
        let dir = std::env::temp_dir().join(format!("patchbay-click-flip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("local")).unwrap();
        std::fs::write(dir.join("local/t.txt"), "x").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        let link = dir.join("flip");
        let share = std::path::Path::new(r"\\patchbay-nonexistent-host.invalid\share");
        for round in 0..2 {
            if std::os::windows::fs::symlink_dir(&dir.join("local"), &link).is_err() {
                eprintln!("no symlink rights: skipped");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            let want = opener_path(std::fs::canonicalize(dir.join("local")).unwrap().join("t.txt"));
            assert_eq!(plan_open("flip/t.txt", Some(&cwd)), Some(ClickPlan::Open(want)), "round {round}: local");
            std::fs::remove_dir(&link).unwrap();
            std::os::windows::fs::symlink_dir(share, &link).unwrap();
            let started = std::time::Instant::now();
            assert_eq!(plan_open("flip/t.txt", Some(&cwd)), Some(ClickPlan::Copy("flip/t.txt".into())), "round {round}: share");
            assert!(started.elapsed() < std::time::Duration::from_secs(2), "the share was probed");
            std::fs::remove_dir(&link).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// pb-20261111-22: the quit gate's decision table — attached quits at once (no dialog: the
/// daemon keeps working), the standalone owner waits only while turns run, re-entry ignored.
#[cfg(all(test, feature = "ipc-test"))]
#[test]
fn quit_gate_decides_wait_vs_go_now() {
    assert_eq!(plan_quit(false, 3, false), QuitPlan::GoNow, "attached with turns: no dialog");
    assert_eq!(plan_quit(false, 0, false), QuitPlan::GoNow, "attached idle");
    assert_eq!(plan_quit(true, 2, false), QuitPlan::ShowWait, "standalone with turns: wait");
    assert_eq!(plan_quit(true, 0, false), QuitPlan::GoNow, "standalone idle: nothing to wait for");
    // A second Quit while the dialog is up is NOT ignored: it re-raises and re-emits (the
    // plan no longer looks at `showing`), so the quit button can never be a dead one.
    assert_eq!(plan_quit(true, 2, false), QuitPlan::ShowWait, "second quit re-emits");
    assert_eq!(plan_quit(true, 2, true), QuitPlan::Ignore, "already quitting");
    // Destroyed-window reset (round 3): only with no normal window left — closing a second
    // window while the dialog lives in the first must not drop the pending quit.
    assert!(destroyed_resets_gate(0), "no window left: the gate may reset");
    assert!(!destroyed_resets_gate(1), "a window remains: the pending quit stays");
    // Cancel-race status (round 3): showing without a pending quit reports nothing.
    assert!(quit_status_pending(true, Some(QuitAfter::Exit)));
    assert!(!quit_status_pending(true, None), "a cancelled wait must not report showing");
    assert!(!quit_status_pending(false, Some(QuitAfter::Exit)));
}

/// pb-20261114-01: the AppKit terminate hook runs the same quit gate and never lets AppKit
/// terminate on its own, so a running turn can never be bypassed. The entry points it covers
/// are Cmd-Q, the app menu's Quit, the Dock's Quit and logout (all end in terminate:); window
/// close and the tray/menu-bar Quit already call `begin_quit` directly. terminate: cannot be
/// driven headless, so this proves the hook's body; the wiring is the class_addMethod install.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn the_appkit_terminate_hook_reaches_the_quit_gate_and_cancels() {
    let reached = std::cell::Cell::new(false);
    assert_eq!(terminate_reply(|| reached.set(true)), TERMINATE_CANCEL);
    assert!(reached.get(), "terminate: must reach the quit gate before AppKit is cancelled");
}

/// The hook's wiring lives in `run`'s setup, which a headless test cannot execute (NSApplication
/// needs a GUI main-thread session), so this guard fails if the install call or the AppKit
/// selector is removed. The needles are built with `concat!` so this test's own text cannot
/// satisfy them.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn setup_wires_the_appkit_terminate_hook() {
    let src = include_str!("desktop.rs");
    assert!(src.contains(concat!("install_terminate_hook(&", "handle);")), "setup must install the terminate hook");
    assert!(
        src.contains(concat!("Sel::register(c\"applicationShould", "Terminate:\")")),
        "the hook must be AppKit's applicationShouldTerminate: selector"
    );
    assert!(src.contains(concat!("objc2::ffi::class_", "addMethod(")), "the hook must be added to the delegate class");
}

/// The app's own backend serves the local socket, as patchbayd does (`open_owned`).
#[cfg(all(test, unix))]
mod owned_socket_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use crate::ipc::client::{AttachError, Conn};

    struct NoHooks;
    impl crate::DesktopHooks for NoHooks {
        fn validate_shortcut(&self, _: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        fn set_quick_shortcut(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn apply_title_bar(&self, _: &str) {}
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn app_owned_folder_serves_the_socket_to_local_tools() {
        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir("app-own");
        assert!(crate::lock_data_dir(&dir).unwrap());
        let window = Arc::new(Mutex::new(Vec::new()));
        let w = window.clone();
        let ui: crate::mesh::node::UiSink = Arc::new(move |name: &str, _: Value| w.lock().unwrap().push(name.to_owned()));
        let (state, _) = super::open_owned(dir.to_path_buf(), ui, Arc::new(NoHooks)).unwrap();
        let id = state.db.create_code_session("/w/owned", None, "patchbay", "default").unwrap().id;

        // User-only, like patchbayd's.
        for f in ["patchbayd.sock", "ipc-token"] {
            let mode = std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f}");
        }
        // And the folder they sit in (pb-20261201-04 F1): the OS default would leave it 0755.
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "the data folder");

        // A local tool (accept_app) runs the commands it is allowed, and is sent no app events: the
        // window gets them, the socket carries commands only.
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let conn = Conn::open(&dir, true, Arc::new(move |name: &str, _| g.lock().unwrap().push(name.to_owned())), || {})
            .await
            .unwrap();
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        let list = conn.call("list_code_sessions", json!({}), &no_chans).await.unwrap();
        assert!(list.as_array().unwrap().iter().any(|s| s["id"] == id.as_str()), "{list}");
        (state.emit)("test://ping", json!(1));
        until(|| window.lock().unwrap().contains(&"test://ping".to_owned())).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(got.lock().unwrap().is_empty(), "an app-owned socket client got app events: {:?}", got.lock().unwrap());
        assert!(window.lock().unwrap().contains(&"test://ping".to_owned()), "the window still does");

        // A second desktop app (no accept_app) is refused, not attached to this app.
        let second = Conn::open(&dir, false, Arc::new(|_, _| {}), || {}).await;
        assert!(matches!(second, Err(AttachError::AppOwned)), "{:?}", second.err());

        drop(conn);
        crate::ipc::server::cleanup(&dir);
        assert!(!dir.join("patchbayd.sock").exists() && !dir.join("ipc-token").exists());
        state.shutdown();
        drop(dir);
    }

    /// An app-owned socket with a signed-in local tool, and the state behind it.
    async fn app_socket(tag: &str) -> (crate::AppState, Arc<Conn>, crate::test_support::TestDir) {
        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir(tag);
        assert!(crate::lock_data_dir(&dir).unwrap());
        let ui: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        let (state, _) = super::open_owned(dir.to_path_buf(), ui, Arc::new(NoHooks)).unwrap();
        let conn = Conn::open(&dir, true, Arc::new(|_, _| {}), || {}).await.unwrap();
        (state, conn, dir)
    }

    async fn close(state: crate::AppState, conn: Arc<Conn>, dir: crate::test_support::TestDir) {
        drop(conn);
        crate::ipc::server::cleanup(&dir);
        state.shutdown();
        drop(dir);
    }

    /// The commands the app's socket accepts, exactly. Adding one is a reviewed change.
    #[test]
    fn the_app_socket_accepts_exactly_these_commands() {
        assert_eq!(
            crate::ipc::server::APP_SOCKET_COMMANDS,
            [
                "code_live",
                "list_code_sessions",
                "mesh_create",
                "mesh_join",
                "mesh_leave",
                "mesh_reject",
                "mesh_status",
                "update_code_session",
            ]
        );
        // All of them are real commands, and none is a way to run another command by name.
        for c in crate::ipc::server::APP_SOCKET_COMMANDS {
            assert!(crate::api::COMMANDS.contains(c), "{c}");
        }
        assert!(!crate::ipc::server::APP_SOCKET_COMMANDS.contains(&"mesh_approve"));
        // A scheduled task is a standing unattended grant: never reachable from the socket.
        assert!(crate::ipc::server::APP_SOCKET_COMMANDS.iter().all(|c| !c.starts_with("scheduled_")));
    }

    /// Every other command is refused before it reaches `api::call`: nothing it would do happens.
    #[tokio::test]
    async fn the_app_socket_refuses_every_other_command_without_running_it() {
        let (state, conn, dir) = app_socket("app-deny").await;
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        // Side effects would show: a setting, a permission rule.
        let e = conn.call("set_setting", json!({ "key": "pwned", "value": "yes" }), &no_chans).await.unwrap_err();
        assert!(e.contains("accepts only"), "{e}");
        assert_eq!(state.db.get_setting("pwned").unwrap(), None, "set_setting ran");
        let e = conn
            .call("add_permission_rule", json!({ "cwd": "/w", "toolKind": "shell", "pattern": "*" }), &no_chans)
            .await
            .unwrap_err();
        assert!(e.contains("accepts only"), "{e}");
        assert!(state.db.list_permission_rules().unwrap().is_empty(), "add_permission_rule ran");
        let e = conn
            .call("code_permission_respond", json!({ "requestId": "r", "optionId": "allow", "id": "s" }), &no_chans)
            .await
            .unwrap_err();
        assert!(e.contains("accepts only"), "{e}");
        // Every command that is not on the list gets the refusal, whatever its arguments.
        // (`resume_*` are answered by the client itself and never sent.)
        let sent = |c: &&&str| !crate::ipc::server::APP_SOCKET_COMMANDS.contains(*c) && !matches!(**c, "resume_candidates" | "resume_apply");
        for cmd in crate::api::COMMANDS.iter().filter(sent) {
            let e = conn.call(cmd, json!({}), &no_chans).await.unwrap_err();
            let want = if *cmd == "mesh_approve" { "Approve this device in the Patchbay app" } else { "accepts only" };
            assert!(e.contains(want), "{cmd}: {e}");
        }
        // Not an alias, a case change or an unknown name either.
        for cmd in ["MESH_STATUS", "mesh_status ", "api.call", "batch", ""] {
            let e = conn.call(cmd, json!({}), &no_chans).await.unwrap_err();
            assert!(e.contains("accepts only"), "{cmd:?}: {e}");
        }
        close(state, conn, dir).await;
    }

    /// The commands the CLIs send still work, and a session update cannot reach its permission mode,
    /// agent or folder, or its model.
    #[tokio::test]
    async fn the_app_socket_serves_the_cli_commands_and_a_narrow_session_update() {
        let (state, conn, dir) = app_socket("app-allow").await;
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        let s = state.db.create_code_session("/w/owned", Some("m:1"), "patchbay", "default").unwrap();
        conn.call("mesh_status", json!({}), &no_chans).await.unwrap();
        conn.call("code_live", json!({}), &no_chans).await.unwrap();
        let list = conn.call("list_code_sessions", json!({}), &no_chans).await.unwrap();
        assert!(list.as_array().unwrap().iter().any(|x| x["id"] == s.id.as_str()));
        let e = conn.call("mesh_reject", json!({ "nodeId": "nobody" }), &no_chans).await.err().unwrap_or_default();
        assert!(!e.contains("accepts only"), "mesh_reject was refused: {e}");
        // patchbay-sessions' call: {id, archived}.
        conn.call("update_code_session", json!({ "id": s.id, "archived": true }), &no_chans).await.unwrap();
        assert!(state.db.get_code_session(&s.id).unwrap().unwrap().archived_at.is_some());
        // The fields it may carry go through; any other is refused and nothing is applied.
        conn.call("update_code_session", json!({ "id": s.id, "title": "renamed", "pinned": true, "activity": "edit" }), &no_chans)
            .await
            .unwrap();
        for field in [("permissionMode", json!("always-approve")), ("agent", json!("grok")), ("cwd", json!("/etc")), ("hostNode", json!("x")), ("modelRef", json!("other:2"))] {
            let e = conn
                .call("update_code_session", json!({ "id": s.id, "title": "again", field.0: field.1 }), &no_chans)
                .await
                .unwrap_err();
            assert!(e.contains(&format!("change {} in the app", field.0)), "{e}");
        }
        // Whatever its value: a null for a field that is not allowed is refused too.
        let e = conn.call("update_code_session", json!({ "id": s.id, "modelRef": null }), &no_chans).await.unwrap_err();
        assert!(e.contains("change modelRef in the app"), "{e}");
        let now = state.db.get_code_session(&s.id).unwrap().unwrap();
        assert_eq!((now.title.as_str(), now.pinned), ("renamed", true), "a refused update applied part of itself");
        assert_eq!((now.permission_mode.as_str(), now.agent.as_str(), now.cwd.as_str()), ("default", "patchbay", "/w/owned"));
        assert_eq!(now.model_ref.as_deref(), Some("m:1"));
        close(state, conn, dir).await;
    }

    /// While a session writes output and a permission request waits, the window gets every event
    /// (the control: the events are really sent) and an app-owned socket client gets none.
    #[tokio::test]
    async fn an_app_socket_client_gets_no_app_events_while_a_session_runs_and_asks() {
        crate::test_support::raise_fd_limit();
        let dir = crate::test_support::short_dir("app-noev");
        assert!(crate::lock_data_dir(&dir).unwrap());
        let window = Arc::new(Mutex::new(Vec::new()));
        let w = window.clone();
        let ui: crate::mesh::node::UiSink = Arc::new(move |name: &str, p: Value| w.lock().unwrap().push((name.to_owned(), p)));
        let (state, _) = super::open_owned(dir.to_path_buf(), ui, Arc::new(NoHooks)).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let conn = Conn::open(&dir, true, Arc::new(move |name: &str, p| s.lock().unwrap().push((name.to_owned(), p))), || {})
            .await
            .unwrap();
        let no_chans: crate::api::ChanFactory = Arc::new(|_| None);
        conn.call("mesh_status", json!({}), &no_chans).await.unwrap(); // the session is signed in and live
        let sid = state.db.create_code_session("/w/owned", None, "patchbay", "default").unwrap().id;
        let ev = |event: Value| (state.emit)(crate::code::acp::EVENT, json!({ "codeSessionId": sid, "event": event }));
        ev(json!({ "type": "update", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "secret output" } } }));
        ev(json!({ "type": "permission", "requestId": "r1", "toolCall": { "title": "rm -rf /w" }, "options": [] }));
        (state.emit)("test://ping", json!(1));
        until(|| window.lock().unwrap().len() >= 3).await;
        assert_eq!(window.lock().unwrap().len(), 3, "the window gets the output, the permission request and the ping");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(seen.lock().unwrap().is_empty(), "the socket client got app events: {:?}", seen.lock().unwrap());
        // And it is still signed in and answered.
        conn.call("mesh_status", json!({}), &no_chans).await.unwrap();
        close(state, conn, dir).await;
    }

    /// An app-owned socket on a scratch folder for the real CLIs to talk to (`PB_E2E_DIR`, a new
    /// empty folder; stops when `<dir>/stop` appears). Not part of the suite: the end-to-end driver
    /// starts it with `--ignored`. No window, no port, nothing of the live data folder.
    #[tokio::test]
    #[ignore = "scratch server for the end-to-end driver"]
    async fn scratch_app_socket_for_the_cli_driver() {
        let dir = std::path::PathBuf::from(std::env::var("PB_E2E_DIR").expect("PB_E2E_DIR"));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(crate::lock_data_dir(&dir).unwrap());
        let ui: crate::mesh::node::UiSink = Arc::new(|_: &str, _: Value| {});
        let (state, _) = super::open_owned(dir.clone(), ui, Arc::new(NoHooks)).unwrap();
        // Never the mesh's default port: an OS-assigned loopback one.
        state.mesh.set_config(Some("scratch-node"), Some("127.0.0.1:0"), None).unwrap();
        let s = state.db.create_code_session("/w/scratch", None, "patchbay", "default").unwrap();
        state.db.update_code_session(&s.id, None, Some("Scratch session"), None).unwrap();
        std::fs::write(dir.join("ready"), &s.id).unwrap();
        for _ in 0..1200 {
            if dir.join("stop").exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        crate::ipc::server::cleanup(&dir);
        state.shutdown();
    }
}

/// PR C: the ChatGPT plan commands, their guards and the one-flow state. No keyring and no network.
#[cfg(test)]
mod chatgpt_login_tests {
    use super::*;
    use crate::api::{self, Caller};
    use crate::chatgpt_fence::{self, AccessToken};
    use crate::db::{AuthMode, Model, Provider as DbProvider, ProviderKind};
    use crate::test_support::TestDir;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const REG: &str = "reg-fake-c";
    const CG_MODEL: &str = "m-cg";
    /// A token value that must never appear in a command result, event, log or error.
    const SENTINEL: &str = "sk-SENTINEL-never-shown";

    struct Fx {
        dir: TestDir,
        state: crate::AppState,
    }

    fn fixture(name: &str) -> Fx {
        let dir = TestDir::new("pb", name);
        let state = crate::open_state(dir.to_path_buf(), Arc::new(|_: &str, _: serde_json::Value| {})).unwrap();
        for (id, mode) in [("p-cg", AuthMode::ChatgptLogin), ("p-key", AuthMode::ApiKey)] {
            let p = DbProvider {
                id: id.into(),
                name: id.into(),
                kind: ProviderKind::OpenaiResponses,
                base_url: "https://api.openai.com/v1".into(),
                has_key: false,
                auth_mode: mode,
                claude_config_dir: None,
                grok_home: None,
                gemini_home: None,
                anthropic_config_dir: None,
                anthropic_profile: None,
            };
            state.db.upsert_provider(&p, None).unwrap();
        }
        state.db.set_chatgpt_registration("p-cg", Some(REG)).unwrap();
        let m = Model {
            id: CG_MODEL.into(),
            provider_id: "p-cg".into(),
            model_id: "gpt-x".into(),
            display_name: CG_MODEL.into(),
            vision: false,
            context_window: None,
            params: Default::default(),
            params_error: None,
        };
        state.db.upsert_model(&m).unwrap();
        Fx { dir, state }
    }

    impl Fx {
        fn cwd(&self) -> String {
            self.dir.to_string_lossy().into_owned()
        }
        async fn session(&self) -> crate::db::CodeSession {
            let args = serde_json::json!({ "cwd": self.cwd(), "modelRef": CG_MODEL, "agent": "patchbay" });
            let chans: api::ChanFactory = Arc::new(|_| None);
            let v = api::call(&self.state, Caller::Desktop, "create_code_session", args, &chans).await.unwrap();
            self.state.db.get_code_session(v["id"].as_str().unwrap()).unwrap().unwrap()
        }
    }

    /// A scripted token source: counts sign-outs and hands out the tokens in order (the last repeats).
    struct Fake {
        tokens: std::sync::Mutex<Vec<Result<String, chatgpt_auth::AuthError>>>,
        calls: AtomicUsize,
        sign_outs: AtomicUsize,
        signed_in: std::sync::atomic::AtomicBool,
        out: std::sync::Mutex<Option<chatgpt_auth::SignOut>>,
    }

    fn fake(tokens: Vec<Result<String, chatgpt_auth::AuthError>>) -> Arc<Fake> {
        Arc::new(Fake {
            tokens: std::sync::Mutex::new(tokens),
            calls: AtomicUsize::new(0),
            sign_outs: AtomicUsize::new(0),
            signed_in: std::sync::atomic::AtomicBool::new(true),
            out: std::sync::Mutex::new(None),
        })
    }

    #[async_trait]
    impl AccessToken for Fake {
        async fn access_token(&self) -> Result<String, chatgpt_auth::AuthError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let t = self.tokens.lock().unwrap();
            match &t[n.min(t.len() - 1)] {
                Ok(s) => Ok(s.clone()),
                Err(e) => Err(match e {
                    chatgpt_auth::AuthError::SignInAgain => chatgpt_auth::AuthError::SignInAgain,
                    chatgpt_auth::AuthError::PlanRemoved => chatgpt_auth::AuthError::PlanRemoved,
                    chatgpt_auth::AuthError::TooEarly => chatgpt_auth::AuthError::TooEarly,
                    chatgpt_auth::AuthError::NotPersisted => chatgpt_auth::AuthError::NotPersisted,
                    chatgpt_auth::AuthError::TooManyUnrevoked => chatgpt_auth::AuthError::TooManyUnrevoked,
                    _ => chatgpt_auth::AuthError::NotSignedIn,
                }),
            }
        }
        fn is_signed_in(&self) -> bool {
            self.signed_in.load(Ordering::SeqCst)
        }
        async fn sign_out(&self) -> chatgpt_auth::SignOut {
            self.sign_outs.fetch_add(1, Ordering::SeqCst);
            self.out.lock().unwrap().take().unwrap_or(chatgpt_auth::SignOut { accepted: 0, unconfirmed: 0, local_failure: None })
        }
    }

    async fn install(dir: &Path, registration: &str, auth: Arc<dyn AccessToken>) {
        chatgpt_fence::registry(dir).auth(registration, || async { Ok(auth) }).await.unwrap();
    }

    /// The real `Auth` over an in-memory vault: `begin_sign_in` binds a loopback listener without any network.
    #[derive(Default)]
    struct TestVault {
        m: std::sync::Mutex<HashMap<String, String>>,
    }

    impl chatgpt_auth::Vault for TestVault {
        fn try_get(&self, a: &str) -> Result<Option<String>, String> {
            Ok(self.m.lock().unwrap().get(a).cloned())
        }
        fn set(&self, a: &str, v: &str) -> bool {
            self.m.lock().unwrap().insert(a.into(), v.into());
            true
        }
        fn delete(&self, a: &str) -> crate::secret_vault::Deleted {
            if self.m.lock().unwrap().remove(a).is_some() { crate::secret_vault::Deleted::Removed } else { crate::secret_vault::Deleted::NotFound }
        }
    }

    fn endpoints() -> chatgpt_auth::Endpoints {
        chatgpt_auth::Endpoints::from_discovery(&serde_json::json!({
            "issuer": chatgpt_auth::ISSUER,
            "authorization_endpoint": "https://auth.openai.com/authorize",
            "token_endpoint": "https://auth.openai.com/token",
            "jwks_uri": "https://auth.openai.com/jwks",
            "revocation_endpoint": "https://auth.openai.com/revoke",
        }))
        .unwrap()
    }

    async fn install_real(fx: &Fx) {
        let auth = chatgpt_auth::Auth::new(TestVault::default(), REG.to_owned(), endpoints(), fx.state.data_dir.clone());
        install(&fx.state.data_dir, REG, Arc::new(auth)).await;
    }

    fn port(url: &str) -> u16 {
        // The listener's port is in the redirect_uri query parameter, not the authorization URL's own authority.
        let u = url::Url::parse(url).unwrap();
        let redirect = u.query_pairs().find(|(k, _)| k == "redirect_uri").unwrap().1.into_owned();
        url::Url::parse(&redirect).unwrap().port().unwrap()
    }

    async fn closed(port: u16) -> bool {
        tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err()
    }

    async fn wait_taken(flow: &ChatGptLogin) {
        for _ in 0..200 {
            if flow.inner.lock().unwrap().as_ref().is_some_and(|a| a.sign_in.is_none()) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the waiting command never took the sign-in");
    }

    // ---- status, validation, no token in the result ----

    #[tokio::test]
    async fn status_is_status_only_and_validates_the_provider() {
        let fx = fixture("cgc-status");
        install(&fx.state.data_dir, REG, fake(vec![Ok(SENTINEL.into())])).await;
        let s = chatgpt_status_for(&fx.state, "p-cg").await.unwrap();
        assert!(s.registration && s.signed_in);
        // Result shape: ids and booleans only, never a token.
        let v = serde_json::to_value(&s).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["providerId", "registration", "signedIn"]);
        assert!(!v.to_string().contains(SENTINEL), "{v}");
        // A row synced from another computer: no registration here.
        fx.state.db.set_chatgpt_registration("p-cg", None).unwrap();
        let s = chatgpt_status_for(&fx.state, "p-cg").await.unwrap();
        assert!(!s.registration && !s.signed_in);
        // Bogus and foreign provider ids are refused.
        assert_eq!(chatgpt_status_for(&fx.state, "nope").await.unwrap_err(), "provider not found");
        assert_eq!(chatgpt_status_for(&fx.state, "p-key").await.unwrap_err(), NOT_CHATGPT_PROVIDER);
    }

    // ---- A2: sessionless model discovery ----

    #[tokio::test]
    async fn discovery_uses_the_token_without_poisoning_a_session_401() {
        let fx = fixture("cgc-discovery");
        let f = fake(vec![Ok("tok-1".into())]);
        install(&fx.state.data_dir, REG, f.clone()).await;
        let s = fx.session().await;
        let reg = chatgpt_fence::registry(&fx.state.data_dir);
        chatgpt_fence::chatgpt_bearer_for_discovery(&reg, &fx.state.db, &fx.state.data_dir, "p-cg").await.unwrap();
        assert_eq!(f.calls.load(Ordering::SeqCst), 1);
        // No `issued` digest was recorded by discovery: a 401 retry gets an (unchanged) token back, not "sign in again".
        chatgpt_fence::chatgpt_bearer(&reg, &fx.state.db, &fx.state.data_dir, &s.id, CG_MODEL, true).await.unwrap();
        // A non-ChatGPT provider and an unknown one get nothing.
        assert_eq!(chatgpt_fence::chatgpt_bearer_for_discovery(&reg, &fx.state.db, &fx.state.data_dir, "p-key").await.unwrap_err(), chatgpt_auth::AuthError::NotSignedIn.to_string());
        assert_eq!(chatgpt_fence::chatgpt_bearer_for_discovery(&reg, &fx.state.db, &fx.state.data_dir, "nope").await.unwrap_err(), chatgpt_auth::AuthError::NotSignedIn.to_string());
    }

    // ---- A3/A8: another account is a new provider row ----

    #[tokio::test]
    async fn another_account_is_a_new_row_and_the_old_sign_in_is_untouched() {
        let fx = fixture("cgc-other");
        let f = fake(vec![Ok("tok-old".into())]);
        install(&fx.state.data_dir, REG, f.clone()).await;
        let s = fx.session().await;
        let newp = chatgpt_other_account(&fx.state.db, "p-cg").unwrap();
        assert_ne!(newp.id, "p-cg");
        assert_eq!(newp.auth_mode, AuthMode::ChatgptLogin);
        let old_reg = fx.state.db.chatgpt_registration("p-cg").unwrap();
        let new_reg = fx.state.db.chatgpt_registration(&newp.id).unwrap();
        assert_eq!(old_reg.as_deref(), Some(REG), "the old row keeps its registration");
        assert!(new_reg.is_some() && new_reg != old_reg, "a new registration, never re-pointed");
        // The old session still gets the OLD registration's token.
        let reg = chatgpt_fence::registry(&fx.state.data_dir);
        chatgpt_fence::chatgpt_bearer(&reg, &fx.state.db, &fx.state.data_dir, &s.id, CG_MODEL, false).await.unwrap();
        assert_eq!(f.calls.load(Ordering::SeqCst), 1);
        // The mismatch text sends the user to a deliberate choice, not an in-place switch.
        assert!(chatgpt_auth::AuthError::AccountMismatch.to_string().contains("different ChatGPT account"));
    }

    // ---- A4: sign-out before a delete, row goes even when unconfirmed ----

    #[tokio::test]
    async fn a_provider_delete_signs_out_first_and_still_deletes() {
        let fx = fixture("cgc-delete");
        let f = fake(vec![Ok("tok".into())]);
        *f.out.lock().unwrap() = Some(chatgpt_auth::SignOut { accepted: 1, unconfirmed: 2, local_failure: None });
        install(&fx.state.data_dir, REG, f.clone()).await;
        let msg = crate::chatgpt_before_provider_delete(&fx.state, "p-cg").await.unwrap().unwrap();
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 1);
        assert!(msg.contains("could not confirm"), "{msg}");
        assert!(msg.contains(chatgpt_auth::text::LOGIN_CONNECTIONS), "{msg}");
        assert!(!msg.contains("verified"), "never claims verification: {msg}");
        // A non-ChatGPT provider is not signed out.
        let none = crate::chatgpt_before_provider_delete(&fx.state, "p-key").await.unwrap();
        assert_eq!(none, None);
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_synced_provider_delete_signs_out_locally_only_when_the_row_is_gone() {
        let fx = fixture("cgc-mesh-delete");
        let f = fake(vec![Ok("tok".into())]);
        install(&fx.state.data_dir, REG, f.clone()).await;
        // Still present (a concurrent local re-create): nothing is signed out.
        chatgpt_fence::sign_out_deleted_registrations(&fx.state.db, &fx.state.data_dir, vec![("p-cg".into(), REG.into())]).await;
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 0);
        // The peer's delete landed: the local sign-in ends.
        fx.state.db.delete_provider("p-cg").unwrap();
        chatgpt_fence::sign_out_deleted_registrations(&fx.state.db, &fx.state.data_dir, vec![("p-cg".into(), REG.into())]).await;
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 1);
    }

    // ---- A6: one flow at a time, cancel and close tear the listener down ----

    #[tokio::test]
    async fn a_second_begin_closes_the_first_listener() {
        let fx = fixture("cgc-two-begins");
        install_real(&fx).await;
        let flow = ChatGptLogin::default();
        let (_, url1) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        let p1 = port(&url1);
        assert!(!closed(p1).await, "the first listener is open");
        let (_, url2) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        assert_ne!(port(&url2), p1);
        assert!(closed(p1).await, "the first listener is closed before the new one starts");
        assert!(!closed(port(&url2)).await);
    }

    #[tokio::test]
    async fn cancel_and_window_close_close_the_listener() {
        let fx = fixture("cgc-cancel");
        install_real(&fx).await;
        // No waiting command: cancel drops the stored sign-in itself.
        let flow = ChatGptLogin::default();
        let (_, url) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        chatgpt_sign_in_cancel_for(&flow);
        assert!(closed(port(&url)).await);
        // A waiting command: cancel ends the wait with PR A's declined text and closes the listener.
        let flow = Arc::new(ChatGptLogin::default());
        let (_, url) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        let f = flow.clone();
        let db = fx.state.db.clone();
        let wait = tokio::spawn(async move { chatgpt_sign_in_wait_for(&db, &f, "p-cg").await });
        wait_taken(&flow).await;
        chatgpt_sign_in_cancel_for(&flow);
        let e = wait.await.unwrap().unwrap_err();
        assert_eq!(e, chatgpt_auth::AuthError::Declined.to_string());
        assert!(closed(port(&url)).await);
    }

    /// A4: the sign-out runs before the row is removed.
    #[test]
    fn delete_provider_signs_out_before_removing_the_row() {
        let src = include_str!("lib.rs");
        let from = src.find("async fn delete_provider(").unwrap();
        let body = &src[from..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let sign_out = body.find("chatgpt_before_provider_delete").expect("signs out first");
        let delete = body.find("delete_provider_with").expect("removes the row");
        assert!(sign_out < delete, "sign-out before the row goes");
    }

    // ---- A1, A5, A8, criterion 8/10: static and runtime exposure guards ----

    const CHATGPT_COMMANDS: [&str; 7] =
        ["chatgpt_status", "chatgpt_sign_in_begin", "chatgpt_sign_in_wait", "chatgpt_sign_in_cancel", "chatgpt_sign_out", "chatgpt_discover_models", "chatgpt_use_other_account"];

    fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
        out
    }

    #[tokio::test]
    async fn no_chatgpt_command_is_reachable_outside_the_desktop_window() {
        // Runtime: api::call (web, socket, daemon) does not know any of them.
        let fx = fixture("cgc-exposure");
        let chans: api::ChanFactory = Arc::new(|_| None);
        for cmd in CHATGPT_COMMANDS {
            for caller in [Caller::Web, Caller::Socket] {
                let e = api::call(&fx.state, caller, cmd, serde_json::json!({}), &chans).await.unwrap_err();
                assert!(e.0.contains("unknown command"), "{cmd} for {caller:?}: {}", e.0);
            }
        }
        // Static: the names appear in no allowlist or other Rust file, and only desktop.rs defines them.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for f in walk(&root) {
            let text = std::fs::read_to_string(&f).unwrap();
            let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            for cmd in CHATGPT_COMMANDS {
                if rel == "desktop.rs" {
                    continue;
                }
                assert!(!text.contains(cmd), "{cmd} outside desktop.rs: {rel}");
            }
        }
        // The commands are Tauri-only, in the desktop module's own handler list, and desktop.rs is compiled out
        // of web/daemon builds.
        let desk = std::fs::read_to_string(root.join("desktop.rs")).unwrap();
        let handlers = &desk[desk.find("tauri::generate_handler![").unwrap()..];
        let handlers = &handlers[..handlers.find(']').unwrap()];
        for cmd in CHATGPT_COMMANDS {
            assert!(handlers.contains(cmd), "{cmd} in the desktop handler list");
            assert!(desk.contains(&format!("async fn {cmd}(")) || desk.contains(&format!("fn {cmd}(")), "{cmd} defined here");
        }
        let lib = std::fs::read_to_string(root.join("lib.rs")).unwrap();
        assert!(lib.contains("#[cfg(feature = \"desktop\")]\nmod desktop;"), "desktop.rs is desktop-only");
        // No capability grants a remote surface anything.
        let caps = std::fs::read_dir(root.join("../capabilities")).unwrap().flatten();
        for c in caps {
            let text = std::fs::read_to_string(c.path()).unwrap();
            assert!(!text.contains("\"remote\""), "{}", c.path().display());
        }
        // A5: the ChatGPT block emits no event at all, so none can be forwarded to Browser access, phone or mesh.
        let block = &desk[desk.find("// ---------------- ChatGPT plan sign-in").unwrap()..desk.find("fn invoke_handler").unwrap()];
        assert!(!block.contains("emit"), "no ChatGPT event");
        assert!(!block.contains("chatgpt://"), "no ChatGPT event name");
        // The webview passes only a provider id.
        for line in block.lines().filter(|l| l.trim_start().starts_with("async fn chatgpt_") || l.trim_start().starts_with("fn chatgpt_")) {
            assert!(!line.contains("registration") && !line.contains("token"), "no registration or token argument: {line}");
        }
    }

    /// Begins through the real listener, completes through a scripted fake (no network), counts sign-outs.
    struct Hybrid {
        real: chatgpt_auth::Auth<TestVault>,
        signed_out: Arc<Fake>,
    }

    #[async_trait]
    impl AccessToken for Hybrid {
        async fn access_token(&self) -> Result<String, chatgpt_auth::AuthError> {
            self.signed_out.access_token().await
        }
        fn is_signed_in(&self) -> bool {
            true
        }
        async fn sign_out(&self) -> chatgpt_auth::SignOut {
            self.signed_out.sign_out().await
        }
        async fn begin_sign_in(&self, host_id: &str) -> Result<chatgpt_auth::SignIn, chatgpt_auth::AuthError> {
            self.real.begin_sign_in(host_id).await
        }
        async fn complete_sign_in(&self, _si: &chatgpt_auth::SignIn, _cb: chatgpt_auth::Callback) -> Result<Option<String>, chatgpt_auth::AuthError> {
            Ok(None)
        }
    }

    fn state_of(url: &str) -> String {
        url::Url::parse(url).unwrap().query_pairs().find(|(k, _)| k == "state").unwrap().1.into_owned()
    }

    /// The browser's callback, on the loopback listener.
    async fn callback(port: u16, state: &str) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!("GET /auth/callback?state={state}&code=test-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
    }

    /// A sign-in that finishes after its provider was deleted is ended at once, never saved.
    #[tokio::test]
    async fn a_sign_in_that_finishes_after_its_provider_was_deleted_is_ended() {
        let fx = fixture("cgc-deleted-during");
        let f = fake(vec![Ok("tok".into())]);
        let real = chatgpt_auth::Auth::new(TestVault::default(), REG.to_owned(), endpoints(), fx.state.data_dir.clone());
        install(&fx.state.data_dir, REG, Arc::new(Hybrid { real, signed_out: f.clone() })).await;
        let flow = ChatGptLogin::default();
        let (_, url) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        // The row is deleted while the browser is open.
        fx.state.db.delete_provider("p-cg").unwrap();
        let db = fx.state.db.clone();
        let (port, state) = (port(&url), state_of(&url));
        let (r, _) = tokio::join!(chatgpt_sign_in_wait_for(&db, &flow, "p-cg"), callback(port, &state));
        assert_eq!(r.unwrap_err(), PROVIDER_REMOVED_DURING_SIGN_IN);
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 1, "the finished sign-in is ended");
    }

    /// C1: begin uses the Auth of the registration it captured, so a later row registration cannot make the
    /// completion sign out the wrong (possibly only valid) sign-in.
    #[tokio::test]
    async fn a_begin_uses_the_registration_it_captured_not_the_rows_later_one() {
        let fx = fixture("cgc-captured-reg");
        let f = fake(vec![Ok("tok".into())]);
        let real = chatgpt_auth::Auth::new(TestVault::default(), REG.to_owned(), endpoints(), fx.state.data_dir.clone());
        install(&fx.state.data_dir, REG, Arc::new(Hybrid { real, signed_out: f.clone() })).await;
        let other = fake(vec![Ok("tok-other".into())]);
        install(&fx.state.data_dir, "reg-other", other.clone()).await;
        let flow = ChatGptLogin::default();
        let (_, url) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        // The row moves to another registration before the browser finishes.
        fx.state.db.set_chatgpt_registration("p-cg", Some("reg-other")).unwrap();
        let db = fx.state.db.clone();
        let (port, state) = (port(&url), state_of(&url));
        let (r, _) = tokio::join!(chatgpt_sign_in_wait_for(&db, &flow, "p-cg"), callback(port, &state));
        assert_eq!(r.unwrap_err(), PROVIDER_REMOVED_DURING_SIGN_IN);
        assert_eq!(f.sign_outs.load(Ordering::SeqCst), 1, "the flow's own Auth is signed out");
        assert_eq!(other.sign_outs.load(Ordering::SeqCst), 0, "never the row's later registration");
    }

    /// C2: an unclean SignOut keeps the first sentence and carries its own message.
    #[tokio::test]
    async fn an_unclean_sign_out_after_a_delete_shows_its_message() {
        let fx = fixture("cgc-deleted-unclean");
        let f = fake(vec![Ok("tok".into())]);
        *f.out.lock().unwrap() = Some(chatgpt_auth::SignOut { accepted: 0, unconfirmed: 1, local_failure: Some("locked".into()) });
        let real = chatgpt_auth::Auth::new(TestVault::default(), REG.to_owned(), endpoints(), fx.state.data_dir.clone());
        install(&fx.state.data_dir, REG, Arc::new(Hybrid { real, signed_out: f.clone() })).await;
        let flow = ChatGptLogin::default();
        let (_, url) = chatgpt_sign_in_begin_for(&fx.state, &flow, "p-cg").await.unwrap();
        fx.state.db.delete_provider("p-cg").unwrap();
        let db = fx.state.db.clone();
        let (port, state) = (port(&url), state_of(&url));
        let (r, _) = tokio::join!(chatgpt_sign_in_wait_for(&db, &flow, "p-cg"), callback(port, &state));
        let text = r.unwrap_err();
        assert!(text.starts_with("This provider was removed while you were signing in. "), "{text}");
        assert!(text.contains("could not remove the sign-in from your system password store (locked)"), "{text}");
        assert_ne!(text, PROVIDER_REMOVED_DURING_SIGN_IN);
    }

    /// C1 source guard: begin binds its Auth to the registration it captured, never re-reads the row for it.
    /// The race itself is not forced; the behavioural test above is the regression guard for its effect.
    #[test]
    fn begin_binds_the_auth_to_the_registration_it_captured() {
        let src = include_str!("desktop.rs");
        let from = src.find("async fn chatgpt_sign_in_begin_for(").unwrap();
        let rest = &src[from..];
        let raw = &rest[..rest.find("\n}\n").unwrap()];
        let body = raw.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        assert!(body.contains("auth_for(&registration"), "{body}");
        assert!(!body.contains("chatgpt_auth(state"), "{body}");
        let capture = body.find("auth_for(&registration").unwrap();
        assert!(!body[capture..].contains("chatgpt_registration("), "no registration read after the capture");
    }
}
