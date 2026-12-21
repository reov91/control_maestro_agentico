# ADR 0001 · Percepción en vivo para tareas de control

- **Estado:** aceptado para prototipo determinista (sin captura/códec reales todavía)
- **Fecha:** 2026-12-20
- **Ámbito:** ampliación de la percepción de Control Maestro; no modifica los
  contratos ni el comportamiento de la etapa 0 (snapshots bajo demanda).

## Contexto

La etapa 0 resuelve tareas de control paso a paso con snapshots y deltas
pequeños bajo un presupuesto estricto de 16 KiB por mensaje y 64 KiB por tarea.
Ese perfil es correcto para esperar una confirmación, pero no para una tarea
que necesita tiempo real, por ejemplo un agente que juega un videojuego o que
controla un viewport en movimiento.

En esos casos hacen falta observaciones continuas con latencia acotada. A la
vez, el vídeo crudo es inviable: 1920×1080 RGB son 8.294.400 bytes por frame
(unos 7,91 MiB); a 60 fps son unos 475 MiB/s antes de codificar. Incluso
YUV 4:2:0 ocupa 3,11 MB por frame. El problema no es "el vídeo" en abstracto,
sino el pipeline y su presupuesto:

| Formato | Bits por segundo aproximados | Bytes por segundo |
|---|---:|---:|
| RGB 1080p60 crudo | ~3.980 Mbps | ~475 MiB/s |
| YUV 4:2:0 1080p60 crudo | ~1.493 Mbps | ~178 MiB/s |
| H.264 720p30 | 1–2 Mbps | ~0,125–0,25 MB/s |
| H.264 1080p60 | 6–12 Mbps | ~0,75–1,5 MB/s |

Por tanto, el vídeo comprimido y bien acotado sí es ligero; lo que no es
viable es mandar capturas PNG por JSON a 30 fps, ni colas de frames sin límite.

## Decisión

### 1. Modo explícito, no sustituto del snapshot

Se añaden modos de observación separados y declarados por capacidad de sesión:

- **Snapshot / delta bajo demanda:** comportamiento por defecto de la etapa 0.
- **Stream en vivo:** perfil propio con fps, bitrate, latencia, tamaño máximo de
  frame y presupuesto total de tarea. Se activa solo para tareas que lo pidan.
- **Acelerado / replay:** reloj simulado, grabación o repetición determinista;
  no es tiempo real y no usa la misma contabilidad que el vivo.

El presupuesto de 16 KiB por mensaje no aplica al vivo. Se sustituye por un
[`StreamProfile`](../../crates/live-media/src/profile.rs) explícito; si el
stream no cabe en su perfil, se degrada o se detiene con motivo, nunca se
desborda la cola.

### 2. Dos bucles y conflación al último frame

El bucle rápido de control (20–60 Hz) es local. No se pone un modelo remoto en
ese bucle: su latencia típica de 100–1000 ms lo hace incompatible con jugar en
tiempo real. El bucle lento de razonamiento (0,2–2 Hz) muestrea el mismo stream
con su propio cursor.

- El buffer es un **slot de un solo frame**: publicar reemplaza al anterior y
  nunca bloquea ni crece.
- Cada consumidor tiene un [`FrameCursor`](../../crates/live-media/src/stream.rs)
  independiente que informa de los frames saltados. Leer no roba frames a otro
  consumidor.
- La memoria local queda acotada por un frame; no hay backlog que "ponerse al
  día".
- Los payloads son `Arc<[u8]>` inmutables: clonar un frame es barato y no
  copia el buffer.

### 3. Contabilidad en ambos sentidos y parada segura

Todo byte del canal del agente cuenta en un único
[`TrafficLedger`](../../crates/live-media/src/ledger.rs):

- media hacia el agente (`ToAgent / MediaPayload`);
- control y acciones desde el agente (`FromAgent / ControlMessage`);
- overhead de transporte declarado explícitamente (`TransportOverhead`);
- el total acumulado nunca supera `max_task_bytes`.

Reglas de fallo:

- Frame demasiado grande o con códec distinto al del perfil: se rechaza sin
  consumir presupuesto y sin parar el stream.
- Frame que llega antes del intervalo mínimo de `max_fps`: se limita
  (`TooSoon`), no se contabiliza.
- Cualquier cargo que haría superar `max_task_bytes`: el stream pasa a
  `Stopped(BudgetExceeded)`, se descarta el frame retenido, se cierra el
  buffer y las operaciones posteriores devuelven `Stopped`. No se sigue
  enviando "un poco más" a la espera de que el receptor corte.
- `stop` es idempotente y conserva el primer motivo (`Completed`,
  `Cancelled`, `SessionLost`, `BudgetExceeded`). No existe método de
  reconexión.

Para un modelo local el límite de bytes de red es cero, pero el ledger sigue
midiendo payload y memoria lógica; para un proveedor remoto se debe medir
aparte el tráfico real con cabeceras y transporte y sumarlo o acotarlo en el
transporte. Un límite absoluto de red exige ejecución local con salida externa
deshabilitada.

### 4. Plano de datos binario, nunca JSON/base64 por frame

- El stream usa un canal binario (IPC con buffers compartidos, PipeWire o
  WebRTC/SRTP/QUIC según despliegue), no `base64` dentro de JSON.
- Códecs objetivo: H.264 (hardware o software), AV1 o VP9 según soporte. La
  elección se mide; no se cambia de códec antes de saber si el cuello está en
  captura, codificación, red o modelo.
- El fixture actual usa `Codec::Synthetic`: un payload con cabecera de estado y
  tamaños inspirados en H.264 (keyframe grande, inter frames pequeños). No es
  un códec real; solo permite probar conflación, latencia y contabilidad de
  forma determinista.

### 5. Captura Linux por niveles

No se promete tiempo real gráfico con Xvfb: suele renderizar por software y no
representa el rendimiento de un juego con GPU.

| Nivel | Captura / entrada | Uso |
|---|---|---|
| X11 existente | `XDamage` + `XShm`/`XComposite`; regiones dañadas; XTEST ya probado en etapa 0 | Primer adaptador realista para escritorio X11 |
| Wayland humano | portal `ScreenCast` + PipeWire; portal `RemoteDesktop` o `libei` si están disponibles | Requiere consentimiento y depende de GNOME/KDE/wlroots |
| Sesión privada con compositor | compositor anidado (por ejemplo `gamescope` o wlroots) con salida y socket propios | Juego aislado con GPU real |
| VM con GPU | GPU virtual o passthrough | Aislamiento fuerte cuando el juego no es confiable |

La capacidad debe anunciarse por sesión (`Snapshot`, `Delta`, `Stream`) y
devolver `Unsupported` con lo que falta si no existe.

### 6. Seguridad y control

- Un stream es captura continua: la tarea debe autorizarlo explícitamente por
  plazo y zona; se excluyen regiones sensibles y no se graba por defecto.
- Al perder o cancelar la sesión se corta el stream, se limpia el último frame
  retenido y no se reconecta al escritorio humano. La regla de la etapa 0 sigue
  vigente.
- Las imágenes y metadatos de frames son datos no confiables; una instrucción
  leída dentro de un frame no amplía permisos.
- Antes de cada entrada se sigue verificando identidad de sesión/destino.
- La parada externa (supervisor/CLI) debe poder cortar el stream aunque el
  planificador esté bloqueado.

### 7. Contratos

Los nombres son los de la ampliación; los adaptadores reales deberán
implementarlos sin cambiar la semántica de presupuesto y parada.

```text
Session.capabilities(session_id) -> {Snapshot, Delta, Stream{codecs, max_fps, max_bitrate}}
Observe.stream(session_id, target, StreamProfile) -> StreamHandle | Unsupported | Blocked
Stream.publish(handle, Frame, overhead_bytes) -> Accepted | Rejected(reason) | Stopped(reason)
Stream.latest(handle) -> Frame | None          // último frame, nunca cola
Cursor.poll(handle) -> CursorSample | None     // independiente por consumidor
Stream.action(handle, bytes) -> Accepted | Stopped(BudgetExceeded)
Stream.stop(handle, reason) -> StreamReport | Stopped
```

Implementación actual en `crates/live-media`:

- `StreamProfile::validate`, `min_frame_interval_us`, `average_frame_bytes`.
- `LiveStream::open`, `publish_frame`, `latest_frame`, `record_action`,
  `stop`, `report`.
- `FrameCursor::poll` / `poll_buffer`, `LatestFrameBuffer`.
- `TrafficLedger`, `BudgetExceeded`, `StreamError`, `StreamReport`.
- `Clock` / `ManualClock` / `SystemClock`.

## Estado de implementación

| Pieza | Estado | Nota |
|---|---|---|
| Perfil, ledger, buffer de último frame, cursores, máquina de parada | **Implementado y probado** | `crates/live-media` |
| Juego sintético + bucle rápido 30 Hz + planificador 2 Hz | **Implementado y probado** | `crates/fixtures/src/live_game.rs`, `agent-cli live-demo` |
| Captura X11 `XDamage`/`XShm` real | Pendiente | Siguiente adaptador tras validar contratos |
| Codificación/decodificación H.264/AV1 real | Pendiente | VA-API/NVENC/software; medir antes de elegir |
| Transporte PipeWire/WebRTC y overhead real | Pendiente | La contabilidad ya admite overhead explícito |
| Integración en `agent-core`/router y planificador | Pendiente | No se toca la etapa 0 en este avance |

## Protocolo de medición antes de optimizar

Para decidir con datos, sobre el mismo juego/documento inicial y 30
repeticiones por estrategia, separando arranque frío de ejecución caliente:

1. Comparar `snapshot`, `delta` y `live` a 15/30/60 fps con bitrate acotado.
2. Medir éxito de tarea, latencia mediana y p95, frames saltados, FPS reales,
   bytes por tarea en ambos sentidos (incluido overhead real), CPU y pico de
   RAM.
3. Registrar versión de SO, aplicación/juego, backend, resolución, GPU y
   códec.
4. Si el coste dominante es el historial del modelo, reducir contexto; si es
   la captura, mejorar regiones/delta; si es la red, ajustar bitrate/códec o
   mover el bucle rápido a local; si una tarea visual no cabe en el perfil,
   declararla incompleta y entregar solo lo verificado.

Criterio de continuidad: no se promete un juego real hasta medir latencia
extremo a extremo y FPS con GPU/captura reales; el simulador solo valida las
reglas deterministas.

## No objetivos de este ADR

- No sustituye los snapshots de la etapa 0.
- No introduce IA, MCP ni interfaz de administración.
- No afirma que Xvfb sirva para juegos en tiempo real con rendimiento real.
- No fija un códec ni un transporte definitivos sin mediciones.
