//! Implementación Linux basada en PulseAudio / PipeWire (pulse compatibility).
//!
//! Estrategia: se crea un *null sink*, se mueven hacia él los streams de la app
//! seleccionada y se captura su `monitor` con `parec`. Un `module-loopback`
//! devuelve el audio al altavoz por defecto para que el usuario lo siga oyendo.
//!
//! Funciona tanto con PulseAudio real como con `pipewire-pulse`. No necesita
//! enlazar contra libpulse: usa los binarios `pactl` y `parec`.

use std::collections::HashSet;
use std::io::Read;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use super::{
    AppAudio, AudioChunk, CHANNELS, CHUNK_FRAMES, CaptureSession, ChunkSender, LevelMeter,
    SAMPLE_RATE, store_level,
};

#[derive(Clone, Debug)]
struct SinkInput {
    index: u32,
    sink: String,
    state: String,
    app_name: String,
    binary: String,
    pid: Option<u32>,
    media_name: String,
}

fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .context("No se pudo ejecutar `pactl`. ¿Está instalado PulseAudio/PipeWire?")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`pactl {}` falló: {}",
            args.first().copied().unwrap_or(""),
            err.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn load_module(args: &[&str]) -> Result<u32> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("load-module");
    full.extend_from_slice(args);
    let out = pactl(&full)?;
    out.trim()
        .parse::<u32>()
        .with_context(|| format!("Respuesta inesperada de pactl load-module: {out:?}"))
}

fn list_sink_inputs() -> Result<Vec<SinkInput>> {
    let out = Command::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
        .context("No se pudo ejecutar `pactl list sink-inputs`")?;
    if !out.status.success() {
        bail!(
            "`pactl list sink-inputs` falló: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_sink_inputs(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_sink_inputs(text: &str) -> Vec<SinkInput> {
    let mut result = Vec::new();
    let mut current: Option<SinkInput> = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Sink Input #") {
            if let Some(prev) = current.take() {
                result.push(prev);
            }
            let index = rest.trim().parse::<u32>().unwrap_or(0);
            current = Some(SinkInput {
                index,
                sink: String::new(),
                state: String::new(),
                app_name: String::new(),
                binary: String::new(),
                pid: None,
                media_name: String::new(),
            });
            continue;
        }

        let Some(input) = current.as_mut() else {
            continue;
        };
        let trimmed = line.trim();

        if let Some(v) = trimmed.strip_prefix("Sink: ") {
            input.sink = v.trim().to_string();
        } else if let Some(v) = trimmed.strip_prefix("State: ") {
            input.state = v.trim().to_string();
        } else if let Some((key, value)) = trimmed.split_once(" = ") {
            let value = value.trim().trim_matches('"');
            match key.trim() {
                "application.name" => input.app_name = value.to_string(),
                "application.process.binary" => input.binary = value.to_string(),
                "application.process.id" => input.pid = value.parse().ok(),
                "media.name" => input.media_name = value.to_string(),
                _ => {}
            }
        }
    }

    if let Some(prev) = current {
        result.push(prev);
    }
    result
}

fn app_name_of(input: &SinkInput) -> String {
    if !input.app_name.is_empty() {
        input.app_name.clone()
    } else if !input.binary.is_empty() {
        input.binary.clone()
    } else if !input.media_name.is_empty() {
        input.media_name.clone()
    } else {
        format!("PID {}", input.pid.unwrap_or(0))
    }
}

fn default_sink() -> Result<String> {
    if let Ok(name) = pactl(&["get-default-sink"]) {
        let name = name.trim();
        if !name.is_empty() {
            return Ok(name.to_string());
        }
    }
    let info = pactl(&["info"])?;
    for line in info.lines() {
        if let Some(value) = line.strip_prefix("Default Sink:") {
            let value = value.trim();
            if !value.is_empty() {
                return Ok(value.to_string());
            }
        }
    }
    bail!("No se pudo determinar el altavoz (sink) por defecto")
}

pub fn list_apps() -> Result<Vec<AppAudio>> {
    let inputs = list_sink_inputs()?;

    // Agrupamos por nombre de aplicación: Discord puede abrir varios streams.
    let mut groups: Vec<(String, u32, bool, String)> = Vec::new();
    for input in &inputs {
        let name = app_name_of(input);
        let key = name.to_lowercase();
        // PipeWire no siempre expone `State` para sink-inputs: si hay stream,
        // lo consideramos activo salvo que PulseAudio lo marque como pausado.
        let active = !input.state.eq_ignore_ascii_case("CORKED")
            && !input.state.eq_ignore_ascii_case("INACTIVE");
        let pid = input.pid.unwrap_or(0);
        if let Some(group) = groups.iter_mut().find(|(_, _, _, k)| *k == key) {
            group.2 |= active;
            if group.1 == 0 {
                group.1 = pid;
            }
        } else {
            groups.push((name, pid, active, key));
        }
    }

    let mut apps: Vec<AppAudio> = groups
        .into_iter()
        .map(|(name, pid, active, _)| AppAudio {
            detail: if pid > 0 {
                format!("PID {pid}")
            } else {
                String::new()
            },
            name,
            pid,
            active,
        })
        .collect();

    apps.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(apps)
}

pub struct LinuxCapture {
    stop: Arc<AtomicBool>,
    child: Option<Child>,
    reader: Option<JoinHandle<()>>,
    monitor: Option<JoinHandle<()>>,
    moved: Arc<Mutex<Vec<(u32, String)>>>,
    modules: Vec<u32>,
}

impl LinuxCapture {
    fn cleanup(&mut self) {
        self.stop.store(true, Ordering::SeqCst);

        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.monitor.take() {
            let _ = handle.join();
        }

        let moved = {
            let mut guard = self.moved.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
        if !moved.is_empty() {
            let existing: HashSet<u32> = list_sink_inputs()
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.index)
                .collect();
            for (index, original_sink) in moved {
                if existing.contains(&index) {
                    let _ = pactl(&["move-sink-input", &index.to_string(), &original_sink]);
                }
            }
        }

        for module in self.modules.drain(..).rev() {
            let _ = pactl(&["unload-module", &module.to_string()]);
        }
    }
}

impl CaptureSession for LinuxCapture {
    fn stop(&mut self) {
        self.cleanup();
    }
}

impl Drop for LinuxCapture {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub fn start_capture(
    app: &AppAudio,
    tx: ChunkSender,
    meter: LevelMeter,
) -> Result<Box<dyn CaptureSession>> {
    let inputs = list_sink_inputs()?;
    let matching: Vec<SinkInput> = inputs
        .into_iter()
        .filter(|input| app_name_of(input).eq_ignore_ascii_case(&app.name))
        .collect();

    if matching.is_empty() {
        bail!(
            "«{}» no tiene ningún stream de audio abierto ahora mismo. Reproduce algo en la app y vuelve a intentarlo.",
            app.name
        );
    }

    let default = default_sink().unwrap_or_default();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let sink_name = format!("nhtv_cap_{}_{}", std::process::id(), stamp);

    let mut session = LinuxCapture {
        stop: Arc::new(AtomicBool::new(false)),
        child: None,
        reader: None,
        monitor: None,
        moved: Arc::new(Mutex::new(Vec::new())),
        modules: Vec::new(),
    };

    let stdout = match setup(&mut session, &matching, &sink_name, &default) {
        Ok(stdout) => stdout,
        Err(err) => {
            session.cleanup();
            return Err(err);
        }
    };

    let stop_reader = session.stop.clone();
    let reader = thread::Builder::new()
        .name("nhtv-capture-reader".into())
        .spawn(move || reader_loop(stdout, tx, meter, stop_reader))
        .context("No se pudo crear el hilo de lectura de audio")?;
    session.reader = Some(reader);

    let stop_monitor = session.stop.clone();
    let moved_monitor = session.moved.clone();
    let app_name = app.name.clone();
    let sink_for_monitor = sink_name.clone();
    let monitor = thread::Builder::new()
        .name("nhtv-capture-monitor".into())
        .spawn(move || monitor_loop(app_name, sink_for_monitor, stop_monitor, moved_monitor))
        .context("No se pudo crear el hilo de seguimiento de streams")?;
    session.monitor = Some(monitor);

    Ok(Box::new(session))
}

fn setup(
    session: &mut LinuxCapture,
    matching: &[SinkInput],
    sink_name: &str,
    default_sink: &str,
) -> Result<ChildStdout> {
    let sink_property = format!("sink_name={sink_name}");
    let null_module = load_module(&[
        "module-null-sink",
        &sink_property,
        "sink_properties=device.description=NHTV_Audio_Redirect",
    ])
    .context("No se pudo crear el sink virtual de captura")?;
    session.modules.push(null_module);

    if !default_sink.is_empty() {
        let source = format!("source={sink_name}.monitor");
        let sink = format!("sink={default_sink}");
        match load_module(&["module-loopback", &source, &sink, "latency_msec=60"]) {
            Ok(module) => session.modules.push(module),
            Err(err) => {
                // Sin loopback seguimos capturando, pero el usuario deja de oír
                // a la app localmente. No abortamos por esto.
                eprintln!("aviso: no se pudo crear el loopback local: {err}");
            }
        }
    }

    let mut moved_any = false;
    for input in matching {
        match pactl(&["move-sink-input", &input.index.to_string(), sink_name]) {
            Ok(_) => {
                let mut guard = session.moved.lock().unwrap_or_else(|p| p.into_inner());
                guard.push((input.index, input.sink.clone()));
                moved_any = true;
            }
            Err(err) => {
                eprintln!(
                    "aviso: no se pudo mover el stream {} de «{}»: {err}",
                    input.index,
                    app_name_of(input)
                );
            }
        }
    }

    if !moved_any {
        bail!(
            "No se pudo redirigir ningún stream de audio de «{}».",
            app_name_of(&matching[0])
        );
    }

    let mut child = Command::new("parec")
        .arg(format!("--device={sink_name}.monitor"))
        .arg("--format=s16le")
        .arg(format!("--rate={SAMPLE_RATE}"))
        .arg(format!("--channels={CHANNELS}"))
        .arg("--latency-msec=60")
        .arg("--raw")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(
            "No se pudo ejecutar `parec` (instala el paquete pulseaudio-utils o pipewire-pulse)",
        )?;

    // Detectamos fallos inmediatos de parec (dispositivo inexistente, etc.).
    thread::sleep(Duration::from_millis(150));
    if let Some(status) = child.try_wait().context("No se pudo comprobar `parec`")? {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        bail!("`parec` terminó al arrancar ({status}): {}", stderr.trim());
    }

    let stdout = child
        .stdout
        .take()
        .context("`parec` no expuso su salida estándar")?;
    session.child = Some(child);
    Ok(stdout)
}

fn reader_loop(mut stdout: ChildStdout, tx: ChunkSender, meter: LevelMeter, stop: Arc<AtomicBool>) {
    let bytes_per_chunk = CHUNK_FRAMES * CHANNELS as usize * 2;
    let mut buffer = vec![0u8; bytes_per_chunk];

    while !stop.load(Ordering::Relaxed) {
        match stdout.read_exact(&mut buffer) {
            Ok(()) => {
                let pcm: Vec<i16> = buffer
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| i16::from_le_bytes(*pair))
                    .collect();
                store_level(&meter, &pcm);
                // Si la red va lenta preferimos descartar antes que acumular
                // segundos de retraso.
                let _ = tx.try_send(AudioChunk { pcm });
            }
            Err(_) => break,
        }
    }

    super::silence_level(&meter);
}

fn monitor_loop(
    app_name: String,
    sink_name: String,
    stop: Arc<AtomicBool>,
    moved: Arc<Mutex<Vec<(u32, String)>>>,
) {
    while !stop.load(Ordering::Relaxed) {
        // Dormimos en tramos cortos para que `Detener` no se sienta lento.
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }

        let Ok(inputs) = list_sink_inputs() else {
            continue;
        };

        let already: HashSet<u32> = {
            let guard = moved.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().map(|(index, _)| *index).collect()
        };

        for input in inputs {
            if !app_name_of(&input).eq_ignore_ascii_case(&app_name) {
                continue;
            }
            if already.contains(&input.index) {
                continue;
            }
            if pactl(&["move-sink-input", &input.index.to_string(), &sink_name]).is_ok() {
                let mut guard = moved.lock().unwrap_or_else(|p| p.into_inner());
                guard.push((input.index, input.sink.clone()));
            }
        }
    }
}
