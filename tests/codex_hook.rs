//! `setup --codex`, then its hook commands run by the shell Codex uses.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn attention(exe: &Path, dir: &Path, args: &[&str]) -> String {
    let out = Command::new(exe)
        .args(args)
        .current_dir(dir)
        .env("CODEX_HOME", dir.join("codex home"))
        .env("ATTENTION_ORCA", "no-such-orca")
        .env_remove("ATTENTION_ROOT")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Codex runs `cmd.exe /C "<command>"` on Windows, `$SHELL -lc` elsewhere.
fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd.exe");
        c.arg("/C").raw_arg(format!("\"{command}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("/bin/sh");
        c.arg("-lc").arg(command);
        c
    }
}

#[test]
fn installed_commands_deliver_through_the_shell_while_the_ledger_is_locked() {
    let base: PathBuf = std::env::temp_dir().join(format!("attention-it-{}", std::process::id()));
    let dir = base.join("it's a & b $HOME (50%)");
    let root = dir.join("the root;x");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(dir.join("codex home")).unwrap();
    let exe = dir.join(if cfg!(windows) {
        "attention.exe"
    } else {
        "attention"
    });
    fs::copy(env!("CARGO_BIN_EXE_attention"), &exe).unwrap();
    let hooks = dir.join("codex home").join("hooks.json");
    let other = "attention-metrics hook codex";
    fs::write(
        &hooks,
        json!({ "hooks": { "PostModelRequest": [{ "hooks": [{ "type": "command", "command": other }] }] } })
            .to_string(),
    )
    .unwrap();

    // The root is given relative to the folder setup runs in.
    let setup = ["setup", "--codex", "--root", "the root;x"];
    attention(&exe, &dir, &setup);
    assert!(attention(&exe, &dir, &setup).contains("already installed"));
    let v: Value = serde_json::from_str(&fs::read_to_string(&hooks).unwrap()).unwrap();
    let post = v["hooks"]["PostModelRequest"].as_array().unwrap();
    assert_eq!(post.len(), 2);
    assert_eq!(post[0]["hooks"][0]["command"], other);
    assert_eq!(post[1]["hooks"][0]["async"], Value::Null);
    assert_eq!(v["hooks"]["PreModelRequest"][0]["hooks"][0]["async"], true);
    let command = |event: &str| {
        let groups = v["hooks"][event].as_array().unwrap();
        let hook = &groups.last().unwrap()["hooks"][0];
        hook["command"].as_str().unwrap().to_string()
    };

    let transcript = dir.join("session.jsonl");
    let meta = json!({ "type": "session_meta", "payload": { "model_provider": "openai" } });
    fs::write(&transcript, format!("{meta}\n")).unwrap();
    let run = |event: &str, id: &str, status: &str, error: Option<&str>| {
        let input = json!({ "hook_event_name": event, "request_id": id, "attempt_number": 1,
            "status": status, "error": error, "model": "m", "cwd": "/w/project",
            "transcript_path": transcript });
        let mut child = shell(&command(event))
            .current_dir(&base)
            .env("CODEX_HOME", dir.join("codex home"))
            .env_remove("ATTENTION_ROOT")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
    };
    let lock = root.join("loops.lock");
    fs::write(&lock, "").unwrap();
    let began = Instant::now();
    let error = "You\u{2019}ve hit your usage limit. Try again later.";
    run("PreModelRequest", "r1", "", None);
    run("PostModelRequest", "r1", "failed", Some(error));
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "waited for the lock"
    );
    // Later than a background start hook can be delayed.
    std::thread::sleep(Duration::from_millis(5200));
    let began = Instant::now();
    run("PreModelRequest", "r2", "", None);
    run("PostModelRequest", "r2", "completed", None);
    assert!(
        began.elapsed() < Duration::from_secs(4),
        "waited for the lock"
    );
    fs::remove_file(&lock).unwrap();

    let root = root.to_str().unwrap();
    attention(&exe, &dir, &["tick", "--root", root]);
    let report = attention(
        &exe,
        &dir,
        &["call", "new_since_last_report", "--root", root],
    );
    assert!(report.contains("Codex is out of usage"), "{report}");
    assert!(report.contains("Codex is usable again"), "{report}");
    fs::remove_dir_all(&base).unwrap();
}
