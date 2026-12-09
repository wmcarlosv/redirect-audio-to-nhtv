# Verificación de los cambios de backend (2026-12-08)

## Lo que quedó correcto

- `POST /api/rust-audio/transmissions/{id}/start` devuelve ahora:
  - `frame_bytes = 640`
  - `frame_samples = 320`
  - `frame_duration_ms = 20`
  - `sample_rate = 16000`
  - `channels = 1`
  - `format = "pcm_s16le"`
  - `max_frame_bytes` (nuevo)
- El cliente usa esos valores dinámicamente: captura, remuestrea a 16 kHz mono,
  trocea en 640 bytes y envía a 50 tramas/s.
- Existe `GET /api/rust-audio/transmissions/{id}/metrics` y la lista de
  transmisiones incluye `rust_audio_ingest`.
- En una prueba sintética de 12 s el cliente envió **560 tramas / 358.400 bytes**
  con **0 descartes, 0 underruns y 0 pérdidas**. El servidor recibió exactamente
  esas 560 tramas: `frames_received` +560, `bytes_received` +358.400,
  `invalid_frames = 0`, `underrun_frames = 0`.

## Lo que sigue fallando

### 1. El buffer de ingest se llena y descarta

En la misma prueba de 12 s, a los 6 s las métricas mostraban:

```json
{
  "active_sources": 1,
  "buffer_frames_current": 44,
  "buffer_frames_max": 50,
  "dropped_frames": 321,
  "frames_received": 1120,
  "underrun_frames": 0,
  "last_frame_age_ms": 26
}
```

Los contadores son acumulativos entre sesiones, pero el delta de esta prueba es
claro: se recibieron 560 tramas nuevas y `dropped_frames` pasó de 166 a 321
(**+155 descartadas**). El buffer llegó a 44–50 tramas (0,88–1,0 s) cuando el
objetivo documentado es 320 ms (16 tramas). `underruns = 0`: no es un problema
de falta de datos, es que **el playout drena más lento que la ingesta**.

### 2. Los oyentes sufren drops y resincronizaciones

Durante la misma prueba:

```json
{
  "listeners": 39,
  "dropped_chunks": 4536,
  "resyncs": 189,
  "queue_depth_max": 24,
  "queue_high_water": 24
}
```

A los 12 s, `dropped_chunks` subió a 8064 y `resyncs` a 336. Aunque estas cifras
son agregadas entre oyentes/sesiones, el incremento ocurre mientras se transmite
y explica los cortes que escucha el usuario.

### 3. La URL del WebSocket sigue duplicada

`/start` sigue devolviendo:

```
wss://www.nhtv.livewss://www.nhtv.live/vivo/<token>?role=broadcast&source=rust
```

El cliente la normaliza, pero debe corregirse en la API.

### 4. Las métricas no son por sesión

`frames_received`, `dropped_frames`, etc. son acumulativos y no se reinician en
`/start`. Las métricas de oyentes parecen agregadas por conexiones actuales y
cambian de forma no monotónica. Sin un `session_id`/reset o una serie temporal,
no se puede verificar con precisión una sesión concreta.

## Prompt de seguimiento para la IA de backend

> Verifiqué los cambios del backend de audio Rust con un cliente real.
>
> **Lo que funciona:** `/start` devuelve 640 bytes / 320 muestras / 20 ms,
> 16 kHz mono, PCM S16LE; el cliente envía 560 tramas en 12 s; el servidor
> recibe las 560 tramas, 0 inválidas y 0 underruns de ingest.
>
> **Lo que falla:** el buffer de ingest se llena hasta el tope de 50 tramas
> (1 s) en lugar de estabilizarse en las 16 tramas (320 ms) de prebuffer; en la
> prueba se descartaron +155 tramas y los oyentes acumularon miles de
> `dropped_chunks` y cientos de `resyncs`. `underrun_frames` es 0: no falta
> audio, el playout drena más lento que la entrada. Además, `websocket_url`
> sigue duplicado (`wss://host` + `wss://host/...`).
>
> Necesito que:
> 1. Verifiques el reloj de playout: debe consumir **una trama normalizada de
>    20 ms cada 20 ms (50 fps)** de forma independiente de la llegada por red.
> 2. El buffer se estabilice cerca de 320 ms (16 tramas), no en 1 s; que no haya
>    `dropped_frames` en régimen estable.
> 3. Revises el fanout a oyentes: cada cola debe drenar a 50 fps y no debe haber
>    `dropped_chunks` ni `resyncs` en régimen estable.
> 4. Expongas métricas **por sesión**: reinicio o `session_id` en `/start`,
>    contadores con timestamp y serie temporal de `buffer_frames_current`.
> 5. Corrijas `websocket_url` para que sea una sola URL válida.
>
> Criterio de aceptación: 60 s de PCM continuo a 50 fps → ~3000 tramas
> recibidas, buffer estable ~16 tramas, `dropped_frames = 0`,
> `underrun_frames = 0`, `resyncs = 0`, sin cortes audibles. El cliente ya está
> corregido y no descarta tramas por su parte.

## Nota sobre el cliente

En la prueba con captura local, el cliente tuvo 13 descartes del conversor
(no del transporte) por backpressure TCP mientras el servidor acumulaba buffer.
Cuando el servidor drene a 50 fps, esos descartes deberían desaparecer. El
transporte ya usa prebuffer de 3 tramas, cadencia fija, cola de ~1 s y métricas
de descartes/underruns.
