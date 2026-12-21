# Running Attention on macOS with launchd

`attention serve` should run all the time: it answers MCP calls and ticks
every 60 seconds (sensors, expectations, the morning report, escalation).
On macOS a per-user `launchd` agent keeps it running and starts it at login.

## 1. Install the binary

```sh
cargo build --release
mkdir -p ~/.local/bin
cp target/release/attention ~/.local/bin/attention
~/.local/bin/attention --version
```

## 2. Make a token

```sh
openssl rand -hex 24
```

Keep the output; MCP clients send it as `Authorization: Bearer <token>`.

## 3. Write the plist

Save as `~/Library/LaunchAgents/com.example.attention.plist`. Replace
`/Users/YOU` (launchd does not expand `~` or `$HOME`) and the token. Keep
the label's reverse-DNS form; any name you own works.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.example.attention</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/YOU/.local/bin/attention</string>
    <string>serve</string>
    <string>--bind</string>
    <string>127.0.0.1:7890</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>ATTENTION_ROOT</key>
    <string>/Users/YOU/.attention</string>
    <key>ATTENTION_TOKEN</key>
    <string>PASTE-THE-TOKEN-HERE</string>
    <!-- The wake channel and orca run as child processes: give them a PATH. -->
    <key>PATH</key>
    <string>/Users/YOU/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>/Users/YOU/.attention/serve.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/YOU/.attention/serve.log</string>
</dict>
</plist>
```

The plist holds the token, so make it readable only by you, and make the
folder the log goes to (launchd does not create it):

```sh
chmod 600 ~/Library/LaunchAgents/com.example.attention.plist
mkdir -p ~/.attention
```

## 4. Load, check, unload

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.example.attention.plist
launchctl print gui/$(id -u)/com.example.attention | head -20
tail -f ~/.attention/serve.log
```

After editing the plist or replacing the binary:

```sh
launchctl kickstart -k gui/$(id -u)/com.example.attention
```

To stop it and remove it from login:

```sh
launchctl bootout gui/$(id -u)/com.example.attention
rm ~/Library/LaunchAgents/com.example.attention.plist
```

## Notes

- `attention setup` (the Claude Code hooks) is separate from the service:
  it edits `~/.claude/settings.json`, found from `$HOME`. Run it once from a
  terminal after installing the binary at its final path, since the hooks
  name that path.
- Times (`quiet_hours`, `morning_report_at`) are the Mac's local time zone.
- A Mac that sleeps does not tick. The morning report is sent on the first
  tick at or after its time, so a wake at 09:00 still sends that day's
  report.
- On Linux the same thing is a `systemd --user` unit; see the README.
