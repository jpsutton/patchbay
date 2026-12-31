//! patchbayd: Patchbay without a window. It runs chats, Code sessions and the mesh like the
//! desktop app, for phones and other computers in the mesh to drive, and (built with the `web`
//! feature) serves the Patchbay UI to a browser.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

const USAGE: &str = "\
Usage: patchbayd [options]
       patchbayd token [--rotate] [options]
       patchbayd agents [options]
       patchbayd mesh <status|create|join|approve|reject|leave> [options]
       patchbayd service <install|uninstall|start|stop|restart|status|run> [options]

Runs Patchbay headless: chats, Code sessions and the mesh, without a window.

Options:
  --data-dir <dir>   Data folder (default: the desktop app's, e.g. ~/.local/share/dev.patchbay.app)
  --listen <addr>    Web UI address (default: 127.0.0.1:4420)
  --ui-dir <dir>     Built frontend to serve (default: found next to the binary)
  --no-web           Don't serve the web UI
  --start             With `service install`: start the service once installed
  -V, --version      Show the version
  -h, --help         Show this help

Commands:
  token              Print the web UI's address with its access token
  token --rotate     Replace the token (open tabs must sign in again)
  agents             Show the subagents of Patchbay's agent sessions: state, idle time, what each is doing
  mesh               Manage this node's mesh membership through the running daemon (see below)
  service            Install and control patchbayd as a Windows service (see below)

Mesh commands (the daemon must be running):
  mesh status                       Mesh membership, members and requests waiting for approval
  mesh create --name <name>         Start a new mesh with this node as its first member
  mesh join <address> --name <name> Ask to join the mesh of the computer at <address>
  mesh approve <node>               Admit a waiting node (its id, an id prefix or its name)
  mesh reject <node>                Turn a waiting node away
  mesh leave                        Leave the mesh
  The passphrase of create and join comes from PATCHBAY_MESH_PASSPHRASE, or from the first line
  of stdin with --passphrase-stdin.

Windows service commands (in an Administrator terminal; status works for any user):
  service install [options] [--start] Register patchbayd as an automatic Windows service, saving
                                       --data-dir, --listen, --ui-dir and --no-web in it
  service uninstall                  Stop and remove the service (its data folder is kept)
  service start                      Start the service and wait until it runs
  service stop                       Stop the service and wait until it stops
  service restart                    Stop the service if needed, then start it
  service status                     Show its state, start type, account and command line
  service run                        Run under the Windows service manager (the service runs this)
  The service's log is <data folder>\\logs\\patchbayd.log.

Environment:
  PATCHBAY_LOG       Log filter (default: info)
";

#[derive(Default)]
struct Args {
    data_dir: Option<PathBuf>,
    listen: Option<String>,
    ui_dir: Option<PathBuf>,
    no_web: bool,
    token: bool,
    rotate: bool,
    agents: bool,
    /// Words after `mesh`: the subcommand, then its arguments.
    mesh: Option<Vec<String>>,
    /// Words after `service`: the subcommand.
    service: Option<Vec<String>>,
    /// `service install`: start the service once installed.
    start: bool,
    name: Option<String>,
    passphrase_stdin: bool,
}

fn parse_args() -> Result<Args> {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--data-dir" => a.data_dir = Some(value("--data-dir")?.into()),
            "--listen" => a.listen = Some(value("--listen")?),
            "--ui-dir" => a.ui_dir = Some(value("--ui-dir")?.into()),
            "--no-web" => a.no_web = true,
            "--rotate" => a.rotate = true,
            "token" => a.token = true,
            "agents" => a.agents = true,
            "mesh" if a.mesh.is_none() => a.mesh = Some(Vec::new()),
            "service" if a.service.is_none() => a.service = Some(Vec::new()),
            "--start" => a.start = true,
            "--name" => a.name = Some(value("--name")?),
            "--passphrase-stdin" => a.passphrase_stdin = true,
            word if a.mesh.is_some() && !word.starts_with('-') => a.mesh.as_mut().unwrap().push(word.to_owned()),
            word if a.service.is_some() && !word.starts_with('-') => a.service.as_mut().unwrap().push(word.to_owned()),
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("patchbayd {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => bail!("unknown argument {other}\n\n{USAGE}"),
        }
    }
    if a.rotate && !a.token {
        bail!("--rotate goes with the token command");
    }
    if a.mesh.is_none() && (a.name.is_some() || a.passphrase_stdin) {
        bail!("--name and --passphrase-stdin go with the mesh command");
    }
    let service_sub = a.service.as_ref().and_then(|w| w.first()).map(String::as_str);
    if a.start && service_sub != Some("install") {
        bail!("--start goes with the service install command");
    }
    if a.service.is_some() && (a.token || a.agents || a.mesh.is_some()) {
        bail!("the service command can't be combined with another command");
    }
    Ok(a)
}

/// The web UI's access token lives in one place for every surface (`web_token`, pb-20261110-04):
/// the daemon and the desktop app create and read the same `data_dir/web-token`, so a local
/// consumer has one discovery path whichever is running.

#[cfg_attr(not(feature = "web"), allow(dead_code))]
fn find_ui_dir(given: Option<PathBuf>) -> Option<PathBuf> {
    let has_index = |p: &PathBuf| p.join("index.html").is_file();
    if let Some(p) = given.or_else(|| std::env::var_os("PATCHBAY_WEB_DIR").map(PathBuf::from)) {
        return Some(p);
    }
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from));
    let mut candidates = Vec::new();
    if let Some(d) = &exe_dir {
        candidates.push(d.join("web"));
        candidates.push(d.join("../share/patchbay/web"));
        candidates.push(d.join("../lib/patchbay/web"));
    }
    candidates.push(PathBuf::from("/usr/share/patchbay/web"));
    // A dev build, run from the source tree.
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dist"));
    candidates.into_iter().find(has_index)
}

/// `45s`, `3m 05s`, `1h 02m`.
fn span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// What the agent wrote to `agent/subagents/<session>/status.json`: one block per session. It
/// needs no running daemon, so it also works when the app is stuck or gone; the file's age says
/// which. Idle time is counted on from when the file was written.
fn print_agents(data_dir: &std::path::Path) -> Result<()> {
    let root = data_dir.join("agent").join("subagents");
    let mut sessions: Vec<_> = std::fs::read_dir(&root).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    sessions.sort();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
    let mut any = false;
    for dir in sessions {
        let Ok(text) = std::fs::read_to_string(dir.join("status.json")) else { continue };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let Some(agents) = doc["agents"].as_array().filter(|a| !a.is_empty()) else { continue };
        any = true;
        let age = now.saturating_sub(doc["updated_at_ms"].as_u64().unwrap_or(0)) / 1000;
        let running = agents.iter().any(|a| a["status"] == "running");
        let id = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let note = match (running, age > 60) {
            (true, true) => ", not updated since: the app may have exited or hung",
            _ => "",
        };
        println!("session {id} (state written {} ago{note})", span(age));
        for a in agents {
            let s = |k: &str| a[k].as_str().unwrap_or("").to_owned();
            let n = |k: &str| a[k].as_u64().unwrap_or(0);
            let name = a["name"].as_str().map(|n| format!(" \"{n}\"")).unwrap_or_default();
            if a["status"] == "running" {
                println!(
                    "  {}{name} running {}, idle {}, {} steps: {}  [{}]",
                    s("id"),
                    span(n("elapsed_secs") + age),
                    span(n("idle_secs") + age),
                    n("steps"),
                    s("current"),
                    s("description")
                );
            } else {
                let err = a["error"].as_str().map(|e| format!(": {}", e.lines().next().unwrap_or(""))).unwrap_or_default();
                println!("  {}{name} {}{err}  [{}]", s("id"), s("status"), s("description"));
            }
        }
    }
    if !any {
        println!("No subagent state under {}", root.display());
    }
    Ok(())
}

/// `patchbayd mesh ...`: the mesh commands of Settings → Mesh, run on the daemon that owns the
/// data folder (through the socket the desktop app attaches by).
async fn mesh_cli(words: &[String], args: &Args, data_dir: &std::path::Path) -> Result<()> {
    use patchbay_lib::api::ChanFactory;
    use patchbay_lib::ipc::client::{AttachError, Conn};
    use serde_json::{Value, json};

    let conn = Conn::open(data_dir, true, std::sync::Arc::new(|_, _| {}), || {}).await.map_err(|e| match e {
        AttachError::Unreachable(_) => anyhow::anyhow!(
            "patchbayd isn't running on {}; start it first (for example `systemctl --user start patchbayd`)",
            data_dir.display()
        ),
        e => anyhow::anyhow!("{e}"),
    })?;
    let no_chans: ChanFactory = std::sync::Arc::new(|_| None);
    let call = |cmd: &'static str, a: Value| {
        let (conn, no_chans) = (conn.clone(), no_chans.clone());
        async move { conn.call(cmd, a, &no_chans).await.map_err(|e| anyhow::anyhow!("{e}")) }
    };
    let name = || args.name.clone().context("--name <this node's name> is required");
    let passphrase = || -> Result<String> {
        let p = if args.passphrase_stdin {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            line.trim_end_matches(['\r', '\n']).to_owned()
        } else {
            std::env::var("PATCHBAY_MESH_PASSPHRASE").unwrap_or_default()
        };
        if p.is_empty() {
            bail!("no passphrase: set PATCHBAY_MESH_PASSPHRASE, or pass --passphrase-stdin and write it to stdin");
        }
        Ok(p)
    };
    // The node a waiting request names: its id, a prefix of it, or its name.
    let waiting = |status: &Value, who: &str| -> Result<String> {
        let found: Vec<&Value> = status["pending"]
            .as_array()
            .map(|a| a.iter().filter(|p| p["nodeId"].as_str().is_some_and(|id| id.starts_with(who)) || p["name"] == who).collect())
            .unwrap_or_default();
        match found.as_slice() {
            [one] => Ok(one["nodeId"].as_str().unwrap_or_default().to_owned()),
            [] => bail!("no waiting request matches {who}; see `patchbayd mesh status`"),
            _ => bail!("{who} matches more than one waiting request; use more of the node id"),
        }
    };

    let sub = words.first().map(String::as_str).unwrap_or("status");
    let rest = &words[words.len().min(1)..];
    match (sub, rest) {
        ("status", []) => print_mesh(&call("mesh_status", json!({})).await?),
        ("create", []) => {
            call("mesh_create", json!({ "passphrase": passphrase()?, "name": name()? })).await?;
            println!("Created a mesh. Other computers join with this node's address and the passphrase.");
            print_mesh(&call("mesh_status", json!({})).await?);
        }
        ("join", [address]) => {
            call("mesh_join", json!({ "url": address, "passphrase": passphrase()?, "name": name()? })).await?;
            // The daemon keeps joining after this returns; wait for the code a member must check.
            for _ in 0..60 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let s = call("mesh_status", json!({})).await?;
                let j = &s["joining"];
                let err = j["error"].as_str().unwrap_or("");
                match j["status"].as_str() {
                    Some("waiting") => {
                        println!(
                            "Waiting for approval. On a computer in the mesh, check that this code matches, then approve:\n  code: {}\n  node: {}",
                            j["code"].as_str().unwrap_or("?"),
                            s["nodeId"].as_str().unwrap_or("?")
                        );
                        println!("Approve in Settings → Mesh, or with `patchbayd mesh approve {}` there.", s["name"].as_str().unwrap_or("<name>"));
                        return Ok(());
                    }
                    Some("rejected") => bail!("the request was declined{}", if err.is_empty() { String::new() } else { format!(": {err}") }),
                    Some("failed") => bail!("{}", if err.is_empty() { "couldn't join" } else { err }),
                    _ if s["member"] == true => {
                        println!("Joined the mesh.");
                        return Ok(());
                    }
                    _ => {}
                }
            }
            bail!("still connecting to {address}; check `patchbayd mesh status`, and that the address is reachable");
        }
        ("approve" | "reject", [who]) => {
            let s = call("mesh_status", json!({})).await?;
            let id = waiting(&s, who.as_str())?;
            call(if sub == "approve" { "mesh_approve" } else { "mesh_reject" }, json!({ "nodeId": id })).await?;
            println!("{} {id}", if sub == "approve" { "Approved" } else { "Declined" });
        }
        ("leave", []) => {
            call("mesh_leave", json!({})).await?;
            println!("Left the mesh.");
        }
        _ => bail!("unknown mesh command\n\n{USAGE}"),
    }
    Ok(())
}

fn print_mesh(s: &serde_json::Value) {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or("-").to_owned();
    println!("node {} ({})", text(&s["name"]), text(&s["nodeId"]));
    if let Some(p) = s["problem"].as_object() {
        println!("problem: {}", p.get("message").and_then(|m| m.as_str()).unwrap_or("unknown"));
    }
    if s["member"] != true {
        match s["joining"]["status"].as_str() {
            Some(st) => println!("not in a mesh yet: joining {} ({st}, code {})", text(&s["joining"]["url"]), text(&s["joining"]["code"])),
            None => println!("not in a mesh"),
        }
    } else {
        println!("mesh {}, listening on {}", text(&s["meshId"]), text(&s["listen"]));
        for m in s["members"].as_array().into_iter().flatten() {
            println!("  {}  {}  {}  {}", text(&m["nodeId"]), text(&m["name"]), text(&m["state"]), text(&m["role"]));
        }
    }
    for p in s["pending"].as_array().into_iter().flatten() {
        println!(
            "waiting to join: {} ({}), code {}, connected to {}",
            text(&p["name"]),
            text(&p["nodeId"]),
            text(&p["code"]),
            text(&p["hostName"])
        );
    }
}

fn url_for(listen: &str, token: &str) -> String {
    let shown = listen.replace("0.0.0.0", "127.0.0.1").replace("[::]", "[::1]");
    format!("http://{shown}/#token={token}")
}

fn main() -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(result) = patchbay_lib::run_keychain_worker() {
        return result;
    }
    if std::env::args().nth(1).as_deref() == Some("--agent-messaging-mcp") {
        return patchbay_lib::agent_messaging::run_stdio();
    }
    let mut args = parse_args()?;
    if let Some(words) = args.service.take() {
        return service_cli(&words, args);
    }
    let data_dir = match args.data_dir.clone() {
        Some(d) => d,
        None => patchbay_lib::default_data_dir()?,
    };
    run_daemon(args, data_dir, false)
}

fn no_service_args(words: &[String]) -> Result<()> {
    match words.get(1) {
        Some(w) => bail!("unexpected argument {w}\n\n{USAGE}"),
        None => Ok(()),
    }
}

/// `patchbayd service ...`: the Windows service interface (`windows_service`).
fn service_cli(words: &[String], args: Args) -> Result<()> {
    use patchbay_lib::windows_service as ws;
    match words.first().map(String::as_str).unwrap_or("status") {
        "install" => {
            no_service_args(words)?;
            ws::install(&service_daemon_args(&args), args.start)
        }
        "uninstall" => {
            no_service_args(words)?;
            ws::uninstall()
        }
        "start" => {
            no_service_args(words)?;
            ws::start()
        }
        "stop" => {
            no_service_args(words)?;
            ws::stop()
        }
        "restart" => {
            no_service_args(words)?;
            ws::restart()
        }
        "status" => {
            no_service_args(words)?;
            ws::status()
        }
        "run" => {
            no_service_args(words)?;
            let data_dir = match args.data_dir.clone() {
                Some(d) => d,
                None => patchbay_lib::default_data_dir()?,
            };
            match ws::run_service(move || run_daemon(args, data_dir, true)) {
                Ok(()) => Ok(()),
                Err(e) => {
                    // A service has no console: log it once tracing is up, and write to stderr
                    // only if there is one (a failed write must not panic here).
                    tracing::error!("patchbayd service failed: {e:#}");
                    use std::io::Write as _;
                    let _ = writeln!(std::io::stderr(), "Error: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        other => bail!("unknown service command {other}\n\n{USAGE}"),
    }
}

/// The daemon options `service install` saves in the service's command line.
fn service_daemon_args(args: &Args) -> Vec<String> {
    let mut extra = Vec::new();
    if let Some(d) = &args.data_dir {
        extra.push("--data-dir".to_owned());
        extra.push(d.to_string_lossy().into_owned());
    }
    if let Some(l) = &args.listen {
        extra.push("--listen".to_owned());
        extra.push(l.clone());
    }
    if let Some(u) = &args.ui_dir {
        extra.push("--ui-dir".to_owned());
        extra.push(u.to_string_lossy().into_owned());
    }
    if args.no_web {
        extra.push("--no-web".to_owned());
    }
    extra
}

fn run_daemon(args: Args, data_dir: PathBuf, service: bool) -> Result<()> {
    let listen = args.listen.clone().unwrap_or_else(|| "127.0.0.1:4420".into());
    if args.agents {
        return print_agents(&data_dir);
    }
    if args.token {
        let token = patchbay_lib::web_token::load_token(&data_dir, args.rotate)?;
        println!("{}", url_for(&listen, &token));
        return Ok(());
    }
    if let Some(words) = &args.mesh {
        return tokio::runtime::Runtime::new()?.block_on(mesh_cli(words, &args, &data_dir));
    }

    patchbay_lib::panic_log::set_dir(&data_dir);
    if service {
        // A service has no console: its log goes to the data folder.
        patchbay_lib::init_tracing_to_file(
            &data_dir.join(patchbay_lib::windows_service::LOG_FILE),
        )?;
    } else {
        patchbay_lib::init_tracing();
    }
    patchbay_lib::fd_limit::raise_at_startup();
    let rt = tokio::runtime::Runtime::new()?;
    let _ = patchbay_lib::api::RUNTIME.set(rt.handle().clone());
    rt.block_on(run(args, data_dir, listen, service))
}

async fn run(args: Args, data_dir: PathBuf, listen: String, service: bool) -> Result<()> {
    // App events for browser tabs and an attached desktop app.
    let events: patchbay_lib::ipc::server::Events = tokio::sync::broadcast::channel(4096).0;
    let emit = patchbay_lib::ipc::server::ui_sink(events.clone());

    // Servers rarely run a keyring, so API keys may be stored in the database: a folder the
    // daemon creates is readable by this user only.
    if !data_dir.exists() {
        std::fs::create_dir_all(&data_dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(&data_dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    let state = patchbay_lib::open_state(data_dir.clone(), emit)?;
    tracing::info!("patchbayd running on {}", data_dir.display());
    // A desktop app started on the same folder attaches here and uses this daemon as its backend.
    if let Err(e) = patchbay_lib::ipc::server::start(state.clone(), events.clone(), &data_dir) {
        tracing::warn!("the desktop app can't attach to this daemon: {e:#}");
    }

    #[cfg(feature = "web")]
    let server = if args.no_web {
        // The web UI (and its /share route) is off, but shares still need a server: start the
        // standalone loopback one from the same registry (shares.rs).
        patchbay_lib::shares::spawn(&state);
        None
    } else {
        let addr: std::net::SocketAddr = listen.parse().with_context(|| format!("bad --listen address {listen}"))?;
        let ui_dir = find_ui_dir(args.ui_dir.clone())
            .context("built web UI not found; pass --ui-dir <dist> or --no-web")?;
        if !addr.ip().is_loopback() {
            let note = if addr.ip().is_unspecified() {
                "on this computer's private and VPN addresses (a wildcard never binds a public one)"
            } else if patchbay_lib::net_bind::is_public(addr.ip()) {
                "on a PUBLIC address you named"
            } else {
                "beyond this computer"
            };
            tracing::warn!(
                "the web UI listens on {addr}, {note}, over plain HTTP. Anyone who gets the token can run \
                 commands as this user; prefer the default loopback address and an SSH tunnel."
            );
        }
        let token = patchbay_lib::web_token::load_token(&data_dir, false)?;
        let cfg = patchbay_lib::web::Config {
            listen: addr,
            ui: patchbay_lib::web::Ui::Dir(ui_dir),
            token: token.clone(),
            devices: None,
        };
        let state = state.clone();
        let task = tokio::spawn(patchbay_lib::web::serve(state, events.clone(), cfg));
        if service {
            // A service has no console to print to; the log file has the address.
            tracing::info!("Patchbay web UI: {}", url_for(&listen, &token));
        } else {
            println!("Patchbay web UI: {}", url_for(&listen, &token));
        }
        Some(task)
    };
    #[cfg(not(feature = "web"))]
    {
        let _ = (&listen, args.no_web, &args.ui_dir, service);
        tracing::info!("built without the web UI; drive this node from the mesh");
    }

    #[cfg(feature = "web")]
    let result = match server {
        Some(task) => tokio::select! {
            r = task => r.map_err(anyhow::Error::from).and_then(|r| r),
            _ = shutdown_signal(service) => Ok(()),
        },
        None => {
            shutdown_signal(service).await;
            Ok(())
        }
    };
    #[cfg(not(feature = "web"))]
    let result = {
        shutdown_signal(service).await;
        Ok(())
    };

    tracing::info!("shutting down");
    patchbay_lib::ipc::server::cleanup(&data_dir);
    state.shutdown();
    result
}

/// Waits for SIGINT, SIGTERM or SIGHUP, or for the Windows service manager to stop the service.
/// Installing a handler replaces an inherited SIG_IGN, so a `nohup patchbayd &` now shuts down
/// on HUP instead of ignoring it.
async fn shutdown_signal(service: bool) {
    #[cfg(unix)]
    {
        let _ = service;
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        if service {
            // The SCM stops the process through the service control handler.
            patchbay_lib::windows_service::stop_requested().await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = service;
        let _ = tokio::signal::ctrl_c().await;
    }
}
