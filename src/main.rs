//! attention: an open-loops ledger (goals, tasks, decisions, waits) and
//! plain-code timers that tell the user when agent work went stale or needs
//! them, through a configured main agent.

mod claude;
mod codex;
mod config;
mod digest;
mod engine;
mod expect;
mod ledger;
mod morning;
mod oauth;
mod orca;
mod priority;
mod rule;
mod serve;
mod shell;
mod tools;

use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::Utc;
use serde_json::Value;

use config::Config;
use ledger::Store;

const USAGE: &str = "\
attention: tells the user, through their main agent, when agent work went stale or needs them

  attention setup [--plan] [--settings FILE]   install the Claude Code hooks (idempotent)
  attention setup --codex [--plan]             install the Codex usage-limit hooks (idempotent)
  attention hook notification|stop|codex       Claude Code or Codex hook (reads stdin, never fails)
  attention tick [--dry-run]                   one pass: sensors, digest, timers, escalation
  attention mcp                                MCP over stdio
  attention serve [--bind ADDR]                MCP over HTTP at /mcp, the OAuth door if
                                               configured, and a tick every 60 s
  attention call <tool> ['<json>']             run one MCP tool from a shell
  attention pair                               one-time login code for the OAuth door
  attention oauth status|revoke                OAuth grants
  attention config                             print the effective config
  attention rule                               print the promise-capture rule to paste into
                                               an agent's instructions (AGENTS.md, CLAUDE.md, ...)

Options: --root DIR (else ATTENTION_ROOT, else ~/.attention)
Config: <root>/config.json (roles, wake channel, thresholds, digest, oauth, morning_report_at,
  expectations); see docs/phase-2-spec.md and docs/phase-3-spec.md
Environment (overrides the file): ATTENTION_TOKEN (serve bearer token, 16+ characters),
  ATTENTION_QUIET, ATTENTION_PERMISSION_MIN, ATTENTION_IDLE_MIN, ATTENTION_ORCA_MIN,
  ATTENTION_ORCA_WAIT_MIN, ATTENTION_OWNER_GRACE_MIN, ATTENTION_ORCA (orca),
  LUCID_ROOT (optional, read-only, for Claude session numbers)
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
        "pair" => cmd_pair(args),
        "oauth" => cmd_oauth(args),
        "config" => cmd_config(args),
        "rule" => cmd_rule(args),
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
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    let input: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let now = Utc::now();
    if args.first().is_some_and(|a| a == "codex") {
        let home = codex::home().ok_or("no home folder")?;
        return codex::on_hook(store.root(), &home, &input, now);
    }
    let config = Config::load(store.root())?;
    match args.first().map(String::as_str) {
        Some("notification") => claude::on_notification(&store, &config, &input, now),
        Some("stop") => claude::on_stop(&store, &config, &input, now),
        _ => Err("usage: attention hook notification|stop|codex".into()),
    }
}

fn cmd_setup(mut args: Vec<String>) -> Result<(), String> {
    let plan = flag(&mut args, "--plan");
    let codex = flag(&mut args, "--codex");
    // Codex runs hooks with cmd.exe on Windows, Claude Code with bash.
    let quote = if codex && cfg!(windows) {
        shell::quote_cmd
    } else {
        shell::quote_posix
    };
    let word = |path: PathBuf| {
        let path = path.to_str().ok_or("a path is not valid Unicode")?;
        if cfg!(windows) {
            quote(&path.replace('\\', "/"))
        } else {
            quote(path)
        }
    };
    // A hook sees neither the server's --root nor its environment or folder.
    let options = match take(&mut args, "--root") {
        Some(root) => {
            let root = std::path::absolute(root).map_err(|e| e.to_string())?;
            format!(" --root {}", word(root)?)
        }
        None => String::new(),
    };
    let (hooks, default_path) = if codex {
        (codex::HOOKS, codex::home().map(|h| h.join("hooks.json")))
    } else {
        (claude::HOOKS, claude::settings_path())
    };
    let path = take(&mut args, "--settings")
        .map(PathBuf::from)
        .or(default_path)
        .ok_or("no home folder; pass --settings")?;
    no_more(&args)?;
    let exe = word(std::env::current_exe().map_err(|e| e.to_string())?)?;
    println!("{}", claude::setup(&path, hooks, &exe, &options, plan)?);
    Ok(())
}

fn tick_once(store: &Store, config: &Config, dry_run: bool) -> Result<Vec<String>, String> {
    let mut orca_run = orca::cli_runner(config);
    let mut send = engine::wake_sender(config);
    engine::tick(store, config, &mut orca_run, &mut send, Utc::now(), dry_run)
}

fn cmd_tick(mut args: Vec<String>) -> Result<(), String> {
    let dry_run = flag(&mut args, "--dry-run");
    let store = store(&mut args)?;
    no_more(&args)?;
    let config = Config::load(store.root())?;
    for line in tick_once(&store, &config, dry_run)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_mcp(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    no_more(&args)?;
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                let config = Config::load(store.root())?;
                tools::handle(&store, &config, &msg, Utc::now())
            }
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
    let config = Config::load(&root)?;
    let door = config
        .oauth_resource
        .as_deref()
        .map(|r| oauth::Door::new(r, &config.oauth_redirect_prefixes))
        .transpose()?;
    for w in config.upgrade_warnings(&Store::new(root.clone()).read()?) {
        eprintln!("attention: {w}");
    }
    serve::run(root, &bind, token, door, |store| {
        let config = match Config::load(store.root()) {
            Ok(c) => c,
            Err(e) => return eprintln!("tick: {e}"),
        };
        match tick_once(store, &config, false) {
            Ok(lines) => lines.iter().for_each(|l| eprintln!("tick: {l}")),
            Err(e) => eprintln!("tick: {e}"),
        }
    })
}

fn cmd_pair(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    no_more(&args)?;
    let code = oauth::create_login(store.root())?;
    println!("{code}\nPaste it on the Attention sign-in page within 60 min. It works once.");
    Ok(())
}

fn cmd_oauth(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    match args.as_slice() {
        [w] if w == "status" => println!("{}", oauth::status(store.root())),
        [w] if w == "revoke" => {
            oauth::revoke(store.root())?;
            println!("every OAuth grant and code is revoked");
        }
        _ => return Err("usage: attention oauth status|revoke".into()),
    }
    Ok(())
}

fn cmd_config(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    no_more(&args)?;
    let config = Config::load(store.root())?;
    for w in config.upgrade_warnings(&store.read()?) {
        eprintln!("{w}");
    }
    println!("{}", config.describe());
    Ok(())
}

fn cmd_rule(mut args: Vec<String>) -> Result<(), String> {
    let store = store(&mut args)?;
    no_more(&args)?;
    let config = Config::load(store.root())?;
    print!("{}", rule::render(&config.user));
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
    let config = Config::load(store.root())?;
    println!(
        "{}",
        tools::call(&store, &config, &tool, &arguments, Utc::now())?
    );
    Ok(())
}
