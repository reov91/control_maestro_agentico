# Protocolo de herramientas para agentes (etapa 1 · protocolo /2)

`agent-cli serve` expone sesiones **privadas** o **compartidas** como
herramientas JSON-lines por `stdin`/`stdout`. Un agente (LLM con shell, script
de planificación o bucle de pruebas) envía una petición por línea, lee la
respuesta y decide el siguiente paso. El servidor no llama a ningún modelo.

## Transporte y formato

- Un objeto JSON compacto por línea en `stdin`; una respuesta JSON por línea
  en `stdout`, en orden. Diagnósticos por `stderr`.
- Petición de ejemplo:

```json
{"id": 1, "op": "type_text", "session": "s1", "text": "agente 123"}
```

- Éxito: `{"id":1,"ok":true,"result":{...}}`
- Error: `{"id":1,"ok":false,"error":{"code":"...","message":"..."}}`
- `id` se devuelve tal cual (o `null` si no se pudo leer). Campos desconocidos
  en parámetros se rechazan con `invalid_request`.

## Modos de interacción (`open_session`)

| Modo | Parámetros | Dueño de procesos | Puntero/foco | Al cerrar |
|---|---|---|---|---|
| `private` (defecto) | `label?` | Sí, Xvfb + testigo propios | Virtual del Xvfb privado | Mata y limpia todo |
| `shared` | `mode:"shared"`, `consent:true`, `label?` | No, display externo configurado | **Real** del display externo | Solo desconecta; conserva sesión externa |
| `shared-host` | `mode:"shared-host"`, `consent:true`, `label?`; servidor con `--shared-host` | No, escritorio real del host (uinput virtual) | **Ratón/teclado reales** del usuario | Solo desconecta; conserva escritorio y apps |

- `shared` sin `consent:true` devuelve `consent_required`; si el servidor no
  fue configurado con `--shared-display/--shared-cookie/--shared-token`,
  devuelve `shared_unavailable`; solo puede haber una sesión `shared` abierta
  (`shared_in_use`).
- La sesión `shared` actual apunta a una ventana testigo con token conocido en
  el display externo; no mata procesos ajenos al cerrar.
- Los IDs (`s1`, `s2`...) no se reutilizan. Máximo 8 sesiones abiertas.

## Operaciones

| `op` | Parámetros | Resultado |
|---|---|---|
| `capabilities` | — | Protocolo, ops, modos, límites, `shared_configured`, `handoff_available` y `human_verification` (`handoff-only`, sin resolución automática ni evasión) |
| `stats` | — | Contadores de peticiones, éxitos, errores y sesiones abiertas |
| `open_session` | `label?`, `mode?`, `consent?` | `session`, `mode`, `display`, `target`, `control_state`, `initial`, pids según modo |
| `list_sessions` | — | Sesiones con modo, destino, estado de control y pids |
| `observe` | `session` | `text`, `rev`, `clicks`, `pointer`, `focus`, `geometry`, `mode`, `control_state` |
| `move_pointer` | `session`, `x`, `y` | Coordenadas raíz verificadas tras mover relativo a la ventana (solo witness) |
| `move_by` | `session`, `dx`, `dy` | Solo `shared-host`: pasos relativos del ratón real; devuelve el delta |
| `calibrate` | `session`, `anchor_x?`, `anchor_y?` | Solo `shared-host`: evento de calibración con 8 sondas irregulares; devuelve `gain_x`, `gain_y`, `rmse_px`, muestras y duración |
| `move_to` | `session`, `x`, `y` | Solo `shared-host`: movimiento absoluto con perfil calibrado y dead-reckoning local; devuelve `predicted` |
| `move_path` | `session`, `points:[{x,y}...]` | Solo `shared-host`: lista irregular de waypoints ejecutada localmente; devuelve `predicted` y `duration_ms` |
| `verify_pointer` | `session` | Solo `shared-host`: detecta el puntero real y devuelve `expected`, `observed`, `error_px` |
| `type_text` | `session`, `text` | `sent`, `observed_text`, `base_rev`, `rev`, `pointer`, `focus`, `clicks`, `mode` |
| `click` | `session`, `button` (1–5) | `base_rev`, `rev`, `clicks`, `pointer`, `focus`, `mode` |
| `pause_session` | `session` | `control_state:"paused"`; el agente no puede actuar |
| `resume_session` | `session` | `control_state:"active"`; falla en handoff humano |
| `handoff_session` | `session` | Pasa a `handoff`; el agente queda bloqueado hasta que el operador libere |
| `stop_session` | `session` | `mode`, `reason`, `external_session_preserved`, `cleanup` (privado) o `null` (shared) |
| `shutdown` | — | Cierra todas las sesiones, devuelve resumen y termina el bucle |

### Semántica de control

- **Activo:** el agente puede observar y actuar.
- **Pausado** (`pause_session` o `--pause-file`): las operaciones de entrada
  devuelven `session_paused` o `paused_by_user`; `observe` sigue funcionando.
- **Handoff** (`handoff_session`): el agente recibe `awaiting_human` para
  cualquier entrada (incluido `resume_session`/pausa), pero puede observar. El
  operador humano autenticado puede mover, pulsar y escribir; al liberar, el
  estado vuelve a `active`. `handoff_session` requiere que el visor/operador
  esté iniciado; si no, `handoff_unavailable`.
- **Kill file** (`--kill-file`): en la siguiente petición devuelve
  `emergency_stop`, detiene todas las sesiones (también libera las `shared`)
  y termina el servidor.
- `stop_session` y `shutdown` también funcionan en pausa/handoff.
- Tras perder un servidor privado, las operaciones devuelven `session_lost`; no
  hay reconexión.

## Visor local y operador humano (`agent-cli serve --viewer`)

- Escucha solo en `127.0.0.1` (nunca `0.0.0.0`). Para otro dispositivo, usar
  túnel SSH/WireGuard/Tailscale.
- Al iniciar con `--viewer` (puerto 0 por defecto o `--viewer-port N`) se
  imprime en `stderr`:
  - URL del visor de solo lectura.
  - URL del canal de operador con un **token efímero** que nunca se devuelve
    por las respuestas del protocolo del agente.
- Rutas HTTP:
  - `GET /`: página de solo lectura ("SOLO LECTURA") con imagen BMP de la
    ventana objetivo (cruz roja en el puntero real) y estado.
  - `GET /api/sessions`: sesiones y `control_state`.
  - `GET /api/state?session=...`: observación + estado de control.
  - `GET /frame.bmp?session=...`: captura X11 real de la ventana en BMP 24 bits.
  - `GET /operator?token=...`: página de operador; incluye controles para
    mover, pulsar, escribir ASCII y "Devolver control".
  - `POST /operator/input?session=...` con cabecera `X-Operator-Token` y
    JSON `{"type":"move","x":..,"y":..}`, `{"type":"click","button":..}` o
    `{"type":"text","text":".."}`. Solo se permite en estado `handoff`
    (si no, 409 `not_in_handoff`); token incorrecto -> 403.
  - `POST /operator/release?session=...`: con token y en `handoff`, devuelve
    el control al agente (`active`).
- No existe ruta HTTP de entrada fuera del canal de operador autenticado.
- El visor nunca expone cookie X11 ni token de operador en sus API.

## Control y transparencia desde la CLI

```bash
# Requiere Xvfb/xauth en PATH o XVFB_BIN; si el testigo no está junto al binario:
export XVFB_BIN=/ruta/a/Xvfb

agent-cli serve --viewer --viewer-port 7788 \
  --audit-log /tmp/control-maestro-audit.jsonl \
  --pause-file /tmp/control-maestro.pause \
  --kill-file /tmp/control-maestro.kill
```

- `--audit-log <ruta>`: archivo JSONL 0600 en modo append. Cada línea:
  `ts_ms`, `id`, `op`, `session`, `mode`, `ok`, `error_code`,
  `latency_us`, `request_bytes`, `response_bytes`. **No** guarda parámetros,
  texto tecleado, etiquetas, cookie ni contenido de frames.
- `--pause-file <ruta>`: mientras exista, bloquea la entrada del agente
  (`paused_by_user`) sin impedir observar, parar o limpiar.
- `--kill-file <ruta>`: mientras exista, la siguiente petición devuelve
  `emergency_stop`, detiene todo y termina el servidor.
- `--shared-display <N> --shared-cookie <32hex> --shared-token <token>`:
  configura el objetivo de modo `shared` (las tres opciones juntas). Para un
  display X11 real (por ejemplo `DISPLAY=:0` con XWayland) es una autorización
  explícita; el adaptador compartido permite display 0 pero el modo privado
  sigue rechazándolo.
- Acceso remoto del usuario: `ssh -L 7788:127.0.0.1:7788 usuario@equipo` y
  abrir el enlace desde el otro dispositivo. El visor en sí no escucha fuera de
  loopback.

## Códigos de error estables

`invalid_request`, `request_too_large`, `unknown_operation`,
`unknown_session`, `session_limit`, `tool_not_found`, `auth_failed`,
`xvfb_start_failed`, `session_timeout`, `no_free_display`, `startup_timeout`,
`session_stopped`, `unsafe_endpoint`, `connect_failed`, `xtest_unavailable`,
`keymap_unavailable`, `session_lost`, `x11_protocol_error`,
`target_mismatch`, `target_gone`, `target_not_viewable`,
`coordinate_out_of_bounds`, `unsupported_character`, `invalid_button`,
`verification_failed`, `evidence_timeout`, `io_error`,
`consent_required`, `shared_unavailable`, `shared_in_use`,
`paused_by_user`, `session_paused`, `awaiting_human`,
`handoff_unavailable`, `emergency_stop`.

## Límites

- Línea de petición: 64 KiB; texto ASCII: 4096 caracteres; sesiones: 8.
- Entrada: XTEST en el display de la sesión; sin portapapeles, AT-SPI, OCR ni
  fallback silencioso.
- El visor de `shared` captura la ventana testigo y mueve el puntero real del
  display configurado; todavía no captura un escritorio Wayland nativo completo
  ni resuelve CAPTCHA automáticamente (por diseño).
- `live` sigue siendo la simulación determinista `agent-cli live-demo`.

## Pruebas automatizadas

- `crates/agent-tools/tests/protocol.rs`: envelope, errores estables, límites,
  estadísticas, `shutdown` y mapeo de errores.
- `crates/fixtures/tests/agent_protocol.rs`: sesión privada real por JSON-lines,
  rechazos atómicos, limpieza, EOF, límite de sesiones e IDs no reutilizados.
- `crates/fixtures/tests/modes_and_viewer.rs`: modo `shared` con
  consentimiento y conservación del display externo; auditoría/pause/kill;
  visor de solo lectura (HTML, estado JSON, BMP real) y handoff operador →
  agente con retorno de control.

## Próximos pasos

1. Adaptador real del host KDE Wayland: portal `RemoteDesktop`/`ScreenCast` o
   X11/XWayland explícito, captura de pantalla completa y apps arbitrarias.
2. Stream de vídeo real (ADR 0001) para el visor remoto en lugar de BMP a 3 Hz.
3. Detección de desafíos como señal de handoff (nunca resolución automática).
4. Teclado Unicode/tildes para agente y operador.
5. MCP como envoltorio tipado de estas mismas operaciones.
