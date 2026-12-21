# Servidor MCP de Control Maestro

`agent-cli mcp` expone el mismo plano de herramientas de `agent-cli serve`
como **servidor MCP (Model Context Protocol) por stdio**, JSON-RPC 2.0 con un
mensaje por línea. MCP actúa solo como **plano de control**: el bucle rápido,
la captura, la calibración y el control del host viven en el daemon local.

## Arranque

```bash
agent-cli mcp [--witness-bin <ruta>] [opciones de serve]

# Ejemplos
agent-cli mcp --witness-bin ./target/debug/witness
agent-cli mcp --shared-host --audit-log /tmp/control-maestro-audit.jsonl \
  --pause-file /tmp/agent.pause --kill-file /tmp/agent.kill
```

Configuración típica de un cliente MCP (ruta absoluta al binario):

```json
{
  "mcpServers": {
    "control-maestro": {
      "command": "/ruta/a/agent-cli",
      "args": ["mcp", "--shared-host", "--audit-log", "/tmp/control-maestro-audit.jsonl"]
    }
  }
}
```

Sin `--shared-host`, solo están disponibles los modos `private` y `shared`
explícito; con `--shared-host` se habilita `shared-host` (escritorio real KDE
por uinput + spectacle), siempre con `consent: true` por sesión.

## Métodos JSON-RPC

| Método | Respuesta |
|---|---|
| `initialize` | `protocolVersion` (se devuelve la solicitada), `capabilities.tools`, `serverInfo` |
| `notifications/initialized` | Notificación sin respuesta |
| `ping` | `{}` |
| `tools/list` | 16 herramientas con `inputSchema` JSON Schema |
| `tools/call` | `{content:[{type:"text",text}], structuredContent?, isError}` |

Errores de protocolo usan códigos JSON-RPC (`-32700` parse, `-32601` método,
`-32602` parámetros). Los errores de herramienta (`host_unavailable`,
`consent_required`, `awaiting_human`, `not_calibrated`...) se devuelven como
resultado con `isError: true` y el objeto `{code,message}` en el texto.

## Herramientas

| Herramienta | Uso |
|---|---|
| `capabilities` | Protocolo, modos, límites y configuración |
| `list_sessions` | Sesiones abiertas, modo, destino y estado de control |
| `open_session` | Abre sesión `private`, `shared` o `shared-host` (consentimiento) |
| `observe` | Observación/estado sin enviar entrada |
| `calibrate` | Evento de calibración: ancla + 8 sondas irregulares, ganancias y RMSE |
| `move_by` | Movimiento relativo del puntero real |
| `move_to` | Movimiento absoluto con perfil calibrado y dead-reckoning local |
| `move_path` | Trayectoria irregular de waypoints ejecutada localmente |
| `verify_pointer` | Compara posición real observada vs esperada y devuelve `error_px` |
| `click` | Botón 1/2/3 en el destino o host |
| `type_text` | Texto ASCII (valida todo antes de enviar) |
| `pause_session` / `resume_session` | Pausa/reanudación del agente |
| `handoff_session` | Bloquea al agente y exige operador humano |
| `stop_session` | Cierra sesión y devuelve evidencia de limpieza |
| `shutdown` | Detiene todas las sesiones y termina el bucle MCP |

## Principios

- **Nada de vídeo continuo por MCP ni por el LLM**: el stream de vídeo y el
  control rápido local son plano de datos (ADR 0001/0002). MCP envía órdenes,
  recibe estados y resultados medidos.
- **CAPTCHA/verificación humana**: sin resolución automática ni evasión; solo
  `handoff_session` y operador remoto en el visor.
- **Seguridad**: mismas reglas que `serve`: consentimiento para
  `shared`/`shared-host`, auditoría 0600, pausa/kill por archivos, sin
  fallback al escritorio humano, limpieza al recibir `shutdown` o EOF.

## Pruebas

`crates/agent-tools/tests/mcp.rs` cubre `initialize`+`notifications/initialized`,
`tools/list` (16 herramientas), `tools/call`, errores estructurados, errores
JSON-RPC, bucle `run` y parada con `shutdown`. Smoke:

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}' \
  | agent-cli mcp
```
