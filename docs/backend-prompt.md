# Prompt para la IA de backend: cortes en el audio Rust de NHTV

> **Estado (2026-12-08):** aplicación parcial. `/start` ya devuelve 640 bytes /
> 20 ms y existe el endpoint de métricas, pero la verificación posterior muestra
> que el buffer de ingest se llena y descarta, los oyentes resincronizan y
> `websocket_url` sigue duplicada. El prompt accionable está en
> [`backend-followup.md`](backend-followup.md). Este documento se conserva como
> referencia del pedido original.

Copia y pega este mensaje completo en el asistente que mantiene el backend de NHTV.

---

## Contexto

Soy el desarrollador de `NHTV Audio Redirect`, una app de escritorio en Rust que captura el audio de una aplicación local (Discord) y lo publica en una transmisión en vivo de NHTV.

El flujo actual del cliente es:

1. `POST /api/rust-audio/session` con `{email, password}` → `access_token` (8 h).
2. `GET /api/rust-audio/transmissions` con `Authorization: Bearer <access_token>` → transmisiones en vivo con `id`, `name`, `rust_audio_enabled`.
3. `POST /api/rust-audio/transmissions/{id}/start` con Bearer → `websocket_url`, `ingest_token` (12 h), `frame_bytes`, `frame_samples`, `frame_duration_ms`, `format`, `sample_rate`, `channels`.
4. El cliente conecta al `websocket_url` con `Authorization: Bearer <ingest_token>` en el handshake (nunca en la URL).
5. Envía únicamente frames binarios **PCM S16LE, 16 kHz, mono**, de exactamente `frame_bytes` (hoy 4096 bytes = 2048 muestras = 128 ms). No envía JSON, cabecera WAV ni bytes de narrador.

El cliente ya está optimizado:

- Captura local estable: 1504 bloques de 20 ms en 30 s (50/s), sin pérdidas.
- Conversión 48 kHz estéreo → 16 kHz mono.
- Búfer de jitter en el cliente: 3 tramas de prebuffer (~384 ms), envío a cadencia fija de 128 ms, cola máxima de ~1 s y silencio de relleno si hay underrun.
- Prueba de 30 s contra la API real: **227 tramas enviadas, 0 tramas descartadas, 0 underruns, 0 pérdidas del conversor**.
- Red medida desde el cliente: **0 % de pérdida de paquetes, RTT medio ~222 ms, jitter ~35 ms**.

## Síntoma

El audio llega y se transmite, pero los oyentes perciben **cortes/gaps frecuentes**, aunque el cliente confirma que entrega todas las tramas y que no descarta nada.

## Hipótesis principal

El problema está en el tramo **ingest → playout/broadcast del servidor**, no en el cliente. Posibles causas:

- No hay un **jitter buffer** por transmisión; el servidor reproduce/reenvía cada frame en cuanto llega.
- El bucle de recepción WebSocket se bloquea esperando al consumidor/broadcast, o procesa los frames de forma síncrona.
- El servidor asume una cadencia exacta de 128 ms y cualquier variación de red (RTT 222 ms, jitter 35 ms) provoca underruns.
- Los frames de 128 ms son demasiado grandes para el buffer actual; un frame perdido o tardío deja un hueco audible de 128 ms.
- El `websocket_url` que devuelve `/start` tiene el esquema duplicado: `wss://www.nhtv.livewss://www.nhtv.live/vivo/...`. El cliente lo normaliza, pero conviene corregirlo.

## Cambios solicitados al backend

### 1. Jitter buffer por transmisión (prioridad alta)

- Al recibir audio de una transmisión, encolar los frames en un **ring buffer** independiente del WebSocket.
- Reproducir/reenviar a **16 kHz mono con un reloj estable**, no al ritmo de llegada de la red.
- Objetivo de buffer: **250–500 ms** (configurable).
- El bucle de recepción WebSocket debe seguir leyendo aunque el consumidor esté ocupado; nunca bloquearlo.
- Si el buffer se llena, descartar lo más antiguo y registrar el contador; si se vacía, insertar silencio y registrar un underrun.
- No cerrar la entrada por un hueco puntual.

### 2. Aceptar frames más pequeños (prioridad alta)

- Aceptar tramas PCM de **640 bytes (20 ms)** y, en general, cualquier tamaño par hasta 8 KiB, no solo 4096.
- Si el backend puede procesar 20 ms, devolver `frame_bytes: 640` y `frame_duration_ms: 20` en `/start`; el cliente ya usa esos valores para trocear y enviar.
- Si se mantiene 4096, al menos bufferizar correctamente. Los frames de 128 ms hacen que cada pérdida sea muy audible.

### 3. Opus opcional (prioridad media)

- Si es viable, aceptar **Opus** (32–64 kbps) además de PCM. Añadir `codec` a la respuesta de `/start` y documentar el framing.
- Ventajas: reduce el ancho de banda de ~256 kbps a ~32–64 kbps y mejora la resistencia a jitter/pérdidas.
- Si se implementa, indicar exactamente el contenedor/framing esperado (por ejemplo, paquetes Opus crudos, Ogg/WebM, etc.).

### 4. Telemetría de ingest (prioridad alta)

Exponer por transmisión:

- frames y bytes recibidos,
- profundidad actual/máxima del buffer,
- underruns y frames descartados,
- antigüedad del último frame,
- errores de decodificación.

Idealmente en logs del servidor y/o en un endpoint de métricas. Nos permitirá distinguir red, ingest y playout.

### 5. Corregir el `websocket_url`

En `/start`, devolver una sola URL:

```json
"websocket_url": "wss://www.nhtv.live/vivo/<token>/audio?role=broadcast&source=rust"
```

Actualmente llega `wss://www.nhtv.live` + `wss://www.nhtv.live/...`.

### 6. Revisar el consumidor/broadcast

- El consumidor que reenvía a los oyentes (HLS/WebRTC/lo que sea) no debe leer directamente del socket de ingesta.
- Debe tener su propio buffer de salida y tolerar jitter del ingest.
- Si el consumidor se atasca, no debe provocar el cierre del WebSocket ni pérdidas en el ingest.

## Criterios de aceptación

1. Un cliente que envía PCM 16 kHz mono durante **10 minutos** con RTT ~220 ms y jitter ~35 ms produce audio continuo, sin gaps audibles.
2. La telemetría del servidor muestra **0 underruns no recuperados** o, como máximo, descartes acotados y registrados; nunca un flujo que entrecorta constantemente.
3. El servidor acepta y reproduce correctamente tramas de **640 bytes / 20 ms** (si se habilita) o, como mínimo, demuestra que bufferiza las de 4096 bytes sin underruns.
4. El `websocket_url` de `/start` es una URL válida única.
5. Si se añade Opus, `/start` lo indica y el cliente puede elegirlo.

## Qué necesito de ti

1. Diagnóstico del flujo actual de ingest/playout en el backend.
2. Cambios concretos (archivos, funciones, estructuras) para implementar el jitter buffer y, si es posible, frames de 20 ms/Opus.
3. Cómo probarlo y qué métricas revisar.
4. Si algo de lo anterior no es viable, explica la limitación y propone la alternativa más cercana (por ejemplo, WebRTC/SRT en lugar de WebSocket PCM).

No incluyas tokens, contraseñas ni URLs con credenciales en logs ni en el código.
