# ADR 0002 · Modos de interacción y control remoto con handoff humano

- **Estado:** fundamentos implementados y probados en laboratorio; adaptador
  real de escritorio anfitrión (Wayland/KDE) y transporte remoto, pendientes.
- **Fecha:** 2026-12-20
- **Relacionado:** [ADR 0001](0001-percepcion-en-vivo.md),
  [protocolo de agente](../protocolo-agente.md).

## Contexto

El sistema ya tenía un modo privado (`Xvfb`) y un perfil de percepción en vivo.
El usuario quiere además controlar su propio equipo **de forma remota**, sin
tener que acercarse físicamente al teclado y al ratón cada vez que aparece una
verificación humana (CAPTCHA). El principio acordado es que **todas las formas
de interacción estén disponibles y se elija según el propósito**, no que una
sustituya a la otra.

Límite explícito: no se implementa ni se optimiza la evasión de CAPTCHA
(trayectorias "humanas", resolución automática, engaño de análisis anti-bot).
Sí se implementa el flujo legítimo: el agente detecta o declara que necesita un
humano, entra en `handoff`, y el usuario toma el control **remotamente**,
resuelve la verificación y devuelve el control.

## Modos y roles

| Modo / rol | Qué controla | Puntero/foco | Cuándo se usa |
|---|---|---|---|
| `private` (defecto) | `Xvfb` propio + testigo | Virtual del servidor privado | Tareas automatizadas, pruebas, aislamiento |
| `shared` + `consent: true` | Display explícitamente configurado (p. ej. escritorio existente) | **Puntero/foco reales del display** | Tarea acordada sobre un escritorio o app existente |
| Visor de solo lectura | Observa una sesión | No envía entrada | Que el usuario vea lo que hace el agente |
| Operador humano (`handoff`) | Controla la sesión durante la pausa del agente | Puntero/teclado reales del display de la sesión | CAPTCHA, confirmaciones, correcciones |
| `live` (ADR 0001) | Observación continua comprimida | — | Juegos/control en tiempo real |

La modalidad de observación (snapshot/delta/live) es ortogonal al modo de
interacción (private/shared) y al rol (agente/observador/operador humano).

## Reglas de selección

1. Por defecto, `private`. Nunca se pasa a `shared` ni al display humano por
   fallback si falla una sesión privada.
2. `shared` exige configuración explícita del endpoint y del objetivo, y
   `"consent": true` en `open_session`. Sin consentimiento devuelve
   `consent_required`; sin configuración, `shared_unavailable`; solo una
   sesión compartida abierta a la vez (`shared_in_use`).
3. Cerrar una sesión `shared` **no** mata el display externo ni sus procesos:
   `external_session_preserved: true`, `cleanup: null`. La sesión `private`
   sí termina y limpia todo lo propio.
4. Mientras el agente tiene el control, el visor es solo lectura. La ruta de
   operador solo inyecta entrada si la sesión está en estado `handoff`,
   autenticada con un token de operador que nunca se devuelve por el protocolo
   del agente.
5. El agente solicita `handoff_session`; su entrada queda bloqueada con
   `awaiting_human` (observar sí funciona). El operador humano usa la página de
   operador para mover, pulsar y escribir; al pulsar "Devolver control", el
   estado pasa a `active` y el agente continúa. El agente no puede liberar el
   handoff por sí mismo (`resume_session` también devuelve `awaiting_human`).
6. Control fuera del modelo: archivos `--pause-file` (bloquea entrada con
   `paused_by_user`, deja observar) y `--kill-file` (en la siguiente petición:
   `emergency_stop`, detiene todas las sesiones y termina el bucle). El usuario
   puede crearlos desde su terminal o por su canal remoto aunque el agente esté
   bloqueado.
7. Auditoría: `--audit-log` escribe una línea JSONL 0600 por petición con
   `ts_ms`, `id`, `op`, `session`, `mode`, `ok`, `error_code`,
   `latency_us`, `request_bytes`, `response_bytes`. No guarda parámetros,
   texto tecleado, tokens ni contenido de frames.

## Visor local y camino remoto

El visor (`crates/agent-tools/src/viewer.rs`) escucha **solo en
`127.0.0.1`** y sirve:

- `GET /`: página de solo lectura con badge "SOLO LECTURA", selector de
  sesiones, imagen BMP de la ventana objetivo y estado.
- `GET /api/sessions`, `GET /api/state?session=...`: estado JSON sin cookie ni
  token de operador.
- `GET /frame.bmp?session=...`: captura X11 de la ventana objetivo (BMP 24
  bits) con una cruz roja dibujada en la posición real del puntero. Se actualiza
  por sondeo (~3 Hz) desde la página; no es el stream comprimido del ADR 0001.
- `GET /operator?token=...`, `POST /operator/input?session=...`,
  `POST /operator/release?session=...`: canal del operador humano, protegido
  por `X-Operator-Token` (o el parámetro del enlace inicial). El token se
  imprime en `stderr` al lanzar `agent-cli serve --viewer`, nunca en las
  respuestas al agente.

Para usarlo desde otro dispositivo no se abre ningún puerto público: se accede
a `127.0.0.1` a través de un túnel autenticado (SSH `-L`, WireGuard o
Tailscale). El visor no implementa TLS ni autenticación de red para el modo
solo lectura; por eso escucha solo en loopback. El operador usa un token
efímero por proceso.

Flujo de CAPTCHA / verificación humana (sin evasión):

1. El agente (o una regla) decide que la tarea requiere un humano y llama a
   `handoff_session`.
2. El usuario abre la URL de operador desde su portátil/teléfono a través del
   túnel, ve la pantalla y resuelve la verificación con puntero/teclado reales.
3. Pulsa "Devolver control". El agente observa `control_state: active` y
   continúa, verificando el resultado como siempre.

La detección automática de "esto es un CAPTCHA" será una señal de percepción
(etapa 3); el servidor no incluye ningún resolvedor ni heurística de evasión.

## Captura y entrada en el host real (Linux)

La implementación actual de `shared` usa el mismo adaptador X11 explícito:
valida endpoint/cookie, muestra la ventana testigo, mueve el puntero real del
display con XTEST y captura su ventana. Se probó con un segundo `Xvfb` que
representa el escritorio existente, nunca con el escritorio del usuario.

Para el anfitrión real con KDE Plasma Wayland (el entorno de esta máquina):

- Aplicaciones X11/XWayland: `DISPLAY=:0` puede usarse como endpoint
  compartido si el usuario lo autoriza y aporta una ventana testigo;
  `connect_explicit_shared` permite el display 0 solo en este modo explícito.
- Puntero/teclado global nativo Wayland: requiere el portal
  `org.freedesktop.portal.RemoteDesktop` (+ `ScreenCast`/PipeWire) o
  `libei`, con permiso del compositor. XTEST sobre XWayland no controla
  todas las ventanas nativas. Hay que comprobar soporte por versión de KDE.
- Captura de ventana completa y apps arbitrarias: hoy el testigo es una
  ventana X11; para apps nativas/opacas hacen falta captura Wayland y
  percepción visual (etapa 3), más el stream del ADR 0001 si se quiere vídeo
  fluido en vez de BMP a 3 Hz.
- Entrada Unicode/tildes sigue siendo etapa 2 (el operador actual escribe
  ASCII por el canal de handoff).

## Procedimiento de prueba implementado

`crates/fixtures/tests/modes_and_viewer.rs`:

1. `shared_mode_requires_consent_and_preserves_external_display`:
   sin consentimiento no abre; con consentimiento mueve el puntero real del
   display externo simulado, escribe, pulsa; al cerrar la sesión compartida el
   display externo y sus procesos siguen vivos; solo una sesión compartida a la
   vez.
2. `audit_pause_and_kill_files_control_the_agent`: el diario 0600 registra
   cada petición sin texto tecleado ni etiquetas; `pause-file` bloquea teclear
   y mover con `paused_by_user` mientras `observe` sigue funcionando;
   `pause_session/resume_session`; `kill-file` produce `emergency_stop` y
   limpia procesos/socket/lock.
3. `viewer_is_read_only_and_operator_handoff_returns_control`: el visor sirve
   HTML, estado JSON y BMP real con dimensiones correctas; el operador sin
   handoff recibe 409; con `handoff_session` el agente queda bloqueado
   (`awaiting_human`); el operador autenticado mueve el puntero real del
   display externo, pulsa y escribe; token incorrecto da 403; "release"
   devuelve el control al agente y el agente continúa; cerrar la sesión no mata
   el display externo.

## Pendiente / siguientes pasos

1. Adaptador real de host KDE Wayland: sondeo de portal RemoteDesktop/ScreenCast
   y/o X11/XWayland explícito; nunca por defecto.
2. Captura de pantalla completa/ventana nativa para el visor y el operador
   (sustituir el BMP de testigo por regiones reales; después conectar el perfil
   live del ADR 0001).
3. Detección de desafíos como señal de handoff (sin resolverlos).
4. Transporte remoto: documentar/recomendar túnel SSH/WireGuard/Tailscale; no
   exponer el visor en `0.0.0.0`.
5. Soporte de teclado completo (tildes/Unicode) para el operador y el agente.
