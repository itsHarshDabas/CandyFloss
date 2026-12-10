//! The lite engine: fetches a page, parses it with Blitz (html5ever + Stylo +
//! Taffy + Parley) and lays it out on a grid of terminal cells.
//!
//! Every page is laid out with one monospace font at a size where one glyph is
//! exactly one cell wide (CELL_W px) and one line is one cell tall (CELL_H px).
//! CSS widths in px then map straight onto columns, so real layouts (columns,
//! flexbox, grid, tables) survive the trip to the terminal.

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use blitz_dom::{DocumentConfig, FontContext, UserAgentStylesheet};
use blitz_html::HtmlDocument;
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{Body, Method, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use parley::fontique::{Blob, Collection, CollectionOptions, SourceCache};
use url::Url;

/// Width of one terminal cell in CSS px.
pub const CELL_W: f32 = 8.0;
/// Height of one terminal cell in CSS px.
pub const CELL_H: f32 = 16.0;

static MONO: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono.ttf");
static MONO_BOLD: &[u8] = include_bytes!("../assets/fonts/DejaVuSansMono-Bold.ttf");

/// Forces every glyph onto the cell grid. DejaVu Sans Mono advances 0.60205 em,
/// so 13.2878px gives an 8px advance; line-height 16px gives one row per line.
const TERMINAL_CSS: &str = r#"
* , *::before, *::after {
  font-family: "DejaVu Sans Mono" !important;
  font-size: 13.2878px !important;
  line-height: 16px !important;
  letter-spacing: 0 !important;
  word-spacing: 0 !important;
  font-style: normal !important;
}
h1, h2, h3, h4, h5, h6, th, b, strong { font-weight: bold; }
"#;

pub const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (X11; Linux x86_64) CandyFloss/",
    env!("CARGO_PKG_VERSION"),
    " (terminal; like Gecko) w3m/0.5.3"
);

/// A navigation that Blitz asked for (link click or form submit).
pub type NavRequest = NavigationOptions;

struct NavSink(Mutex<mpsc::Sender<NavRequest>>);
impl NavigationProvider for NavSink {
    fn navigate_to(&self, options: NavigationOptions) {
        let _ = self.0.lock().unwrap().send(options);
    }
}

/// Adds our User-Agent to every sub-resource request (some CDNs refuse requests without one).
struct UaProvider(Arc<blitz_net::Provider>);
impl blitz_traits::net::NetProvider for UaProvider {
    fn fetch(&self, doc_id: usize, mut request: Request, handler: Box<dyn blitz_traits::net::NetHandler>) {
        request.headers.insert("user-agent", USER_AGENT.parse().unwrap());
        self.0.fetch(doc_id, request, handler)
    }
}

/// Shared across tabs: one HTTP client (cookies, HTTP/2, rustls) and one font set.
pub struct Engine {
    pub net: Arc<blitz_net::Provider>,
    fonts: FontContext,
    nav_tx: mpsc::Sender<NavRequest>,
    pub nav_rx: mpsc::Receiver<NavRequest>,
}

pub struct Page {
    pub doc: HtmlDocument,
    pub url: Url,
    pub title: String,
}

impl Engine {
    pub fn new() -> Self {
        let mut fonts = FontContext {
            source_cache: SourceCache::new_shared(),
            collection: Collection::new(CollectionOptions { shared: false, system_fonts: false }),
        };
        fonts.collection.register_fonts(Blob::new(Arc::new(MONO)), None);
        fonts.collection.register_fonts(Blob::new(Arc::new(MONO_BOLD)), None);
        let (nav_tx, nav_rx) = mpsc::channel();
        Engine { net: Arc::new(blitz_net::Provider::new(None)), fonts, nav_tx, nav_rx }
    }

    /// Fetch a document. Runs on the tokio runtime the caller has entered.
    pub fn fetch(&self, rt: &tokio::runtime::Runtime, req: Request) -> Result<(Url, String), String> {
        let net = self.net.clone();
        let (url, bytes) = rt
            .block_on(async move { net.fetch_async(req).await })
            .map_err(|e| e.to_string())?;
        let url = Url::parse(&url).map_err(|e| e.to_string())?;
        Ok((url, String::from_utf8_lossy(&bytes).into_owned()))
    }

    pub fn get_request(url: Url) -> Request {
        let mut req = Request::get(url);
        req.headers.insert("user-agent", USER_AGENT.parse().unwrap());
        req.headers.insert("accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5".parse().unwrap());
        req
    }

    pub fn nav_request(nav: NavRequest) -> Request {
        let mut req = Request::get(nav.url);
        req.method = nav.method;
        req.content_type = nav.content_type;
        req.body = nav.document_resource;
        req.headers.insert("user-agent", USER_AGENT.parse().unwrap());
        if req.method == Method::GET {
            req.body = Body::Empty;
        }
        req
    }

    /// Parse and lay out a page for a terminal of `cols` x `rows` cells.
    pub fn build(&self, html: &str, url: Url, cols: u16, rows: u16) -> Page {
        let config = DocumentConfig {
            viewport: Some(viewport(cols, rows)),
            base_url: Some(url.to_string()),
            ua_stylesheets: vec![
                UserAgentStylesheet::default_sheet(),
                UserAgentStylesheet::parse(TERMINAL_CSS),
            ],
            net_provider: Some(Arc::new(UaProvider(self.net.clone()))),
            navigation_provider: Some(Arc::new(NavSink(Mutex::new(self.nav_tx.clone())))),
            font_ctx: Some(clone_fonts(&self.fonts)),
            ..Default::default()
        };
        let mut doc = HtmlDocument::from_html(html, config);
        // Wait (briefly) for stylesheets, which change layout; images arrive later.
        let start = Instant::now();
        loop {
            doc.handle_messages();
            if !doc.has_pending_critical_resources() || start.elapsed() > Duration::from_secs(8) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        resolve(&mut doc);
        let title = doc
            .find_title_node()
            .map(|n| n.text_content().trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| url.host_str().unwrap_or("").to_string());
        Page { doc, url, title }
    }
}

fn clone_fonts(f: &FontContext) -> FontContext {
    FontContext { source_cache: f.source_cache.clone(), collection: f.collection.clone() }
}

pub fn viewport(cols: u16, rows: u16) -> Viewport {
    Viewport::new(
        (cols as f32 * CELL_W) as u32,
        (rows as f32 * CELL_H) as u32,
        1.0,
        ColorScheme::Light,
    )
}

impl Page {
    /// Pick up images and other late resources. Returns true when layout changed.
    pub fn poll(&mut self) -> bool {
        self.doc.handle_messages();
        if self.doc.has_changes() {
            resolve(&mut self.doc);
            true
        } else {
            false
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.doc.set_viewport(viewport(cols, rows));
        resolve(&mut self.doc);
    }

    /// Total page height in rows.
    pub fn height_rows(&self) -> i32 {
        let root = self.doc.root_element();
        let h = root.final_layout().size.height.max(root.scrollable_overflow().height() as f32);
        (h / CELL_H).ceil() as i32
    }
}

/// Resolve style and layout at the current frame time.
pub fn resolve(doc: &mut blitz_dom::BaseDocument) {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(start.elapsed()));
}
