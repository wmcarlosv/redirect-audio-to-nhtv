# NHTV Audio Redirect

Aplicación de escritorio en Rust que captura el audio de **una aplicación local**
(por ejemplo, Discord) y lo publica en una **transmisión en vivo de NHTV**,
autenticándose como administrador y usando el endpoint de audio protegido.

![Interfaz de NHTV Audio Redirect](docs/screenshot.png)

## Estado

- **Linux:** implementado y probado de punta a punta contra la API real de NHTV
  (login → listado → `/start` → WebSocket → PCM 16 kHz mono).
- **Windows:** implementado con WASAPI *process loopback*. La build 0.1.1
  corrige un cierre al iniciar la captura (ciclo de vida del callback COM y
  arranque en segundo plano) y escribe trazas en
  `%APPDATA%\nhtv-audio-redirect\audio.log`; falta confirmarlo en el equipo
  Windows del tester.

## Flujo de uso

1. En el panel de NHTV: inicia la transmisión y abre **Probar**.
2. Activa **Habilitar audio de la app Rust** (solo funciona con la transmisión en vivo).
3. En la app: escribe el **email y la contraseña de administrador** y pulsa
   **Iniciar sesión**. La contraseña no se guarda.
4. Selecciona la **transmisión** (solo aparecen habilitadas las que tienen audio Rust ON).
5. Selecciona el **programa local** que quieres capturar (Discord).
6. Pulsa **Iniciar transmisión**.
7. **Detener** cierra el WebSocket y deja de enviar audio. Para apagar también la
   entrada pública, usa el interruptor del panel de NHTV o llama a
   `POST /api/rust-audio/transmissions/{id}/stop`.

## Cómo funciona

- **Captura local**
  - Windows: WASAPI *process loopback* (`ActivateAudioInterfaceAsync` con el árbol
    de procesos); no requiere cable virtual.
  - Linux: `pactl` + `parec`; mueve los streams de la app a un *null sink* y
    captura su monitor, con un `module-loopback` para seguir oyéndolo. Al detener
    restaura el stream y descarga los módulos.
- **Conversión:** captura interna 48 kHz estéreo S16 → **16 kHz mono S16LE**.
  Se promedia L/R y se remuestrea 48k→16k; se acumulan tramas de exactamente
  `frame_bytes`. La API actual devuelve **640 bytes = 320 muestras = 20 ms**;
  el cliente usa siempre los valores de `/start`, no constantes.
- **Publicación:** WebSocket al `websocket_url` devuelto por `/start`, con
  `Authorization: Bearer <ingest_token>` en el handshake. Solo se envían frames
  binarios PCM; nada de JSON, cabecera WAV ni bytes de narrador.
- **Búfer de entrega:** el transporte acumula 3 tramas (60 ms con el formato
  actual de 20 ms; 384 ms si el servidor volviera a 128 ms) antes de emitir y
  luego envía a cadencia fija (`frame_duration_ms`), no en ráfagas. Mantiene
  como máximo ~1 s de cola; si se llena descarta lo más antiguo y, si se vacía,
  envía silencio para no dejar al servidor sin datos. Las lecturas de control
  TLS se hacen cada 5 s para no frenar el envío.

### Diagnóstico medido

- Captura local: 1504 bloques de 20 ms en 30 s (50/s), sin pérdidas.
- Prueba sintética de 12 s con 640 bytes/20 ms: el cliente envió **560 tramas /
  358.400 bytes**, con **0 descartes y 0 underruns**; el servidor recibió las
  560 tramas, 0 inválidas y 0 underruns de ingest.
- Red: 0 % de pérdida de paquetes, RTT medio ~222 ms, jitter ~35 ms.
- **Pendiente en el backend:** el buffer de ingest se llena hasta el tope de 50
  tramas (1 s), descarta frames y los oyentes acumulan drops/resyncs. Ver
  [`docs/backend-followup.md`](docs/backend-followup.md). Si se oyen cortes, el
  cliente ya no es el origen.

## Requisitos

### Linux

```bash
sudo apt install build-essential pkg-config libssl-dev \
  pulseaudio-utils libxkbcommon0 libgl1 pipewire pipewire-pulse
```

- PipeWire con `pipewire-pulse` (recomendado) o PulseAudio.
- `pactl` y `parec` (`pulseaudio-utils`).
- Sesión X11/Wayland y OpenGL para la GUI.
- `pkg-config` y `libssl-dev` solo para compilar (TLS nativo).

### Windows

- Windows 11 o Windows 10 2004+ (build 19041). La doc oficial de process loopback
  habla de build 20348; en versiones anteriores la API puede no estar disponible.
- Rust con toolchain MSVC y Visual Studio Build Tools (C++).
- TLS vía Schannel (nativo), sin OpenSSL.
- La build 0.1.1 escribe trazas de WASAPI en
  `%APPDATA%\nhtv-audio-redirect\audio.log` y los pánicos en `crash.log`. Si la
  captura falla, envía ambos archivos junto con el resultado de `winver`.

## Guía de ejecución detallada

### Opción rápida: ZIP portable para Windows

1. Descomprime `NHTV-Audio-Redirect-Windows-x64-v0.1.1.zip`.
2. Ejecuta `NHTV-Audio-Redirect.exe`.
   - SmartScreen: **Más información → Ejecutar de todas formas** (no está
     firmado).
3. Requisitos: **Windows 10 2004+ / Windows 11, x64**. No hace falta instalar
   Rust.
4. Si la captura falla o la app se cierra, revisa:
   - `%APPDATA%\nhtv-audio-redirect\audio.log` (pasos de WASAPI),
   - `%APPDATA%\nhtv-audio-redirect\crash.log` (pánicos).
   Borra `audio.log` antes de reproducir para tener un intento limpio y envía
   ambos archivos junto con la salida de `winver`.
5. La app es portable; no hay instalador ni firma digital.

### Linux: instalar dependencias

```bash
sudo apt update
sudo apt install build-essential pkg-config libssl-dev \
  pulseaudio-utils libxkbcommon0 libgl1 pipewire pipewire-pulse
```

- Necesitas **PipeWire con `pipewire-pulse`** (recomendado) o PulseAudio.
- Comprueba que el servidor de audio responde:

```bash
pactl info
pactl list short sinks
```

- Si `pactl` falla o no hay sinks, la app no podrá enumerar ni capturar audio.

### Linux: compilar y ejecutar

```bash
git clone https://github.com/wmcarlosv/redirect-audio-to-nhtv.git
cd redirect-audio-to-nhtv
cargo build --release
./target/release/redirect-audio-nhtv
```

- Para desarrollo: `cargo run` (mantiene consola y backtrace).
- La GUI necesita X11 o Wayland y OpenGL. Si estás por SSH:
  `ssh -X usuario@equipo` y luego ejecuta el binario.
- Si la ventana no aparece, revisa `echo $DISPLAY` y los logs de la consola.

### Linux: primera transmisión

1. Abre Discord y entra en una llamada, o reproduce audio en la app que quieras
   capturar.
2. Abre NHTV Audio Redirect e inicia sesión con la cuenta de administrador.
3. Selecciona la transmisión que esté **en vivo** y con **audio Rust ON**.
4. Elige **Discord** en la pantalla "¿De dónde sale el audio?".
5. Pulsa **Iniciar transmisión** y comprueba el medidor y el estado "En vivo".
6. **Detener** cierra el WebSocket y restaura el audio de Discord a su sink
   original.

Diagnóstico sin GUI:

```bash
# Lista de apps locales con audio
./target/release/redirect-audio-nhtv --list

# Captura real de Discord durante 10 s (mueve y restaura el stream)
./target/release/redirect-audio-nhtv --capture-test Discord 10
```

`--capture-test` es útil si no ves nivel en la GUI: confirma si el problema está
en la captura local o en la red.

### Windows: compilar con MSVC (nativo)

1. Instala Rust con toolchain MSVC:

   ```powershell
   rustup default stable-msvc
   ```

2. Instala **Visual Studio Build Tools** con la carga de trabajo
   "Desarrollo para el escritorio con C++".
3. Compila y ejecuta:

   ```powershell
   cargo build --release
   .\target\release\redirect-audio-nhtv.exe
   ```

- Requisitos: **Windows 10 2004+ / Windows 11, x64**.
- La captura usa WASAPI process loopback; en Windows 10 anteriores a 2004 no
  está disponible.
- El binario de release usa subsistema GUI: no abre consola. Los diagnósticos van
  a `%APPDATA%\nhtv-audio-redirect`.

### Windows: compilar desde Linux (GNU) para el ZIP

```bash
sudo apt install gcc-mingw-w64-x86-64 binutils-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu

RUSTFLAGS='-C target-feature=+crt-static' \
  cargo build --release --target x86_64-pc-windows-gnu
```

- Salida:
  `target/x86_64-pc-windows-gnu/release/redirect-audio-nhtv.exe`.
- `crt-static` deja un ejecutable sin dependencias de `libgcc_s_seh-1.dll` ni
  `libwinpthread-1.dll`; solo usa DLLs del sistema.
- Para empaquetar: copia el `.exe`, pásale
  `x86_64-w64-mingw32-strip --strip-all`, añade un `LEEME-Windows.txt`, calcula
  `SHA256SUMS.txt` y comprime en ZIP.
- Verifica el PE antes de enviarlo:

  ```bash
  file NHTV-Audio-Redirect.exe
  x86_64-w64-mingw32-objdump -p NHTV-Audio-Redirect.exe | grep -E 'Subsystem|DLL Name'
  ```

### Windows: primera transmisión

1. En el panel de NHTV, inicia la transmisión y activa
   **Habilitar audio de la app Rust**.
2. Abre la app, inicia sesión y selecciona la transmisión.
3. Elige Discord en "¿De dónde sale el audio?".
4. Inicia la transmisión. La captura se activa en segundo plano; si WASAPI no
   responde en unos segundos, la app muestra el error en vez de cerrarse.
5. Si la app se cierra, envía `audio.log`, `crash.log` (si existe) y `winver`.

### Diagnóstico por línea de comandos (credenciales por entorno)

```bash
export NHTV_EMAIL='tu-email@ejemplo.com'
read -r -s -p 'Password NHTV: ' NHTV_PASSWORD; echo
export NHTV_PASSWORD

# Login + /start + tono sintético de 440 Hz, sin captura local
./target/release/redirect-audio-nhtv --nhtv-test 1 10

# Flujo completo: captura local de Discord + conversión + publicación
./target/release/redirect-audio-nhtv --nhtv-publish Discord 1 10

unset NHTV_PASSWORD
```

- `--nhtv-test` sirve para validar API, token de ingesta y WebSocket.
- `--nhtv-publish` valida captura, conversión y envío.
- No pases la contraseña como argumento: usa variables de entorno como arriba.
- El selector puede ser el `id` o el nombre exacto de la transmisión; si se
  omite, se usa la primera habilitada.
- En el **release GUI de Windows** no hay consola; estos comandos están pensados
  para Linux o para una build de depuración.

### Solución de problemas

| Síntoma | Qué revisar |
|---|---|
| No aparece Discord en Linux | Entra en una llamada o reproduce audio; pulsa Actualizar; comprueba `pactl list sink-inputs` |
| `pactl`/`parec` no existen | Instala `pulseaudio-utils` y `pipewire-pulse` (o PulseAudio) |
| No hay nivel de audio | Comprueba que el stream se movió al sink `nhtv_cap_*` y que la app no está muteada |
| Login 401 | Email/contraseña incorrectos o sesión vencida (8 h) |
| 403 | La cuenta no es administradora |
| 409 al iniciar | La transmisión no está en vivo o el audio Rust está desactivado en el panel |
| El WebSocket se cierra | Entrada deshabilitada, transmisión detenida o `ingest_token` vencido; pulsa Iniciar de nuevo |
| Cortes/gaps | El cliente ya envía todo; revisa las métricas del backend y `docs/backend-followup.md` |
| La app se cierra en Windows al iniciar | Usa v0.1.1; envía `audio.log`/`crash.log` + `winver`; Windows 10 <2004 no soporta process loopback |
| La GUI no abre en VM/RDP | Faltan drivers OpenGL 3.2+; usa una máquina física o solicita una build con `wgpu`/DX12 |
| SmartScreen/antivirus | Ejecutable sin firma: "Más información → Ejecutar de todas formas" o añade exclusión |
| `websocket_url` raro | La API lo devuelve duplicado; el cliente lo normaliza; pendiente corregirlo en el backend |

### Desarrollo y verificación

```bash
cargo fmt
cargo clippy --all-targets
cargo test
cargo check --target x86_64-pc-windows-msvc
cargo check --target x86_64-pc-windows-gnu
```

- `cargo test` cubre el conversor 48k→16k y la normalización de la URL.
- La documentación técnica completa está en [`context.md`](context.md).
- La verificación del backend y el prompt de corrección están en
  [`docs/backend-followup.md`](docs/backend-followup.md).

## Configuración persistente

Se guarda **solo información no sensible** en:

- Linux: `~/.config/nhtv-audio-redirect/config.json`
- Windows: `%APPDATA%\nhtv-audio-redirect\config.json`

Campos: `email`, `last_app`, `last_transmission_id`. **La contraseña, el
`access_token` y el `ingest_token` no se escriben en disco ni en el log.**

## API utilizada

Base: `https://www.nhtv.live`

1. **Login de administrador**

   ```http
   POST /api/rust-audio/session
   Content-Type: application/json

   {"email": "...", "password": "..."}
   ```

   Respuesta: `access_token` (8 horas), `token_type`, `expires_in`.

2. **Listar transmisiones**

   ```http
   GET /api/rust-audio/transmissions
   Authorization: Bearer ACCESS_TOKEN
   ```

   Respuesta: `transmissions: [{ id, name, rust_audio_enabled }]`. Solo se puede
   emitir en una transmisión en vivo con `rust_audio_enabled = true`.

3. **Obtener endpoint de audio**

   ```http
   POST /api/rust-audio/transmissions/{id}/start
   Authorization: Bearer ACCESS_TOKEN
   ```

   Respuesta: `websocket_url`, `ingest_token` (12 horas), `frame_bytes`,
   `frame_samples`, `frame_duration_ms`, `format`, `sample_rate`, `channels`.

4. **WebSocket**

   ```http
   GET websocket_url
   Authorization: Bearer INGEST_TOKEN
   ```

   Frames binarios: **PCM S16LE, 16 kHz, mono**, `frame_bytes` por trama
   (hoy **640 bytes = 320 muestras = 20 ms**). Máximo 8 KiB por trama. Sin JSON
   ni cabeceras. El cliente lee `frame_bytes`, `frame_samples`,
   `frame_duration_ms`, `sample_rate`, `channels` y `format` de `/start`.

5. **Telemetría**

   ```http
   GET /api/rust-audio/transmissions/{id}/metrics
   Authorization: Bearer ACCESS_TOKEN
   ```

   Devuelve `ingest` (`frames_received`, `bytes_received`,
   `buffer_frames_current/max`, `underrun_frames`, `dropped_frames`,
   `invalid_frames`, `last_frame_age_ms`) y `listener_queues`. La lista de
   transmisiones incluye un resumen `rust_audio_ingest`. Los contadores de ingest
   son acumulativos entre sesiones; conviene reiniciarlos o exponer un
   `session_id` para verificar una sesión concreta.

Errores habituales: `401` credencial o token vencido; `403` la cuenta no es
administradora; `409` transmisión no en vivo o audio Rust deshabilitado. El
WebSocket se cierra al deshabilitar la entrada, detener la transmisión o vencer
el token de ingesta.

> **Nota sobre la API:** `/start` sigue devolviendo `websocket_url` con el
> esquema duplicado (`wss://hostwss://host/ruta`). El cliente lo normaliza en
> `src/nhtv.rs`; falta corregirlo en el servidor.

## Pruebas por consola

```bash
# Lista apps locales con audio
redirect-audio-nhtv --list

# Comprueba la captura local (sin red)
redirect-audio-nhtv --capture-test Discord 5

# Login + /start + envío de un tono sintético (16 kHz mono)
NHTV_EMAIL='...' NHTV_PASSWORD='...' \
  redirect-audio-nhtv --nhtv-test 1 5

# Flujo completo: captura local + conversión + publicación
NHTV_EMAIL='...' NHTV_PASSWORD='...' \
  redirect-audio-nhtv --nhtv-publish Discord 1 5
```

Las credenciales se leen de variables de entorno para no dejarlas en el
historial de comandos. El selector puede ser el `id` o el nombre exacto de la
transmisión; si se omite, se usa la primera habilitada.

## Estructura

```
src/
  main.rs              GUI + modos de diagnóstico
  app.rs               interfaz egui y ciclo de vida captura → NHTV
  nhtv.rs              cliente de la API (login, listado, /start)
  transport.rs         WebSocket de audio (ingest_token en cabecera)
  audio/
    mod.rs             tipos comunes y medidor de nivel
    convert.rs         48 kHz estéreo → 16 kHz mono + tramas
    linux.rs           pactl + parec
    windows.rs         WASAPI process loopback
  config.rs            configuración no sensible
examples/
  ws_sink.rs           receptor WebSocket genérico de PCM (diagnóstico)
  ws_probe.rs          sonda de handshake/mensajes WebSocket
```

## Seguridad

- La contraseña del administrador y ambos tokens viven solo en memoria.
- El `ingest_token` viaja en la cabecera `Authorization`, nunca en la URL.
- La app no escribe tokens ni contraseñas en el log ni en la configuración.
- La contraseña se limpia de la interfaz tras un login correcto.
- Si compartiste la contraseña de administrador por un canal inseguro, cámbiala.

## Limitaciones

- Windows: build 0.1.1 pendiente de confirmación en hardware real; incluye log
  de WASAPI para localizar el fallo si la captura no arranca.
- El audio protegido con DRM no se puede capturar.
- En Linux, mientras se transmite, el audio de la app se enruta a un sink virtual
  y se devuelve a los altavoces con un loopback; al detener se restaura.
- La transmisión debe estar en vivo y con audio Rust habilitado; si no, `/start`
  devuelve `409`.
- No hay reconexión automática: si el WebSocket se cierra, hay que volver a
  pulsar **Iniciar transmisión** (eso obtiene un `ingest_token` nuevo).
- **Detener** cierra el WebSocket, pero no apaga la entrada pública; para eso usa
  el panel de NHTV o `/stop`.
- Ancho de banda: PCM sin comprimir ≈ 256 kbit/s por oyente más la sobrecarga.
  Opus (si el backend lo añade) lo bajaría a ~32–64 kbit/s.
- Si el servidor no tiene jitter buffer, el cliente no puede eliminar los cortes
  por sí solo; ver `docs/backend-prompt.md`.
- No hay instaladores ni CI todavía.

## Próximos pasos

- Pasar [`docs/backend-followup.md`](docs/backend-followup.md) al backend: el
  playout debe drenar a 50 fps, el buffer debe estabilizarse en ~16 tramas y los
  oyentes no deben resincronizar; además, corregir `websocket_url`.
- Probar en Windows 10/11 real.
- Botón opcional para llamar a `/stop` al detener.
- Instaladores `.msi` y `.deb`/AppImage y CI con `windows-latest`.
