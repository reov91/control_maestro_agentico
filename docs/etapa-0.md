# Etapa 0 · Diseño, contratos y evidencia

## Objetivo

Construir solo el laboratorio Linux de la etapa 0:

1. una sesión `Xvfb` privada con autenticación X temporal;
2. una ventana testigo controlada;
3. una conexión explícita que verifica la identidad del destino antes de
   enviar entrada;
4. dos servidores virtuales independientes en las pruebas, uno de ellos
   representando al usuario;
5. movimiento de puntero y tecleo únicamente en el servidor del agente,
   confirmando el estado de ambos antes y después;
6. simulación de pérdida de sesión sin reconexión automática al escritorio
   real;
7. liberación de procesos propios al salir.

Sin IA, MCP, interfaz de administración ni acceso al escritorio real.

## Flujo de una sesión de etapa 0

```text
XvfbSession::start(config)
  ├─ resuelve Xvfb y xauth (config / XVFB_BIN / XAUTH_BIN / PATH)
  ├─ elige display aleatorio 100..=9099, distinto de 0 y del DISPLAY actual,
  │  libre de socket y lock
  ├─ crea directorio 0700 (home, tmp, run, config, cache, data)
  ├─ escribe Xauthority 0600 con cookie MIT-MAGIC-COOKIE-1 de 128 bits
  ├─ lanza Xvfb :N -screen 0 WxHxD -nolisten tcp -auth <archivo> -noreset
  │  con entorno mínimo y grupo de procesos propio
  └─ espera el socket /tmp/.X11-unix/XN con plazo máximo

Rig::start(witness, config)
  ├─ genera token aleatorio de 128 bits
  ├─ lanza witness --token <token> con el entorno saneado de la sesión
  ├─ ExplicitConnection::connect_explicit(endpoint)
  │    ├─ valida endpoint (display != 0 y socket canónico)
  │    ├─ UnixStream::connect(socket) + cookie explícita
  │    ├─ comprueba extensión XTEST y versión
  │    └─ carga mapa de teclado del servidor
  └─ busca la ventana por token y la observa hasta que sea visible
```

## Contratos del plan frente a la implementación

| Contrato conceptual | Etapa 0 |
|---|---|
| `Session.open(profile)` | `XvfbSession::start(&SessionConfig)` |
| `Observe.query(...)` | `ExplicitConnection::observe_witness(&TargetId)` lee propiedades y consulta puntero/foco |
| `Route.choose(...)` | Estrategia fija determinista para la etapa 0: XTEST sobre la sesión privada; no hay router todavía |
| `Execute.apply(...)` | `move_pointer`, `type_text`, `click`; cada uno verifica el destino antes de actuar |
| `Verify.check(...)` | Relectura de `_CONTROL_MAESTRO_TEXT`, `_CONTROL_MAESTRO_CLICKS`, `_CONTROL_MAESTRO_REV`, puntero y foco; errores `VerificationFailed` / `EvidenceTimeout` |
| `Session.stop(...)` | `XvfbSession::stop() -> CleanupReport` (también en `Drop`) |

Cada `TargetId` contiene `display`, `window`, `pid` y `generation` (token
aleatorio de la instancia testigo). Así un identificador de ventana reciclado
no puede aceptarse como el destino original.

## Propiedades de la ventana testigo

| Propiedad X11 | Tipo | Contenido |
|---|---|---|
| `_CONTROL_MAESTRO_TOKEN` | UTF-8 string | Token aleatorio de identidad/generación |
| `_CONTROL_MAESTRO_PID` | CARDINAL | PID del proceso testigo |
| `_CONTROL_MAESTRO_TEXT` | UTF-8 string | Texto tecleado recibido |
| `_CONTROL_MAESTRO_REV` | CARDINAL | Revisión que aumenta con cada evento de estado |
| `_CONTROL_MAESTRO_CLICKS` | CARDINAL | Pulsaciones de botón recibidas |

La ventana se crea con fondo blanco, se mapea, toma el foco de entrada y
selecciona `Expose`, `KeyPress`, `ButtonPress` y `StructureNotify`. El texto
se dibuja con la fuente básica `fixed` de forma best-effort; la verdad
verificable son las propiedades anteriores, no los píxeles.

## Entrada y evidencia

- **Puntero:** `move_pointer(target, rel_x, rel_y)` valida que la coordenada
  relativa esté dentro de la ventana y que la coordenada raíz esté dentro del
  monitor; envía `MotionNotify` por XTEST, sincroniza con el servidor y
  comprueba que `QueryPointer` devuelve exactamente la coordenada esperada.
- **Clic:** `click(target, boton)` exige que el puntero esté dentro de la
  ventana, envía `ButtonPress`/`ButtonRelease`, espera
  `_CONTROL_MAESTRO_CLICKS = base + 1` y devuelve un recibo con revisión y
  evidencia.
- **Texto:** `type_text(target, texto)` rechaza caracteres no ASCII antes de
  enviar nada. Para cada carácter: reverifica identidad, pulsa `Shift_L` si
  hace falta, pulsa/suelta la tecla, sincroniza y espera a que
  `_CONTROL_MAESTRO_TEXT` coincida exactamente con el prefijo esperado. Un
  fallo de foco, destino o evidencia detiene la operación con error.
- Los tiempos de espera son plazos máximos con sondeo acotado (2 s por defecto,
  intervalo de 2 ms), no pausas fijas de sincronización.
- Tras matar Xvfb, cualquier petición sobre la conexión devuelve
  `DesktopError::SessionLost`; no existe ningún camino de código que vuelva a
  abrir un socket.

## Limpieza

`XvfbSession::stop` es idempotente y:

1. envía `SIGTERM` al grupo de procesos de cada hijo propio y espera con
   plazo; si no sale, `SIGKILL` y recolecta el proceso;
2. hace lo mismo con Xvfb (plazo mayor);
3. elimina `/tmp/.X<N>-lock` y `/tmp/.X11-unix/X<N>` solo si el lock contiene
   el PID de nuestro Xvfb (caso de pérdida abrupta);
4. elimina el directorio de sesión completo (incluido `Xauthority`) y
   comprueba que ya no existe;
5. devuelve `CleanupReport` con procesos terminados, procesos que ya habían
   salido, PIDs restantes, artefactos retirados y banderas de auth/directorio.

## Matriz de pruebas de etapa 0

Ejecutar con `cargo test --workspace --locked` y `Xvfb`/`xauth` disponibles.

| Criterio del plan | Prueba | Resultado esperado |
|---|---|---|
| Dos focos independientes, cero eventos cruzados en 100 ciclos | `stage0::independent_focus_zero_crossed_events_for_100_cycles` | El testigo humano conserva texto vacío, revisión, puntero, foco y clics en cada uno de los 100 ciclos; el agente recibe exactamente el texto esperado. |
| Fallo seguro al desconectar el servidor | `session_loss::lost_private_session_never_reconnects_to_default_or_human_display` | `SessionLost` en observar/mover/teclear/clicar; estado humano idéntico; lock/socket huérfanos eliminados; sin procesos restantes. |
| Verificar identidad del destino antes de enviar entrada | `stage0::mismatched_target_identity_blocks_input_before_sending` | `TargetMismatch` para token/PID/display/ventana erróneos y estado intacto. |
| No recurrir al display predeterminado | `stage0::explicit_connection_refuses_display_zero_and_mismatched_socket` y prueba de pérdida con `DISPLAY` apuntando al humano | `:0` y endpoints incoherentes rechazados; nunca se abre el display heredado. |
| Entorno aislado de hijos | `stage0::witness_runs_with_sanitized_private_environment` | Solo variables de la lista blanca; sin Wayland, D-Bus de sesión ni display humano. |
| Liberar procesos y credenciales propios | `stage0::cleanup_releases_owned_processes_auth_and_artifacts` | `CleanupReport::is_clean()`, permisos 0700/0600, PIDs ausentes, directorio/socket/lock eliminados. |
| Entrada no soportada sin efectos parciales | `stage0::unsupported_character_is_rejected_before_any_key_is_sent` | `UnsupportedCharacter` antes de teclear el prefijo ASCII. |

## Dependencias

- `x11rb` 0.13.2 (Rust puro, característica `xtest`; sin `libxcb`).
- `thiserror`, `libc` (señales y comprobación de PIDs).
- `Xvfb` y `xauth` del sistema.
- `xvfb-run`/`xdpyinfo` solo son útiles para la comprobación manual de
  extensiones; las pruebas no los necesitan.

En CI se usa Ubuntu con `xvfb`, `xauth` y `x11-utils`. En sistemas donde el
repositorio no empaquete `Xvfb`, se puede apuntar `XVFB_BIN` a un binario
compatible (por ejemplo, extraído de un RPM de Fedora) siempre que sus
bibliotecas estén presentes.

## Próximas etapas (fuera de este bloque)

- Etapa 1: contratos completos de `agent-core`, política, simulador, CLI de
  control y cancelación con reloj sustituible.
- Etapa 2: gestor de ventanas ligero, texto Unicode/tildes con diseño español,
  teclas muertas, guardado en archivo y verificación de bytes.
- Etapa 3+: AT-SPI, DAMAGE, presupuestos de bytes, MCP, Blender, planificación
  y portabilidad.
