//! Envío de audio a NHTV por WebSocket.
//!
//! El endpoint y el `ingest_token` se obtienen de la API de NHTV
//! (`POST /api/rust-audio/transmissions/{id}/start`). El token viaja en la
//! cabecera `Authorization: Bearer ...`, nunca en la URL.
//!
//! Solo se envían tramas binarias PCM S16LE, 16 kHz, mono, de exactamente
//! `frame_bytes` (normalmente 4096 bytes = 2048 muestras = 128 ms). No se envía
//! ningún JSON ni cabecera WAV por el WebSocket.
//!
//! Si el servidor cierra la conexión (entrada deshabilitada, transmisión
//! detenida o token vencido) no se reintenta con el mismo token: se marca la
//! sesión como terminada y la UI detiene la captura.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::audio::PcmFrame;

#[derive(Clone, Debug)]
pub struct NetStatus {
    pub connected: bool,
    /// La conexión terminó de forma no solicitada (servidor, token, red…).
    pub fatal: bool,
    pub detail: String,
    pub sent_bytes: u64,
    pub sent_frames: u64,
    /// Tramas tiradas del búfer de cadencia por ir con retraso.
    pub dropped_frames: u64,
    /// Huecos rellenados con silencio para no dejar al servidor sin datos.
    pub underruns: u64,
    /// Tramas esperando en el búfer de cadencia.
    pub queued_frames: u64,
}

impl Default for NetStatus {
    fn default() -> Self {
        Self {
            connected: false,
            fatal: false,
            detail: "Sin conexión".to_string(),
            sent_bytes: 0,
            sent_frames: 0,
            dropped_frames: 0,
            underruns: 0,
            queued_frames: 0,
        }
    }
}

pub fn snapshot(status: &Arc<Mutex<NetStatus>>) -> NetStatus {
    status.lock().map(|guard| guard.clone()).unwrap_or_default()
}

fn set(status: &Arc<Mutex<NetStatus>>, f: impl FnOnce(&mut NetStatus)) {
    if let Ok(mut guard) = status.lock() {
        f(&mut guard);
    }
}

fn event(events: &Sender<String>, message: impl Into<String>) {
    let _ = events.send(message.into());
}

fn fail(status: &Arc<Mutex<NetStatus>>, events: &Sender<String>, message: String) {
    event(events, message.clone());
    set(status, |s| {
        s.connected = false;
        s.fatal = true;
        s.detail = message;
    });
}

#[allow(clippy::too_many_arguments)]
pub fn spawn(
    endpoint: String,
    ingest_token: String,
    frame_bytes: usize,
    frame_duration: Duration,
    frames: Receiver<PcmFrame>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<NetStatus>>,
    events: Sender<String>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("nhtv-transport".into())
        .spawn(move || {
            run(
                endpoint,
                ingest_token,
                frame_bytes,
                frame_duration,
                frames,
                stop,
                status,
                events,
            )
        })
        .expect("no se pudo crear el hilo de transporte")
}

#[allow(clippy::too_many_arguments)]
fn run(
    endpoint: String,
    ingest_token: String,
    frame_bytes: usize,
    frame_duration: Duration,
    frames: Receiver<PcmFrame>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<NetStatus>>,
    events: Sender<String>,
) {
    set(&status, |s| {
        s.connected = false;
        s.fatal = false;
        s.detail = "Conectando…".to_string();
    });

    let request = match endpoint.as_str().into_client_request() {
        Ok(mut request) => {
            match HeaderValue::from_str(&format!("Bearer {}", ingest_token.trim())) {
                Ok(value) => {
                    request.headers_mut().insert(AUTHORIZATION, value);
                    request
                }
                Err(err) => {
                    fail(
                        &status,
                        &events,
                        format!("Token de ingesta inválido: {err}"),
                    );
                    return;
                }
            }
        }
        Err(err) => {
            fail(
                &status,
                &events,
                format!("URL de WebSocket inválida: {err}"),
            );
            return;
        }
    };

    match connect_with_timeout(request, Duration::from_secs(10)) {
        Ok(mut socket) => {
            set_timeouts(&mut socket);
            set(&status, |s| {
                s.connected = true;
                s.detail = "Conectado".to_string();
            });
            event(&events, "Conectado a NHTV; enviando audio.");

            match pump(
                &mut socket,
                &frames,
                frame_bytes,
                frame_duration,
                &stop,
                &status,
                &events,
            ) {
                Ok(()) => {
                    if !stop.load(Ordering::Relaxed) {
                        set(&status, |s| {
                            s.connected = false;
                            s.fatal = true;
                            if !s.detail.starts_with("Cerrado") {
                                s.detail = "La conexión se cerró".to_string();
                            }
                        });
                    }
                }
                Err(err) => {
                    fail(&status, &events, format!("Conexión perdida: {err}"));
                }
            }
            let _ = socket.close(None);
        }
        Err(err) => {
            fail(&status, &events, format!("No se pudo conectar: {err}"));
        }
    }

    set(&status, |s| {
        s.connected = false;
        if !s.fatal {
            s.detail = "Detenido".to_string();
        }
    });
}

fn connect_with_timeout(
    request: tungstenite::http::Request<()>,
    timeout: Duration,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>> {
    let uri = request.uri().clone();
    let host = uri
        .host()
        .context("La URL de destino no tiene host")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let default_port = if uri.scheme_str() == Some("wss") {
        443
    } else {
        80
    };
    let port = uri.port_u16().unwrap_or(default_port);

    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("No se pudo resolver {host}:{port}"))?;

    let mut connected = None;
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(err) => last_error = Some(err),
        }
    }

    let stream = connected.ok_or_else(|| {
        anyhow!(
            "No se pudo conectar a {host}:{port}: {}",
            last_error
                .map(|err| err.to_string())
                .unwrap_or_else(|| "sin direcciones disponibles".to_string())
        )
    })?;
    let _ = stream.set_nodelay(true);

    let (socket, _response) = tungstenite::client_tls_with_config(request, stream, None, None)
        .map_err(|err| anyhow!("Handshake WebSocket falló: {err}"))?;
    Ok(socket)
}

fn set_timeouts(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    let write = Some(Duration::from_secs(10));
    let read = Some(Duration::from_millis(2));
    match ws.get_mut() {
        MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_write_timeout(write);
            let _ = stream.set_read_timeout(read);
        }
        MaybeTlsStream::NativeTls(stream) => {
            let tcp = stream.get_ref();
            let _ = tcp.set_write_timeout(write);
            let _ = tcp.set_read_timeout(read);
        }
        _ => {}
    }
}

/// Mantiene 3 tramas de colchón antes de empezar a emitir (60 ms con el
/// formato actual de 20 ms; 384 ms si el servidor volviera a 128 ms).
const PREBUFFER_FRAMES: usize = 3;
/// Como máximo guardamos ~1 s; si la red se atasca, tiramos lo más antiguo.
const MAX_QUEUE_MS: u128 = 1_000;

fn pump(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    frames: &Receiver<PcmFrame>,
    frame_bytes: usize,
    frame_duration: Duration,
    stop: &AtomicBool,
    status: &Arc<Mutex<NetStatus>>,
    events: &Sender<String>,
) -> Result<()> {
    let frame_duration = frame_duration.max(Duration::from_millis(20));
    let max_queue_frames = (MAX_QUEUE_MS / frame_duration.as_millis().max(1)) as usize;
    let max_queue_frames = max_queue_frames.clamp(8, 64);
    let mut queue: VecDeque<PcmFrame> = VecDeque::with_capacity(max_queue_frames + 1);
    let mut prebuffered = false;
    let mut next_send = Instant::now();
    let started = Instant::now();
    let silence = vec![0u8; frame_bytes];
    let mut last_ping = Instant::now();
    let mut last_read = Instant::now() - Duration::from_secs(10);
    let mut warned_drop = false;
    let mut warned_underrun = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }

        // Pasamos lo que haya en el canal a nuestro búfer interno para que el
        // conversor no se bloquee y podamos emitir a cadencia fija.
        while let Ok(frame) = frames.try_recv() {
            if frame.data.is_empty() {
                continue;
            }
            if queue.len() >= max_queue_frames {
                queue.pop_front();
                set(status, |s| {
                    s.dropped_frames = s.dropped_frames.saturating_add(1)
                });
                if !warned_drop {
                    warned_drop = true;
                    event(
                        events,
                        "Búfer lleno: se descartan tramas antiguas para no acumular retraso.",
                    );
                }
            }
            queue.push_back(frame);
        }
        set(status, |s| s.queued_frames = queue.len() as u64);

        let now = Instant::now();
        if !prebuffered
            && (queue.len() >= PREBUFFER_FRAMES
                || (started.elapsed() >= Duration::from_secs(2) && !queue.is_empty()))
        {
            prebuffered = true;
            next_send = now;
        }

        if prebuffered && now >= next_send {
            let frame = match queue.pop_front() {
                Some(frame) => frame,
                None => {
                    set(status, |s| s.underruns = s.underruns.saturating_add(1));
                    if !warned_underrun {
                        warned_underrun = true;
                        event(
                            events,
                            "Hueco en el audio: se envía silencio para mantener el flujo.",
                        );
                    }
                    PcmFrame {
                        data: silence.clone(),
                    }
                }
            };
            let len = frame.data.len();
            ws.send(Message::binary(frame.data))
                .context("error de WebSocket al enviar audio")?;
            set(status, |s| {
                s.sent_bytes = s.sent_bytes.saturating_add(len as u64);
                s.sent_frames = s.sent_frames.saturating_add(1);
                s.queued_frames = queue.len() as u64;
            });
            next_send += frame_duration;
            let after = Instant::now();
            if after.duration_since(next_send) > Duration::from_secs(1) {
                next_send = after + frame_duration;
            }
        }

        // Con TLS, leer en cada trama frena el envío. Cada 5 s es suficiente
        // para atender cierres y mensajes de control.
        if last_read.elapsed() >= Duration::from_secs(5) {
            last_read = Instant::now();
            match ws.read() {
                Ok(Message::Close(frame)) => {
                    let reason = frame
                        .as_ref()
                        .map(|frame| format!("{:?}: {}", frame.code, frame.reason.as_str()))
                        .unwrap_or_else(|| "sin motivo".to_string());
                    set(status, |s| {
                        s.connected = false;
                        s.fatal = true;
                        s.detail = format!("Cerrado por NHTV: {reason}");
                    });
                    event(events, format!("NHTV cerró la conexión ({reason})."));
                    return Ok(());
                }
                Ok(Message::Text(text)) => {
                    event(events, format!("Mensaje de NHTV: {}", text.as_str()));
                }
                Ok(Message::Binary(data)) => {
                    event(events, format!("NHTV envió {} bytes binarios.", data.len()));
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(tungstenite::Error::ConnectionClosed)
                | Err(tungstenite::Error::AlreadyClosed) => {
                    return Ok(());
                }
                Err(err) => return Err(anyhow!(err)),
            }
        }

        if last_ping.elapsed() >= Duration::from_secs(15) {
            ws.send(Message::Ping(Vec::new().into()))
                .context("error de WebSocket al enviar ping")?;
            last_ping = Instant::now();
        }

        // Dormimos hasta el siguiente hueco de envío, con un máximo de 5 ms
        // para seguir vaciando el canal y detectar `stop`.
        let sleep_for = if prebuffered {
            next_send
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(5))
        } else {
            Duration::from_millis(5)
        };
        thread::sleep(sleep_for);
    }
}
