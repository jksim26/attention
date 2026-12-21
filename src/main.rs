//! attention: an open-loops ledger and plain-code timers that tell JK when an
//! agent task on this PC went stale or needs his decision.

mod claude;
mod engine;
mod ledger;
mod orca;
mod tools;

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;

use engine::Config;
use ledger::Store;

const USAGE: &str = "\
attention: tells JK when an agent task went stale or needs his decision

  attention setup [--plan] [--settings FILE]   install the Claude Code hooks (idempotent)
  attention hook notification|stop             Claude Code hook (reads stdin, never fails)
  attention tick [--dry-run]                   one pass: Orca sensor, timers, escalation
  attention mcp                                MCP over stdio
  attention serve [--bind ADDR]                MCP over HTTP at /mcp, and tick every 60 s
  attention call <tool> ['<json>']             run one MCP tool from a shell

Options: --root DIR (else ATTENTION_ROOT, else ~/.attention)
Environment: ATTENTION_TOKEN (serve bearer token), ATTENTION_QUIET (23:00-08:00 or off),
  ATTENTION_PERMISSION_MIN (15), ATTENTION_IDLE_MIN (120), ATTENTION_ORCA_MIN (240),
  ATTENTION_ORCA_WAIT_MIN (1440),
  ATTENTION_OWNER_GRACE_MIN (60), ATTENTION_LUCID (lucid-dream), ATTENTION_ORCA (orca),
  LUCID_ROOT (read-only, for session numbers), LUCID_URL and LUCID_TOKEN (for send)
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("attention {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let command = args.remove(0);
    if command == "hook" {
        // A hook must never fail or slow a session.
        if let Err(e) = hook(args) {
            if std::env::var_os("ATTENTION_DEBUG").is_some() {
                eprintln!("attention hook: {e}");
            }
        }
        return ExitCode::SUCCESS;
    }
    let result = match command.as_str() {
        "setup" => cmd_setup(args),
        "tick" => cmd_tick(args),
        "mcp" => cmd_mcp(args),
        "serve" => cmd_serve(args),
        "call" => cmd_call(args),
        _ => Err(format!("unknown command: {command}\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("attention: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Pull `--name value` out of the arguments.
fn take(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.remove(i);
    (i < args.len()).then(|| args.remove(i))
}

fn flag(args: &mut Vec<String>, name: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != name);
    args.len() != before
}

fn store(args: &mut Vec<String>) -> Result<Store, String> {
    let root = take(args, "--root")
        .or_else(|| {
            std::env::var("ATTENTION_ROOT")
                .ok()
                .filter(|r| !r.is_empty())
        })
        .map(PathBuf::from)
        .or_else(|| {
            let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
            Some(PathBuf::from(home).join(".attention"))
        })
        .ok_or("no --root, ATTENTION_ROOT or home folder")?;
    Ok(Store::new(root))
}

fn no_more(args: &[String]) -> Result<(), String> {
    match args.first() {
        Some(a) => Err(format!("unexpected argument: {a}")),
        None => Ok(()),
    }
}

fn hook(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    let config = Config::from_env()?;
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    let input: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let now = Utc::now();
    match args.first().map(String::as_str) {
        Some("notification") => claude::on_notification(&store, &config, &input, now),
        Some("stop") => claude::on_stop(&store, &input, now),
        _ => Err("usage: attention hook notification|stop".into()),
    }
}

fn cmd_setup(mut args: Vec<String>) -> Result<(), String> {
    let plan = flag(&mut args, "--plan");
    let path = take(&mut args, "--settings")
        .map(PathBuf::from)
        .or_else(claude::settings_path)
        .ok_or("no home folder; pass --settings")?;
    no_more(&args)?;
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    let exe = if exe.contains(' ') {
        format!("\"{exe}\"")
    } else {
        exe
    };
    println!("{}", claude::setup(&path, &exe, plan)?);
    Ok(())
}

fn tick_once(store: &Store, config: &Config, dry_run: bool) -> Result<Vec<String>, String> {
    let mut orca_run = orca::cli_runner(config);
    if dry_run {
        let mut send = |to: &str, session: Option<&str>, text: &str| {
            println!(
                "--- would send to {to}{}\n{text}",
                session.map(|s| format!(" #{s}")).unwrap_or_default()
            );
            Err("dry run".to_string())
        };
        engine::tick(store, config, &mut orca_run, &mut send, Utc::now())
    } else {
        let mut send = engine::lucid_sender(config);
        engine::tick(store, config, &mut orca_run, &mut send, Utc::now())
    }
}

fn cmd_tick(mut args: Vec<String>) -> Result<(), String> {
    let dry_run = flag(&mut args, "--dry-run");
    let store = store(&mut args)?;
    no_more(&args)?;
    let config = Config::from_env()?;
    for line in tick_once(&store, &config, dry_run)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_mcp(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    no_more(&args)?;
    let config = Config::from_env()?;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => tools::handle(&store, &config, &msg, Utc::now()),
            Err(_) => Some(serde_json::json!({ "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": "parse error" } })),
        };
        if let Some(r) = reply {
            writeln!(out, "{r}")
                .and_then(|_| out.flush())
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn cmd_serve(mut args: Vec<String>) -> Result<(), String> {
    let bind = take(&mut args, "--bind").unwrap_or_else(|| "127.0.0.1:7890".into());
    let root = store(&mut args)?.root().to_path_buf();
    no_more(&args)?;
    let token = std::env::var("ATTENTION_TOKEN")
        .ok()
        .filter(|t| t.len() >= 16)
        .ok_or("set ATTENTION_TOKEN (16+ characters) before serve")?;
    Config::from_env()?;
    let server = tiny_http::Server::http(&bind).map_err(|e| format!("{bind}: {e}"))?;
    eprintln!("attention: MCP at http://{bind}/mcp, ticking every 60 s");

    let tick_root = root.clone();
    std::thread::spawn(move || loop {
        let config = Config::from_env().unwrap_or_default();
        match tick_once(&Store::new(tick_root.clone()), &config, false) {
            Ok(lines) => lines.iter().for_each(|l| eprintln!("tick: {l}")),
            Err(e) => eprintln!("tick: {e}"),
        }
        std::thread::sleep(Duration::from_secs(60));
    });

    let store = Store::new(root);
    for mut request in server.incoming_requests() {
        let respond = |status: u16, body: String| {
            tiny_http::Response::from_string(body)
                .with_status_code(status)
                .with_header(
                    "Content-Type: application/json"
                        .parse::<tiny_http::Header>()
                        .unwrap(),
                )
        };
        if request.url() == "/health" {
            let _ = request.respond(respond(200, "\"ok\"".into()));
            continue;
        }
        if request.url() != "/mcp" || *request.method() != tiny_http::Method::Post {
            let _ = request.respond(respond(404, "{}".into()));
            continue;
        }
        let authorized = request.headers().iter().any(|h| {
            h.field.equiv("Authorization") && h.value.as_str() == format!("Bearer {token}")
        });
        if !authorized {
            let _ = request.respond(respond(401, "{}".into()));
            continue;
        }
        let mut body = String::new();
        let _ = request.as_reader().read_to_string(&mut body);
        let config = Config::from_env().unwrap_or_default();
        let reply = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|msg| tools::handle(&store, &config, &msg, Utc::now()));
        let _ = match reply {
            Some(r) => request.respond(respond(200, r.to_string())),
            None => request.respond(respond(202, String::new())),
        };
    }
    Ok(())
}

fn cmd_call(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    let (tool, json) = match args.as_slice() {
        [tool] => (tool.clone(), "{}".to_string()),
        [tool, json] => (tool.clone(), json.clone()),
        _ => return Err("usage: attention call <tool> ['<json>']".into()),
    };
    let arguments: Value = serde_json::from_str(&json).map_err(|e| format!("bad JSON: {e}"))?;
    let config = Config::from_env()?;
    println!(
        "{}",
        tools::call(&store, &config, &tool, &arguments, Utc::now())?
    );
    Ok(())
}
