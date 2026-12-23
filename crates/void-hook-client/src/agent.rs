//! The agent's side: its void commands, and its way to the proxy.

use std::ffi::OsString;
use std::io::{self, Error, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::thread;

use void_hook_client::protocol::{self, SOCKET_DIR, TOKEN_ENV_VAR};

/// Send a void command to the gateway and print what it returns.
pub fn command(args: &[OsString]) -> io::Result<i32> {
    let token = std::env::var_os(TOKEN_ENV_VAR)
        .ok_or_else(|| Error::other(format!("{TOKEN_ENV_VAR} is not set")))?;
    let mut gateway = connect("void.sock")?;
    let fields = std::iter::once(&token).chain(args).map(|a| a.as_bytes());
    let request = protocol::encode(fields);
    if request.len() > protocol::MAX_REQUEST {
        return Err(Error::other("the command line is too long"));
    }
    protocol::write_frame(&mut gateway, 0, &request)?;
    let (_, answer) = protocol::read_frame(&mut gateway, protocol::MAX_ANSWER)
        .map_err(|e| Error::other(format!("void did not answer: {e}")))?;
    let answer = protocol::decode(&answer);
    let Some([code, stdout, stderr]) = answer.as_deref() else {
        return Err(Error::other("unexpected answer from void"));
    };
    io::stdout().write_all(stdout)?;
    io::stderr().write_all(stderr)?;
    Ok(<[u8; 4]>::try_from(*code).map_or(1, i32::from_be_bytes))
}

fn connect(socket: &str) -> io::Result<UnixStream> {
    UnixStream::connect(PathBuf::from(SOCKET_DIR).join(socket))
        .map_err(|e| Error::other(format!("cannot reach void ({socket}): {e}")))
}

/// Run the agent and return its exit code.
pub fn run(args: &[OsString]) -> io::Result<i32> {
    let (proxy, args) = match args {
        [flag, rest @ ..] if flag == "--proxy" => (true, rest),
        _ => (false, args),
    };
    let [separator, program, args @ ..] = args else {
        return Err(Error::other("usage: hook-agent [--proxy] -- <program>"));
    };
    if separator != "--" {
        return Err(Error::other("usage: hook-agent [--proxy] -- <program>"));
    }
    let mut agent = Command::new(program);
    agent.args(args);
    if proxy {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            agent.env(name, &url);
        }
        for name in ["NO_PROXY", "no_proxy"] {
            agent.env(name, "localhost,127.0.0.1,::1");
        }
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                thread::spawn(move || relay(client));
            }
        });
    }
    let status = agent
        .status()
        .map_err(|e| Error::other(format!("cannot start {program:?} in the container: {e}")))?;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Connect a program of the agent to the gateway's proxy.
fn relay(client: TcpStream) -> io::Result<()> {
    let gateway = connect("proxy.sock")?;
    let (mut from_client, mut to_gateway) = (client.try_clone()?, gateway.try_clone()?);
    thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_gateway);
        let _ = to_gateway.shutdown(Shutdown::Write);
    });
    let (mut from_gateway, mut to_client) = (gateway, client);
    let _ = io::copy(&mut from_gateway, &mut to_client);
    to_client.shutdown(Shutdown::Write)
}
