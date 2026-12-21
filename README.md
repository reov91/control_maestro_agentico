# Control Maestro · Etapa 0 (Linux) + percepción en vivo + modos y herramientas para agentes

Implementación de la **etapa 0** del plan de ingeniería: un laboratorio mínimo
en Rust para Linux con una sesión Xvfb privada, autenticación X temporal, una
ventana testigo controlada y un adaptador que solo puede actuar sobre el
servidor X al que se conecta de forma explícita.

Incluye además:

- El **avance de percepción en vivo** diseñado en la
  [ADR 0001](docs/adr/0001-percepcion-en-vivo.md): perfil de stream separado
  del presupuesto de snapshots, slot de último frame, cursores independientes
  para bucle rápido y planificador lento, contabilidad en ambos sentidos y
  parada segura. El prototipo actual es determinista y sintético (sin códec,
  GPU ni red reales todavía).
- El **protocolo de herramientas para agentes** (`agent-cli serve`, protocolo
  /2): sesiones privadas o compartidas por stdin/stdout, visor local de solo
  lectura, auditoría, pausa/parada externas, handoff a un operador humano y
  **modo `shared-host`** que controla el escritorio real KDE Wayland mediante
  uinput virtual + captura `spectacle` + calibración real del puntero.
- El mismo plano de herramientas como **servidor MCP** (`agent-cli mcp`,
  JSON-RPC 2.0 por stdio): ver [`docs/mcp.md`](docs/mcp.md).
- La **calibración de puntero** (`calibrate`, `move_to`, `move_path`,
  `verify_pointer`): mide la ganancia real con sondas irregulares, ejecuta
  trayectorias locales sin ida y vuelta por waypoint y verifica el error en
  píxeles.

Los **modos** permiten elegir private, shared, shared-host, visor o handoff según
el propósito: [`docs/protocolo-agente.md`](docs/protocolo-agente.md) y
[ADR 0002](docs/adr/0002-modos-control-remoto.md).

**Alcance.** No incluye IA/LLM propio, interfaz de administración ni acceso
implícito al escritorio real. Tampoco incluye AT-SPI, capturas Wayland nativas,
OCR, Wayland nativo general, Windows/macOS ni entrada Unicode con tildes
(etapa 2). La entrada de texto actual es ASCII sobre el mapa X11 estándar.

## Política de verificación humana (CAPTCHA)

Esta restricción es **deliberada de diseño**, no una limitación técnica ni una
herramienta ausente:

- El sistema **no** resuelve, evita, automatiza ni simula comportamiento humano
  para superar CAPTCHA ni controles anti-bot.
- No integra servicios de resolución de CAPTCHA, bibliotecas de stealth ni
  trayectorias de ratón diseñadas para engañar análisis de comportamiento.
- Ante un desafío de verificación humana, el único camino previsto es:
  1. el agente se detiene y solicita `handoff_session`;
  2. su entrada queda bloqueada (`awaiting_human`);
  3. un operador humano autenticado resuelve el desafío **remotamente** a través
     del visor y el canal de operador;
  4. el operador pulsa "Devolver control" y el agente continúa.
- La automatización prevista alrededor de un CAPTCHA se limita a **detectarlo,
  pausar y notificar**; nunca a superarlo.
- Para pruebas de una aplicación propia, el camino correcto es desactivar el
  CAPTCHA en desarrollo o usar las claves de prueba oficiales del proveedor.
- Esta política también se expone en `capabilities.human_verification`
  (`mode: "handoff-only"`, `automated_solving: false`,
  `anti_bot_evasion: false`) y en cada herramienta MCP.

## Qué demuestra la etapa 0

- Dos servidores `Xvfb` independientes, cada uno con su propio display, cookie
  de autenticación temporal y ventana testigo con token aleatorio.
- Una conexión X11 **explícita** al socket y a la cookie de la sesión privada.
  El adaptador nunca lee `DISPLAY` ni `XAUTHORITY`, rechaza el display `:0`
  en modo privado y no tiene lógica de reconexión.
- Verificación de identidad del destino antes de enviar entrada: ventana
  visible, token de generación, PID y display deben coincidir.
- Movimiento de puntero, teclas (mayúsculas con `Shift`) y clic mediante
  **XTEST**, comprobando después las propiedades del testigo (texto, revisión,
  clics, puntero y foco).
- 100 ciclos de entrada en el agente con **cero eventos cruzados** en la sesión
  que representa al usuario.
- Pérdida abrupta de sesión: las operaciones siguientes fallan con
  `SessionLost`; el display humano simulado queda intacto y se limpian
  procesos, auth, sockets y locks.

## Avance de percepción en vivo

Motor en `crates/live-media` y fixture determinista en
`crates/fixtures/src/live_game.rs`:

- `StreamProfile`: fps máximo, bitrate, latencia máxima, tamaño máximo de frame
  y presupuesto total de tarea (sin el límite de 16 KiB del snapshot).
- Slot de **último frame** sin cola y cursores independientes por consumidor
  (bucle rápido 30 Hz y planificador lento 2 Hz) sin backlog.
- Contabilidad explícita en ambos sentidos y fail-closed al agotar presupuesto.
- Simulación determinista: 300 frames, bucle rápido 0 saltos, lento 266 saltos,
  latencia p95 16,7 ms, ~2,09 MB de 4 MiB.

Pendiente: captura PipeWire/XDamage real, códec H.264/AV1 real, transporte y
overhead real e integración con router/planificador. Diseño y métricas en
[`docs/adr/0001-percepcion-en-vivo.md`](docs/adr/0001-percepcion-en-vivo.md).

## Modos de interacción y control remoto

| Modo / rol | Control | Puntero/foco | Uso |
|---|---|---|---|
| `private` (defecto) | Xvfb y testigo propios | Virtual del Xvfb | Automatización y pruebas aisladas |
| `shared` + `consent: true` | Display explícito ya configurado (testigo X11) | **Real** del display externo | Tarea acordada sobre un display X11 existente |
| `shared-host` + `--shared-host` + `consent: true` | **Escritorio real del host** (KDE Wayland): uinput virtual + captura spectacle | **Ratón/teclado reales del usuario** | Revisión/demo real desde `agent-cli serve`/`mcp` |
| Visor local | Solo lectura en `127.0.0.1` | No envía entrada | Que el usuario vea la sesión (BMP + estado) |
| Operador / handoff | Humano durante pausa del agente | Real del display de la sesión | Resolver CAPTCHA o confirmar remotamente |
| `live` | Observación continua determinista (ADR 0001) | — | Juegos/control en tiempo real |

Reglas clave:

- `shared` exige `--shared-display/--shared-cookie/--shared-token` y
  `"consent": true`. Cerrar una sesión compartida **no** mata el display
  externo ni sus procesos.
- `shared-host` requiere `--shared-host` en `agent-cli serve`/`mcp` y
  `"consent": true`; usa `/dev/uinput` (ACL del usuario), `spectacle` e
  ImageMagick. `move_by(dx,dy)` y `move_to`/`move_path` mueven el ratón real;
  `click` pulsa y `type_text` teclea. `observe` informa pantalla/contadores y
  el visor `/frame.bmp` captura la pantalla real con el puntero incluido.
- La **calibración** (`calibrate`) mide la ganancia real del puntero con 8
  sondas irregulares y detección del cursor por diferencia de capturas
  `spectacle`; `move_to`/`move_path` usan el perfil con cadencia fija
  (~12 px / 8 ms) y `verify_pointer` mide el error real en píxeles. Medido:
  ganancias 1.000/1.000, RMSE 0.000; 6 waypoints irregulares en 962 ms y
  error final 0.0 px.
- El visor escucha solo en loopback. Para verlo desde otro equipo se usa un
  túnel SSH/WireGuard/Tailscale. El token de operador se imprime en `stderr`
  (nunca en stdout del protocolo).
- El canal de operador solo inyecta entrada en estado `handoff`; el agente
  queda bloqueado con `awaiting_human` y solo la página del operador devuelve
  el control.
- Control fuera del modelo: `--pause-file` bloquea la entrada del agente
  (`paused_by_user`); `--kill-file` detiene las sesiones y el servidor
  (`emergency_stop`). `--audit-log` escribe JSONL 0600 sin texto tecleado ni
  parámetros sensibles.

```bash
export XVFB_BIN=/ruta/a/Xvfb   # si no está en PATH
./target/debug/agent-cli serve --viewer --viewer-port 7788 \
  --shared-host --audit-log /tmp/control-maestro-audit.jsonl \
  --pause-file /tmp/control-maestro.pause \
  --kill-file /tmp/control-maestro.kill
```

Limitación actual: el modo `shared` apunta a un testigo X11; `shared-host`
controla el escritorio KDE Wayland mediante uinput/spectacle, pero aún no
captura vídeo continuo con PipeWire/ScreenCast ni codifica H.264/AV1. Detalles
en [`docs/adr/0002-modos-control-remoto.md`](docs/adr/0002-modos-control-remoto.md).

## Uso por un agente (JSON-lines por stdio)

`agent-cli serve` mantiene sesiones y expone operaciones acotadas a un agente
que lee y escribe una línea JSON por vez:

```bash
printf '%s\n' '{"id":1,"op":"capabilities"}' | ./target/debug/agent-cli serve
```

Operaciones: `capabilities`, `stats`, `open_session` (modos `private`, `shared`,
`shared-host`), `list_sessions`, `observe`, `move_pointer`, `move_by`,
`calibrate`, `move_to`, `move_path`, `verify_pointer`, `type_text`, `click`,
`pause_session`, `resume_session`, `handoff_session`, `stop_session`,
`shutdown`. La especificación completa está en
[`docs/protocolo-agente.md`](docs/protocolo-agente.md).

## Servidor MCP

`agent-cli mcp` sirve las mismas herramientas por MCP (JSON-RPC 2.0 stdio):
`initialize`, `notifications/initialized`, `ping`, `tools/list` y
`tools/call` con 16 herramientas (`open_session`, `calibrate`, `move_to`,
`move_path`, `verify_pointer`, `handoff_session`, ...). MCP es el plano de
control; el bucle rápido de vídeo/entrada no pasa por MCP ni por el LLM.
Documentación y configuración de cliente en [`docs/mcp.md`](docs/mcp.md).

## Estructura del workspace

| Crate | Responsabilidad |
|---|---|
| `crates/agent-core` | Contratos sin dependencias gráficas: átomos de propiedades, `TargetId`, `DisplayEndpoint` y aleatoriedad. |
| `crates/session` | Crear/identificar/cerrar una sesión `Xvfb` privada: display aleatorio, `xauth`, entorno saneado, hijos propios y limpieza. |
| `crates/desktop-linux` | Conexión X11 explícita, verificación de destino, observación, XTEST y captura BMP de la ventana testigo. |
| `crates/live-media` | Perfiles de stream, ledger de bytes, buffer de último frame, cursores independientes y parada segura. |
| `crates/agent-tools` | Servidor JSON-lines, modos private/shared/shared-host, visor local, handoff, auditoría, pausa/kill, calibración de puntero, backend host uinput+spectacle y servidor MCP. |
| `crates/fixtures` | Ventana testigo, arnés de la etapa 0 y juego sintético determinista para el perfil en vivo. |
| `crates/agent-cli` | CLI `demo`, `live-demo`, `serve` y `mcp`. |

## Requisitos

- Para `demo`: Linux con sockets locales en `/tmp/.X11-unix`, `Xvfb` y `xauth`;
  opcionalmente `x11-utils`.
- Para `live-demo` y `live-media`: no requiere Xvfb, GPU ni red.
- Para `shared-host`: KDE Plasma Wayland, acceso a `/dev/uinput`, `spectacle`
  e ImageMagick (`magick` o `convert`).
- Para `mcp`: lo mismo que `serve` según el modo que se habilite.
- Rust fijado en `rust-toolchain.toml` (1.95.0, `rustfmt` y `clippy`).
  `Cargo.lock` se conserva.

```bash
# Debian / Ubuntu
sudo apt-get install -y xvfb xauth x11-utils
# Fedora
sudo dnf install -y xorg-x11-server-Xvfb xauth x11-utils
```

Si `Xvfb`/`xauth` están en otra ruta: `XVFB_BIN` / `XAUTH_BIN`. Si el binario
`witness` no está junto a `agent-cli`: `CONTROL_MAESTRO_WITNESS_BIN` o
`--witness-bin <ruta>`.

## Compilar, probar y ejecutar

```bash
cargo build --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

./target/debug/agent-cli live-demo
./target/debug/agent-cli serve
./target/debug/agent-cli mcp
```

### Pruebas de integración

Las pruebas de etapa 0, agente, modos, visor y protocolo usan `Xvfb` y
`xauth` en `PATH` (o variables anteriores). Cada una crea sus propios
servidores privados y no usa el display del entorno de pruebas. Las de
`live-media`, `live_perception` y `mcp` no necesitan Xvfb.

| Prueba | Qué comprueba |
|---|---|
| `stage0` (6) | 100 ciclos sin eventos cruzados, identidad de destino, rechazo Unicode atómico, entorno saneado, rechazo de `:0`, limpieza completa. |
| `session_loss` (1) | Pérdida abrupta: `SessionLost`, sin reconexión al display humano, limpieza de lock/socket. |
| `live_media` (5) | Perfil, conflación de último frame, cursores independientes, límites sin cargos, presupuesto agotado fail-closed, ledger atómico. |
| `live_perception` (3) | Simulación 10 s: 300 frames, carreras 0/266 saltos, latencia 16,7 ms, bytes exactos, presupuesto pequeño fail-closed, configuración inválida. |
| `agent_protocol` (2) | Control real por JSON-lines: open/list/observe/move/type/click, rechazos, limpieza, EOF, límite de sesiones e IDs no reutilizados. |
| `modes_and_viewer` (3) | `shared` con consentimiento y display externo preservado; auditoría 0600/pause/kill; visor read-only BMP/JSON/HTML y handoff operador→agente. |
| `agent-tools/protocol` (5) | Capacidades, envelope JSON, errores estables, límites, stats, shutdown, mapeo de errores y modo `shared-host` apagado/consentimiento. |
| `agent-tools/mcp` (3) | `initialize`, `notifications/initialized`, `tools/list` (16), `tools/call`, errores JSON-RPC y parada `shutdown`. |

## Seguridad y límites

- El adaptador privado solo abre el socket Unix y la cookie del
  `DisplayEndpoint`; nunca `DISPLAY`/`XAUTHORITY` heredados, nunca `:0` en
  privado, sin reconexión ni fallback.
- Hijos con `env_clear()` y lista blanca; directorio 0700 y `Xauthority` 0600;
  grupos de procesos propios terminados al salir.
- Destino reverificado antes de cada entrada; coordenadas fuera de ventana o
  monitor rechazadas; errores dejan estado sin cambios parciales.
- `shared-host` solo tras consentimiento por sesión; los dispositivos virtuales
  y capturas no matan aplicaciones del escritorio al cerrar.
- Auditoría JSONL 0600 sin texto tecleado ni parámetros sensibles; pausa/kill
  controlados por el usuario fuera del modelo; handoff exige token de operador
  y liberación explícita.
- **CAPTCHA:** ver política arriba; sin evasión ni resolución automática.
- **Límite real:** Xvfb y uinput separan la interacción, no el sistema de
  archivos del mismo usuario. Para herramientas no confiables hace falta
  aislamiento adicional o VM.

## Integración continua

[`.github/workflows/stage0.yml`](.github/workflows/stage0.yml) instala
`xvfb`, `xauth` y `x11-utils` en Ubuntu, ejecuta formato, Clippy con
`-D warnings`, todas las pruebas del workspace, las demostraciones `demo` y
`live-demo`, una comprobación de `serve` (protocolo /2) y un smoke de MCP.

## Licencia

MIT; consulta [`LICENSE`](LICENSE).
