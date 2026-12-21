//! The command line behind the `hypsicare-mcp` binary.
//!
//! ```text
//! hypsicare-mcp [--home DIR] [stdio]                         serve MCP on stdin/stdout (default)
//! hypsicare-mcp [--home DIR] serve-http [--port N] [--bind ADDR] [--allow-host H]... [--allow-origin O]...
//! hypsicare-mcp [--home DIR] token show|rotate               issue (shown once) / replace the HTTP bearer token
//! hypsicare-mcp [--home DIR] print-config claude-desktop|claude-code|generic-http [--port N]
//! hypsicare-mcp --version | --help
//! ```
//!
//! `--home DIR` is the same as setting `HYPSICARE_HOME=DIR`. Nothing but protocol messages is written to
//! stdout in `stdio` mode; logs and warnings go to stderr.

use crate::http::{DEFAULT_PORT, HttpConfig, is_loopback};
use crate::server::{McpServer, SUPPORTED_PROTOCOLS, ServerConfig, Transport};
use crate::stdio::{self, DEFAULT_MAX_LINE};
use crate::token::TokenStore;
use hypsicare_core::Paths;
use std::io::{BufRead, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

/// A command-line failure. `Debug` prints just the message, so returning it from `main` gives a clean
/// error line and a non-zero exit status.
pub struct CliError(pub String);

impl std::fmt::Debug for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "hypsicare-mcp: {}", self.0)
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

/// The streams the command line works on.
pub struct Io {
    /// Standard input (`stdio` mode).
    pub stdin: Box<dyn BufRead + Send>,
    /// Standard output.
    pub stdout: Box<dyn Write + Send>,
    /// Standard error.
    pub stderr: Box<dyn Write + Send>,
}

const USAGE: &str = "usage: hypsicare-mcp [--home DIR] [stdio]\n       hypsicare-mcp [--home DIR] serve-http [--port N] [--bind ADDR] [--allow-host HOST]... [--allow-origin ORIGIN]...\n       hypsicare-mcp [--home DIR] token show|rotate\n       hypsicare-mcp [--home DIR] print-config claude-desktop|claude-code|generic-http [--port N]\n       hypsicare-mcp --version | --help";

/// Runs the command line.
///
/// # Errors
/// [`CliError`] for bad arguments and I/O failures.
pub fn run(args: Vec<String>, mut io: Io) -> Result<(), CliError> {
    let mut home: Option<PathBuf> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--home" => {
                let v = it.next().ok_or_else(|| CliError("--home needs a directory".into()))?;
                home = Some(PathBuf::from(v));
            }
            "--version" | "-V" => {
                writeln!(
                    io.stdout,
                    "hypsicare-mcp {} (MCP {})",
                    env!("CARGO_PKG_VERSION"),
                    SUPPORTED_PROTOCOLS.join(", ")
                )?;
                return Ok(());
            }
            "--help" | "-h" => {
                writeln!(io.stdout, "{USAGE}")?;
                return Ok(());
            }
            _ => rest.push(a),
        }
    }
    let paths = match home {
        Some(h) => Paths::under(std::path::absolute(&h).map_err(|e| CliError(format!("bad --home: {e}")))?),
        None => Paths::from_env().map_err(|e| CliError(e.to_string()))?,
    };
    let mut rest = rest.into_iter();
    let cmd = rest.next().unwrap_or_else(|| "stdio".into());
    let tail: Vec<String> = rest.collect();
    match cmd.as_str() {
        "stdio" => {
            no_args(&tail)?;
            let server = McpServer::new(&paths, ServerConfig::default());
            let conn = server.connection(Transport::Stdio);
            stdio::serve(&conn, io.stdin, io.stdout, DEFAULT_MAX_LINE)?;
            Ok(())
        }
        "serve-http" => serve_http(&paths, &tail, &mut io),
        "token" => token_cmd(&paths, &tail, &mut io),
        "print-config" => {
            let (client, port) = print_config_args(&tail)?;
            let exe = std::env::current_exe().map_err(|e| CliError(format!("cannot find own path: {e}")))?;
            let text = print_config(&client, &exe.to_string_lossy(), port, home_arg(&paths).as_deref())?;
            writeln!(io.stdout, "{text}")?;
            writeln!(
                io.stderr,
                "note: the HTTP forms never contain the token; put the token that `hypsicare-mcp token show` (first time) or `token rotate` printed in the environment variable HYPSICARE_MCP_TOKEN."
            )?;
            Ok(())
        }
        other => Err(CliError(format!("unknown command `{other}`\n{USAGE}"))),
    }
}

/// `--home` is only echoed into generated configs when `HYPSICARE_HOME` is the active override.
fn home_arg(paths: &Paths) -> Option<String> {
    std::env::var(hypsicare_core::paths::HOME_OVERRIDE_ENV).ok().filter(|h| Paths::under(h) == *paths)
}

fn no_args(tail: &[String]) -> Result<(), CliError> {
    if tail.is_empty() { Ok(()) } else { Err(CliError(format!("unexpected argument `{}`\n{USAGE}", tail[0]))) }
}

fn serve_http(paths: &Paths, tail: &[String], io: &mut Io) -> Result<(), CliError> {
    let mut port = DEFAULT_PORT;
    let mut bind: Option<String> = None;
    let mut cfg = HttpConfig::default();
    let mut it = tail.iter();
    while let Some(a) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| CliError(format!("{name} needs a value")));
        match a.as_str() {
            "--port" => port = value("--port")?.parse().map_err(|_| CliError("--port must be 0-65535".into()))?,
            "--bind" => bind = Some(value("--bind")?),
            "--allow-host" => cfg.allowed_hosts.push(value("--allow-host")?),
            "--allow-origin" => cfg.allowed_origins.push(value("--allow-origin")?),
            other => return Err(CliError(format!("unexpected argument `{other}`\n{USAGE}"))),
        }
    }
    cfg.bind = match bind {
        None => SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port),
        Some(b) => parse_bind(&b, port)?,
    };
    let tokens = TokenStore::new(paths);
    // The server never creates (or prints) a token: it would end up in a service log. The user issues it
    // on their own terminal, once.
    match tokens.is_issued() {
        Ok(true) => {}
        Ok(false) => {
            return Err(CliError(
                "no HTTP token has been issued yet: run `hypsicare-mcp token show` once and keep what it prints (only its hash is stored)"
                    .into(),
            ));
        }
        Err(e) => return Err(CliError(format!("token: {e}"))),
    }
    if !is_loopback(&cfg.bind) {
        writeln!(
            io.stderr,
            "WARNING: binding {} makes the diagnostics server reachable from other machines. Anyone who obtains the bearer token can read everything you have shared. There is no TLS: put it behind a TLS-terminating tunnel or reverse proxy, and pass --allow-host for the name clients use.",
            cfg.bind
        )?;
    }
    let server = McpServer::new(paths, ServerConfig::default());
    let handle = crate::http::start(server, tokens, cfg).map_err(|e| CliError(format!("cannot listen: {e}")))?;
    writeln!(
        io.stderr,
        "hypsicare-mcp: Streamable HTTP on http://{}{} (Authorization: Bearer <token>)",
        handle.local_addr(),
        crate::http::MCP_PATH
    )?;
    io.stderr.flush()?;
    handle.wait();
    Ok(())
}

fn parse_bind(text: &str, port: u16) -> Result<SocketAddr, CliError> {
    if let Ok(sa) = text.parse::<SocketAddr>() {
        return Ok(sa);
    }
    if let Ok(ip) = text.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    Err(CliError(format!("--bind `{}` is not an IP address or IP:PORT", text.chars().take(60).collect::<String>())))
}

fn token_cmd(paths: &Paths, tail: &[String], io: &mut Io) -> Result<(), CliError> {
    let store = TokenStore::new(paths);
    match tail {
        [a] if a == "show" => match store.show_once().map_err(|e| CliError(format!("token: {e}")))? {
            Some(t) => {
                writeln!(io.stdout, "{t}")?;
                writeln!(
                    io.stderr,
                    "hypsicare-mcp: created the HTTP token. This is the only time it is shown: only its hash is stored (mode 0600). Keep it in HYPSICARE_MCP_TOKEN."
                )?;
                Ok(())
            }
            None => Err(CliError(
                "the HTTP token was already shown and cannot be shown again (only its hash is stored); run `hypsicare-mcp token rotate` for a new one, which invalidates the old"
                    .into(),
            )),
        },
        [a] if a == "rotate" => {
            let t = store.rotate().map_err(|e| CliError(format!("token: {e}")))?;
            writeln!(io.stdout, "{t}")?;
            writeln!(io.stderr, "hypsicare-mcp: the previous token no longer works")?;
            Ok(())
        }
        _ => Err(CliError(format!("token needs `show` or `rotate`\n{USAGE}"))),
    }
}

fn print_config_args(tail: &[String]) -> Result<(String, u16), CliError> {
    let mut client: Option<String> = None;
    let mut port = DEFAULT_PORT;
    let mut it = tail.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => {
                port = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| CliError("--port needs a number 1-65535".into()))?;
            }
            c if client.is_none() && !c.starts_with('-') => client = Some(c.to_string()),
            other => return Err(CliError(format!("unexpected argument `{other}`\n{USAGE}"))),
        }
    }
    let client = client.ok_or_else(|| CliError(format!("print-config needs a client\n{USAGE}")))?;
    Ok((client, port))
}

/// Shell-quotes one word for display.
fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-=:@%+,".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Ready-to-paste configuration for `client` (`claude-desktop`, `claude-code`, `generic-http`). The HTTP
/// forms reference the token through `HYPSICARE_MCP_TOKEN`; the token itself is never printed here.
///
/// # Errors
/// [`CliError`] for an unknown client.
pub fn print_config(client: &str, exe: &str, port: u16, home: Option<&str>) -> Result<String, CliError> {
    let url = format!("http://127.0.0.1:{port}{}", crate::http::MCP_PATH);
    match client {
        "claude-desktop" => {
            let mut server = serde_json::json!({"command": exe, "args": ["stdio"]});
            if let Some(h) = home {
                server["env"] = serde_json::json!({ hypsicare_core::paths::HOME_OVERRIDE_ENV: h });
            }
            serde_json::to_string_pretty(&serde_json::json!({"mcpServers": {"hypsicare": server}}))
                .map_err(|e| CliError(e.to_string()))
        }
        "claude-code" => {
            let env = home
                .map(|h| format!(" -e {}={}", hypsicare_core::paths::HOME_OVERRIDE_ENV, shell_quote(h)))
                .unwrap_or_default();
            Ok(format!(
                "claude mcp add hypsicare{env} -- {} stdio\n# or, with `hypsicare-mcp serve-http` running:\nclaude mcp add --transport http hypsicare {url} --header \"Authorization: Bearer $HYPSICARE_MCP_TOKEN\"",
                shell_quote(exe)
            ))
        }
        "generic-http" => serde_json::to_string_pretty(&serde_json::json!({
            "type": "http",
            "url": url,
            "headers": {"Authorization": "Bearer ${HYPSICARE_MCP_TOKEN}"},
        }))
        .map_err(|e| CliError(e.to_string())),
        other => Err(CliError(format!(
            "unknown client `{}`; use claude-desktop, claude-code or generic-http",
            other.chars().take(40).collect::<String>()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_are_valid_and_secret_free() {
        let d = print_config("claude-desktop", "/opt/hyp sicare/hypsicare-mcp", 7421, None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&d).unwrap();
        assert_eq!(v["mcpServers"]["hypsicare"]["command"], "/opt/hyp sicare/hypsicare-mcp");
        assert_eq!(v["mcpServers"]["hypsicare"]["args"][0], "stdio");
        let c = print_config("claude-code", "/opt/hyp sicare/hypsicare-mcp", 7421, None).unwrap();
        assert!(c.contains("'/opt/hyp sicare/hypsicare-mcp' stdio"));
        let g = print_config("generic-http", "x", 9000, None).unwrap();
        let v: serde_json::Value = serde_json::from_str(&g).unwrap();
        assert_eq!(v["url"], "http://127.0.0.1:9000/mcp");
        assert!(print_config("nope", "x", 1, None).is_err());
    }

    #[test]
    fn bind_parsing() {
        assert_eq!(parse_bind("0.0.0.0", 5).unwrap().to_string(), "0.0.0.0:5");
        assert_eq!(parse_bind("10.0.0.1:99", 5).unwrap().to_string(), "10.0.0.1:99");
        assert_eq!(parse_bind("::1", 5).unwrap().to_string(), "[::1]:5");
        assert!(parse_bind("not an ip", 5).is_err());
    }
}
