# Política de seguridad

Esta política cubre la etapa 0, el servidor de herramientas para agentes
(protocolo JSON-lines /2), los modos de interacción y el visor/handoff local.
El proyecto no publica binarios ni ofrece aislamiento fuerte del sistema
anfitrión.

## Modelo de amenaza

- El modo por defecto es `private`: `Xvfb` propio, autenticación temporal,
  display aleatorio distinto de 0 y del `DISPLAY` humano, sin reconexión ni
  fallback al escritorio real.
- El modo `shared` solo se habilita con un endpoint y un objetivo configurados
  explícitamente por el usuario en la línea de comandos y exige
  `"consent": true` en `open_session`. Cerrar una sesión compartida no mata el
  display externo ni sus procesos. Solo hay una sesión compartida a la vez.
- La identidad del destino (display, ventana, PID y token de generación) se
  verifica antes de cada envío de entrada y se comprueba evidencia tras cada
  acción. Carácter no soportado, coordenada fuera de rango, botón inválido o
  sesión detenida no envían entrada ni dejan estado parcial.
- Los procesos hijos propios se lanzan con `env_clear()` y lista blanca, con
  grupo de procesos propio. Los archivos temporales son 0600 en directorio 0700
  y se eliminan al cerrar; una sesión compartida nunca toca procesos ajenos.
- El servidor limita a 8 sesiones, líneas de 64 KiB y textos ASCII de 4096
  caracteres; rechaza campos desconocidos; limpia todas sus sesiones en
  `shutdown`, EOF o caída.

## Control del usuario y transparencia

- **Visor local de solo lectura** en `127.0.0.1` (nunca `0.0.0.0`): HTML,
  estado JSON sin cookie/token y BMP de la ventana objetivo. Para acceso remoto
  debe usarse un túnel autenticado (SSH/WireGuard/Tailscale); el visor no
  implementa TLS ni autenticación de red para lectura.
- **Canal de operador humano**: requiere un token efímero generado al iniciar
  `--viewer`, impreso solo en `stderr` y nunca devuelto por el protocolo del
  agente. Las rutas de entrada del operador solo actúan cuando la sesión está
  en `handoff`; el agente no puede liberar el handoff por sí mismo.
- **Handoff para verificaciones humanas**: el agente solicita `handoff_session`;
  su entrada queda bloqueada (`awaiting_human`) y el usuario puede resolver
  CAPTCHA o confirmaciones remotamente con puntero/teclado reales y devolver el
  control. No se implementa evasión ni resolución automática de CAPTCHA.
- **Pausa y parada externas**: `--pause-file` bloquea la entrada del agente
  (`paused_by_user`) sin impedir observar o limpiar; `--kill-file` detiene
  todas las sesiones y el servidor (`emergency_stop`) en la siguiente
  petición. Son archivos que el usuario controla fuera del modelo.
- **Auditoría**: `--audit-log` escribe JSONL 0600 por petición con hora, id,
  operación, sesión, modo, resultado, código de error, latencia y bytes de
  petición/respuesta. No registra texto tecleado, parámetros, etiquetas, tokens
  ni frames.

## Límites conocidos

- Xvfb separa la interacción gráfica, no el sistema de archivos ni las
  credenciales del mismo usuario. Un agente que controla `agent-cli serve`
  tiene los permisos del usuario que lo lanzó.
- El modo `shared` actual usa un testigo X11 en un display explícito y mueve su
  puntero real mediante XTEST. En KDE Plasma Wayland nativo, controlar ventanas
  Wayland y capturar la pantalla completa requiere portales
  `RemoteDesktop`/`ScreenCast`/PipeWire o `libei`; XTEST solo cubre
  X11/XWayland. No se asume que `DISPLAY=:0` baste.
- El visor muestra BMP a baja frecuencia (sondeo ~3 Hz), no un stream de vídeo
  continuo. El operador actual solo escribe ASCII.
- El visor de solo lectura no autentica clientes locales (cualquier proceso del
  mismo usuario/host que alcance el puerto loopback puede ver el frame y el
  estado). El túnel debe restringir el acceso; el token de operador protege la
  entrada, no la lectura.

## Cómo informar de una vulnerabilidad

No publiques datos sensibles, tokens ni capturas personales en un issue
público. Abre un informe privado con una descripción del fallo, pasos de
reproducción mínimos sin datos reales y las versiones de sistema, Rust, Xvfb y
aplicación afectadas. Antes de una publicación estable se definirá un canal
privado de coordinación.
