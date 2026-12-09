//! Sonda de solo lectura para un endpoint WebSocket.
//!
//! Uso:
//!   cargo run --example ws_probe -- 'wss://...' [segundos]
//!
//! Conecta, imprime la respuesta HTTP del handshake y los mensajes que envíe
//! el servidor. No envía audio.

use std::error::Error;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use tungstenite::Message;
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;

fn main() -> Result<(), Box<dyn Error>> {
    let url = std::env::args()
        .nth(1)
        .ok_or("falta la URL del WebSocket")?;
    let seconds = std::env::args()
        .nth(2)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(8);
    let mode = std::env::args().nth(3).unwrap_or_default();

    let request = url.as_str().into_client_request()?;
    let uri = request.uri().clone();
    let host = uri
        .host()
        .ok_or("la URL no tiene host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let addrs = (host.as_str(), port).to_socket_addrs()?;

    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            Ok(socket) => {
                stream = Some(socket);
                break;
            }
            Err(err) => eprintln!("  {addr}: {err}"),
        }
    }
    let stream = stream.ok_or("no se pudo conectar")?;

    let (mut socket, response) =
        match tungstenite::client_tls_with_config(request, stream, None, None) {
            Ok(result) => result,
            Err(err) => {
                println!("Handshake falló: {err}");
                return Ok(());
            }
        };

    println!("Handshake OK: HTTP {}", response.status());
    for (name, value) in response.headers() {
        println!("  {name}: {}", value.to_str().unwrap_or("<valor no UTF-8>"));
    }

    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        }
        MaybeTlsStream::NativeTls(stream) => {
            let _ = stream
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(500)));
        }
        _ => {}
    }

    let started = Instant::now();
    if mode == "hello" {
        let hello = r#"{"type":"hello","v":1,"client":"nhtv-audio-redirect","codec":"pcm_s16le","sample_rate":48000,"channels":2}"#;
        match socket.send(Message::text(hello)) {
            Ok(()) => println!("[{:?}] Enviado hello de texto.", started.elapsed()),
            Err(err) => {
                println!("[{:?}] No se pudo enviar hello: {err}", started.elapsed());
                return Ok(());
            }
        }
    }

    println!("Escuchando {} s sin enviar audio…", seconds);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        match socket.read() {
            Ok(Message::Text(text)) => {
                println!("[{:?}] TEXT: {}", started.elapsed(), text.as_str())
            }
            Ok(Message::Binary(data)) => {
                println!("[{:?}] BINARY: {} bytes", started.elapsed(), data.len())
            }
            Ok(Message::Ping(data)) => {
                println!("[{:?}] PING: {} bytes", started.elapsed(), data.len())
            }
            Ok(Message::Pong(data)) => {
                println!("[{:?}] PONG: {} bytes", started.elapsed(), data.len())
            }
            Ok(Message::Close(frame)) => {
                println!("[{:?}] CLOSE: {frame:?}", started.elapsed());
                break;
            }
            Ok(Message::Frame(_)) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(tungstenite::Error::ConnectionClosed) => {
                println!("[{:?}] El servidor cerró la conexión.", started.elapsed());
                break;
            }
            Err(err) => {
                println!("[{:?}] ERROR: {err}", started.elapsed());
                break;
            }
        }
    }

    let _ = socket.close(None);
    Ok(())
}
