//! Receptor WebSocket de prueba para el protocolo de `redirect-audio-nhtv`.
//!
//! Uso:
//!   cargo run --example ws_sink -- 127.0.0.1:8080
//!
//! Imprime el mensaje de saludo y valida que los frames binarios traen PCM
//! s16le 48 kHz estéreo (calcula pico y número de muestras).

use std::net::TcpListener;
use std::time::Instant;

use tungstenite::{Message, accept};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let listener = TcpListener::bind(&addr)?;
    println!("Receptor WebSocket escuchando en ws://{addr}");

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("Error aceptando conexión: {err}");
                continue;
            }
        };
        let mut socket = match accept(stream) {
            Ok(socket) => socket,
            Err(err) => {
                eprintln!("Handshake fallido: {err}");
                continue;
            }
        };

        println!("Cliente conectado.");
        let started = Instant::now();
        let mut frames = 0u64;
        let mut bytes = 0u64;
        let mut samples = 0u64;
        let mut peak = 0i16;

        loop {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    println!("Saludo: {}", text.as_str());
                }
                Ok(Message::Binary(data)) => {
                    frames += 1;
                    bytes += data.len() as u64;
                    for pair in data.as_chunks::<2>().0 {
                        let sample = i16::from_le_bytes(*pair);
                        peak = peak.max(sample.abs());
                        samples += 1;
                    }
                    if frames.is_multiple_of(50) {
                        println!(
                            "  {frames} frames · {bytes} bytes · {samples} muestras · pico {peak}"
                        );
                    }
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(tungstenite::Error::ConnectionClosed) => break,
                Err(err) => {
                    eprintln!("Error de WebSocket: {err}");
                    break;
                }
            }
        }

        println!(
            "Cliente desconectado tras {:?}: {frames} frames, {bytes} bytes, {samples} muestras, pico {peak}",
            started.elapsed()
        );
    }

    Ok(())
}
