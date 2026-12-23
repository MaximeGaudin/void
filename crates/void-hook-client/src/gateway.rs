//! The gateway: relays the agent's void commands to void, over stdin and
//! stdout, and its connections to the hosts of the allow-list.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Error, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use void_hook_client::protocol::{self, SOCKET_DIR};

/// Connections served at the same time; the ones above are closed.
const MAX_CONNECTIONS: usize = 100;
const MAX_CONNECT_REQUEST: usize = 16 * 1024;
/// Time a client has to send its request, and a host to accept a connection.
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Commands waiting for void's answer, by ID.
type Waiting = Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>>;

/// Serve until void closes stdin, which it also does by dying.
pub fn run(allowed: &[OsString]) -> io::Result<i32> {
    let allowed: Arc<Vec<String>> = Arc::new(
        allowed
            .iter()
            .map(|host| host.to_string_lossy().to_ascii_lowercase())
            .collect(),
    );
    let waiting = Waiting::default();
    let next_id = Arc::new(AtomicU32::new(0));
    let commands = Arc::clone(&waiting);
    serve("void.sock", move |client| {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        relay_command(client, id, &commands)
    })?;
    if !allowed.is_empty() {
        serve("proxy.sock", move |client| proxy(client, &allowed))?;
    }

    let mut stdout = io::stdout().lock();
    stdout.write_all(protocol::GREETING)?;
    stdout.flush()?;
    drop(stdout);

    let mut stdin = io::stdin().lock();
    while let Ok((id, answer)) = protocol::read_frame(&mut stdin, protocol::MAX_ANSWER) {
        if let Some(client) = lock(&waiting).remove(&id) {
            let _ = client.send(answer);
        }
    }
    Ok(0)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Accept connections on `socket`, each handled by `handler` in a thread.
fn serve<F>(socket: &str, handler: F) -> io::Result<()>
where
    F: Fn(UnixStream) -> io::Result<()> + Send + Sync + 'static,
{
    let listener = UnixListener::bind(PathBuf::from(SOCKET_DIR).join(socket))?;
    let handler = Arc::new(handler);
    let open = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                open.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let (handler, open) = (Arc::clone(&handler), Arc::clone(&open));
            thread::spawn(move || {
                let _ = handler(client);
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    Ok(())
}

/// Pass one command to void and its answer back. Whether it may run, and for
/// which hook, is void's decision.
fn relay_command(mut client: UnixStream, id: u32, waiting: &Waiting) -> io::Result<()> {
    client.set_read_timeout(Some(SETUP_TIMEOUT))?;
    let (_, request) = protocol::read_frame(&mut client, protocol::MAX_REQUEST)?;
    let (answer_to, answer) = mpsc::channel();
    lock(waiting).insert(id, answer_to);
    protocol::write_frame(&mut io::stdout().lock(), id, &request)?;
    let answer = answer.recv().map_err(Error::other)?;
    protocol::write_frame(&mut client, 0, &answer)
}

/// Serve one `CONNECT <host>:<port>` request.
fn proxy(mut client: UnixStream, allowed: &[String]) -> io::Result<()> {
    client.set_read_timeout(Some(SETUP_TIMEOUT))?;
    let request = read_head(&mut client)?;
    let target = match connect_target(&request) {
        Some(target) if allowed.contains(&target) => target,
        Some(target) => {
            eprintln!("refused {target:?}");
            return refuse(&mut client, "403 Forbidden", "host not in the hook's list");
        }
        None => {
            eprintln!("refused a request without CONNECT");
            return refuse(&mut client, "405 Method Not Allowed", "HTTPS only");
        }
    };
    let Some(host) = connect(&target) else {
        eprintln!("cannot connect to {target:?}");
        return refuse(&mut client, "502 Bad Gateway", "cannot reach the host");
    };
    client.set_read_timeout(None)?;
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;

    let (mut from_client, mut to_host) = (client.try_clone()?, host.try_clone()?);
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_host);
        let _ = to_host.shutdown(Shutdown::Write);
    });
    let (mut from_host, mut to_client) = (host, client);
    let _ = io::copy(&mut from_host, &mut to_client);
    // The host is gone: nothing more to upload.
    let _ = to_client.shutdown(Shutdown::Both);
    let _ = upload.join();
    Ok(())
}

/// The request line and headers. Nothing after them is read: what follows
/// belongs to the connection.
fn read_head(client: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_CONNECT_REQUEST {
            return Err(Error::other("request too long"));
        }
        client.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(head)
}

/// `host:port` of a `CONNECT` request, in lower case.
fn connect_target(head: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(head).ok()?.lines().next()?;
    let mut words = line.split(' ');
    if words.next()? != "CONNECT" {
        return None;
    }
    Some(words.next()?.to_ascii_lowercase())
}

fn connect(target: &str) -> Option<TcpStream> {
    target
        .to_socket_addrs()
        .ok()?
        .find_map(|address| TcpStream::connect_timeout(&address, SETUP_TIMEOUT).ok())
}

fn refuse(client: &mut UnixStream, status: &str, why: &str) -> io::Result<()> {
    let body = format!("void: {why}\n");
    write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(request: &str, allowed: &[&str]) -> String {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(request.as_bytes()).unwrap();
        let allowed: Vec<String> = allowed.iter().map(|h| h.to_string()).collect();
        proxy(server, &allowed).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        answer.lines().next().unwrap_or_default().to_string()
    }

    #[test]
    fn only_listed_hosts_and_ports_are_reached() {
        let allowed = ["api.example.com:443"];
        for request in [
            "CONNECT example.com:443 HTTP/1.1\r\n\r\n",
            "CONNECT api.example.com:80 HTTP/1.1\r\n\r\n",
            "CONNECT api.example.com.evil.test:443 HTTP/1.1\r\n\r\n",
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n",
        ] {
            assert_eq!(ask(request, &allowed), "HTTP/1.1 403 Forbidden");
        }
        let plain = "GET http://api.example.com/ HTTP/1.1\r\n\r\n";
        assert_eq!(ask(plain, &allowed), "HTTP/1.1 405 Method Not Allowed");
    }

    #[test]
    fn a_listed_host_gets_the_bytes_that_follow() {
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = host.local_addr().unwrap().to_string();
        let echo = thread::spawn(move || {
            let (mut stream, _) = host.accept().unwrap();
            let mut got = [0; 5];
            stream.read_exact(&mut got).unwrap();
            stream.write_all(&got).unwrap();
        });
        let (mut client, server) = UnixStream::pair().unwrap();
        write!(client, "CONNECT {target} HTTP/1.1\r\n\r\nhello").unwrap();
        let served = thread::spawn(move || proxy(server, &[target]));
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(answer.ends_with("\r\n\r\nhello"), "{answer}");
        echo.join().unwrap();
        served.join().unwrap().unwrap();
    }
}
