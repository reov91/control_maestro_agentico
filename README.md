# Control Maestro · Etapa 0 (Linux) + percepción en vivo + modos y herramientas para agentes

Implementación de la **etapa 0** del plan de ingeniería: un laboratorio mínimo
en Rust para Linux con una sesión Xvfb privada, autenticación X temporal, una
ventana testigo controlada y un adaptador que solo puede actuar sobre el
servidor X al que se conecta de forma explícita.

Incluye además un **avance de percepción en vivo** diseñado en la
[ADR 0001](docs/adr/0001-percepcion-en-vivo.md): perfil de stream separado del
presupuesto de snapshots, slot de último frame, cursores independientes para
bucle rápido y planificador lento, contabilidad en ambos sentidos y parada
segura. El prototipo actual es determinista y sintético (sin códec, GPU ni red
reales todavía).

Incluye además el **protocolo de herramientas para agentes** (`agent-cli
serve`, protocolo /2): sesiones privadas o compartidas por stdin/stdout,
visor local de solo lectura, auditoría, pausa/parada externas y handoff a un
operador humano. La verificación humana (CAPTCHA) se resuelve siempre por
handoff a una persona; el sistema no la resuelve ni la evade. Los **modos** permiten elegir private, shared, visor o
handoff según el propósito: [`docs/protocolo-agente.md`](docs/protocolo-agente.md)
y [ADR 0002](docs/adr/0002-modos-control-remoto.md).

**Alcance.** No incluye IA/LLM, MCP, interfaz de administración ni acceso al
escritorio real. Tampoco incluye AT-SPI, capturas, OCR, Wayland nativo,
Windows/macOS ni entrada Unicode con tildes (etapa 2). La entrada de texto de
la etapa 0 es ASCII sobre el mapa de teclado X11 estándar.

## Qué demuestra la etapa 0

- Dos servidores `Xvfb` independientes, cada uno con su propio display, cookie
  de autenticación temporal y ventana testigo con token aleatorio.
- Una conexión X11 **explícita** al socket y a la cookie de la sesión privada.
  El adaptador nunca lee `DISPLAY` ni `XAUTHORITY`, rechaza el display `:0`
  y no tiene lógica de reconexión.
- Verificación de identidad del destino antes de enviar entrada: ventana
  visible, token de generación, PID y display deben coincidir. Si no, se
  devuelve `TargetMismatch` y no se envía ningún evento.
- Movimiento de puntero, teclas (incluidas mayúsculas con `Shift`) y clic de
  botón mediante **XTEST**, comprobando después la evidencia en las propiedades
  de la ventana testigo (texto, revisión, clics, puntero y foco).
- 100 ciclos de entrada en la sesión del agente con **cero eventos cruzados**
  en la sesión que representa al usuario.
- Pérdida abrupta de la sesión privada: todas las operaciones posteriores
  fallan con `SessionLost`; el display humano simulado permanece intacto.
- Al salir se terminan los procesos propios (grupos de procesos incluidos), se
  eliminan `Xauthority`, el directorio 0700 de sesión, el socket y el lock del
  display si quedaron de nuestro Xvfb, y se devuelve un `CleanupReport`.

## Avance de percepción en vivo

Motor en `crates/live-media` y fixture determinista en
`crates/fixtures/src/live_game.rs`:

- `StreamProfile`: fps máximo, bitrate, latencia máxima, tamaño máximo de frame
  y presupuesto total de tarea. No se aplica el límite de 16 KiB del snapshot.
- Slot de **último frame** sin cola: publicar reemplaza al anterior; la memoria
  local queda acotada por un frame.
- Cursores independientes por consumidor: el bucle rápido (30 Hz) y el
  planificador lento (2 Hz) leen el mismo stream sin robarse frames ni crear
  backlog; cada uno informa de frames saltados.
- Cuenta explícita de bytes en ambos sentidos: media hacia el agente, control
  desde el agente y overhead de transporte declarado, bajo un único límite.
- `LiveStream`: rechaza frames demasiado grandes o con códec incorrecto sin
  consumir presupuesto, limita frames que llegan antes de `max_fps`, y ante
  agotar el presupuesto pasa a `Stopped(BudgetExceeded)`, descarta el buffer y
  falla cerrado sin reconexión.
- Simulación determinista: juego sintético a 60 Hz, captura 30 fps, controlador
  local 30 Hz, planificador 2 Hz, 10 s; los 300 frames se observan sin saltos en
  el bucle rápido y el planificador ve 20 muestras saltándose 266, con latencia
  p95 de 16,7 ms y ~2,09 MB contabilizados frente a 4 MiB de límite.

Pendiente y fuera de este avance: captura X11 `XDamage`/`XShm` o PipeWire real,
códec H.264/AV1 real, transporte y overhead real, y conexión con el router y el
planificador. Los detalles y el protocolo de medición están en
[`docs/adr/0001-percepcion-en-vivo.md`](docs/adr/0001-percepcion-en-vivo.md).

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
  `anti_bot_evasion: false`) para que cualquier agente que use el protocolo
  conozca la regla antes de actuar.

## Modos de interacción y control remoto

Todas las formas de interacción conviven y se eligen por propósito:

| Modo / rol | Control | Puntero/foco | Uso |
|---|---|---|---|
| `private` (defecto) | Xvfb y testigo propios | Virtual del Xvfb | Automatización y pruebas aisladas |
| `shared` + `consent: true` | Display explícito ya configurado (testigo X11) | **Real** del display externo | Tarea acordada sobre un display X11 existente |
| `shared-host` + `--shared-host` + `consent: true` | **Escritorio real del host** (KDE Wayland): uinput virtual + captura spectacle | **Ratón/teclado reales del usuario** | Revisión/demo real desde `agent-cli serve`; el visor sirve capturas reales |
| Visor local | Solo lectura en `127.0.0.1` | No envía entrada | Que el usuario vea la sesión (BMP + estado) |
| Operador / handoff | Humano durante pausa del agente | Real del display de la sesión | Resolver CAPTCHA o confirmar remotamente |
| `live` | Observación continua determinista (ADR 0001) | — | Juegos/control en tiempo real |

Reglas clave:

- `shared` exige `--shared-display/--shared-cookie/--shared-token` y
  `"consent": true`; sin consentimiento devuelve `consent_required`. Cerrar
  una sesión compartida **no** mata el display externo ni sus procesos.
- `shared-host` requiere `--shared-host` en `agent-cli serve` y `consent:true`;
  usa `/dev/uinput` (ACL del usuario), `spectacle` e ImageMagick `magick`/`convert`.
  En este modo `move_by(dx,dy)` mueve el ratón real por pasos relativos,
  `click` pulsa y `type_text` teclea; `observe` informa pantalla/contadores y el
  visor `/frame.bmp` captura la pantalla real con el puntero incluido.
- El visor escucha solo en loopback. Para verlo desde otro equipo se usa un
  túnel SSH/WireGuard/Tailscale (por ejemplo `ssh -L 7788:127.0.0.1:7788`).
- El canal de operador tiene un token efímero impreso en `stderr` (nunca en
  stdout del protocolo). Solo inyecta entrada cuando la sesión está en
  `handoff`; el agente queda bloqueado con `awaiting_human` y solo la página
  del operador puede devolver el control (`POST /operator/release`).
- Flujo para un CAPTCHA: el agente llama `handoff_session`; el usuario abre la
  URL de operador desde su portátil/teléfono a través del túnel, resuelve el
  desafío con puntero/teclado reales y pulsa "Devolver control"; el agente
  continúa. No hay resolución automática ni evasión de CAPTCHA.
- Control fuera del modelo: `--pause-file` bloquea la entrada del agente
  (`paused_by_user`); `--kill-file` detiene todas las sesiones y el servidor
  (`emergency_stop`). `--audit-log` escribe JSONL 0600 por petición sin texto
  tecleado ni parámetros sensibles.

```bash
export XVFB_BIN=/ruta/a/Xvfb   # si no está en PATH
./target/debug/agent-cli serve --viewer --viewer-port 7788 \
  --audit-log /tmp/control-maestro-audit.jsonl \
  --pause-file /tmp/control-maestro.pause \
  --kill-file /tmp/control-maestro.kill
```

Limitación actual: el modo `shared` apunta a una ventana testigo X11 en un
display explícito (probado con un Xvfb que simula el escritorio existente); aún
no captura un escritorio Wayland nativo completo (KDE Plasma requiere portal
`RemoteDesktop`/`ScreenCast`/PipeWire o `libei`) ni sustituye el BMP del visor
por vídeo continuo. Detalles en
[`docs/adr/0002-modos-control-remoto.md`](docs/adr/0002-modos-control-remoto.md).

## Uso por un agente (JSON-lines por stdio)

`agent-cli serve` mantiene sesiones y expone operaciones acotadas a un agente
que lee y escribe una línea JSON por vez:

```bash
printf '%s\n' '{"id":1,"op":"capabilities"}' | ./target/debug/agent-cli serve
```

Operaciones: `capabilities`, `stats`, `open_session` (modos `private`/`shared`),
`list_sessions`, `observe`, `move_pointer`, `type_text`, `click`,
`pause_session`, `resume_session`, `handoff_session`, `stop_session`,
`shutdown`. Errores estables: `consent_required`, `awaiting_human`,
`paused_by_user`, `emergency_stop`, `session_lost`, `target_mismatch`, etc.
Al cerrar stdin o el proceso se limpian todas las sesiones.

```bash
# Una sesión privada controlada por el agente
printf '%s\n' \
  '{"id":1,"op":"open_session","label":"tarea"}' \
  '{"id":2,"op":"type_text","session":"s1","text":"agente 123"}' \
  '{"id":3,"op":"observe","session":"s1"}' \
  '{"id":4,"op":"shutdown"}' \
  | ./target/debug/agent-cli serve
```

La especificación detallada (modos, visor, handoff, códigos de error, opciones)
está en [`docs/protocolo-agente.md`](docs/protocolo-agente.md).

## Estructura del workspace

| Crate | Responsabilidad |
|---|---|
| `crates/agent-core` | Contratos sin dependencias gráficas: nombres de propiedades, `TargetId`, `DisplayEndpoint` y generación aleatoria. |
| `crates/session` | Crear/identificar/cerrar una sesión `Xvfb` privada: display aleatorio, `xauth`, entorno saneado, hijos propios y limpieza (etapa 0). |
| `crates/desktop-linux` | Conexión X11 explícita, verificación de destino, observación de evidencia y entrada XTEST (etapa 0). |
| `crates/live-media` | Perfiles de stream, ledger de bytes, buffer de último frame, cursores independientes y parada segura (avance en vivo). |
| `crates/agent-tools` | Servidor JSON-lines /2, modos private/shared, visor local, handoff humano, auditoría, pausa/kill, observación, entrada verificada y limpieza. |
| `crates/fixtures` | Ventana testigo y arnés de la etapa 0; juego sintético determinista para el perfil en vivo. |
| `crates/agent-cli` | CLI `demo` (etapa 0), `live-demo` (simulación en vivo) y `serve` (herramientas JSON-lines para agentes). |

La documentación de la etapa 0 está en [`docs/etapa-0.md`](docs/etapa-0.md).

## Requisitos

- Para `demo` (etapa 0): Linux con sockets locales en `/tmp/.X11-unix`,
  `Xvfb` y `xauth`; opcionalmente `x11-utils` (`xdpyinfo`).
- Para `live-demo` y las pruebas de `live-media`: no necesita Xvfb, GPU ni red.
- Herramienta de Rust fijada en `rust-toolchain.toml` (1.95.0, con `rustfmt` y
  `clippy`). `Cargo.lock` se conserva en el repositorio.

Instalación habitual para la etapa 0:

```bash
# Debian / Ubuntu
sudo apt-get install -y xvfb xauth x11-utils

# Fedora
sudo dnf install -y xorg-x11-server-Xvfb xauth x11-utils
```

Si `Xvfb` o `xauth` están en otra ruta, indica `XVFB_BIN` / `XAUTH_BIN`. Si
el binario `witness` no está junto a `agent-cli`, indica
`CONTROL_MAESTRO_WITNESS_BIN` o `--witness-bin <ruta>`.

Comprobación manual de extensiones (prueba de disponibilidad, no deja sesión):

```bash
xvfb-run -a -s "-screen 0 1280x720x24 -nolisten tcp" xdpyinfo -queryExtensions | grep -i xtest
```

## Compilar, probar y ejecutar

```bash
cargo build --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Herramientas para un agente por stdin/stdout
./target/debug/agent-cli serve

# Simulación de percepción en vivo (no requiere Xvfb)
./target/debug/agent-cli live-demo
./target/debug/agent-cli live-demo --seconds 5

# Etapa 0 con sesiones Xvfb privadas (requiere Xvfb y xauth)
./target/debug/agent-cli demo
./target/debug/agent-cli demo --text "orbita 456"
```

Si se ejecuta `cargo run -p agent-cli` sin haber compilado antes todo el
workspace, compila primero el testigo:

```bash
cargo build --workspace --locked
```

### Pruebas de integración

Las pruebas de etapa 0, agente, modos y visor necesitan `Xvfb` y `xauth` en
`PATH` (o las variables anteriores). Crean sus propios servidores X privados en displays
altos aleatorios y no usan el display del entorno de pruebas. Las pruebas de
percepción en vivo no necesitan ninguno de los dos.

| Prueba | Qué comprueba |
|---|---|
| `independent_focus_zero_crossed_events_for_100_cycles` | Dos sesiones Xvfb; 100 ciclos de puntero y teclado en el agente; estado humano idéntico en cada ciclo; clic aislado; limpieza de ambos. |
| `mismatched_target_identity_blocks_input_before_sending` | Token, PID, display o ventana incorrectos devuelven `TargetMismatch` sin enviar entrada. |
| `unsupported_character_is_rejected_before_any_key_is_sent` | Un carácter no ASCII se rechaza antes de teclear ningún prefijo. |
| `cleanup_releases_owned_processes_auth_and_artifacts` | Permisos 0700/0600, procesos terminados, `Xauthority`, directorio, socket y lock eliminados, `CleanupReport` limpio. |
| `witness_runs_with_sanitized_private_environment` | El testigo solo hereda la lista blanca de variables; sin `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, etc. |
| `explicit_connection_refuses_display_zero_and_mismatched_socket` | Se rechaza el display `:0` y endpoints cuyo socket no corresponde al display declarado. |
| `lost_private_session_never_reconnects_to_default_or_human_display` | Con `DISPLAY` apuntando al servidor humano simulado, tras matar el Xvfb del agente se obtiene `SessionLost`, sin reconexión y sin cambios en el humano; la limpieza retira lock/socket huérfanos. |
| `live_media` (5 pruebas) | Validación de perfil; conflación del slot y cursores independientes; límites de fps/tamaño/códec sin cargos; presupuesto agotado en ambos sentidos con descarte del buffer y parada terminal; ledger atómico y overflow. |
| `live_perception` (3 pruebas) | Simulación sintética de 10 s: 300 frames, cursores rápido/lento (0 y 266 saltos), latencia p95 16,7 ms, bytes exactos en ambos sentidos, controlador local con puntuación; presupuesto pequeño falla cerrado; configuración inválida rechazada. |
| `agent-tools/protocol` (4 pruebas) | Capacidades, envelope JSON, errores estables, límite de línea, campos desconocidos, stats, shutdown y mapeo de errores de escritorio. |
| `agent_protocol` (2 pruebas) | Un agente controla una sesión real por JSON-lines: open, list, observe, move, type, click, rechazos atómicos, limpieza por stop/shutdown, EOF y límite de sesiones; IDs no reutilizados. |
| `modes_and_viewer` (3 pruebas) | Modo shared con consentimiento que mueve el puntero real de un display externo simulado y lo conserva al cerrar; auditoría 0600 sin contenido, pause-file y kill-file; visor loopback solo lectura (HTML/JSON/BMP 720x420) y handoff operador -> agente con retorno de control. |

## Seguridad y límites

- El adaptador de la etapa 0 solo abre el socket Unix indicado en
  `DisplayEndpoint` y presenta la cookie `MIT-MAGIC-COOKIE-1` de 128 bits
  generada desde `/dev/urandom`.
- Los procesos hijos se lanzan con `env_clear()` y lista blanca
  (`DISPLAY`, `XAUTHORITY`, `HOME`, `TMPDIR`, `XDG_*`, `PATH`, `LANG`);
  no heredan el display, Wayland, D-Bus de sesión ni el resto del entorno
  personal. Cada hijo usa su propio grupo de procesos.
- El directorio de sesión se crea con modo `0700` y el archivo `Xauthority`
  con `0600`.
- El destino se reverifica antes de cada carácter y antes de mover/clicar; no
  se aceptan coordenadas fuera de la ventana testigo ni del monitor.
- Tras perder la sesión no hay reintentos ni reconexión silenciosa al
  escritorio humano. `SessionLost` es un error terminal para esa conexión.
- En percepción en vivo, un perfil debe autorizarse por tarea; al parar o
  agotar presupuesto se descarta el frame retenido y no hay reconexión. El
  fixture sintético no captura ninguna pantalla real.
- El servidor de agentes (`agent-cli serve`) limita a 8 sesiones, líneas de 64 KiB y textos ASCII de 4096 caracteres; rechaza campos desconocidos y limpia todas sus sesiones en `shutdown`, EOF o caída del proceso.
- En `shared`, el consentimiento es por sesión y el display externo nunca se
  mata al cerrar; el visor escucha solo en `127.0.0.1`, el token de operador no
  se devuelve al agente y el handoff bloquea la entrada del agente hasta que el
  operador lo libera. Para acceso remoto se usa un túnel autenticado.
- No se usan capturas de escritorio real, portapapeles, OCR ni accesibilidad en
  esta etapa; el visor solo captura la ventana testigo de la sesión.
- **Límite real de Xvfb:** separa la interacción gráfica, pero con el mismo
  usuario los procesos aún pueden acceder a archivos, sockets y credenciales
  personales. Para herramientas externas hará falta limitar permisos y montar
  solo una carpeta de intercambio; para software no confiable, una VM. Xvfb
  suele renderizar por software, así que no sirve para prometer rendimiento de
  juego en tiempo real con GPU.
- No hay gestor de ventanas en la sesión privada; la ventana testigo toma el
  foco explícitamente. El teclado asume el mapa X11 estándar (US); tildes,
  teclas muertas y diseño español corresponden a la etapa 2.
- No se ha añadido bus D-Bus privado porque la etapa 0 no lo necesita para el
  testigo; el entorno lo excluye explícitamente en lugar de heredarlo.

## Integración continua

[`.github/workflows/stage0.yml`](.github/workflows/stage0.yml) instala
`xvfb`, `xauth` y `x11-utils` en Ubuntu, ejecuta formato, Clippy con
`-D warnings`, todas las pruebas del workspace, las demostraciones `demo` y
`live-demo` y una comprobación de `serve` con `capabilities` (protocolo /2).

## Licencia

MIT; consulta [`LICENSE`](LICENSE).
