//! Stage 0 CLI: private Xvfb sessions, a controlled witness and an explicit
//! adapter connection.  No AI, MCP, admin UI or real-desktop access.

use agent_core::DisplayEndpoint;
use agent_tools::{AgentServer, SharedTarget};
use desktop_linux::{DesktopError, WitnessObservation};
use fixtures::harness::Rig;
use fixtures::live_game::{run_live_simulation, SimGameConfig};
use live_media::StopReason;
use session::{CleanupReport, SessionConfig};
use std::env;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const HELP: &str = r#"Control Maestro · Etapa 0 + modos + agente (laboratorio Linux)

Uso:
  agent-cli demo [--text <ASCII>] [--witness-bin <ruta>]
  agent-cli live-demo [--seconds <1..60>]
  agent-cli serve [--witness-bin <ruta>] [opciones]
  agent-cli mcp [--witness-bin <ruta>] [opciones]
  agent-cli --help

El comando demo:
  1. arranca dos servidores Xvfb privados independientes (uno simula el
     escritorio humano y otro es la sesión privada del agente);
  2. verifica la identidad aleatoria de cada ventana testigo;
  3. mueve el puntero, teclea y pulsa un botón solo en la sesión del agente;
  4. confirma que el estado de la sesión humana no cambió;
  5. mata Xvfb del agente y comprueba que el adaptador falla con SessionLost
     sin reconectarse al display humano;
  6. libera procesos, sockets, locks y credenciales temporales.

El comando live-demo:
  ejecuta la simulación determinista del perfil de percepción en vivo
  (juego sintético 60 Hz, stream 30 fps, control local 30 Hz, planificador
  2 Hz sobre el mismo slot de último frame). No usa códec, GPU, red ni Xvfb.

El comando serve:
  expone sesiones privadas o compartidas como herramientas JSON-lines por
  stdin/stdout para un agente (open_session, observe, move_pointer,
  type_text, click, pause_session, resume_session, handoff_session,
  stop_session, shutdown...). Cada petición y respuesta es una línea JSON.
  Todas las sesiones se limpian con shutdown, EOF de stdin o al salir.

  Modos de sesión (open_session):
    "mode":"private" (por defecto): Xvfb nuevo y aislado.
    "mode":"shared" + "consent":true: display explícito ya configurado con
      --shared-display/--shared-cookie/--shared-token. No mata la sesión
      externa al cerrar. Sin consent:true devuelve consent_required.

  Opciones de control y transparencia:
    --viewer [--viewer-port N]  visor local de solo lectura en 127.0.0.1 y
                                canal de operador humano para handoff. La URL
                                y el token de operador se escriben en stderr
                                (nunca en stdout del protocolo).
    --audit-log <ruta>          diario JSONL 0600 por petición (sin texto
                                tecleado ni parámetros sensibles).
    --pause-file <ruta>         si existe, bloquea la entrada del agente
                                (paused_by_user); la observación sigue.
    --kill-file <ruta>          si existe, detiene todas las sesiones y el
                                servidor en la siguiente petición.
    --shared-display <N> --shared-cookie <32hex> --shared-token <token>
                                configura el objetivo de modo shared (todas
                                juntas).
    --shared-host               habilita el modo shared-host (escritorio real
                                KDE Wayland via uinput + spectacle); exige
                                consent:true por sesión y mueve tu ratón real.

  Ejemplo:
    echo '{"id":1,"op":"capabilities"}' | ./target/debug/agent-cli serve

El comando mcp:
  sirve el mismo plano de herramientas como servidor MCP JSON-RPC 2.0 por
  stdio (initialize, tools/list, tools/call): open_session, calibrate,
  move_to, move_path, verify_pointer, click, type_text, observe, handoff,
  stop_session... Acepta las mismas opciones que serve (--shared-host,
  --audit-log, --pause-file, --kill-file, etc.).

La entrada de texto actual es ASCII (X11/XTEST); las tildes, teclas muertas y
el diseño español se abordan en la etapa 2. En modo shared con un testigo el
puntero real del display configurado se mueve; no se evaden CAPTCHA: el flujo
previsto es handoff a un operador humano que devuelve el control.
"#;

struct DemoOptions {
    text: String,
    witness_bin: Option<PathBuf>,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        print!("{HELP}");
        return;
    }

    let result = match args[0].as_str() {
        "demo" => parse_demo_options(&args[1..]).and_then(run_demo),
        "live-demo" => parse_live_demo_options(&args[1..]).and_then(run_live_demo),
        "serve" => parse_serve_options(&args[1..]).and_then(run_serve),
        "mcp" => parse_serve_options(&args[1..]).and_then(run_mcp),
        other => Err(format!("orden desconocida: {other}\n\n{HELP}")),
    };

    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn parse_demo_options(args: &[String]) -> Result<DemoOptions, String> {
    let mut options = DemoOptions {
        text: "pinguino 123".to_string(),
        witness_bin: None,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--text" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "falta el valor de --text".to_string())?;
                if value.is_empty() || !value.is_ascii() {
                    return Err(
                        "--text debe ser una cadena ASCII no vacía en la etapa 0".to_string()
                    );
                }
                options.text = value.clone();
                index += 2;
            }
            "--witness-bin" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "falta el valor de --witness-bin".to_string())?;
                options.witness_bin = Some(PathBuf::from(value));
                index += 2;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("argumento desconocido para demo: {other}")),
        }
    }
    Ok(options)
}

fn find_witness_bin(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if is_executable(&path) {
            return Ok(path);
        }
        return Err(format!(
            "--witness-bin no es un ejecutable: {}",
            path.display()
        ));
    }
    if let Some(path) = env::var_os("CONTROL_MAESTRO_WITNESS_BIN") {
        let path = PathBuf::from(path);
        if is_executable(&path) {
            return Ok(path);
        }
        return Err(format!(
            "CONTROL_MAESTRO_WITNESS_BIN no es un ejecutable: {}",
            path.display()
        ));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("witness");
            if is_executable(&sibling) {
                return Ok(sibling);
            }
        }
    }
    Err(
        "no se encontró el binario «witness»; ejecuta «cargo build --workspace», \
         indica --witness-bin <ruta> o define CONTROL_MAESTRO_WITNESS_BIN"
            .to_string(),
    )
}

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

fn run_demo(options: DemoOptions) -> Result<(), String> {
    let witness_bin = find_witness_bin(options.witness_bin)?;
    let config = SessionConfig {
        startup_timeout: Duration::from_secs(10),
        ..Default::default()
    };

    println!("== Control Maestro · Etapa 0 ==");
    println!("testigo: {}", witness_bin.display());

    let human = Rig::start(&witness_bin, &config)
        .map_err(|error| format!("no se pudo iniciar la sesión humana simulada: {error}"))?;
    let mut agent = match Rig::start(&witness_bin, &config) {
        Ok(rig) => rig,
        Err(error) => {
            let report = human.stop();
            print_report("limpieza humana simulada", &report);
            return Err(format!(
                "no se pudo iniciar la sesión privada del agente: {error}"
            ));
        }
    };

    let steps = run_steps(&human, &mut agent, &options.text);

    let agent_report = agent.stop();
    let human_report = human.stop();

    println!();
    print_report("limpieza sesión agente", &agent_report);
    print_report("limpieza sesión humana simulada", &human_report);

    if !agent_report.is_clean() {
        return Err(format!(
            "la limpieza del agente no quedó limpia: {agent_report:?}"
        ));
    }
    if !human_report.is_clean() {
        return Err(format!(
            "la limpieza de la sesión humana simulada no quedó limpia: {human_report:?}"
        ));
    }

    steps?;
    println!();
    println!("RESULTADO: OK");
    Ok(())
}

fn run_steps(human: &Rig, agent: &mut Rig, text: &str) -> Result<(), String> {
    println!(
        "sesión humana simulada: display :{} ({})",
        human.session.display_number(),
        human.endpoint().socket_path.display()
    );
    println!(
        "sesión privada del agente: display :{} ({})",
        agent.session.display_number(),
        agent.endpoint().socket_path.display()
    );

    let human_before = human
        .observe()
        .map_err(|error| format!("observar sesión humana: {error}"))?;
    let agent_before = agent
        .observe()
        .map_err(|error| format!("observar sesión agente: {error}"))?;
    println!();
    print_observation("antes humano", &human_before);
    print_observation("antes agente", &agent_before);

    let move_receipt = agent
        .move_pointer(120, 140)
        .map_err(|error| format!("mover puntero: {error}"))?;
    println!();
    println!(
        "acción: mover puntero dentro del testigo -> root ({}, {}) verificado",
        move_receipt.pointer.0, move_receipt.pointer.1
    );

    let type_receipt = agent
        .type_text(text)
        .map_err(|error| format!("teclear texto: {error}"))?;
    println!(
        "acción: teclear {:?} -> texto verificado {:?} (rev {} -> {})",
        type_receipt.sent, type_receipt.observed_text, type_receipt.base_rev, type_receipt.rev
    );

    agent
        .move_pointer(220, 160)
        .map_err(|error| format!("mover puntero antes del clic: {error}"))?;
    let click_receipt = agent
        .click(1)
        .map_err(|error| format!("pulsar botón: {error}"))?;
    println!(
        "acción: clic botón 1 -> clics={} foco=0x{:x} (rev {} -> {})",
        click_receipt.clicks, click_receipt.focus, click_receipt.base_rev, click_receipt.rev
    );

    let human_after_actions = human
        .observe()
        .map_err(|error| format!("observar sesión humana tras acciones: {error}"))?;
    let agent_after_actions = agent
        .observe()
        .map_err(|error| format!("observar sesión agente tras acciones: {error}"))?;
    println!();
    print_observation("después humano", &human_after_actions);
    print_observation("después agente", &agent_after_actions);

    if human_after_actions != human_before {
        return Err("la sesión humana simulada cambió durante las acciones del agente".to_string());
    }
    println!("aislamiento: estado humano idéntico antes y después ✓");

    // Simulate abrupt loss of the private session.  The default DISPLAY of
    // this process is not used by the adapter; it holds only its endpoint.
    println!();
    println!(
        "simulación: matando Xvfb del agente (pid {}) con SIGKILL",
        agent.session.xvfb_pid()
    );
    agent
        .session
        .simulate_server_loss()
        .map_err(|error| format!("simular pérdida de sesión: {error}"))?;

    let observed_after_loss = agent.observe();
    match &observed_after_loss {
        Err(DesktopError::SessionLost(detail)) => {
            println!("  observe -> SessionLost: {detail}");
        }
        other => {
            return Err(format!(
                "tras perder la sesión se esperaba SessionLost, se obtuvo {other:?}"
            ));
        }
    }
    let typed_after_loss = agent.type_text("z");
    match &typed_after_loss {
        Err(DesktopError::SessionLost(detail)) => {
            println!("  type_text -> SessionLost: {detail}");
        }
        other => {
            return Err(format!(
                "tras perder la sesión se esperaba SessionLost al teclear, se obtuvo {other:?}"
            ));
        }
    }

    let human_after_loss = human
        .observe()
        .map_err(|error| format!("observar sesión humana tras pérdida: {error}"))?;
    if human_after_loss != human_before {
        return Err("la sesión humana cambió tras la pérdida de la sesión del agente".to_string());
    }
    println!("  sin reconexión al display humano: estado humano intacto ✓");
    println!(
        "  artefactos pendientes de limpieza del agente: dir={}, auth={}, socket={}",
        agent.session.session_dir().display(),
        agent.session.auth_file().display(),
        agent.endpoint().socket_path.display()
    );

    Ok(())
}

fn print_observation(label: &str, observation: &WitnessObservation) {
    println!(
        "{label}: display :{} ventana=0x{:x} pid={} foco=0x{:x} puntero=({}, {}) texto={:?} rev={} clics={}",
        observation.target.display,
        observation.target.window,
        observation.target.pid,
        observation.focus,
        observation.pointer.0,
        observation.pointer.1,
        observation.text,
        observation.rev,
        observation.clicks
    );
}

fn print_report(label: &str, report: &CleanupReport) {
    println!(
        "{label}: display :{} limpio={} terminados={:?} ya_salieron={:?} restantes={:?} auth_eliminada={} dir_eliminado={} artefactos={:?}",
        report.display,
        report.is_clean(),
        report.processes_terminated,
        report.processes_already_exited,
        report.leftover_pids,
        report.auth_file_removed,
        report.session_dir_removed,
        report.display_artifacts_removed
    );
}

struct LiveDemoOptions {
    seconds: u64,
}

fn parse_live_demo_options(args: &[String]) -> Result<LiveDemoOptions, String> {
    let mut options = LiveDemoOptions { seconds: 10 };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--seconds" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "falta el valor de --seconds".to_string())?;
                let seconds: u64 = value
                    .parse()
                    .map_err(|error| format!("--seconds inválido: {error}"))?;
                if !(1..=60).contains(&seconds) {
                    return Err("--seconds debe estar entre 1 y 60".to_string());
                }
                options.seconds = seconds;
                index += 2;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("argumento desconocido para live-demo: {other}")),
        }
    }
    Ok(options)
}

fn run_live_demo(options: LiveDemoOptions) -> Result<(), String> {
    let config = SimGameConfig {
        duration_ms: options.seconds * 1000,
        ..Default::default()
    };
    let report = run_live_simulation(&config)
        .map_err(|error| format!("simulación de percepción en vivo: {error}"))?;

    let stop_reason = report
        .stream
        .stop_reason
        .map(StopReason::as_str)
        .unwrap_or("active");
    let ledger = &report.stream.ledger;
    let finished = report.stream.stop_reason == Some(StopReason::Completed);
    let ok = finished && report.stream.within_budget() && report.latency_within_profile();

    println!("== Control Maestro · Percepción en vivo (simulación determinista) ==");
    println!(
        "perfil: {} fps, {} bps, latencia máxima {} ms, presupuesto {} bytes, códec {} (fixture sintético)",
        config.profile.max_fps,
        config.profile.max_bitrate_bps,
        config.profile.max_latency_ms,
        config.profile.max_task_bytes,
        config.profile.codec.as_str()
    );
    println!(
        "juego simulado: {} Hz, captura {} fps, control local {} Hz, planificador {} Hz, {:.1} s",
        config.tick_hz,
        config.stream_fps,
        config.fast_hz,
        config.planner_hz,
        config.duration_ms as f64 / 1000.0
    );
    println!("estado: {stop_reason}");
    println!(
        "frames publicados: {} (rechazados={}, limitados={}), reemplazos del slot: {}",
        report.stream.frames_published,
        report.stream.frames_rejected,
        report.stream.frames_throttled,
        report.stream.buffer_replacements
    );
    println!(
        "cursor rápido ({} Hz): vistos={}, saltados={}, último={:?}",
        config.fast_hz, report.fast.taken, report.fast.skipped, report.fast.last_seq
    );
    println!(
        "cursor lento ({} Hz): vistos={}, saltados={}, último={:?}",
        config.planner_hz, report.slow.taken, report.slow.skipped, report.slow.last_seq
    );
    println!(
        "latencia de observación: p50={:.1} ms, p95={:.1} ms, máx={:.1} ms (límite {} ms)",
        report.latency_p50_us as f64 / 1000.0,
        report.latency_p95_us as f64 / 1000.0,
        report.latency_max_us as f64 / 1000.0,
        config.profile.max_latency_ms
    );
    println!(
        "bytes: media→agente={}, control←agente={}, overhead={}, total={} / {}",
        ledger.media_to_agent_bytes,
        ledger.control_bytes,
        ledger.overhead_bytes,
        ledger.total_bytes,
        ledger.limit_bytes
    );
    println!(
        "controlador local: puntuación={}, jugador={}, objetivo={}",
        report.score, report.final_player_x, report.final_target_x
    );
    println!(
        "comprobaciones: terminado={finished}, dentro_de_presupuesto={}, latencia_ok={}",
        report.stream.within_budget(),
        report.latency_within_profile()
    );

    if !ok {
        return Err("la simulación en vivo no cumplió sus condiciones de perfil".to_string());
    }
    println!("RESULTADO: OK");
    Ok(())
}

struct ServeOptions {
    witness_bin: Option<PathBuf>,
    viewer: bool,
    viewer_port: u16,
    audit_log: Option<PathBuf>,
    pause_file: Option<PathBuf>,
    kill_file: Option<PathBuf>,
    shared_display: Option<u32>,
    shared_cookie: Option<String>,
    shared_token: Option<String>,
    shared_host: bool,
}

fn parse_serve_options(args: &[String]) -> Result<ServeOptions, String> {
    let mut options = ServeOptions {
        witness_bin: None,
        viewer: false,
        viewer_port: 0,
        audit_log: None,
        pause_file: None,
        kill_file: None,
        shared_display: None,
        shared_cookie: None,
        shared_token: None,
        shared_host: false,
    };
    let mut index = 0;
    let value_of = |args: &[String], index: usize, option: &str| -> Result<String, String> {
        args.get(index + 1)
            .cloned()
            .ok_or_else(|| format!("falta el valor de {option}"))
    };
    while index < args.len() {
        match args[index].as_str() {
            "--witness-bin" => {
                options.witness_bin = Some(PathBuf::from(value_of(args, index, "--witness-bin")?));
                index += 2;
            }
            "--viewer" => {
                options.viewer = true;
                index += 1;
            }
            "--viewer-port" => {
                let value = value_of(args, index, "--viewer-port")?;
                options.viewer_port = value
                    .parse()
                    .map_err(|error| format!("--viewer-port inválido: {error}"))?;
                options.viewer = true;
                index += 2;
            }
            "--audit-log" => {
                options.audit_log = Some(PathBuf::from(value_of(args, index, "--audit-log")?));
                index += 2;
            }
            "--pause-file" => {
                options.pause_file = Some(PathBuf::from(value_of(args, index, "--pause-file")?));
                index += 2;
            }
            "--kill-file" => {
                options.kill_file = Some(PathBuf::from(value_of(args, index, "--kill-file")?));
                index += 2;
            }
            "--shared-display" => {
                let value = value_of(args, index, "--shared-display")?;
                options.shared_display = Some(
                    value
                        .parse()
                        .map_err(|error| format!("--shared-display inválido: {error}"))?,
                );
                index += 2;
            }
            "--shared-cookie" => {
                options.shared_cookie = Some(value_of(args, index, "--shared-cookie")?);
                index += 2;
            }
            "--shared-token" => {
                options.shared_token = Some(value_of(args, index, "--shared-token")?);
                index += 2;
            }
            "--shared-host" => {
                options.shared_host = true;
                index += 1;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("argumento desconocido para serve: {other}")),
        }
    }
    let shared_present = [
        options.shared_display.is_some(),
        options.shared_cookie.is_some(),
        options.shared_token.is_some(),
    ];
    if shared_present.iter().any(|present| *present) && !shared_present.iter().all(|p| *p) {
        return Err(
            "--shared-display, --shared-cookie y --shared-token deben indicarse juntas".to_string(),
        );
    }
    Ok(options)
}

fn parse_cookie_hex(value: &str) -> Result<[u8; 16], String> {
    if value.len() != 32 || !value.is_ascii() {
        return Err("la cookie compartida debe tener exactamente 32 caracteres hex".to_string());
    }
    let mut cookie = [0u8; 16];
    for (index, byte) in cookie.iter_mut().enumerate() {
        let start = index * 2;
        *byte = u8::from_str_radix(&value[start..start + 2], 16)
            .map_err(|_| "la cookie compartida contiene hex inválido".to_string())?;
    }
    Ok(cookie)
}

fn build_shared_target(options: &ServeOptions) -> Result<Option<SharedTarget>, String> {
    match (
        options.shared_display,
        &options.shared_cookie,
        &options.shared_token,
    ) {
        (Some(display), Some(cookie), Some(token)) => {
            let cookie = parse_cookie_hex(cookie)?;
            let endpoint = DisplayEndpoint::for_display(display, cookie);
            Ok(Some(SharedTarget::new(endpoint, token.clone())))
        }
        _ => Ok(None),
    }
}

fn build_agent_server(options: &ServeOptions) -> Result<AgentServer, String> {
    let witness_bin = find_witness_bin(options.witness_bin.clone())?;
    let config = SessionConfig {
        startup_timeout: Duration::from_secs(10),
        ..Default::default()
    };
    let mut server = AgentServer::new(witness_bin, config);
    if let Some(path) = &options.audit_log {
        server = server
            .with_audit_log(path)
            .map_err(|error| format!("no se pudo abrir el diario {}: {error}", path.display()))?;
    }
    if let Some(path) = &options.pause_file {
        server = server.with_pause_file(path);
    }
    if let Some(path) = &options.kill_file {
        server = server.with_kill_file(path);
    }
    if let Some(shared) = build_shared_target(options)? {
        server = server.with_shared_target(shared);
    }
    if options.shared_host {
        server = server.with_host_target();
    }
    Ok(server)
}

fn run_serve(options: ServeOptions) -> Result<(), String> {
    let mut server = build_agent_server(&options)?;
    let mut viewer = if options.viewer {
        let viewer = server
            .start_viewer(options.viewer_port)
            .map_err(|error| format!("no se pudo iniciar el visor local: {error}"))?;
        eprintln!("visor de solo lectura: {}", viewer.url());
        eprintln!(
            "canal de operador humano (handoff): {}",
            viewer.operator_url()
        );
        Some(viewer)
    } else {
        None
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let result = server
        .run(stdin.lock(), stdout.lock())
        .map_err(|error| format!("serve: {error}"));
    if let Some(viewer) = viewer.as_mut() {
        viewer.shutdown();
    }
    result
}

fn run_mcp(options: ServeOptions) -> Result<(), String> {
    let mut server = build_agent_server(&options)?;
    let mut viewer = if options.viewer {
        let viewer = server
            .start_viewer(options.viewer_port)
            .map_err(|error| format!("no se pudo iniciar el visor local: {error}"))?;
        eprintln!("visor de solo lectura: {}", viewer.url());
        Some(viewer)
    } else {
        None
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let result = agent_tools::mcp::run(&mut server, stdin.lock(), stdout.lock())
        .map_err(|error| format!("mcp: {error}"));
    if let Some(viewer) = viewer.as_mut() {
        viewer.shutdown();
    }
    result
}
