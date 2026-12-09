use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
use eframe::egui;

use crate::audio::{self, AppAudio, CaptureSession, LevelMeter, Pcm16kMonoFramer};
use crate::config::{self, Config};
use crate::nhtv::{self, Session, Transmission};
use crate::transport::{self, NetStatus};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Login,
    Transmissions,
    Source,
    Streaming,
}

#[derive(Clone, Copy)]
enum Action {
    Login,
    Logout,
    RefreshTransmissions,
    Continue,
    Back,
    RefreshApps,
    Start,
    Stop,
}

enum ApiEvent {
    Login {
        session: Session,
        transmissions: Result<Vec<Transmission>, String>,
    },
    LoginFailed(String),
    Transmissions(Result<Vec<Transmission>, String>),
    Start {
        transmission_id: i64,
        result: Result<nhtv::StartResponse, String>,
    },
    CaptureStarted(Result<StartedStream, String>),
}

struct ActiveCapture {
    session: Option<Box<dyn CaptureSession>>,
    converter: Option<JoinHandle<()>>,
    net: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    meter: LevelMeter,
    app_name: String,
    transmission_name: String,
    started: Instant,
    stats: audio::SharedPipelineStats,
    frame_bytes: usize,
    frame_duration_ms: u32,
}

impl ActiveCapture {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut session) = self.session.take() {
            session.stop();
        }
        if let Some(handle) = self.converter.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.net.take() {
            // No bloqueamos la UI esperando a un connect en curso.
            drop(handle);
        }
        audio::silence_level(&self.meter);
    }
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StartedStream {
    active: ActiveCapture,
    status: Arc<Mutex<NetStatus>>,
    meter: LevelMeter,
    transmission_id: i64,
}

struct StreamStart {
    app: AppAudio,
    transmission_name: String,
    transmission_id: i64,
    endpoint: String,
    ingest_token: String,
    frame_bytes: usize,
    frame_duration_ms: u32,
    events: Sender<String>,
}

pub struct App {
    screen: Screen,

    apps: Vec<AppAudio>,
    apps_rx: Receiver<Result<Vec<AppAudio>, String>>,
    refresh_tx: Sender<()>,
    selected_app: Option<String>,

    email: String,
    password: String,
    show_password: bool,
    session: Option<Session>,
    transmissions: Vec<Transmission>,
    selected_transmission: Option<i64>,
    api_busy: bool,
    api_error: bool,
    api_status: String,
    api_tx: Sender<ApiEvent>,
    api_rx: Receiver<ApiEvent>,

    active: Option<ActiveCapture>,
    meter: LevelMeter,
    net: Arc<Mutex<NetStatus>>,

    events_rx: Receiver<String>,
    events_tx: Sender<String>,
    log: Vec<String>,
    clock: Instant,

    config: Config,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.visuals.panel_fill = egui::Color32::from_rgb(21, 23, 28);
            style.visuals.window_fill = egui::Color32::from_rgb(27, 30, 36);
            style.visuals.extreme_bg_color = egui::Color32::from_rgb(15, 17, 21);
            style.visuals.selection.bg_fill = egui::Color32::from_rgb(40, 98, 185);
            style.visuals.hyperlink_color = egui::Color32::from_rgb(95, 170, 255);
        });

        let config = config::load();

        let (apps_tx, apps_rx) = unbounded();
        let (refresh_tx, refresh_rx) = bounded(1);
        let _ = thread::Builder::new()
            .name("nhtv-apps-refresh".into())
            .spawn(move || {
                loop {
                    let result = audio::list_apps().map_err(|err| err.to_string());
                    if apps_tx.send(result).is_err() {
                        break;
                    }
                    match refresh_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });

        let (events_tx, events_rx) = unbounded();
        let (api_tx, api_rx) = unbounded();

        let mut app = Self {
            screen: Screen::Login,
            apps: Vec::new(),
            apps_rx,
            refresh_tx,
            selected_app: config.last_app.as_ref().map(|name| name.to_lowercase()),
            email: config.email.clone(),
            password: String::new(),
            show_password: false,
            session: None,
            transmissions: Vec::new(),
            selected_transmission: config.last_transmission_id,
            api_busy: false,
            api_error: false,
            api_status: "Introduce tu cuenta de administrador de NHTV.".to_string(),
            api_tx,
            api_rx,
            active: None,
            meter: Arc::new(AtomicU32::new(0f32.to_bits())),
            net: Arc::new(Mutex::new(NetStatus::default())),
            events_rx,
            events_tx,
            log: Vec::new(),
            clock: Instant::now(),
            config,
        };

        #[cfg(target_os = "linux")]
        let backend = "PulseAudio/PipeWire vía pactl + parec";
        #[cfg(windows)]
        let backend = "WASAPI loopback por proceso";
        app.log(format!("Captura local: {backend}."));
        app.log("La contraseña y los tokens no se guardan en disco.");
        app
    }

    fn log(&mut self, message: impl Into<String>) {
        let secs = self.clock.elapsed().as_secs();
        self.log.push(format!(
            "[{:02}:{:02}] {}",
            secs / 60,
            secs % 60,
            message.into()
        ));
        if self.log.len() > 250 {
            let excess = self.log.len() - 250;
            self.log.drain(0..excess);
        }
    }

    fn apply_apps(&mut self, apps: Vec<AppAudio>) {
        self.apps = apps;
        if let Some(selected) = &self.selected_app
            && !self.apps.iter().any(|app| &app.key() == selected)
        {
            self.selected_app = None;
        }
        if self.selected_app.is_none() {
            if let Some(app) = self
                .apps
                .iter()
                .find(|app| app.name.to_lowercase().contains("discord"))
            {
                self.selected_app = Some(app.key());
            } else if let Some(app) = self
                .apps
                .iter()
                .find(|app| app.active)
                .or_else(|| self.apps.first())
            {
                self.selected_app = Some(app.key());
            }
        }
    }

    fn apply_transmissions(&mut self, list: Vec<Transmission>) {
        self.transmissions = list;

        let current = self.selected_transmission.and_then(|id| {
            self.transmissions
                .iter()
                .find(|item| item.id == id && item.rust_audio_enabled)
                .map(|item| item.id)
        });
        let remembered = self.config.last_transmission_id.and_then(|id| {
            self.transmissions
                .iter()
                .find(|item| item.id == id && item.rust_audio_enabled)
                .map(|item| item.id)
        });

        self.selected_transmission = current.or(remembered).or_else(|| {
            self.transmissions
                .iter()
                .find(|item| item.rust_audio_enabled)
                .map(|item| item.id)
        });

        if self.selected_transmission != self.config.last_transmission_id {
            self.config.last_transmission_id = self.selected_transmission;
            let _ = config::save(&self.config);
        }
    }

    fn spawn_login(&mut self) {
        if self.api_busy {
            return;
        }
        let email = self.email.trim().to_string();
        let password = self.password.clone();
        if email.is_empty() || password.is_empty() {
            self.api_status = "Escribe el email y la contraseña de administrador.".to_string();
            self.api_error = true;
            return;
        }

        self.api_busy = true;
        self.api_error = false;
        self.api_status = "Iniciando sesión…".to_string();
        let tx = self.api_tx.clone();
        let _ = thread::Builder::new()
            .name("nhtv-login".into())
            .spawn(move || match nhtv::login(&email, &password) {
                Ok(session) => {
                    let transmissions =
                        nhtv::list_transmissions(&session).map_err(|err| format!("{err:#}"));
                    let _ = tx.send(ApiEvent::Login {
                        session,
                        transmissions,
                    });
                }
                Err(err) => {
                    let _ = tx.send(ApiEvent::LoginFailed(format!("{err:#}")));
                }
            });
    }

    fn spawn_refresh_transmissions(&mut self) {
        if self.api_busy {
            return;
        }
        let Some(session) = self.session.clone() else {
            self.screen = Screen::Login;
            return;
        };
        if session.is_expired() {
            self.session = None;
            self.screen = Screen::Login;
            self.api_status = "La sesión expiró. Inicia sesión de nuevo.".to_string();
            self.api_error = true;
            return;
        }

        self.api_busy = true;
        self.api_error = false;
        self.api_status = "Cargando transmisiones…".to_string();
        let tx = self.api_tx.clone();
        let _ = thread::Builder::new()
            .name("nhtv-list".into())
            .spawn(move || {
                let result = nhtv::list_transmissions(&session).map_err(|err| format!("{err:#}"));
                let _ = tx.send(ApiEvent::Transmissions(result));
            });
    }

    fn request_start(&mut self) {
        if self.api_busy || self.active.is_some() {
            return;
        }
        let Some(session) = self.session.clone() else {
            self.screen = Screen::Login;
            return;
        };
        if session.is_expired() {
            self.session = None;
            self.screen = Screen::Login;
            self.api_status = "La sesión expiró. Inicia sesión de nuevo.".to_string();
            self.api_error = true;
            return;
        }
        let Some(transmission_id) = self.selected_transmission else {
            self.api_status = "Selecciona una transmisión con audio Rust habilitado.".to_string();
            self.api_error = true;
            return;
        };
        let enabled = self
            .transmissions
            .iter()
            .find(|item| item.id == transmission_id)
            .map(|item| item.rust_audio_enabled)
            .unwrap_or(false);
        if !enabled {
            self.api_status =
                "Esa transmisión no tiene habilitado el audio de la app Rust.".to_string();
            self.api_error = true;
            return;
        }
        if self.selected_app.is_none() {
            self.api_status = "Selecciona un programa local para capturar.".to_string();
            self.api_error = true;
            return;
        }

        self.api_busy = true;
        self.api_error = false;
        self.api_status = "Solicitando entrada de audio…".to_string();
        let tx = self.api_tx.clone();
        let _ = thread::Builder::new()
            .name("nhtv-start".into())
            .spawn(move || {
                let result = nhtv::start_transmission(&session, transmission_id)
                    .map_err(|err| format!("{err:#}"));
                let _ = tx.send(ApiEvent::Start {
                    transmission_id,
                    result,
                });
            });
    }

    fn begin_stream(&mut self, start: nhtv::StartResponse, transmission_id: i64) {
        self.api_busy = false;
        if !start.format.is_empty() && !start.format.eq_ignore_ascii_case("pcm_s16le") {
            self.api_status = format!("Formato no soportado por la app: {}", start.format);
            self.api_error = true;
            self.log(self.api_status.clone());
            return;
        }
        if start.sample_rate != 16_000 || start.channels != 1 {
            self.api_status = format!(
                "Formato inesperado: {} Hz y {} canal(es); se esperaba 16 kHz mono.",
                start.sample_rate, start.channels
            );
            self.api_error = true;
            self.log(self.api_status.clone());
            return;
        }
        if let Err(err) = Pcm16kMonoFramer::new(start.frame_bytes) {
            self.api_status = format!("Trama PCM inválida: {err:#}");
            self.api_error = true;
            self.log(self.api_status.clone());
            return;
        }
        if start.frame_samples > 0 && start.frame_bytes != start.frame_samples * 2 {
            self.api_status =
                "La API devolvió frame_bytes y frame_samples incoherentes.".to_string();
            self.api_error = true;
            self.log(self.api_status.clone());
            return;
        }

        let Some(app_key) = self.selected_app.clone() else {
            self.api_status = "No hay programa local seleccionado.".to_string();
            self.api_error = true;
            return;
        };
        let Some(app) = self.apps.iter().find(|app| app.key() == app_key).cloned() else {
            self.api_status = "El programa local seleccionado ya no está disponible.".to_string();
            self.api_error = true;
            return;
        };
        let transmission_name = self
            .transmissions
            .iter()
            .find(|item| item.id == transmission_id)
            .map(|item| item.name.clone())
            .unwrap_or_else(|| format!("#{transmission_id}"));

        let frame_duration_ms = start.frame_duration_ms.max(1);
        let data = StreamStart {
            app,
            transmission_name,
            transmission_id,
            endpoint: start.websocket_url,
            ingest_token: start.ingest_token,
            frame_bytes: start.frame_bytes,
            frame_duration_ms,
            events: self.events_tx.clone(),
        };

        self.api_busy = true;
        self.api_error = false;
        self.api_status = "Iniciando captura de audio…".to_string();

        let tx = self.api_tx.clone();
        match thread::Builder::new()
            .name("nhtv-start-capture".into())
            .spawn(move || {
                let result = run_stream_start(data);
                let _ = tx.send(ApiEvent::CaptureStarted(result));
            }) {
            Ok(_) => {}
            Err(err) => {
                self.api_busy = false;
                self.api_status = format!("No se pudo crear el hilo de captura: {err}");
                self.api_error = true;
                self.log(self.api_status.clone());
            }
        }
    }

    fn stop_stream(&mut self) {
        if let Some(mut active) = self.active.take() {
            let name = active.transmission_name.clone();
            active.stop();
            self.log(format!("Transmisión «{name}» detenida."));
        }
        self.net = Arc::new(Mutex::new(NetStatus::default()));
        audio::silence_level(&self.meter);
        self.api_busy = false;
        self.api_error = false;
        self.api_status = "Detenido.".to_string();
    }

    fn logout(&mut self) {
        if self.active.is_some() {
            self.api_status = "Detén la transmisión antes de cerrar la sesión.".to_string();
            self.api_error = true;
            return;
        }
        self.session = None;
        self.transmissions.clear();
        self.selected_transmission = None;
        self.password.clear();
        self.api_busy = false;
        self.api_error = false;
        self.api_status = "Sesión cerrada.".to_string();
    }

    fn handle_api_event(&mut self, event: ApiEvent) {
        match event {
            ApiEvent::Login {
                session,
                transmissions,
            } => {
                self.api_busy = false;
                self.session = Some(session);
                self.password.clear();
                self.api_error = false;
                self.api_status = "Sesión iniciada.".to_string();
                self.config.email = self.email.trim().to_string();
                let _ = config::save(&self.config);
                self.log("Sesión de administrador iniciada.");
                self.screen = Screen::Transmissions;

                match transmissions {
                    Ok(list) => self.apply_transmissions(list),
                    Err(err) => {
                        self.api_status = format!("Sesión iniciada; error al listar: {err}");
                        self.api_error = true;
                        self.log(self.api_status.clone());
                    }
                }
            }
            ApiEvent::LoginFailed(err) => {
                self.api_busy = false;
                self.api_status = format!("No se pudo iniciar sesión: {err}");
                self.api_error = true;
                self.log(self.api_status.clone());
                self.screen = Screen::Login;
            }
            ApiEvent::Transmissions(result) => {
                self.api_busy = false;
                match result {
                    Ok(list) => {
                        self.apply_transmissions(list);
                        self.api_error = false;
                        self.api_status = "Transmisiones actualizadas.".to_string();
                    }
                    Err(err) => {
                        self.api_status = format!("Error al listar transmisiones: {err}");
                        self.api_error = true;
                        self.log(self.api_status.clone());
                        if err.contains("401") {
                            self.session = None;
                            self.transmissions.clear();
                            self.selected_transmission = None;
                            self.api_status =
                                "Sesión expirada. Inicia sesión de nuevo.".to_string();
                            self.screen = Screen::Login;
                        }
                    }
                }
            }
            ApiEvent::Start {
                transmission_id,
                result,
            } => {
                self.api_busy = false;
                match result {
                    Ok(start) => self.begin_stream(start, transmission_id),
                    Err(err) => {
                        self.api_status = format!("No se pudo iniciar la transmisión: {err}");
                        self.api_error = true;
                        self.log(self.api_status.clone());
                    }
                }
            }
            ApiEvent::CaptureStarted(result) => {
                self.api_busy = false;
                match result {
                    Ok(started) => {
                        self.net = started.status;
                        self.meter = started.meter;
                        self.config.last_app = Some(started.active.app_name.clone());
                        self.config.last_transmission_id = Some(started.transmission_id);
                        let _ = config::save(&self.config);

                        let app_name = started.active.app_name.clone();
                        let transmission_name = started.active.transmission_name.clone();
                        let frame_bytes = started.active.frame_bytes;
                        self.active = Some(started.active);
                        self.api_error = false;
                        self.api_status = "Transmitiendo.".to_string();
                        self.screen = Screen::Streaming;
                        self.log(format!(
                            "Publicando «{}» en «{}» (16 kHz mono, tramas de {} bytes).",
                            app_name, transmission_name, frame_bytes
                        ));
                    }
                    Err(err) => {
                        self.api_error = true;
                        self.api_status = format!("No se pudo iniciar la captura: {err}");
                        self.log(self.api_status.clone());
                    }
                }
            }
        }
    }

    fn poll(&mut self) {
        while let Ok(result) = self.apps_rx.try_recv() {
            match result {
                Ok(apps) => self.apply_apps(apps),
                Err(err) => self.log(format!("No se pudo listar los programas: {err}")),
            }
        }
        while let Ok(event) = self.events_rx.try_recv() {
            self.log(event);
        }
        while let Ok(event) = self.api_rx.try_recv() {
            self.handle_api_event(event);
        }

        if self.active.is_none()
            && let Some(session) = &self.session
            && session.is_expired()
        {
            self.session = None;
            self.transmissions.clear();
            self.selected_transmission = None;
            self.api_status = "La sesión expiró. Inicia sesión de nuevo.".to_string();
            self.api_error = true;
            self.screen = Screen::Login;
        }

        let status = transport::snapshot(&self.net);
        if self.active.is_some() && status.fatal {
            let reason = status.detail.clone();
            self.stop_stream();
            self.log(format!("La transmisión se detuvo: {reason}"));
            self.api_status = format!("La transmisión se detuvo: {reason}");
            self.api_error = true;
            self.screen = Screen::Source;
        }

        if self.screen == Screen::Login && self.session.is_some() && self.active.is_none() {
            self.screen = Screen::Transmissions;
        }
        if self.screen != Screen::Login && self.session.is_none() && self.active.is_none() {
            self.screen = Screen::Login;
        }
        if self.screen == Screen::Streaming && self.active.is_none() {
            self.screen = Screen::Source;
        }
        if self.screen == Screen::Source && self.selected_transmission.is_none() {
            self.screen = Screen::Transmissions;
        }
    }

    fn handle_action(&mut self, action: Option<Action>) {
        match action {
            Some(Action::Login) => self.spawn_login(),
            Some(Action::Logout) => {
                self.logout();
                if self.session.is_none() {
                    self.screen = Screen::Login;
                }
            }
            Some(Action::RefreshTransmissions) => self.spawn_refresh_transmissions(),
            Some(Action::Continue) => {
                let valid = self
                    .selected_transmission
                    .and_then(|id| self.transmissions.iter().find(|item| item.id == id))
                    .map(|item| item.rust_audio_enabled)
                    .unwrap_or(false);
                if valid {
                    self.api_error = false;
                    self.api_status = "Elige el origen del audio.".to_string();
                    self.screen = Screen::Source;
                } else {
                    self.api_status = "Selecciona una transmisión habilitada.".to_string();
                    self.api_error = true;
                }
            }
            Some(Action::Back) => {
                self.screen = Screen::Transmissions;
            }
            Some(Action::RefreshApps) => {
                let _ = self.refresh_tx.try_send(());
            }
            Some(Action::Start) => self.request_start(),
            Some(Action::Stop) => {
                self.stop_stream();
                self.screen = Screen::Source;
            }
            None => {}
        }
    }

    fn ui_header(&self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.heading(egui::RichText::new("NHTV Audio Redirect").strong());
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new("audio de una app · transmisión NHTV")
                    .weak()
                    .small(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (color, text) = if self.active.is_some() {
                    (egui::Color32::from_rgb(80, 220, 125), "En vivo")
                } else if self.api_busy {
                    (egui::Color32::from_rgb(235, 180, 80), "Procesando…")
                } else {
                    (egui::Color32::GRAY, "Detenido")
                };
                ui.colored_label(color, text);

                let step = match self.screen {
                    Screen::Login => "Paso 1 · Iniciar sesión",
                    Screen::Transmissions => "Paso 2 · Transmisión",
                    Screen::Source => "Paso 3 · Origen del audio",
                    Screen::Streaming => "Paso 4 · En vivo",
                };
                ui.add_space(12.0);
                ui.label(egui::RichText::new(step).small().weak());

                if let Some(session) = &self.session {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new(&session.email).small().weak());
                }
            });
        });
        ui.add_space(8.0);
    }

    fn ui_login(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        let mut email = self.email.clone();
        let mut password = self.password.clone();
        let mut show_password = self.show_password;

        ui.vertical_centered(|ui| {
            ui.add_space(46.0);
            ui.heading(egui::RichText::new("NHTV Audio Redirect").size(26.0));
            ui.label(
                egui::RichText::new("Publica el audio de una app en tu transmisión de NHTV").weak(),
            );
            ui.add_space(24.0);

            egui::Frame::group(ui.style())
                .inner_margin(egui::Margin::same(18))
                .show(ui, |ui| {
                    ui.set_width(380.0);
                    ui.heading("Iniciar sesión");
                    ui.label(
                        egui::RichText::new(
                            "Cuenta de administrador. La contraseña y los tokens no se guardan.",
                        )
                        .small()
                        .weak(),
                    );
                    ui.add_space(12.0);

                    ui.label("Email");
                    ui.add(
                        egui::TextEdit::singleline(&mut email)
                            .hint_text("admin@ejemplo.com")
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(6.0);
                    ui.label("Contraseña");
                    ui.horizontal(|ui| {
                        let width = (ui.available_width() - 60.0).max(120.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut password)
                                .password(!show_password)
                                .hint_text("no se guarda")
                                .desired_width(width),
                        );
                        ui.checkbox(&mut show_password, "ver");
                    });

                    ui.add_space(14.0);
                    let can_login =
                        !self.api_busy && !email.trim().is_empty() && !password.is_empty();
                    if ui
                        .add_enabled(
                            can_login,
                            egui::Button::new(egui::RichText::new("Iniciar sesión").strong())
                                .min_size(egui::vec2(ui.available_width(), 34.0)),
                        )
                        .clicked()
                    {
                        action = Some(Action::Login);
                    }

                    ui.add_space(10.0);
                    if self.api_busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(egui::RichText::new(&self.api_status).small());
                        });
                    } else if self.api_error {
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 110, 110),
                            egui::RichText::new(&self.api_status).small(),
                        );
                    } else {
                        ui.label(egui::RichText::new(&self.api_status).small().weak());
                    }
                });
        });

        self.email = email;
        self.password = password;
        self.show_password = show_password;
        action
    }

    fn ui_transmissions(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        let mut new_selection = None;

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.heading("Elige la transmisión");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.api_busy && self.active.is_none(),
                        egui::Button::new("Cerrar sesión"),
                    )
                    .clicked()
                {
                    action = Some(Action::Logout);
                }
                if ui
                    .add_enabled(
                        !self.api_busy && self.active.is_none(),
                        egui::Button::new("Actualizar"),
                    )
                    .clicked()
                {
                    action = Some(Action::RefreshTransmissions);
                }
            });
        });
        if let Some(session) = &self.session {
            ui.label(
                egui::RichText::new(format!(
                    "Sesión: {} · {}",
                    session.email,
                    format_remaining(session.remaining())
                ))
                .small()
                .weak(),
            );
        }
        ui.label(
            egui::RichText::new(
                "Solo se puede emitir en transmisiones en vivo con «audio Rust» habilitado.",
            )
            .small()
            .weak(),
        );
        ui.add_space(10.0);

        if self.api_busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new(&self.api_status).small());
            });
        } else if self.api_error {
            ui.colored_label(
                egui::Color32::from_rgb(235, 110, 110),
                egui::RichText::new(&self.api_status).small(),
            );
        }

        if self.transmissions.is_empty() {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(
                    "No hay transmisiones en vivo. Inicia una en el panel de NHTV y pulsa Actualizar.",
                )
                .weak(),
            );
        } else {
            let max_height = (ui.available_height() - 110.0).max(140.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height(max_height)
                .show(ui, |ui| {
                    for transmission in &self.transmissions {
                        let selected = self.selected_transmission == Some(transmission.id);
                        let enabled = transmission.rust_audio_enabled;
                        let marker = if transmission.rust_audio_enabled {
                            "[ON]"
                        } else {
                            "[OFF]"
                        };
                        let label = format!("{marker}  {}", transmission.name);
                        if ui
                            .add_enabled(
                                enabled,
                                egui::Button::selectable(
                                    selected,
                                    egui::RichText::new(label).size(16.0),
                                )
                                .min_size(egui::vec2(ui.available_width(), 38.0)),
                            )
                            .clicked()
                        {
                            new_selection = Some(transmission.id);
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!("#{}", transmission.id))
                                    .small()
                                    .weak(),
                            );
                            if transmission.rust_audio_enabled {
                                ui.colored_label(
                                    egui::Color32::from_rgb(80, 220, 125),
                                    "audio Rust habilitado",
                                );
                            } else {
                                ui.colored_label(
                                    egui::Color32::from_rgb(235, 180, 80),
                                    "audio Rust OFF",
                                );
                            }
                        });
                        ui.add_space(6.0);
                    }
                });
        }

        ui.add_space(12.0);
        let can_continue = self
            .selected_transmission
            .and_then(|id| self.transmissions.iter().find(|item| item.id == id))
            .map(|item| item.rust_audio_enabled)
            .unwrap_or(false);
        if ui
            .add_enabled(
                can_continue && !self.api_busy,
                egui::Button::new(egui::RichText::new("Continuar").strong())
                    .min_size(egui::vec2(170.0, 36.0)),
            )
            .clicked()
        {
            action = Some(Action::Continue);
        }

        if let Some(id) = new_selection {
            self.selected_transmission = Some(id);
            self.config.last_transmission_id = Some(id);
            let _ = config::save(&self.config);
        }

        action
    }

    fn ui_source(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;
        let mut new_app = None;

        let transmission_name = self
            .selected_transmission
            .and_then(|id| self.transmissions.iter().find(|item| item.id == id))
            .map(|item| item.name.clone())
            .unwrap_or_else(|| "—".to_string());

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.api_busy, egui::Button::new("Volver"))
                .clicked()
            {
                action = Some(Action::Back);
            }
            ui.heading("¿De dónde sale el audio?");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.api_busy && self.active.is_none(),
                        egui::Button::new("Cerrar sesión"),
                    )
                    .clicked()
                {
                    action = Some(Action::Logout);
                }
                if ui
                    .add_enabled(!self.api_busy, egui::Button::new("Actualizar"))
                    .clicked()
                {
                    action = Some(Action::RefreshApps);
                }
            });
        });
        ui.label(
            egui::RichText::new(format!("Transmisión: {transmission_name}"))
                .small()
                .weak(),
        );
        ui.label(
            egui::RichText::new(
                "Elige el programa que está reproduciendo el audio (por ejemplo, Discord).",
            )
            .small()
            .weak(),
        );
        ui.add_space(10.0);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height(240.0)
                .show(ui, |ui| {
                    if self.apps.is_empty() {
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(
                                "No hay aplicaciones con audio. Abre Discord y entra en una llamada.",
                            )
                            .weak(),
                        );
                        return;
                    }
                    for app in &self.apps {
                        let selected = self.selected_app.as_deref() == Some(app.key().as_str());
                        if ui
                            .add_enabled(
                                !self.api_busy,
                                egui::Button::selectable(
                                    selected,
                                    egui::RichText::new(&app.name).size(16.0),
                                )
                                .min_size(egui::vec2(ui.available_width(), 36.0)),
                            )
                            .clicked()
                        {
                            new_app = Some(app.key());
                        }
                        ui.horizontal(|ui| {
                            if app.active {
                                ui.colored_label(
                                    egui::Color32::from_rgb(80, 220, 125),
                                    "activo",
                                );
                            }
                            if !app.detail.is_empty() {
                                ui.label(egui::RichText::new(&app.detail).small().weak());
                            }
                        });
                        ui.add_space(4.0);
                    }
                });
        });

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let can_start = self.selected_app.is_some() && !self.api_busy;
            if ui
                .add_enabled(
                    can_start,
                    egui::Button::new(egui::RichText::new("Iniciar transmisión").strong())
                        .fill(egui::Color32::from_rgb(40, 110, 70))
                        .min_size(egui::vec2(210.0, 38.0)),
                )
                .clicked()
            {
                action = Some(Action::Start);
            }

            if self.api_busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new(&self.api_status).small());
                });
            } else if self.api_error {
                ui.colored_label(
                    egui::Color32::from_rgb(235, 110, 110),
                    egui::RichText::new(&self.api_status).small(),
                );
            }
        });

        if let Some(key) = new_app {
            self.selected_app = Some(key);
        }

        self.ui_log(ui);
        action
    }

    fn ui_streaming(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let mut action = None;

        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.heading("Transmitiendo en vivo");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        self.active.is_some(),
                        egui::Button::new(egui::RichText::new("Detener").strong())
                            .min_size(egui::vec2(130.0, 34.0)),
                    )
                    .clicked()
                {
                    action = Some(Action::Stop);
                }
            });
        });

        if let Some(active) = &self.active {
            ui.label(
                egui::RichText::new(format!(
                    "«{}» · «{}» · {}",
                    active.app_name,
                    active.transmission_name,
                    format_duration(active.started.elapsed())
                ))
                .size(15.0),
            );
        }

        if let Some(session) = &self.session
            && session.is_expired()
        {
            ui.colored_label(
                egui::Color32::from_rgb(235, 180, 80),
                egui::RichText::new(
                    "La sesión de administrador expiró; el audio en curso sigue. Al detenerlo tendrás que iniciar sesión de nuevo.",
                )
                .small(),
            );
        }

        ui.add_space(12.0);
        let status = transport::snapshot(&self.net);
        let dot_color = if status.connected {
            egui::Color32::from_rgb(80, 220, 125)
        } else {
            egui::Color32::from_rgb(235, 180, 80)
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(dot_color, &status.detail);
            ui.separator();
            ui.label(format!("Enviado: {}", human_bytes(status.sent_bytes)));
            ui.label(format!("{} tramas", status.sent_frames));
            ui.label(format!("búfer: {}", status.queued_frames));
        });
        if status.dropped_frames > 0 || status.underruns > 0 {
            ui.horizontal_wrapped(|ui| {
                if status.dropped_frames > 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(235, 180, 80),
                        format!("{} tramas descartadas", status.dropped_frames),
                    );
                }
                if status.underruns > 0 {
                    ui.colored_label(
                        egui::Color32::from_rgb(235, 180, 80),
                        format!("{} huecos rellenados con silencio", status.underruns),
                    );
                }
            });
        }
        if let Some(active) = &self.active {
            let converter_drops = active.stats.frames_dropped.load(Ordering::Relaxed);
            if converter_drops > 0 {
                ui.colored_label(
                    egui::Color32::from_rgb(235, 180, 80),
                    format!("Conversor: {converter_drops} tramas descartadas"),
                );
            }
        }
        if let Some(active) = &self.active {
            ui.label(
                egui::RichText::new(format!(
                    "PCM S16LE · 16 kHz · mono · tramas de {} ms ({} bytes)",
                    active.frame_duration_ms, active.frame_bytes
                ))
                .small()
                .weak(),
            );
        }

        ui.add_space(10.0);
        let level = audio::load_level(&self.meter);
        ui.add(
            egui::ProgressBar::new(level)
                .show_percentage()
                .desired_height(16.0),
        );
        ui.label(
            egui::RichText::new("Nivel de audio capturado")
                .small()
                .weak(),
        );

        self.ui_log(ui);
        action
    }

    fn ui_log(&self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.separator();
        let height = (ui.available_height() - 6.0).clamp(60.0, 150.0);
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .max_height(height)
            .show(ui, |ui| {
                if self.log.is_empty() {
                    ui.label(egui::RichText::new("Sin eventos todavía.").weak());
                }
                for line in &self.log {
                    ui.monospace(line);
                }
            });
    }
}

fn run_stream_start(data: StreamStart) -> Result<StartedStream, String> {
    let StreamStart {
        app,
        transmission_name,
        transmission_id,
        endpoint,
        ingest_token,
        frame_bytes,
        frame_duration_ms,
        events,
    } = data;

    let (chunk_tx, chunk_rx) = bounded(64);
    let (frame_tx, frame_rx) = bounded(32);
    let meter: LevelMeter = Arc::new(AtomicU32::new(0f32.to_bits()));
    let stop = Arc::new(AtomicBool::new(false));

    let mut capture = match audio::start_capture(&app, chunk_tx, meter.clone()) {
        Ok(capture) => capture,
        Err(err) => {
            return Err(format!("No se pudo capturar el audio local: {err:#}"));
        }
    };

    let stats = Arc::new(audio::PipelineStats::default());
    let converter = match audio::spawn_converter(
        chunk_rx,
        frame_tx,
        stop.clone(),
        frame_bytes,
        stats.clone(),
    ) {
        Ok(handle) => handle,
        Err(err) => {
            capture.stop();
            return Err(format!("No se pudo crear el conversor de audio: {err}"));
        }
    };

    let status = Arc::new(Mutex::new(NetStatus::default()));
    let net = transport::spawn(
        endpoint,
        ingest_token,
        frame_bytes,
        Duration::from_millis(frame_duration_ms as u64),
        frame_rx,
        stop.clone(),
        status.clone(),
        events,
    );

    let active = ActiveCapture {
        session: Some(capture),
        converter: Some(converter),
        net: Some(net),
        stop,
        meter: meter.clone(),
        app_name: app.name.clone(),
        transmission_name: transmission_name.clone(),
        started: Instant::now(),
        stats,
        frame_bytes,
        frame_duration_ms,
    };

    Ok(StartedStream {
        active,
        status,
        meter,
        transmission_id,
    })
}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        self.poll();

        egui::Panel::top("header").show(root, |ui| self.ui_header(ui));

        let response = egui::CentralPanel::default().show(root, |ui| match self.screen {
            Screen::Login => self.ui_login(ui),
            Screen::Transmissions => self.ui_transmissions(ui),
            Screen::Source => self.ui_source(ui),
            Screen::Streaming => self.ui_streaming(ui),
        });

        self.handle_action(response.inner);
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}

fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn format_remaining(duration: Duration) -> String {
    let secs = duration.as_secs();
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    if duration.is_zero() {
        "Sesión expirada".to_string()
    } else if hours > 0 {
        format!("{hours} h {minutes} min de sesión")
    } else {
        format!("{minutes} min de sesión")
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
