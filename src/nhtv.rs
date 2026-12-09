//! Cliente de la API de audio Rust de NHTV.
//!
//! Flujo:
//!   1. POST /api/rust-audio/session                        (email + contraseña)
//!   2. GET  /api/rust-audio/transmissions                  (Bearer access_token)
//!   3. POST /api/rust-audio/transmissions/{id}/start       (Bearer access_token)
//!   4. WebSocket al `websocket_url` con `Authorization: Bearer ingest_token`
//!   5. Tramas binarias PCM S16LE, 16 kHz, mono, `frame_bytes` cada una.
//!
//! La contraseña y los tokens no se guardan en disco ni se escriben en el log.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const API_BASE: &str = "https://www.nhtv.live";

#[derive(Clone)]
pub struct Session {
    pub access_token: String,
    pub email: String,
    pub expires_at: Instant,
}

impl Session {
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }

    pub fn remaining(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Transmission {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub rust_audio_enabled: bool,
}

#[derive(Deserialize)]
struct TransmissionList {
    #[serde(default)]
    transmissions: Vec<Transmission>,
}

#[derive(Deserialize)]
struct LoginResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

/// Respuesta de `/start`. Contiene el token de ingesta: no se imprime.
#[derive(Clone)]
pub struct StartResponse {
    pub websocket_url: String,
    pub ingest_token: String,
    pub frame_bytes: usize,
    pub frame_samples: usize,
    pub frame_duration_ms: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub format: String,
}

fn frame_bytes_default() -> usize {
    4_096
}
fn frame_samples_default() -> usize {
    2_048
}
fn frame_duration_default() -> u32 {
    128
}
fn sample_rate_default() -> u32 {
    16_000
}
fn channels_default() -> u16 {
    1
}

#[derive(Deserialize)]
struct StartWire {
    websocket_url: String,
    ingest_token: String,
    #[serde(default = "frame_bytes_default")]
    frame_bytes: usize,
    #[serde(default = "frame_samples_default")]
    frame_samples: usize,
    #[serde(default = "frame_duration_default")]
    frame_duration_ms: u32,
    #[serde(default = "sample_rate_default")]
    sample_rate: u32,
    #[serde(default = "channels_default")]
    channels: u16,
    #[serde(default = "format_default")]
    format: String,
}

fn format_default() -> String {
    "pcm_s16le".to_string()
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("No se pudo crear el cliente HTTP")
}

fn response_json<T: serde::de::DeserializeOwned>(
    response: reqwest::blocking::Response,
) -> Result<T> {
    let status = response.status();
    let body = response
        .text()
        .context("No se pudo leer la respuesta HTTP")?;
    if !status.is_success() {
        bail!("HTTP {}: {}", status.as_u16(), error_message(&body));
    }
    serde_json::from_str(&body)
        .with_context(|| format!("Respuesta JSON inesperada: {}", truncate(&body, 240)))
}

fn error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        for key in ["error", "message", "detail"] {
            if let Some(text) = value.get(key).and_then(|value| value.as_str()) {
                return text.to_string();
            }
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "sin detalle".to_string()
    } else {
        truncate(trimmed, 240)
    }
}

/// La API actual puede devolver `wss://host` + `wss://host/ruta` (esquema
/// duplicado). Nos quedamos con la última aparición para que el handshake
/// funcione; con una URL normal no cambia nada.
fn normalize_websocket_url(raw: &str) -> String {
    let raw = raw.trim();
    for scheme in ["wss://", "ws://"] {
        if raw.matches(scheme).count() > 1
            && let Some(position) = raw.rfind(scheme)
        {
            return raw[position..].to_string();
        }
    }
    raw.to_string()
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut result: String = text.chars().take(max_chars).collect();
        result.push('…');
        result
    }
}

pub fn login(email: &str, password: &str) -> Result<Session> {
    #[derive(Serialize)]
    struct Body<'a> {
        email: &'a str,
        password: &'a str,
    }

    let response = client()?
        .post(format!("{API_BASE}/api/rust-audio/session"))
        .json(&Body { email, password })
        .send()
        .context("No se pudo conectar con el servidor de sesión")?;

    let login: LoginResponse = response_json(response)?;
    if login.access_token.is_empty() {
        bail!("El servidor no devolvió un access_token");
    }

    // 8 horas por defecto; dejamos 30 s de margen antes de renovar.
    let ttl = if login.expires_in == 0 {
        8 * 3600
    } else {
        login.expires_in
    };
    let expires_at = Instant::now() + Duration::from_secs(ttl.saturating_sub(30));

    Ok(Session {
        access_token: login.access_token,
        email: email.to_string(),
        expires_at,
    })
}

pub fn list_transmissions(session: &Session) -> Result<Vec<Transmission>> {
    let response = client()?
        .get(format!("{API_BASE}/api/rust-audio/transmissions"))
        .bearer_auth(&session.access_token)
        .send()
        .context("No se pudo consultar las transmisiones")?;

    let list: TransmissionList = response_json(response)?;
    Ok(list.transmissions)
}

pub fn start_transmission(session: &Session, transmission_id: i64) -> Result<StartResponse> {
    let response = client()?
        .post(format!(
            "{API_BASE}/api/rust-audio/transmissions/{transmission_id}/start"
        ))
        .bearer_auth(&session.access_token)
        .send()
        .context("No se pudo iniciar la entrada de audio")?;

    let wire: StartWire = response_json(response)?;
    if wire.websocket_url.trim().is_empty() {
        bail!("La API no devolvió websocket_url");
    }
    if wire.ingest_token.trim().is_empty() {
        bail!("La API no devolvió ingest_token");
    }

    Ok(StartResponse {
        websocket_url: normalize_websocket_url(&wire.websocket_url),
        ingest_token: wire.ingest_token,
        frame_bytes: wire.frame_bytes,
        frame_samples: wire.frame_samples,
        frame_duration_ms: wire.frame_duration_ms,
        sample_rate: wire.sample_rate,
        channels: wire.channels,
        format: wire.format,
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_websocket_url;

    #[test]
    fn normalizes_duplicated_scheme() {
        assert_eq!(
            normalize_websocket_url(
                "wss://www.nhtv.livewss://www.nhtv.live/vivo/abc/audio?role=broadcast"
            ),
            "wss://www.nhtv.live/vivo/abc/audio?role=broadcast"
        );
    }

    #[test]
    fn keeps_a_normal_url() {
        assert_eq!(
            normalize_websocket_url("wss://www.nhtv.live/vivo/abc/audio?role=broadcast"),
            "wss://www.nhtv.live/vivo/abc/audio?role=broadcast"
        );
    }
}
