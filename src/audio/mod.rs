//! Captura de audio por aplicación.
//!
//! La interfaz pública es común; la implementación real vive en `linux.rs` o
//! `windows.rs` según la plataforma. La captura se entrega como PCM entrelazado
//! de 16 bits, 48 kHz, estéreo; `Pcm16kMonoFramer` lo convierte al formato de
//! NHTV (16 kHz, mono, tramas de `frame_bytes`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use anyhow::Result;
use crossbeam_channel::Sender;

pub const SAMPLE_RATE: u32 = 48_000;
#[allow(dead_code)] // usado por la captura de Linux
pub const CHANNELS: u16 = 2;
/// 20 ms a 48 kHz.
#[allow(dead_code)] // usado por la captura de Linux
pub const CHUNK_FRAMES: usize = 960;

/// Un programa que en este momento tiene (o tuvo) audio abierto en el sistema.
#[derive(Clone, Debug)]
pub struct AppAudio {
    pub name: String,
    pub pid: u32,
    pub detail: String,
    pub active: bool,
}

impl AppAudio {
    pub fn key(&self) -> String {
        self.name.to_lowercase()
    }
}

#[derive(Clone, Debug)]
pub struct AudioChunk {
    pub pcm: Vec<i16>,
}

pub type ChunkSender = Sender<AudioChunk>;

/// Trama ya convertida al formato de NHTV: PCM S16LE, 16 kHz, mono.
#[derive(Clone, Debug)]
pub struct PcmFrame {
    pub data: Vec<u8>,
}

/// Contadores del conversor para diagnosticar pérdidas en el pipeline.
#[derive(Default)]
pub struct PipelineStats {
    pub frames_emitted: AtomicU64,
    pub frames_dropped: AtomicU64,
}

pub type SharedPipelineStats = Arc<PipelineStats>;
/// Medidor de nivel compartido: f32 empaquetado con `to_bits`.
pub type LevelMeter = Arc<AtomicU32>;

pub trait CaptureSession: Send {
    fn stop(&mut self);
}

/// Publica en el medidor un nivel normalizado 0..=1 a partir del RMS del bloque.
pub fn store_level(meter: &LevelMeter, pcm: &[i16]) {
    if pcm.is_empty() {
        return;
    }
    let mean_sq: f64 = pcm
        .iter()
        .map(|&s| {
            let x = s as f64 / 32768.0;
            x * x
        })
        .sum::<f64>()
        / pcm.len() as f64;
    let rms = mean_sq.sqrt().max(1e-6);
    let db = 20.0 * rms.log10();
    // Escala visual de -60 dB a 0 dB.
    let normalized = ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32;
    store_level_value(meter, normalized);
}

pub fn store_level_value(meter: &LevelMeter, value: f32) {
    meter.store(value.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

pub fn silence_level(meter: &LevelMeter) {
    store_level_value(meter, 0.0);
}

pub fn load_level(meter: &LevelMeter) -> f32 {
    f32::from_bits(meter.load(Ordering::Relaxed))
}

mod convert;
pub use convert::{Pcm16kMonoFramer, spawn_converter};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{list_apps, start_capture};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{list_apps, start_capture};

/// Devuelve la lista de programas con audio, ordenados por actividad.
#[allow(dead_code)]
pub fn probe() -> Result<Vec<AppAudio>> {
    list_apps()
}
