//! An approved Monitor connection. Only connect to the requested URL.
//! No ambient cookies, client credentials or automatic redirects.
use super::Exit;
use super::text;
use std::{
    fs::File,
    io::{ErrorKind, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use tungstenite::{
    Error, Message, WebSocket, client::IntoClientRequest, protocol::WebSocketConfig,
    stream::MaybeTlsStream,
};

pub(super) struct Watch(WebSocket<MaybeTlsStream<TcpStream>>);

pub(super) fn open(source: crate::shell::WebSocket, deadline: Instant) -> Result<Watch, String> {
    let mut request = source.url.into_client_request().map_err(text)?;
    let uri = request.uri();
    let port = match uri.scheme_str() {
        Some("ws") => 80,
        Some("wss") => 443,
        _ => return Err("Expected a ws:// or wss:// URL.".into()),
    };
    let host = uri
        .host()
        .ok_or("missing WebSocket host")?
        .trim_matches(['[', ']']);
    let until = deadline.min(Instant::now() + Duration::from_secs(10));
    let addresses = (host, uri.port_u16().unwrap_or(port))
        .to_socket_addrs()
        .map_err(text)?;
    let stream = addresses
        .filter_map(|address| {
            TcpStream::connect_timeout(&address, until.saturating_duration_since(Instant::now()))
                .ok()
        })
        .next()
        .ok_or("WebSocket connection failed.")?;
    if !source.protocols.is_empty() {
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            source.protocols.join(", ").parse().map_err(text)?,
        );
    }
    let timeout = Some(until.saturating_duration_since(Instant::now()));
    stream.set_read_timeout(timeout).map_err(text)?;
    stream.set_write_timeout(timeout).map_err(text)?;
    let control = stream.try_clone().map_err(text)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(1 << 20))
        .max_frame_size(Some(1 << 20));
    let (socket, _) =
        tungstenite::client_tls_with_config(request, stream, Some(config), None).map_err(text)?;
    control
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(text)?;
    Ok(Watch(socket))
}

impl Watch {
    pub(super) fn run(
        mut self,
        mut file: File,
        mut send: Box<dyn FnMut(String) + Send>,
        cancel: Receiver<()>,
        deadline: Instant,
    ) -> Exit {
        loop {
            let stopped = cancel.try_recv().is_ok();
            if stopped || Instant::now() >= deadline {
                let _ = self.0.close(None);
                return if stopped {
                    Exit::Stopped
                } else {
                    Exit::TimedOut
                };
            }
            let line = match self.0.read() {
                Ok(Message::Text(text)) => text.to_string(),
                Ok(Message::Binary(data)) => format!("[binary frame: {} bytes]", data.len()),
                Ok(Message::Close(_)) | Err(Error::ConnectionClosed) => {
                    return Exit::Ended(Some(0));
                }
                Ok(_) => continue,
                Err(Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(e) => {
                    let _ = writeln!(file, "{e}");
                    return Exit::Ended(Some(1));
                }
            };
            let _ = writeln!(file, "{line}");
            send(line);
        }
    }
}
