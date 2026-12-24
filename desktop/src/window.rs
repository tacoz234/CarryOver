//! The main window: devices, adding a device, and settings. A web view drawn
//! from `window.html`, which talks to `App` through `window.ipc`.
use crate::app::App;
use anyhow::Result;
use serde_json::Value;
use tao::dpi::LogicalSize;
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window as TaoWindow, WindowBuilder, WindowId};
use wry::{WebView, WebViewBuilder};

const PAGE: &str = include_str!("window.html");

/// Messages from the web view to the event loop.
#[derive(Debug)]
pub enum UserEvent {
    Request(String),
    /// From the notification area panel (Windows).
    #[cfg(any(windows, target_os = "linux"))]
    Panel(String),
    #[cfg(target_os = "linux")]
    TrayActivate {
        x: i32,
        y: i32,
    },
    #[cfg(target_os = "linux")]
    TrayTogglePause,
    #[cfg(target_os = "linux")]
    TrayQuit,
    /// From another launch of Carryover.
    Control(crate::control::Command),
}

pub struct Window {
    // Drop the web view before its parent window so wry doesn't tear down
    // an already-destroyed native window on close.
    webview: OwnedWebView,
    window: TaoWindow,
    shown: Option<Value>,
    /// The page to show once loaded.
    tab: Option<&'static str>,
}

#[cfg(target_os = "linux")]
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the web view isn't used after this.
        unsafe { release_webview(&mut self.webview) }
    }
}

impl Window {
    #[cfg(target_os = "linux")]
    pub fn open(
        target: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        tab: Option<&'static str>,
        web_context: &mut wry::WebContext,
    ) -> Result<Self> {
        Self::open_with(target, proxy, tab, Some(web_context))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open(
        target: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        tab: Option<&'static str>,
    ) -> Result<Self> {
        Self::open_with(target, proxy, tab, None)
    }

    fn open_with(
        target: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        tab: Option<&'static str>,
        web_context: Option<&mut wry::WebContext>,
    ) -> Result<Self> {
        let window = WindowBuilder::new()
            .with_title("Carryover")
            .with_inner_size(LogicalSize::new(760.0, 540.0))
            .with_min_inner_size(LogicalSize::new(600.0, 420.0))
            .with_window_icon(crate::setup::window_icon())
            // Shown once the web view is in, so a failure leaves no blank window.
            .with_visible(false)
            .build(target)?;
        let builder = app_webview_with_context(PAGE, web_context, move |body| {
            let _ = proxy.send_event(UserEvent::Request(body));
        })
        .with_devtools(cfg!(debug_assertions));
        let webview = build_webview(builder, &window)?;
        show_focused(&window);
        Ok(Self {
            window,
            webview: own_webview(webview),
            shown: None,
            tab,
        })
    }

    /// The page finished loading and asked for its contents.
    pub fn loaded(&mut self, app: &App) {
        if let Err(error) = self.set_invite(&app.invite_link()) {
            eprintln!("couldn't draw the invite: {error:#}");
        }
        self.shown = None;
        self.refresh(app);
        if let Some(tab) = self.tab.take() {
            self.show(tab);
        }
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    pub fn focus(&self) {
        self.window.set_minimized(false);
        show_focused(&self.window);
    }

    /// Sends a fresh snapshot, if anything changed since the last one.
    pub fn refresh(&mut self, app: &App) {
        app.hub.history.lock().unwrap().refresh_thumbnails();
        let snapshot = app.snapshot();
        let history_changed = self.shown.as_ref().map(|shown| &shown["historyVersion"])
            != Some(&snapshot["historyVersion"]);
        if history_changed {
            self.call("setHistory", &[app.history()]);
        }
        if self.shown.as_ref() != Some(&snapshot) {
            self.call("render", std::slice::from_ref(&snapshot));
            self.shown = Some(snapshot);
        }
    }

    /// Switches page, or remembers it until the page has loaded.
    pub fn show_tab(&mut self, tab: &'static str) {
        if self.shown.is_some() {
            self.show(tab);
        } else {
            self.tab = Some(tab);
        }
    }

    fn show(&self, tab: &str) {
        self.call("show", &[Value::from(tab)]);
    }

    pub fn toast(&self, message: &str) {
        self.call("toast", &[Value::from(message)]);
    }

    fn set_invite(&self, link: &str) -> Result<()> {
        self.call(
            "setInvite",
            &[Value::from(qr_svg(link)?), Value::from(link)],
        );
        Ok(())
    }

    /// Calls a function on the page. Arguments go through JSON, so they can't
    /// break out of the call.
    fn call(&self, function: &str, arguments: &[Value]) {
        let arguments: Vec<String> = arguments.iter().map(Value::to_string).collect();
        let script = format!(
            "window.{function} && window.{function}({})",
            arguments.join(",")
        );
        if let Err(error) = self.webview.evaluate_script(&script) {
            eprintln!("couldn't update the window: {error}");
        }
    }
}

/// The invite as a QR code, black on white with a quiet zone, in SVG.
pub fn qr_svg(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text)?;
    let width = code.width();
    let side = width + 8;
    let mut path = String::new();
    for (index, color) in code.to_colors().iter().enumerate() {
        if *color == qrcode::Color::Dark {
            let (x, y) = (index % width + 4, index / width + 4);
            path.push_str(&format!("M{x} {y}h1v1h-1z"));
        }
    }
    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {side} {side}" shape-rendering="crispEdges"><rect width="{side}" height="{side}" fill="#fff"/><path d="{path}" fill="#000"/></svg>"##
    ))
}

/// The address of a page loaded with `with_html`. WKWebView (no base URL)
/// and WebKitGTK (no base URI) load it at `about:blank`, and WebView2's
/// `NavigateToString` gives the document an `about:blank` location too.
const APP_PAGE: &str = "about:blank";

/// A web view for one of Carryover's own pages, locked to that page.
///
/// wry gives `window.ipc` to whatever document is loaded, and the page is
/// sent the invite link and clipboard history. So the view never leaves the
/// page (no links, dropped files or other navigations), never opens other
/// windows, and only takes messages from the page itself.
pub(crate) fn app_webview<'a>(
    html: &str,
    on_message: impl Fn(String) + 'static,
) -> WebViewBuilder<'a> {
    app_webview_with_context(html, None, on_message)
}

pub(crate) fn app_webview_with_context<'a>(
    html: &str,
    web_context: Option<&'a mut wry::WebContext>,
    on_message: impl Fn(String) + 'static,
) -> WebViewBuilder<'a> {
    let builder = match web_context {
        Some(ctx) => WebViewBuilder::new_with_web_context(ctx),
        None => WebViewBuilder::new(),
    };
    builder
        .with_html(html)
        .with_navigation_handler(|url| {
            let allowed = is_app_page_navigation(&url);
            if !allowed {
                eprintln!("blocked navigation to {}", truncate(&url, 80));
            }
            allowed
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        // Handle drops ourselves (by ignoring them) so the OS doesn't open
        // dropped files in the view. Windows ignores the return value and
        // turns off external drops once a handler is set.
        .with_drag_drop_handler(|_| true)
        .with_ipc_handler(move |request| {
            if is_app_page(&request.uri().to_string()) {
                on_message(request.into_body());
            } else {
                eprintln!(
                    "ignored a message from {}",
                    truncate(&request.uri().to_string(), 80)
                );
            }
        })
}

/// Whether the view may load `url`: only the inline page itself.
fn is_app_page_navigation(url: &str) -> bool {
    // WebView2 reports `NavigateToString` content as a `data:` URL when it
    // starts loading. Elsewhere `data:` is never ours.
    if cfg!(windows) && url.starts_with("data:text/html") {
        return true;
    }
    url == APP_PAGE
}

/// Whether an IPC message came from the inline page.
fn is_app_page(uri: &str) -> bool {
    uri == APP_PAGE
}

fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_inline_page_may_load_or_send() {
        assert!(is_app_page_navigation("about:blank"));
        for url in [
            "https://example.com/",
            "file:///Users/someone/Downloads/page.html",
            "about:srcdoc",
            "carryover://join?code=00",
            "",
        ] {
            assert!(!is_app_page_navigation(url), "{url}");
            assert!(!is_app_page(url), "{url}");
        }
        assert_eq!(
            is_app_page_navigation("data:text/html;charset=utf-8;base64,PGh0bWw+"),
            cfg!(windows)
        );
        assert!(is_app_page("about:blank"));
        assert!(!is_app_page("data:text/html;charset=utf-8;base64,PGh0bWw+"));
    }

    #[test]
    fn ipc_uri_of_the_inline_page_round_trips() {
        // wry builds an `http::Uri` from the sender's address.
        let request = wry::http::Request::builder()
            .uri(APP_PAGE)
            .body(String::new())
            .unwrap();
        assert!(is_app_page(&request.uri().to_string()));
    }

    #[test]
    fn pages_have_a_strict_content_security_policy() {
        let csp = r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; form-action 'none'; base-uri 'none'">"#;
        for page in [PAGE, include_str!("setup.html"), include_str!("panel.html")] {
            assert!(page.contains(csp));
        }
    }

    #[test]
    fn invite_qr_has_a_quiet_zone() {
        let svg = qr_svg("carryover://join?code=00").unwrap();
        // Version 2 codes are 25 modules wide, plus 4 on each side.
        assert!(svg.contains(r#"viewBox="0 0 33 33""#), "{svg}");
        // The top-left finder pattern starts right after the quiet zone.
        assert!(svg.contains("M4 4h1v1h-1z"));
    }
}

/// Use GTK's container on Linux so the web view works on Wayland as well as X11.
pub(crate) fn build_webview<'a>(
    builder: WebViewBuilder<'a>,
    window: &'a TaoWindow,
) -> wry::Result<WebView> {
    #[cfg(target_os = "linux")]
    {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().expect("window has a default GTK box"))
    }
    #[cfg(not(target_os = "linux"))]
    builder.build(window)
}

/// On Linux a web view is released by hand (see `release_webview`).
#[cfg(target_os = "linux")]
pub(crate) type OwnedWebView = std::mem::ManuallyDrop<WebView>;
#[cfg(not(target_os = "linux"))]
pub(crate) type OwnedWebView = WebView;

pub(crate) fn own_webview(webview: WebView) -> OwnedWebView {
    #[cfg(target_os = "linux")]
    return std::mem::ManuallyDrop::new(webview);
    #[cfg(not(target_os = "linux"))]
    webview
}

/// Destroys a Linux web view so its WebKitWebProcess exits. wry's IPC
/// handler is connected to the view's UserContentManager and captures the
/// view, a reference cycle that otherwise keeps both alive after the widget
/// is destroyed. The view is destroyed first, while its content manager is
/// still intact, then the manager is disposed, which drops that handler and
/// lets the view finalize. The shared network process stays for reuse.
///
/// # Safety
/// `webview` must not be used afterwards.
#[cfg(target_os = "linux")]
pub(crate) unsafe fn release_webview(webview: &mut OwnedWebView) {
    use gtk::glib::prelude::*;
    use wry::WebViewExtUnix;
    let manager = webview
        .webview()
        .property::<Option<gtk::glib::Object>>("user-content-manager");
    // SAFETY: the caller never uses the web view again.
    unsafe { std::mem::ManuallyDrop::drop(webview) };
    if let Some(manager) = manager {
        // SAFETY: the view that used this manager is destroyed; our reference
        // keeps the object valid until it is finalized after disposal.
        unsafe { manager.run_dispose() };
    }
}

/// Shows a window and gives it keyboard focus. On Linux, Tao queues the
/// visibility change, so an immediate `set_focus` would see the still-hidden
/// GTK widget and do nothing; focus is requested once GTK has mapped it.
pub(crate) fn show_focused(window: &TaoWindow) {
    window.set_visible(true);
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::*;
        use tao::platform::unix::WindowExtUnix;
        let gtk_window = window.gtk_window().clone();
        gtk::glib::idle_add_local_once(move || {
            if gtk_window.is_visible() {
                gtk_window.present();
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    window.set_focus();
}
