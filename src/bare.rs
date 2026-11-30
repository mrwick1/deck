//! Minimal MCP client (JSON-RPC 2.0, one JSON object per line) for `bare-mcp`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use anyhow::{Context, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const PROTOCOL: &str = "2025-06-18";
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(900);

/// The time limit of one call. Step lines can ask for long waits, such as a
/// phone approval in a login, so the limit covers each line at its step time.
fn call_timeout(args: &Value) -> Duration {
    let mut step_ms = args["timeout_ms"].as_u64().unwrap_or(10_000);
    let mut lines = 1; // the open step of open and ensure_session
    for key in ["login", "check", "steps"] {
        for line in args[key].as_str().unwrap_or("").lines().map(str::trim) {
            match line
                .strip_prefix("timeout ")
                .map(|n| n.trim().parse::<u64>())
            {
                Some(Ok(ms)) => step_ms = step_ms.max(ms),
                _ if line.is_empty() || line.starts_with('#') => {}
                _ => lines += 1,
            }
        }
    }
    let want = Duration::from_millis(step_ms.saturating_mul(lines)) + Duration::from_secs(30);
    want.clamp(CALL_TIMEOUT, MAX_CALL_TIMEOUT)
}

/// One JSON-RPC connection over any byte transport.
pub struct Conn<R, W> {
    reader: BufReader<R>,
    writer: W,
    next_id: u64,
    dead: bool,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Conn<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            dead: false,
        }
    }

    async fn send(&mut self, msg: &Value) -> anyhow::Result<()> {
        let mut line = msg.to_string();
        line.push('\n');
        let r = async {
            self.writer.write_all(line.as_bytes()).await?;
            self.writer.flush().await
        }
        .await;
        r.inspect_err(|_| self.dead = true)
            .context("cannot write to bare-mcp")
    }

    async fn notify(&mut self, method: &str) -> anyhow::Result<()> {
        self.send(&json!({"jsonrpc":"2.0","method":method})).await
    }

    /// Send a request and wait for the response with the same id.
    async fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .await
                .inspect_err(|_| self.dead = true)
                .context("cannot read from bare-mcp")?;
            if n == 0 {
                self.dead = true;
                return Err(anyhow!("bare-mcp closed the connection"));
            }
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if v["id"] != json!(id) {
                continue; // a notification or a stale reply
            }
            if let Some(e) = v.get("error") {
                return Err(anyhow!("bare-mcp error: {e}"));
            }
            return Ok(v["result"].clone());
        }
    }

    pub async fn handshake(&mut self) -> anyhow::Result<()> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "deck", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await?;
        self.notify("notifications/initialized").await
    }

    /// The browser tools of offstage (`browser_<name>`), by their Bare names. The other offstage tools are dropped.
    pub async fn list_tools(&mut self) -> anyhow::Result<Value> {
        let mut list = self.request("tools/list", json!({})).await?;
        if let Some(tools) = list["tools"].as_array_mut() {
            tools.retain_mut(|t| {
                let Some(name) = t["name"].as_str().and_then(|n| n.strip_prefix("browser_")) else {
                    return false;
                };
                t["name"] = name.into();
                true
            });
        }
        Ok(list)
    }

    /// Call a Bare tool through offstage. A JSON report in `content[0].text` is parsed; other text (a snapshot, a receipt) is a string.
    pub async fn call_tool(&mut self, name: &str, args: Value) -> anyhow::Result<Value> {
        let r = self
            .request(
                "tools/call",
                json!({"name": format!("browser_{name}"), "arguments": args}),
            )
            .await?;
        tool_value(&r)
    }
}

/// The value of an MCP tool result: a JSON report in `content[0].text` is parsed; other text stays a string.
/// offstage marks a failed report (`"ok": false`) as an error. It stays a report, as from Bare itself.
pub fn tool_value(r: &Value) -> anyhow::Result<Value> {
    let text = r["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow!("bare result has no text"))?;
    let value: Option<Value> = serde_json::from_str(text).ok();
    let failed = r["isError"] == true;
    if let Some(details) = r["structuredContent"].as_object() {
        let failed = failed || details.contains_key("failure");
        let mut report = value
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"receipt": text}));
        if failed || report["ok"].is_null() {
            report["ok"] = json!(!failed);
        }
        report["structuredContent"] = Value::Object(details.clone());
        return Ok(report);
    }
    if failed && !value.as_ref().is_some_and(|v| v["ok"].is_boolean()) {
        return Err(anyhow!("bare tool error: {text}"));
    }
    Ok(value.unwrap_or_else(|| Value::String(text.to_owned())))
}

type Pipes = Conn<tokio::process::ChildStdout, tokio::process::ChildStdin>;

struct Session {
    conn: Pipes,
    /// The `tools` of `tools/list`.
    tools: Vec<Value>,
    _child: Child,
}

/// One `bare-mcp` child process, started on first use and serialized by a mutex.
pub struct Bare {
    command: String,
    args: Vec<String>,
    session: Mutex<Option<Session>>,
    outs: StdMutex<HashSet<PathBuf>>,
}

impl Bare {
    pub fn new(command: String, args: Vec<String>) -> Self {
        Self {
            command,
            args,
            session: Mutex::new(None),
            outs: StdMutex::new(HashSet::new()),
        }
    }

    async fn spawn(&self) -> anyhow::Result<Session> {
        let mut cmd = Command::new(&self.command);
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        // SAFETY: the closure only calls prctl, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("cannot start {}", self.command))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let mut conn = Conn::new(stdout, stdin);
        let list = tokio::time::timeout(Duration::from_secs(30), async {
            conn.handshake().await?;
            conn.list_tools().await
        })
        .await
        .context("bare-mcp handshake timed out")??;
        let tools = list["tools"].as_array().cloned().unwrap_or_default();
        Ok(Session {
            conn,
            tools,
            _child: child,
        })
    }

    /// The tools of bare-mcp. Starts it when it does not run.
    pub async fn tools(&self) -> anyhow::Result<Vec<Value>> {
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            *guard = Some(self.spawn().await?);
        }
        Ok(guard.as_ref().expect("session set above").tools.clone())
    }

    /// Start a new process on the next call if the last connection was lost.
    pub async fn call(&self, name: &str, args: Value) -> anyhow::Result<Value> {
        let mut guard = self.session.lock().await;
        if guard.is_none() {
            *guard = Some(self.spawn().await?);
        }
        let session = guard.as_mut().expect("session set above");
        let verification = if args.get("expect").is_some() {
            "unknown"
        } else {
            "not_requested"
        };
        let limit = call_timeout(&args);
        let result = tokio::time::timeout(limit, session.conn.call_tool(name, args)).await;
        let reason = match result {
            Err(_) => "browser_timeout",
            Ok(_) if session.conn.dead => "browser_disconnected",
            Ok(report) => {
                if let Ok(value) = &report
                    && let Some(out) = value["out"].as_str()
                {
                    self.outs.lock().expect("outs lock").insert(out.into());
                }
                return report;
            }
        };

        // Input may have reached the site before the reply was lost.
        *guard = None;
        let mut details = json!({
            "failure": {
                "code": reason,
                "message": "Browser reply lost. Open a new page and check the outcome before retrying.",
                "next_action": "inspect_page",
                "input_dispatched": "unknown",
            },
        });
        if name == "act" {
            details["action_status"] = json!("unknown");
            details["page_status"] = json!("unknown");
            details["verification"] = json!(verification);
        }
        Ok(json!({"ok":false, "structuredContent":details}))
    }

    /// Capture folders seen in reports so far.
    pub fn out_dirs(&self) -> Vec<PathBuf> {
        self.outs
            .lock()
            .expect("outs lock")
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex, split};

    /// Replays a real transcript of Bare through offstage over an in-process pipe.
    async fn fake_server(io: DuplexStream) {
        let (r, mut w) = split(io);
        let mut lines = BufReader::new(r).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            let Some(id) = v.get("id") else { continue };
            let result = match v["method"].as_str().unwrap() {
                "initialize" => {
                    assert_eq!(v["params"]["protocolVersion"], PROTOCOL);
                    json!({"protocolVersion":PROTOCOL,"capabilities":{"tools":{}},"serverInfo":{"name":"offstage"}})
                }
                "tools/list" => {
                    json!({"tools":[{"name":"screen_create"},{"name":"browser_open"},{"name":"browser_step"},{"name":"browser_close"}]})
                }
                "tools/call" => {
                    let report = match v["params"]["name"].as_str().unwrap() {
                        // offstage marks a failed report as an error.
                        "browser_close" => {
                            return_error(&mut w, id, json!({"ok":false,"failure":"x"})).await;
                            continue;
                        }
                        "browser_open" => {
                            json!({"ok":true,"steps":[],"out":"/data/tmp/bare-mcp-3150233-1"})
                        }
                        "browser_step" => {
                            json!({"ok":true,"steps":[{"line":2,"step":"shot home","ok":true,"note":"/data/tmp/bare-mcp-3150233-1/home.png"}],"out":"/data/tmp/bare-mcp-3150233-1"})
                        }
                        _ => json!({"ok":false}),
                    };
                    json!({"content":[{"type":"text","text":report.to_string()}]})
                }
                m => panic!("unexpected {m}"),
            };
            // A notification first: the client must skip it.
            let note = json!({"jsonrpc":"2.0","method":"notifications/message","params":{}});
            let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
            w.write_all(format!("{note}\n{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    }

    async fn return_error(w: &mut tokio::io::WriteHalf<DuplexStream>, id: &Value, report: Value) {
        let result = json!({"content":[{"type":"text","text":report.to_string()}],"isError":true});
        let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
        w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn replays_the_transcript() {
        let (a, b) = duplex(8192);
        tokio::spawn(fake_server(b));
        let (r, w) = split(a);
        let mut c = Conn::new(r, w);
        c.handshake().await.unwrap();
        // Only the browser tools of offstage, by their Bare names.
        let names: Vec<Value> = c.list_tools().await.unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].clone())
            .collect();
        assert_eq!(names, [json!("open"), json!("step"), json!("close")]);
        let open = c
            .call_tool("open", json!({"url":"file:///x/p.html"}))
            .await
            .unwrap();
        assert_eq!(open["out"], "/data/tmp/bare-mcp-3150233-1");
        let step = c
            .call_tool("step", json!({"steps":"shot home"}))
            .await
            .unwrap();
        assert_eq!(
            step["steps"][0]["note"],
            "/data/tmp/bare-mcp-3150233-1/home.png"
        );
        // A failed report stays a report, as from Bare itself.
        let close = c.call_tool("close", json!({})).await.unwrap();
        assert_eq!(close["ok"], false);
    }

    #[tokio::test]
    async fn closed_pipe_marks_dead() {
        let (a, b) = duplex(64);
        drop(b);
        let (r, w) = split(a);
        let mut c = Conn::new(r, w);
        assert!(c.call_tool("open", json!({})).await.is_err());
        assert!(c.dead);
    }

    #[test]
    fn call_timeout_covers_the_requested_step_time() {
        assert_eq!(
            call_timeout(&json!({"url": "https://x.test"})),
            CALL_TIMEOUT
        );
        // The ensure_session call of a Gmail login that waits for a phone approval.
        let login = json!({
            "login": "type css=\"input[type=email]\" \"${E}\"\npress Enter\ntimeout 180000\nexpect url~\"mail\"",
            "check": "expect url~\"inbox\"",
            "timeout_ms": 190000,
        });
        assert!(call_timeout(&login) > Duration::from_secs(190 * 2));
        assert_eq!(
            call_timeout(&json!({"steps": "timeout 99999999\nclick ref=e1"})),
            MAX_CALL_TIMEOUT
        );
    }

    #[test]
    fn structured_failure_stays_with_the_browser_receipt() {
        let result = json!({
            "isError": true,
            "content": [{"type":"text","text":"click completed; postcondition failed"}],
            "structuredContent": {
                "action_status":"completed",
                "verification":"failed",
                "failure":{"next_action":"inspect_page"},
            },
        });
        let value = tool_value(&result).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["receipt"], "click completed; postcondition failed");
        assert_eq!(value["structuredContent"], result["structuredContent"]);
    }

    #[tokio::test]
    async fn lost_reply_after_write_is_not_replayed() {
        let path = std::env::temp_dir().join(format!("deck-committed-{}", uuid::Uuid::new_v4()));
        let script = r#"
read -r request || exit 1
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
read -r request || exit 1
read -r request || exit 1
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}'
read -r request || exit 1
case "$request" in
  *browser_act*) printf 'write\n' >> "$1"; exit 0 ;;
  *browser_eval*)
    printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$(wc -l < "$1")" ;;
  *) exit 1 ;;
esac
"#;
        let bare = Bare::new(
            "sh".into(),
            vec![
                "-c".into(),
                script.into(),
                "fixture".into(),
                path.display().to_string(),
            ],
        );
        let result = bare.call("act", json!({"op":"click","ref":"e1"})).await;
        let count = bare
            .call("eval", json!({"js":"read_committed_write_count()"}))
            .await;
        let writes = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(writes, "write\n");
        assert_eq!(count.unwrap(), 1);
        let result = result.unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["structuredContent"]["action_status"], "unknown");
        assert_eq!(
            result["structuredContent"]["failure"]["next_action"],
            "inspect_page"
        );
    }

    #[tokio::test]
    async fn missing_command_is_an_error() {
        let b = Bare::new("/nonexistent/bare-mcp".into(), vec![]);
        let e = b.call("open", json!({})).await.unwrap_err().to_string();
        assert!(e.contains("cannot start"), "{e}");
    }
}
