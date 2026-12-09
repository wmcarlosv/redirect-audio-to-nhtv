//! Implementación Windows basada en WASAPI *process loopback*.
//!
//! `ActivateAudioInterfaceAsync` con `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`
//! permite capturar el audio de un proceso y de sus hijos (el árbol de Discord)
//! sin instalar un cable virtual. Disponible en Windows 11 y, en la práctica,
//! desde Windows 10 2004; la documentación oficial la marca a partir de la
//! build 20348.
//!
//! La captura llega en el formato de mezcla del sistema (normalmente float32
//! 48 kHz estéreo) y aquí se convierte a s16le 48 kHz estéreo.

#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, AudioSessionStateActive, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{GUID, IUnknown, Interface, Ref, implement};

use super::{
    AppAudio, AudioChunk, CaptureSession, ChunkSender, LevelMeter, SAMPLE_RATE, store_level,
};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const IEEE_FLOAT_SUBFORMAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// Traza a stderr y a `%APPDATA%\nhtv-audio-redirect\audio.log`.
/// En el build GUI de Windows no hay consola; el archivo es lo que nos permite
/// saber hasta dónde llegó WASAPI si la app se cierra.
fn trace(message: impl AsRef<str>) {
    let message = message.as_ref();
    eprintln!("[wasapi] {message}");
    if let Some(dir) = dirs::config_dir() {
        let path = dir.join("nhtv-audio-redirect").join("audio.log");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "[{seconds}] {message}");
        }
    }
}

pub fn list_apps() -> Result<Vec<AppAudio>> {
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let result = (|| -> Result<Vec<AppAudio>> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            let count = sessions.GetCount()?;

            let mut apps: Vec<AppAudio> = Vec::new();
            for index in 0..count as i32 {
                let Ok(control) = sessions.GetSession(index) else {
                    continue;
                };
                let state = control.GetState().unwrap_or_default();
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let pid = control2.GetProcessId().unwrap_or(0);
                if pid == 0 {
                    continue;
                }

                let active = state == AudioSessionStateActive;
                if let Some(existing) = apps.iter_mut().find(|app| app.pid == pid) {
                    existing.active |= active;
                    continue;
                }

                let name = process_name(pid).unwrap_or_else(|| format!("PID {pid}"));
                apps.push(AppAudio {
                    name,
                    pid,
                    detail: format!("PID {pid}"),
                    active,
                });
            }

            apps.sort_by(|a, b| {
                b.active
                    .cmp(&a.active)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            Ok(apps)
        })();

        if initialized {
            CoUninitialize();
        }
        result
    }
}

unsafe fn process_name(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buffer = vec![0u16; 32_768];
    let mut size = buffer.len() as u32;
    let result = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        windows::core::PWSTR(buffer.as_mut_ptr()),
        &mut size,
    );
    let _ = CloseHandle(handle);
    result.ok()?;

    let path = String::from_utf16_lossy(&buffer[..size as usize]);
    std::path::Path::new(&path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
}

struct HandlerState {
    completed: Mutex<bool>,
    cv: Condvar,
}

/// Mantiene vivos los parámetros, el PROPVARIANT, el handler COM y la
/// operación mientras la activación asíncrona está en curso. Si hay timeout,
/// se filtra a propósito: el callback puede llegar después y no debe encontrar
/// memoria liberada.
struct ActivationContext {
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
    prop: PROPVARIANT,
    state: Arc<HandlerState>,
    handler: IActivateAudioInterfaceCompletionHandler,
    operation: Option<IActivateAudioInterfaceAsyncOperation>,
}

/// `ActivateCompleted` solo señaliza. La interfaz se obtiene con
/// `GetActivateResult` en el hilo que espera, que es el que va a usar el
/// cliente de audio (las interfaces COM de windows-rs no son `Send`).
/// Se marca como `IAgileObject` porque el callback llega desde un hilo worker.
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct CompletionHandler {
    state: Arc<HandlerState>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for CompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        if let Ok(mut completed) = self.state.completed.lock() {
            *completed = true;
        }
        self.state.cv.notify_all();
        Ok(())
    }
}

impl IAgileObject_Impl for CompletionHandler_Impl {}

fn wait_for_completion(state: &HandlerState, timeout: Duration) -> Result<()> {
    let mut completed = state
        .completed
        .lock()
        .map_err(|_| anyhow!("estado de activación envenenado"))?;
    let deadline = Instant::now() + timeout;

    loop {
        if *completed {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            bail!("La activación del audio del proceso no respondió a tiempo.");
        }
        let (next, wait) = state
            .cv
            .wait_timeout(completed, deadline - now)
            .map_err(|_| anyhow!("condvar de activación envenenada"))?;
        completed = next;
        if wait.timed_out() && !*completed {
            bail!("La activación del audio del proceso no respondió a tiempo.");
        }
    }
}

#[derive(Clone, Copy)]
struct Fmt {
    channels: u16,
    rate: u32,
    bits: u16,
    block_align: u16,
    float: bool,
}

unsafe fn read_format(ptr: *const WAVEFORMATEX) -> Result<Fmt> {
    if ptr.is_null() {
        bail!("WASAPI GetMixFormat devolvió un puntero nulo");
    }

    // WAVEFORMATEX está empaquetado (packed) en esta versión de windows-rs:
    // leemos los campos con read_unaligned para no crear referencias desalineadas.
    let format_tag = std::ptr::addr_of!((*ptr).wFormatTag).read_unaligned();
    let channels = std::ptr::addr_of!((*ptr).nChannels).read_unaligned();
    let rate = std::ptr::addr_of!((*ptr).nSamplesPerSec).read_unaligned();
    let bits = std::ptr::addr_of!((*ptr).wBitsPerSample).read_unaligned();
    let block_align = std::ptr::addr_of!((*ptr).nBlockAlign).read_unaligned();
    let cb_size = std::ptr::addr_of!((*ptr).cbSize).read_unaligned();

    if !(1..=64).contains(&channels) {
        bail!("Número de canales no válido: {channels}");
    }
    if !(8_000..=384_000).contains(&rate) {
        bail!("Frecuencia de muestreo no válida: {rate} Hz");
    }
    if format_tag == WAVE_FORMAT_EXTENSIBLE && cb_size < 22 {
        bail!("WAVEFORMATEXTENSIBLE incompleto (cbSize={cb_size})");
    }

    let mut is_float = format_tag == WAVE_FORMAT_IEEE_FLOAT;
    if format_tag == WAVE_FORMAT_EXTENSIBLE {
        let extensible = &*ptr.cast::<WAVEFORMATEXTENSIBLE>();
        let subformat = std::ptr::addr_of!(extensible.SubFormat).read_unaligned();
        is_float = subformat == IEEE_FLOAT_SUBFORMAT;
    }

    let sample_bytes: u32 = match (is_float, bits) {
        (true, 32) => 4,
        (false, 16) => 2,
        (false, 24) => 3,
        (false, 32) => 4,
        _ => bail!("Formato de muestra no soportado (float={is_float}, bits={bits})"),
    };
    let min_block = u32::from(channels) * sample_bytes;
    if u32::from(block_align) < min_block {
        bail!("nBlockAlign={block_align} menor que el mínimo {min_block}");
    }

    Ok(Fmt {
        channels,
        rate,
        bits,
        block_align,
        float: is_float,
    })
}

unsafe fn activate(pid: u32) -> Result<(IAudioClient, IAudioCaptureClient, Fmt)> {
    trace(format!("activate: pid={pid}"));
    let state = Arc::new(HandlerState {
        completed: Mutex::new(false),
        cv: Condvar::new(),
    });
    let handler: IActivateAudioInterfaceCompletionHandler = CompletionHandler {
        state: state.clone(),
    }
    .into();

    let mut context = Box::new(ActivationContext {
        params: AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        },
        prop: PROPVARIANT::default(),
        state: state.clone(),
        handler,
        operation: None,
    });

    {
        let inner = &mut context.prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&raw mut context.params).cast::<u8>(),
        };
    }

    let operation = match ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &<IAudioClient as Interface>::IID,
        Some(&context.prop),
        &context.handler,
    ) {
        Ok(operation) => operation,
        Err(err) => {
            trace(format!("ActivateAudioInterfaceAsync error: {err}"));
            // No se espera callback si la llamada falló, pero por seguridad no
            // liberamos el contexto: un callback tardío no debe tocar memoria
            // liberada.
            let _ = Box::leak(context);
            return Err(err).context(
                "ActivateAudioInterfaceAsync falló. La captura por proceso requiere Windows 10 2004+ o Windows 11.",
            );
        }
    };
    context.operation = Some(operation);
    trace("esperando ActivateCompleted…");

    if let Err(err) = wait_for_completion(&context.state, Duration::from_secs(5)) {
        trace(format!("ActivateCompleted timeout/error: {err}"));
        // El callback COM todavía puede llegar. Liberar el contexto aquí
        // provocaría un use-after-free y cerraría la aplicación.
        let _ = Box::leak(context);
        return Err(err).context(
            "La activación del audio no respondió. Comprueba que Windows sea 10 2004+ o 11 y que el proceso tenga audio.",
        );
    }
    trace("ActivateCompleted recibido");

    let operation = context
        .operation
        .take()
        .ok_or_else(|| anyhow!("No hay operación de activación pendiente"))?;

    let mut hr = windows::core::HRESULT(0);
    let mut activated: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut hr, &mut activated) }
        .context("GetActivateResult falló")?;
    if hr.0 < 0 {
        trace(format!("GetActivateResult HRESULT=0x{:08X}", hr.0 as u32));
    }
    hr.ok().with_context(|| {
        format!(
            "La activación de WASAPI falló (HRESULT 0x{:08X}). Se requiere Windows 10 2004+ o Windows 11.",
            hr.0 as u32
        )
    })?;

    let activated =
        activated.ok_or_else(|| anyhow!("La activación no devolvió ninguna interfaz de audio"))?;
    let client: IAudioClient = activated
        .cast::<IAudioClient>()
        .context("La interfaz activada no es IAudioClient")?;
    trace("IAudioClient obtenido");

    let mix = client
        .GetMixFormat()
        .context("WASAPI GetMixFormat falló (proceso sin formato de mezcla válido)")?;
    if mix.is_null() {
        bail!("WASAPI GetMixFormat devolvió un puntero nulo");
    }

    let format = match read_format(mix) {
        Ok(format) => format,
        Err(err) => {
            CoTaskMemFree(Some(mix as *const c_void));
            return Err(err);
        }
    };
    let format_tag = std::ptr::addr_of!((*mix).wFormatTag).read_unaligned();
    trace(format!(
        "mix format: tag=0x{format_tag:04X} channels={} rate={} bits={} block_align={} float={}",
        format.channels, format.rate, format.bits, format.block_align, format.float
    ));

    let initialization = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        2_000_000,
        0,
        mix,
        None,
    );
    CoTaskMemFree(Some(mix as *const c_void));
    initialization.context(
        "WASAPI Initialize falló para el proceso seleccionado (formato o build no soportado)",
    )?;
    trace("Initialize ok");

    let capture: IAudioCaptureClient = client
        .GetService()
        .context("WASAPI GetService(IAudioCaptureClient) falló")?;
    trace("GetService(IAudioCaptureClient) ok");

    Ok((client, capture, format))
}

pub fn start_capture(
    app: &AppAudio,
    tx: ChunkSender,
    meter: LevelMeter,
) -> Result<Box<dyn CaptureSession>> {
    trace(format!("start_capture: «{}» pid={}", app.name, app.pid));
    if app.pid == 0 {
        trace("start_capture: PID 0 no válido");
        bail!("El programa seleccionado no tiene un PID válido.");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let meter_thread = meter.clone();
    let pid = app.pid;
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();

    let handle = match thread::Builder::new()
        .name("nhtv-wasapi-capture".into())
        .spawn(move || capture_thread(pid, tx, meter_thread, stop_thread, ready_tx))
    {
        Ok(handle) => handle,
        Err(err) => {
            trace(format!("start_capture: no se pudo crear el hilo: {err}"));
            return Err(err).context("No se pudo crear el hilo de captura WASAPI");
        }
    };

    match ready_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => {
            trace("start_capture: captura lista");
            Ok(Box::new(WindowsCapture {
                stop,
                handle: Some(handle),
            }))
        }
        Ok(Err(err)) => {
            trace(format!("start_capture: falló: {err}"));
            stop.store(true, Ordering::SeqCst);
            let _ = handle.join();
            bail!(err);
        }
        Err(_) => {
            trace("start_capture: timeout esperando la captura");
            stop.store(true, Ordering::SeqCst);
            // No hacemos join: si el hilo está bloqueado en la activación COM,
            // bloquearíamos la UI. El hilo comprobará `stop` y terminará solo.
            drop(handle);
            bail!(
                "La captura de audio no respondió a tiempo. Comprueba que «{}» esté reproduciendo audio.",
                app.name
            );
        }
    }
}

struct WindowsCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WindowsCapture {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl CaptureSession for WindowsCapture {
    fn stop(&mut self) {
        self.shutdown();
    }
}

impl Drop for WindowsCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn capture_thread(
    pid: u32,
    tx: ChunkSender,
    meter: LevelMeter,
    stop: Arc<AtomicBool>,
    ready: std::sync::mpsc::Sender<std::result::Result<(), String>>,
) {
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    trace(format!(
        "capture_thread: pid={pid} CoInitializeEx={initialized}"
    ));

    let outcome = (|| -> std::result::Result<(), String> {
        let (client, capture, format) = match unsafe { activate(pid) } {
            Ok(value) => value,
            Err(err) => {
                let message = format!("No se pudo activar la captura WASAPI: {err:#}");
                trace(&message);
                return Err(message);
            }
        };

        if let Err(err) = unsafe { client.Start() } {
            let message = format!("No se pudo iniciar el cliente WASAPI: {err}");
            trace(&message);
            return Err(message);
        }
        trace("client.Start ok");
        let _ = ready.send(Ok(()));

        let mut left_resampler = LinearResampler::new(format.rate);
        let mut right_resampler = LinearResampler::new(format.rate);
        let mut first_packet = true;
        let mut logged_channel_full = false;

        while !stop.load(Ordering::Relaxed) {
            let mut pending = match unsafe { capture.GetNextPacketSize() } {
                Ok(pending) => pending,
                Err(err) => {
                    trace(format!("GetNextPacketSize error: {err}; salgo del bucle"));
                    break;
                }
            };

            while pending > 0 {
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;

                if let Err(err) =
                    unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
                {
                    trace(format!("GetBuffer error: {err}; salgo del bucle"));
                    break;
                }

                let byte_len = frames as usize * format.block_align as usize;
                if byte_len > 16 * 1024 * 1024 {
                    trace(format!(
                        "GetBuffer devolvió un tamaño anómalo: {byte_len} bytes"
                    ));
                    let _ = unsafe { capture.ReleaseBuffer(frames) };
                    break;
                }

                let mut bytes = Vec::with_capacity(byte_len);
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    bytes.resize(byte_len, 0);
                } else if byte_len > 0 {
                    bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(data, byte_len) });
                }
                let _ = unsafe { capture.ReleaseBuffer(frames) };

                let pcm = convert(&bytes, &format, &mut left_resampler, &mut right_resampler);
                if first_packet {
                    trace(format!(
                        "primer packet: frames={frames} flags=0x{flags:X} bytes={byte_len} pcm_samples={}",
                        pcm.len()
                    ));
                    first_packet = false;
                }
                if !pcm.is_empty() {
                    store_level(&meter, &pcm);
                    if tx.try_send(AudioChunk { pcm }).is_err() && !logged_channel_full {
                        logged_channel_full = true;
                        trace("canal de captura lleno: se descartan bloques");
                    }
                }

                pending = unsafe { capture.GetNextPacketSize() }.unwrap_or(0);
            }

            thread::sleep(Duration::from_millis(10));
        }

        trace("saliendo del bucle de captura");
        let _ = unsafe { client.Stop() };
        trace("client.Stop ok");
        Ok(())
    })();

    if let Err(err) = &outcome {
        trace(format!("capture_thread error: {err}"));
    }
    if let Err(err) = outcome {
        let _ = ready.send(Err(err));
    }
    if initialized {
        unsafe { CoUninitialize() };
    }
    trace("capture_thread fin");
}

fn sample_at(bytes: &[u8], offset: usize, format: &Fmt, sample_bytes: usize) -> f32 {
    if offset + sample_bytes > bytes.len() {
        return 0.0;
    }

    match (format.float, format.bits) {
        (true, 32) => f32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]),
        (false, 16) => i16::from_le_bytes([bytes[offset], bytes[offset + 1]]) as f32 / 32_768.0,
        (false, 24) => {
            let raw = (bytes[offset] as i32)
                | ((bytes[offset + 1] as i32) << 8)
                | ((bytes[offset + 2] as i32) << 16);
            let signed = if raw & 0x0080_0000 != 0 {
                raw | !0x00FF_FFFF
            } else {
                raw
            };
            signed as f32 / 8_388_608.0
        }
        (false, 32) => {
            i32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as f32
                / 2_147_483_648.0
        }
        _ => 0.0,
    }
}

fn convert(
    bytes: &[u8],
    format: &Fmt,
    left_resampler: &mut LinearResampler,
    right_resampler: &mut LinearResampler,
) -> Vec<i16> {
    let frame_bytes = format.block_align as usize;
    if frame_bytes == 0 {
        return Vec::new();
    }

    let frames = bytes.len() / frame_bytes;
    let channels = format.channels.max(1) as usize;
    let sample_bytes = (frame_bytes / channels).max(1);

    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);

    for frame in 0..frames {
        let base = frame * frame_bytes;
        let l = sample_at(bytes, base, format, sample_bytes);
        let r = if channels >= 2 {
            sample_at(bytes, base + sample_bytes, format, sample_bytes)
        } else {
            l
        };
        left.push(l);
        right.push(r);
    }

    let (left, right) = if format.rate == SAMPLE_RATE {
        (left, right)
    } else {
        let mut out_left = Vec::with_capacity(left.len() * 2);
        let mut out_right = Vec::with_capacity(right.len() * 2);
        left_resampler.process(&left, &mut out_left);
        right_resampler.process(&right, &mut out_right);
        (out_left, out_right)
    };

    let frames = left.len().min(right.len());
    let mut pcm = Vec::with_capacity(frames * 2);
    for index in 0..frames {
        pcm.push(f32_to_i16(left[index]));
        pcm.push(f32_to_i16(right[index]));
    }
    pcm
}

fn f32_to_i16(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

struct LinearResampler {
    step: f64,
    position: f64,
    previous: f32,
    primed: bool,
}

impl LinearResampler {
    fn new(input_rate: u32) -> Self {
        Self {
            step: input_rate as f64 / SAMPLE_RATE as f64,
            position: 0.0,
            previous: 0.0,
            primed: false,
        }
    }

    fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        for &sample in input {
            if !self.primed {
                self.previous = sample;
                self.primed = true;
                continue;
            }

            while self.position < 1.0 {
                let interpolated = self.previous + (sample - self.previous) * self.position as f32;
                output.push(interpolated);
                self.position += self.step;
            }
            self.position -= 1.0;
            self.previous = sample;
        }
    }
}
