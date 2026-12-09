# Contexto técnico — NHTV Audio Redirect

- **Repositorio:** https://github.com/wmcarlosv/redirect-audio-to-nhtv
- **Versión actual:** 0.1.1
- **Fecha de esta revisión:** 2026-12-08
- **Objetivo:** aplicación de escritorio en Rust que captura el audio de una
  aplicación local (por ejemplo, Discord), lo convierte al formato de NHTV y lo
  publica en una transmisión en vivo mediante WebSocket seguro.
- **Plataformas:** Linux (X11/Wayland, PipeWire o PulseAudio) y Windows 10
  2004+ / Windows 11 (x86-64).

## Estado actual

- **Linux:** probado de punta a punta contra la API real de NHTV
  (login → listado → `/start` → WebSocket → PCM 16 kHz mono).
- **Windows:** build 0.1.1 con correcciones para el cierre al iniciar la captura;
  pendiente de confirmación en el equipo Windows del tester. Incluye log de
  diagnóstico de WASAPI.
- **Backend de NHTV:** entrega y acepta el PCM correctamente, pero el buffer de
  ingest se llena/descarta y los oyentes resincronizan; hay un prompt de
  seguimiento en `docs/backend-followup.md`.
- **API:** `/start` devuelve el `websocket_url` con el esquema duplicado
  (`wss://hostwss://host/...`); el cliente lo normaliza. Pendiente corregirlo en
  el servidor.

## Arquitectura general

```
┌────────────────────────────┐
│ App local (Discord/Chrome) │
└─────────────┬──────────────┘
              │ audio del proceso
   ┌──────────┴───────────┐
   │ Captura por SO       │
   │ Linux: pactl/parec   │  null sink + loopback
   │ Windows: WASAPI      │  process loopback
   └──────────┬───────────┘
              │ PCM S16LE 48 kHz estéreo
   ┌──────────┴───────────┐
   │ Pcm16kMonoFramer     │  downmix L/R + 48k→16k
   │                      │  tramas de frame_bytes
   └──────────┬───────────┘
              │ PCM S16LE 16 kHz mono (640 B = 20 ms)
   ┌──────────┴───────────┐
   │ Transport WebSocket  │  prebuffer 3 tramas,
   │                      │  cadencia fija, cola ~1 s
   └──────────┬───────────┘
              │ WSS + Authorization: Bearer ingest_token
   ┌──────────┴───────────┐
   │ NHTV (relay/playout) │
   └──────────────────────┘
```

## Flujo funcional/UI

La interfaz es un asistente de cuatro pantallas:

1. **Login:** email y contraseña de administrador de NHTV. La contraseña no se
   guarda; solo vive en memoria hasta el login.
2. **Elegir transmisión:** `GET /api/rust-audio/transmissions`. Solo se puede
   continuar con una transmisión en vivo y `rust_audio_enabled = true`.
3. **¿De dónde sale el audio?:** lista local de programas con audio (Discord,
   Chrome, etc.) y botón para iniciar.
4. **En vivo:** estado del WebSocket, tramas enviadas, búfer, descartes,
   underruns, nivel y botón Detener.

El arranque de la captura (WASAPI en Windows) se ejecuta en un hilo aparte desde
la v0.1.1 para que la UI no se congele y los errores se muestren en pantalla.

## Módulos y archivos

| Archivo | Responsabilidad |
|---|---|
| `src/main.rs` | Arranque, CLI de diagnóstico, subsistema GUI de Windows, panic log |
| `src/app.rs` | UI egui, asistente de pantallas, estado, workers de API/captura |
| `src/nhtv.rs` | Cliente HTTP de NHTV: login, listado, `/start`, normalización de URL |
| `src/transport.rs` | WebSocket WSS, token en cabecera, búfer de jitter y cadencia |
| `src/config.rs` | Configuración no sensible (email, última app/transmisión) |
| `src/audio/mod.rs` | Tipos comunes, medidor de nivel, estadísticas del pipeline |
| `src/audio/convert.rs` | 48 kHz estéreo → 16 kHz mono y tramas de `frame_bytes` |
| `src/audio/linux.rs` | Captura PulseAudio/PipeWire con `pactl` y `parec` |
| `src/audio/windows.rs` | WASAPI process loopback y conversión a 48 kHz estéreo |
| `examples/ws_sink.rs` | Receptor WebSocket de PCM para diagnóstico local |
| `examples/ws_probe.rs` | Sonda de handshake/mensajes WebSocket |
| `docs/backend-prompt.md` | Prompt original para el backend |
| `docs/backend-followup.md` | Verificación y prompt de corrección del backend |

## API de NHTV

Base: `https://www.nhtv.live`

| Método | Ruta | Auth | Respuesta |
|---|---|---|---|
| POST | `/api/rust-audio/session` | JSON email/password | `access_token` (8 h), `expires_in`, `token_type` |
| GET | `/api/rust-audio/transmissions` | Bearer access_token | `transmissions[]` con `id`, `name`, `rust_audio_enabled`, `rust_audio_ingest` |
| POST | `/api/rust-audio/transmissions/{id}/start` | Bearer access_token | `websocket_url`, `ingest_token` (12 h), `frame_bytes=640`, `frame_samples=320`, `frame_duration_ms=20`, `sample_rate=16000`, `channels=1`, `format=pcm_s16le`, `max_frame_bytes` |
| GET | `/api/rust-audio/transmissions/{id}/metrics` | Bearer access_token | métricas de ingest y colas de oyentes |
| WS | `websocket_url` | `Authorization: Bearer ingest_token` | tramas binarias PCM |

- El WebSocket **no** recibe JSON, cabecera WAV ni bytes de narrador.
- Formato actual: **PCM S16LE, 16 kHz, mono, 640 bytes = 320 muestras = 20 ms**.
  El cliente lee siempre los valores de `/start`; no asume constantes.
- Errores: `401` sesión/token vencido; `403` cuenta no administradora; `409`
  transmisión no en vivo o audio Rust deshabilitado.
- Bug conocido: `websocket_url` duplicado; normalizado en `src/nhtv.rs`.
- El servidor documenta prebuffer de 320 ms y reloj de 20 ms, pero la
  verificación mostró buffer lleno, descartes y resyncs; ver follow-up.

## Pipeline de audio

1. **Captura interna:** PCM S16LE 48 kHz estéreo entrelazado.
2. **Conversión** (`Pcm16kMonoFramer`):
   - downmix: `(L + R) / 2`;
   - 48 kHz → 16 kHz: promedio de 3 muestras (filtro de caja);
   - acumulación en `frame_bytes` (hoy 640) y emisión de bytes S16LE.
3. **Transporte**:
   - prebuffer de 3 tramas (60 ms con 20 ms por trama);
   - envío a cadencia fija `frame_duration_ms`;
   - cola máxima ~1 s (8–64 tramas según el tamaño);
   - si la cola se vacía, envía silencio y cuenta `underrun`;
   - si se llena, descarta lo más antiguo y cuenta `dropped_frames`;
   - lee mensajes de control TLS cada 5 s y hace ping cada 15 s.
4. **Métricas en pantalla:** bytes, tramas, búfer, descartes del transporte,
   underruns y descartes del conversor.

## Linux

- `list_apps`: `pactl list sink-inputs`, agrupa por `application.name` (o binario
  y PID como fallback).
- `start_capture`:
  1. crea un `module-null-sink` único;
  2. carga `module-loopback` desde el monitor del null sink al altavoz por
     defecto;
  3. mueve los sink-inputs de la app al null sink;
  4. ejecuta `parec --format=s16le --rate=48000 --channels=2 --raw` sobre el
     monitor;
  5. un hilo monitor mueve streams nuevos de la app cada 1 s;
  6. al detener, restaura los streams, descarga los módulos y mata `parec`.
- Requisitos: PipeWire con `pipewire-pulse` o PulseAudio, `pactl`, `parec`,
  `pulseaudio-utils`.
- En las pruebas: 1504 bloques de 20 ms en 30 s (50/s), sin pérdidas.

## Windows

- Captura con **WASAPI process loopback**:
  `ActivateAudioInterfaceAsync` +
  `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` con
  `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
- Listado de apps: `IMMDeviceEnumerator` + `IAudioSessionManager2` sobre el
  endpoint de render por defecto; deduplicación por PID y nombre de proceso.
- Handler COM:
  - implementa `IActivateAudioInterfaceCompletionHandler` **e `IAgileObject`**;
  - el callback solo señaliza; `GetActivateResult` se ejecuta en el hilo de
    captura;
  - el contexto de activación (params, PROPVARIANT, handler y operación) vive en
    un `Box` y se filtra a propósito si hay timeout de 5 s para evitar un
    use-after-free si el callback llega tarde.
- Validaciones:
  - `GetMixFormat` no nulo;
  - canales 1..=64, frecuencia 8–384 kHz, bits 16/24/32, `nBlockAlign` coherente;
  - lectura de campos empaquetados con `read_unaligned`;
  - límite defensivo de tamaño de paquete.
- Logs:
  - `%APPDATA%\nhtv-audio-redirect\audio.log` — pasos de WASAPI;
  - `%APPDATA%\nhtv-audio-redirect\crash.log` — pánicos de Rust.
- Requisito: Windows 10 2004+ o Windows 11. La API oficial de process loopback
  se documenta desde build 20348; en builds anteriores puede no estar disponible.
- Build 0.1.1: corrección del cierre al iniciar captura (ciclo de vida COM +
  UI asíncrona); pendiente de confirmación en hardware real.

## Configuración y seguridad

- Configuración en:
  - Linux: `~/.config/nhtv-audio-redirect/config.json`
  - Windows: `%APPDATA%\nhtv-audio-redirect\config.json`
- Solo se guardan `email`, `last_app` y `last_transmission_id`.
- **Nunca** se guardan la contraseña, `access_token` ni `ingest_token`.
- El `ingest_token` viaja en la cabecera del handshake WebSocket, no en la URL.
- HTTPS/WSS obligatorio. No se loguean credenciales ni tokens.
- Las credenciales usadas en pruebas no forman parte del repositorio.

## Compilación y ejecución

### Linux

```bash
sudo apt install build-essential pkg-config libssl-dev \
  pulseaudio-utils libxkbcommon0 libgl1 pipewire pipewire-pulse
cargo build --release
./target/release/redirect-audio-nhtv
```

### Windows (MSVC, nativo)

```powershell
rustup default stable-msvc
cargo build --release
.\target\release\redirect-audio-nhtv.exe
```

### Windows desde Linux (GNU, para el ZIP portable)

```bash
sudo apt install gcc-mingw-w64-x86-64 binutils-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
RUSTFLAGS='-C target-feature=+crt-static' \
  cargo build --release --target x86_64-pc-windows-gnu
# target/x86_64-pc-windows-gnu/release/redirect-audio-nhtv.exe
```

El build GNU con `crt-static` no requiere `libgcc_s_seh-1.dll` ni
`libwinpthread-1.dll`; solo DLLs del sistema. El release usa subsistema Windows
GUI (sin consola).

## Pruebas y verificación realizadas

- `cargo test`: 6 tests del conversor y de la normalización de URL.
- API real: login 200, una transmisión, `/start` 200.
- Prueba sintética de 12 s con 640 bytes/20 ms:
  - cliente: 560 tramas / 358.400 bytes, 0 descartes, 0 underruns;
  - servidor: recibió 560 tramas, 0 inválidas, 0 underruns, pero buffer hasta
    44–50 tramas, +155 descartes y oyentes con miles de `dropped_chunks` y
    cientos de `resyncs` (métricas acumuladas/agregadas).
- Red medida: 0 % pérdida, RTT ~222 ms, jitter ~35 ms.
- Captura Linux: 1504 bloques/30 s, sin pérdidas.
- Windows: compilación MSVC/GNU, PE32+ x64 GUI, solo DLLs del sistema; Wine
  arranca la GUI pero no implementa WASAPI (`0x80004001`), por lo que la captura
  real debe probarse en Windows.

## Problemas conocidos / próximos pasos

1. **Backend:** el jitter buffer de ingest se llena y descarta; el playout debe
   drenar a 50 fps y estabilizarse en ~16 tramas; revisar colas de oyentes.
   Ver `docs/backend-followup.md`.
2. **API:** corregir `websocket_url` duplicado.
3. **Windows:** confirmar v0.1.1 en el equipo del tester; si falla, revisar
   `audio.log` + `crash.log` + `winver`. Si la build no soporta process loopback,
   valorar fallback al dispositivo de salida completo o cable virtual.
4. **Opcional:** botón para llamar a `/stop`; Opus si el backend lo añade;
   instaladores `.msi`/`.deb`/AppImage y CI.

## Comandos de diagnóstico

```bash
# Linux
./target/release/redirect-audio-nhtv --list
./target/release/redirect-audio-nhtv --capture-test Discord 10

# Con credenciales en variables de entorno (no en argv)
export NHTV_EMAIL='...'
read -r -s -p 'Password: ' NHTV_PASSWORD; echo; export NHTV_PASSWORD
./target/release/redirect-audio-nhtv --nhtv-test 1 10
./target/release/redirect-audio-nhtv --nhtv-publish Discord 1 10
unset NHTV_PASSWORD
```

- `--nhtv-test`: tono sintético 440 Hz, sin captura local.
- `--nhtv-publish`: captura local → conversión → publicación.

## Notas de seguridad para colaboradores

- No commitear `.env`, configuraciones locales ni archivos de `dist/`.
- No imprimir tokens ni contraseñas en logs, issues o PRs.
- Si se comparte un token de GitHub o credenciales de NHTV por un canal
  inseguro, revocarlo/rotarlo después de usarlo.
