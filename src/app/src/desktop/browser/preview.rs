//! Each preview has a private loopback origin, a random path and the lifetime
//! of its tabs. Only file-backed pages can request local assets.
use super::Incoming;
use gpui::SharedString;
use percent_encoding::percent_decode_str;
use runtime::workspace::Workspace;
use std::{
    collections::HashMap,
    fs::{File, Metadata},
    io::{self, Read},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tiny_http::{Header, Method, Request, Response, Server};
use url::Url;
use uuid::Uuid;

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_millis(400);

pub(super) fn check_entry(path: &Path) -> io::Result<()> {
    if path
        .file_name()
        .is_none_or(|name| name.to_string_lossy().starts_with('.'))
    {
        return Err(io::Error::other("Hidden files cannot be previewed."));
    }
    if File::open(path)?.metadata()?.len() > MAX_BYTES {
        return Err(io::Error::other("HTML previews are limited to 16 MiB."));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Document {
    File(PathBuf),
    Inline(SharedString),
}

#[derive(Clone)]
pub(super) struct Preview {
    pub document: Document,
    pub base: String,
    pub entry: String,
    _lifetime: Arc<()>,
}

impl Preview {
    pub fn start(document: Document, events: async_channel::Sender<Incoming>) -> io::Result<Self> {
        let (name, root) = match &document {
            Document::File(path) => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| io::Error::other("Invalid HTML filename"))?;
                (name, Some(Workspace::new(path.parent().unwrap())?))
            }
            Document::Inline(_) => ("index.html", None),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let host = listener.local_addr()?.to_string();
        let prefix = format!("/{}/", Uuid::new_v4().simple());
        let base = format!("http://{host}{prefix}");
        let mut entry = Url::parse(&base).expect("loopback origin");
        entry.path_segments_mut().unwrap().pop_if_empty().push(name);
        let mut site = Site {
            root,
            document: document.clone(),
            watched: HashMap::new(),
        };
        let server = Server::from_listener(listener, None).map_err(io::Error::other)?;
        let lifetime = Arc::new(());
        let alive = Arc::downgrade(&lifetime);
        let origin = base.clone();
        std::thread::Builder::new()
            .name("syzygy-preview".into())
            .spawn(move || {
                let mut next = Instant::now() + INTERVAL;
                while alive.strong_count() > 0 {
                    match server.recv_timeout(next.saturating_duration_since(Instant::now())) {
                        Ok(Some(req)) => site.serve(req, &host, &prefix),
                        Ok(None) => (),
                        Err(_) => break,
                    }
                    if Instant::now() >= next {
                        if site.changed()
                            && events
                                .send_blocking(Incoming::Refresh(origin.clone()))
                                .is_err()
                        {
                            break;
                        }
                        next = Instant::now() + INTERVAL;
                    }
                }
            })?;
        Ok(Self {
            document,
            base,
            entry: entry.into(),
            _lifetime: lifetime,
        })
    }

    pub fn current<'a>(&self, url: &'a str) -> Option<(&'a str, bool)> {
        let path = url.strip_prefix(&self.base)?;
        Some(match path.strip_prefix("_source/") {
            Some(source) => (source, true),
            None => (path, false),
        })
    }

    pub fn toggle(&self, url: &str) -> Option<String> {
        let (path, source) = self.current(url)?;
        Some(format!(
            "{}{}{path}",
            self.base,
            if source { "" } else { "_source/" }
        ))
    }
}

struct Site {
    root: Option<Workspace>,
    document: Document,
    watched: HashMap<PathBuf, Option<(SystemTime, u64)>>,
}

fn stamp(meta: Metadata) -> Option<(SystemTime, u64)> {
    Some((meta.modified().ok()?, meta.len()))
}

impl Site {
    // Poll only resources actually used by this page, never the workspace.
    fn changed(&mut self) -> bool {
        let mut changed = false;
        for (path, previous) in &mut self.watched {
            let now = path.metadata().ok().and_then(stamp);
            changed |= *previous != now;
            *previous = now;
        }
        changed
    }

    fn serve(&mut self, req: Request, host: &str, prefix: &str) {
        let valid = matches!(req.method(), Method::Get | Method::Head)
            && req
                .headers()
                .iter()
                .any(|h| h.field.equiv("Host") && h.value.as_str() == host);
        let resource = req
            .url()
            .split('?')
            .next()
            .and_then(|path| path.strip_prefix(prefix));
        let (status, mime, bytes) = match resource
            .filter(|_| valid)
            .and_then(|path| self.read(path).ok())
        {
            Some((mime, data)) => (200, mime, data),
            None => (404, "text/plain", b"Preview resource unavailable.".to_vec()),
        };
        let mut response = Response::from_data(bytes).with_status_code(status);
        for (key, value) in [
            ("Content-Type", mime),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("Cross-Origin-Resource-Policy", "same-origin"),
            (
                "Content-Security-Policy",
                "sandbox allow-scripts allow-same-origin; default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; media-src 'self' blob:; connect-src 'self'; worker-src 'none'; frame-ancestors 'none'; base-uri 'self'; form-action 'none'",
            ),
        ] {
            response.add_header(Header::from_bytes(key, value).expect("static HTTP header"));
        }
        let _ = req.respond(response);
    }

    fn read(&mut self, path: &str) -> io::Result<(&'static str, Vec<u8>)> {
        let source = path.strip_prefix("_source/");
        let raw = source.unwrap_or(path);
        let name = decode(raw)?;
        let unavailable = || io::Error::other("Invalid preview path");
        if name.split('/').any(|part| {
            part.is_empty() || part.starts_with('.') || part.contains([':', '\\', '\0'])
        }) {
            return Err(unavailable());
        }
        let mime = media_type(Path::new(name.as_ref())).ok_or_else(unavailable)?;
        let mime = if source.is_some() {
            "text/plain; charset=utf-8"
        } else {
            mime
        };
        if let Document::Inline(html) = &self.document {
            return (name == "index.html")
                .then(|| (mime, html.as_bytes().to_vec()))
                .ok_or_else(unavailable);
        }
        let root = self.root.as_ref().ok_or_else(unavailable)?;
        let file = root.resolve(&name)?;
        if self.watched.len() < 256 || self.watched.contains_key(&file) {
            self.watched
                .insert(file.clone(), file.metadata().ok().and_then(stamp));
        }
        let mut bytes = Vec::new();
        let input = File::open(file)?;
        let meta = input.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(unavailable());
        }
        input.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES as usize {
            return Err(unavailable());
        }
        Ok((mime, bytes))
    }
}

pub(super) fn decode(text: &str) -> io::Result<std::borrow::Cow<'_, str>> {
    percent_decode_str(text)
        .decode_utf8()
        .map_err(|_| io::Error::other("Invalid link encoding"))
}

pub(super) fn is_html(path: &Path) -> bool {
    media_type(path) == Some(HTML)
}

const HTML: &str = "text/html; charset=utf-8";

fn media_type(path: &Path) -> Option<&'static str> {
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "html" | "htm" => HTML,
            "css" => "text/css",
            "js" | "mjs" => "text/javascript",
            "json" => "application/json",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "avif" => "image/avif",
            "ico" => "image/x-icon",
            "woff" => "font/woff",
            "woff2" => "font/woff2",
            "ttf" => "font/ttf",
            "otf" => "font/otf",
            "mp4" => "video/mp4",
            "webm" => "video/webm",
            "mp3" => "audio/mpeg",
            _ => return None,
        },
    )
}
