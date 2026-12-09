//! Conversión de la captura interna (48 kHz, estéreo, S16) al formato que
//! exige NHTV: PCM S16LE, 16 kHz, mono, en tramas de `frame_bytes`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, bail};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};

use super::{AudioChunk, PcmFrame, SharedPipelineStats};

pub struct Pcm16kMonoFramer {
    frame_bytes: usize,
    buffer: Vec<u8>,
    sum: i32,
    count: u8,
}

impl Pcm16kMonoFramer {
    pub fn new(frame_bytes: usize) -> Result<Self> {
        if frame_bytes == 0 {
            bail!("frame_bytes no puede ser 0");
        }
        if !frame_bytes.is_multiple_of(2) {
            bail!("frame_bytes debe ser múltiplo de 2 (muestras S16LE)");
        }
        if frame_bytes > 8 * 1024 {
            bail!("frame_bytes supera el máximo de 8 KiB por trama");
        }
        Ok(Self {
            frame_bytes,
            buffer: Vec::with_capacity(frame_bytes * 2),
            sum: 0,
            count: 0,
        })
    }

    #[cfg(test)]
    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }

    /// Recibe un bloque de 48 kHz estéreo entrelazado y devuelve las tramas
    /// completas de 16 kHz mono listas para enviar. Los restos se guardan para
    /// el siguiente bloque.
    pub fn push(&mut self, pcm_48k_stereo: &[i16]) -> Vec<PcmFrame> {
        let mut frames = Vec::new();

        for pair in pcm_48k_stereo.as_chunks::<2>().0 {
            // Mezcla a mono.
            let mono = (pair[0] as i32 + pair[1] as i32) / 2;

            // 48 kHz -> 16 kHz: promedio de 3 muestras (filtro de caja).
            self.sum += mono;
            self.count += 1;
            if self.count == 3 {
                let sample = (self.sum / 3) as i16;
                self.buffer.extend_from_slice(&sample.to_le_bytes());
                self.sum = 0;
                self.count = 0;

                while self.buffer.len() >= self.frame_bytes {
                    let rest = self.buffer.split_off(self.frame_bytes);
                    let data = std::mem::replace(&mut self.buffer, rest);
                    frames.push(PcmFrame { data });
                }
            }
        }

        frames
    }
}

/// Hilo que consume la captura 48 kHz estéreo y emite tramas 16 kHz mono.
pub fn spawn_converter(
    chunks: Receiver<AudioChunk>,
    frames: Sender<PcmFrame>,
    stop: Arc<AtomicBool>,
    frame_bytes: usize,
    stats: SharedPipelineStats,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("nhtv-convert".into())
        .spawn(move || {
            let Ok(mut framer) = Pcm16kMonoFramer::new(frame_bytes) else {
                return;
            };

            while !stop.load(Ordering::Relaxed) {
                match chunks.recv_timeout(Duration::from_millis(100)) {
                    Ok(chunk) => {
                        for frame in framer.push(&chunk.pcm) {
                            stats.frames_emitted.fetch_add(1, Ordering::Relaxed);
                            // Si la red va lenta, descartamos antes que acumular.
                            if frames.try_send(frame).is_err() {
                                stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_frame_sizes() {
        assert!(Pcm16kMonoFramer::new(0).is_err());
        assert!(Pcm16kMonoFramer::new(4095).is_err());
        assert!(Pcm16kMonoFramer::new(8194).is_err());
        assert!(Pcm16kMonoFramer::new(4096).is_ok());
        assert!(Pcm16kMonoFramer::new(8192).is_ok());
    }

    #[test]
    fn resamples_and_frames_20ms_blocks() {
        let mut framer = Pcm16kMonoFramer::new(640).unwrap();
        let mut frames = Vec::new();

        // 50 bloques de 20 ms: 1 segundo a 48 kHz estéreo.
        for _ in 0..50 {
            let block = vec![1000i16; 960 * 2];
            frames.extend(framer.push(&block));
        }

        // A 16 kHz mono son 16.000 muestras = 32.000 bytes; 50 tramas de 640.
        assert_eq!(frames.len(), 50);
        assert!(frames.iter().all(|frame| frame.data.len() == 640));
        assert_eq!(framer.pending_bytes(), 0);

        // 1000 -> 0x03E8 en little-endian.
        assert_eq!(&frames[0].data[0..2], &[0xE8, 0x03]);
    }

    #[test]
    fn downmixes_stereo_to_mono() {
        let mut framer = Pcm16kMonoFramer::new(640).unwrap();
        let mut block = Vec::new();
        for _ in 0..960 {
            block.push(1000i16);
            block.push(3000i16);
        }
        let frames = framer.push(&block);
        assert_eq!(frames.len(), 1);
        // (1000 + 3000) / 2 = 2000 = 0x07D0.
        assert_eq!(&frames[0].data[0..2], &[0xD0, 0x07]);
    }

    #[test]
    fn keeps_remainder_between_blocks() {
        let mut framer = Pcm16kMonoFramer::new(4096).unwrap();
        let block = vec![500i16; 960 * 2];

        // 1 segundo = 32.000 bytes; 7 tramas completas y 3.328 pendientes.
        for _ in 0..50 {
            framer.push(&block);
        }
        assert_eq!(framer.pending_bytes(), 32_000 - 7 * 4096);
    }
}
