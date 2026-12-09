#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod audio;
mod config;
mod nhtv;
mod transport;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::audio::{Pcm16kMonoFramer, PcmFrame};

#[cfg(windows)]
fn install_panic_logger() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = dirs::config_dir() {
            let path = dir.join("nhtv-audio-redirect").join("crash.log");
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
                let _ = writeln!(file, "[{seconds}] {info}");
            }
        }
        default_hook(info);
    }));
}

fn main() -> eframe::Result {
    #[cfg(windows)]
    install_panic_logger();

    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("--list") => {
            cmd_list();
            return Ok(());
        }
        Some("--capture-test") => {
            let name = args.get(1).map(String::as_str).unwrap_or("Discord");
            let seconds = args
                .get(2)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(6);
            cmd_capture_test(name, seconds);
            return Ok(());
        }
        Some("--nhtv-test") => {
            let (selector, seconds) = if args.len() >= 3 {
                (
                    args.get(1).map(String::as_str),
                    args.get(2)
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(6),
                )
            } else {
                (
                    None,
                    args.get(1)
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(6),
                )
            };
            cmd_nhtv_test(selector, seconds);
            return Ok(());
        }
        Some("--nhtv-publish") => {
            let Some(app) = args.get(1) else {
                eprintln!("Falta el nombre del programa local (por ejemplo, Discord).");
                return Ok(());
            };
            let (selector, seconds) = if args.len() >= 4 {
                (
                    args.get(2).map(String::as_str),
                    args.get(3)
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(6),
                )
            } else {
                (
                    None,
                    args.get(2)
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(6),
                )
            };
            cmd_nhtv_publish(app, selector, seconds);
            return Ok(());
        }
        Some("--help" | "-h") => {
            print_help();
            return Ok(());
        }
        _ => {}
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 780.0])
            .with_min_inner_size([900.0, 640.0])
            .with_title("NHTV Audio Redirect"),
        ..Default::default()
    };

    eframe::run_native(
        "NHTV Audio Redirect",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)) as Box<dyn eframe::App>)),
    )
}

fn print_help() {
    println!("NHTV Audio Redirect");
    println!();
    println!("Uso:");
    println!("  redirect-audio-nhtv                      Abre la interfaz gráfica.");
    println!("  redirect-audio-nhtv --list               Lista programas locales con audio.");
    println!("  redirect-audio-nhtv --capture-test APP N Captura local APP durante N segundos.");
    println!();
    println!("  NHTV_EMAIL=... NHTV_PASSWORD=... \\");
    println!("    redirect-audio-nhtv --nhtv-test [NOMBRE|ID] [SEGUNDOS]");
    println!("                                           Login, selección de transmisión y envío");
    println!("                                           de un tono de prueba por el WebSocket.");
    println!();
    println!("  NHTV_EMAIL=... NHTV_PASSWORD=... \\");
    println!("    redirect-audio-nhtv --nhtv-publish APP [NOMBRE|ID] [SEGUNDOS]");
    println!("                                           Flujo completo: captura local APP,");
    println!("                                           convierte a 16 kHz mono y publica.");
    println!();
    println!("Las credenciales del modo de prueba se leen de variables de entorno,");
    println!("no de la línea de comandos.");
}

fn cmd_list() {
    match audio::list_apps() {
        Ok(apps) if apps.is_empty() => {
            println!("No hay aplicaciones con audio en este momento.");
        }
        Ok(apps) => {
            for app in apps {
                println!(
                    "{:<30} PID {:<8} {:<9} {}",
                    app.name,
                    app.pid,
                    if app.active { "activo" } else { "inactivo" },
                    app.detail
                );
            }
        }
        Err(err) => eprintln!("Error: {err:#}"),
    }
}

fn cmd_capture_test(name: &str, seconds: u64) {
    let apps = match audio::list_apps() {
        Ok(apps) => apps,
        Err(err) => {
            eprintln!("Error listando aplicaciones: {err:#}");
            return;
        }
    };

    let needle = name.to_lowercase();
    let Some(mut selected) = apps
        .into_iter()
        .find(|app| app.name.to_lowercase() == needle || app.name.to_lowercase().contains(&needle))
    else {
        eprintln!("No encontré «{name}». Aplicaciones con audio ahora mismo:");
        for app in audio::list_apps().unwrap_or_default() {
            eprintln!("  - {} (PID {})", app.name, app.pid);
        }
        return;
    };
    selected.active = true;

    let (tx, rx) = crossbeam_channel::bounded(64);
    let meter = Arc::new(AtomicU32::new(0f32.to_bits()));
    let mut session = match audio::start_capture(&selected, tx, meter.clone()) {
        Ok(session) => session,
        Err(err) => {
            eprintln!("No se pudo iniciar la captura: {err:#}");
            return;
        }
    };

    println!(
        "Capturando «{}» (PID {}) durante {} s… (habla o reproduce audio)",
        selected.name, selected.pid, seconds
    );

    let start = Instant::now();
    let mut chunks = 0u64;
    let mut samples = 0u64;
    let mut peak = 0i16;

    while start.elapsed() < Duration::from_secs(seconds) {
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
            chunks += 1;
            samples += chunk.pcm.len() as u64;
            for &sample in &chunk.pcm {
                peak = peak.max(sample.abs());
            }
        }
    }

    session.stop();
    drop(session);

    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let kib_per_second = samples as f64 * 2.0 / elapsed / 1024.0;
    println!(
        "Bloques: {chunks} · muestras i16: {samples} · pico: {peak} · {kib_per_second:.1} KiB/s de PCM"
    );

    if chunks == 0 {
        eprintln!(
            "No llegó audio. Comprueba que «{}» esté reproduciendo sonido y que el stream exista.",
            selected.name
        );
    }
}

fn nhtv_prepare(selector: Option<&str>) -> Option<(nhtv::Transmission, nhtv::StartResponse)> {
    let email = std::env::var("NHTV_EMAIL").unwrap_or_default();
    let password = std::env::var("NHTV_PASSWORD").unwrap_or_default();
    if email.trim().is_empty() || password.is_empty() {
        eprintln!("Define NHTV_EMAIL y NHTV_PASSWORD en el entorno para esta prueba.");
        return None;
    }

    let session = match nhtv::login(email.trim(), &password) {
        Ok(session) => session,
        Err(err) => {
            eprintln!("Login falló: {err:#}");
            return None;
        }
    };
    println!("Sesión iniciada.");

    let transmissions = match nhtv::list_transmissions(&session) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("No se pudieron listar las transmisiones: {err:#}");
            return None;
        }
    };

    let selected = match selector {
        Some(selector) => {
            let found = if let Ok(id) = selector.parse::<i64>() {
                transmissions.iter().find(|item| item.id == id)
            } else {
                transmissions
                    .iter()
                    .find(|item| item.name.eq_ignore_ascii_case(selector))
            };
            match found {
                Some(item) if item.rust_audio_enabled => Some(item),
                Some(item) => {
                    eprintln!(
                        "La transmisión #{} «{}» no tiene habilitado el audio Rust.",
                        item.id, item.name
                    );
                    return None;
                }
                None => {
                    eprintln!("No encontré la transmisión «{selector}».");
                    return None;
                }
            }
        }
        None => transmissions.iter().find(|item| item.rust_audio_enabled),
    };

    let Some(target) = selected else {
        eprintln!("No hay transmisiones habilitadas para audio Rust. Disponibles:");
        for item in &transmissions {
            eprintln!(
                "  - #{} {} (audio Rust: {})",
                item.id,
                item.name,
                if item.rust_audio_enabled { "on" } else { "off" }
            );
        }
        return None;
    };
    let target = target.clone();

    let start = match nhtv::start_transmission(&session, target.id) {
        Ok(start) => start,
        Err(err) => {
            eprintln!("No se pudo iniciar la transmisión: {err:#}");
            return None;
        }
    };

    if !start.format.is_empty() && !start.format.eq_ignore_ascii_case("pcm_s16le") {
        eprintln!("Formato no soportado: {}", start.format);
        return None;
    }
    if start.sample_rate != 16_000 || start.channels != 1 {
        eprintln!(
            "Formato inesperado: {} Hz, {} canal(es); se esperaba 16 kHz mono.",
            start.sample_rate, start.channels
        );
        return None;
    }
    if let Err(err) = Pcm16kMonoFramer::new(start.frame_bytes) {
        eprintln!("Trama PCM inválida: {err:#}");
        return None;
    }
    if start.frame_samples > 0 && start.frame_bytes != start.frame_samples * 2 {
        eprintln!("La API devolvió frame_bytes y frame_samples incoherentes.");
        return None;
    }

    println!(
        "Transmisión «{}» (#{}) · {} bytes/trama · {} Hz · {} canal(es)",
        target.name, target.id, start.frame_bytes, start.sample_rate, start.channels
    );
    Some((target, start))
}

fn cmd_nhtv_test(selector: Option<&str>, seconds: u64) {
    let Some((target, start)) = nhtv_prepare(selector) else {
        return;
    };

    let frame_bytes = start.frame_bytes;
    let samples_per_frame = if start.frame_samples > 0 {
        start.frame_samples
    } else {
        frame_bytes / 2
    };
    let frame_duration = Duration::from_millis(start.frame_duration_ms.max(1) as u64);

    let (tx, rx) = crossbeam_channel::bounded(16);
    let stop = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new(transport::NetStatus::default()));
    let (events_tx, events_rx) = crossbeam_channel::unbounded();
    let net = transport::spawn(
        start.websocket_url,
        start.ingest_token,
        frame_bytes,
        frame_duration,
        rx,
        stop.clone(),
        status.clone(),
        events_tx,
    );

    println!(
        "Publicando tono de prueba en «{}» (#{}) durante {} s…",
        target.name, target.id, seconds
    );

    let started = Instant::now();
    let mut next_send = Instant::now();
    let mut tone_index: u64 = 0;

    while started.elapsed() < Duration::from_secs(seconds) {
        if transport::snapshot(&status).fatal {
            break;
        }

        let mut data = Vec::with_capacity(frame_bytes);
        for _ in 0..samples_per_frame {
            let sample = (0.15
                * 32_767.0
                * (2.0 * std::f64::consts::PI * 440.0 * (tone_index % 16_000) as f64 / 16_000.0)
                    .sin()) as i16;
            data.extend_from_slice(&sample.to_le_bytes());
            tone_index += 1;
        }

        if tx.send(PcmFrame { data }).is_err() {
            break;
        }
        while let Ok(event) = events_rx.try_recv() {
            println!("  evento: {event}");
        }

        next_send += frame_duration;
        let now = Instant::now();
        if next_send > now {
            std::thread::sleep(next_send - now);
        } else if now.duration_since(next_send) > Duration::from_millis(500) {
            next_send = now;
        }
    }

    stop.store(true, Ordering::SeqCst);
    drop(tx);
    let _ = net.join();
    while let Ok(event) = events_rx.try_recv() {
        println!("  evento: {event}");
    }

    let snap = transport::snapshot(&status);
    println!(
        "Conectado: {} · detalle: {} · tramas: {} · bytes: {} · descartadas: {} · underruns: {}",
        snap.connected,
        snap.detail,
        snap.sent_frames,
        snap.sent_bytes,
        snap.dropped_frames,
        snap.underruns
    );

    if snap.sent_frames == 0 {
        eprintln!("No se enviaron tramas. Revisa la transmisión y el token de ingesta.");
    }
}

fn cmd_nhtv_publish(app_name: &str, selector: Option<&str>, seconds: u64) {
    let Some((target, start)) = nhtv_prepare(selector) else {
        return;
    };

    let apps = match audio::list_apps() {
        Ok(apps) => apps,
        Err(err) => {
            eprintln!("Error listando aplicaciones locales: {err:#}");
            return;
        }
    };
    let needle = app_name.to_lowercase();
    let Some(mut selected) = apps
        .into_iter()
        .find(|app| app.name.to_lowercase() == needle || app.name.to_lowercase().contains(&needle))
    else {
        eprintln!("No encontré «{app_name}». Aplicaciones con audio ahora mismo:");
        for app in audio::list_apps().unwrap_or_default() {
            eprintln!("  - {} (PID {})", app.name, app.pid);
        }
        return;
    };
    selected.active = true;

    let (chunk_tx, chunk_rx) = crossbeam_channel::bounded(64);
    let (frame_tx, frame_rx) = crossbeam_channel::bounded(32);
    let meter = Arc::new(AtomicU32::new(0f32.to_bits()));
    let stop = Arc::new(AtomicBool::new(false));

    let mut capture = match audio::start_capture(&selected, chunk_tx, meter.clone()) {
        Ok(capture) => capture,
        Err(err) => {
            eprintln!("No se pudo capturar «{}»: {err:#}", selected.name);
            return;
        }
    };

    let stats = Arc::new(audio::PipelineStats::default());
    let converter = match audio::spawn_converter(
        chunk_rx,
        frame_tx,
        stop.clone(),
        start.frame_bytes,
        stats.clone(),
    ) {
        Ok(handle) => handle,
        Err(err) => {
            capture.stop();
            eprintln!("No se pudo crear el conversor de audio: {err}");
            return;
        }
    };

    let status = Arc::new(Mutex::new(transport::NetStatus::default()));
    let (events_tx, events_rx) = crossbeam_channel::unbounded();
    let net = transport::spawn(
        start.websocket_url,
        start.ingest_token,
        start.frame_bytes,
        Duration::from_millis(start.frame_duration_ms.max(1) as u64),
        frame_rx,
        stop.clone(),
        status.clone(),
        events_tx,
    );

    println!(
        "Capturando «{}» y publicando en «{}» (#{}) durante {} s…",
        selected.name, target.name, target.id, seconds
    );

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        while let Ok(event) = events_rx.try_recv() {
            println!("  evento: {event}");
        }
        if transport::snapshot(&status).fatal {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    stop.store(true, Ordering::SeqCst);
    capture.stop();
    drop(capture);
    let _ = converter.join();
    let _ = net.join();
    while let Ok(event) = events_rx.try_recv() {
        println!("  evento: {event}");
    }

    let snap = transport::snapshot(&status);
    let converter_drops = stats.frames_dropped.load(Ordering::Relaxed);
    println!(
        "Conectado: {} · detalle: {} · tramas: {} · bytes: {} · descartadas: {} · underruns: {} · conversor descartó: {}",
        snap.connected,
        snap.detail,
        snap.sent_frames,
        snap.sent_bytes,
        snap.dropped_frames,
        snap.underruns,
        converter_drops
    );

    if snap.sent_frames == 0 {
        eprintln!("No se enviaron tramas. Revisa la captura local y la transmisión.");
    }
}
