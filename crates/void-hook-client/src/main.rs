//! The `void` command inside a hook's container. It holds no data and opens
//! no store: it relays to the void that started the hook.
//!
//! - `void <args>`, run by the agent: send the arguments, print the answer.
//! - `void hook-agent [--proxy] -- <program> <args>`, started by void: run the
//!   agent, whose container has no network, and give it a proxy on localhost.
//! - `void hook-gateway [<host>:<port>...]`, started by void in a second
//!   container: relay commands to void over stdin and stdout, and connections
//!   to the listed hosts. It is the agent's only way out.

#[cfg(unix)]
mod agent;
#[cfg(unix)]
mod gateway;

#[cfg(unix)]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.first().and_then(|a| a.to_str()) {
        Some("hook-gateway") => gateway::run(&args[1..]),
        Some("hook-agent") => agent::run(&args[1..]),
        _ => agent::command(&args),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("void (hook container): {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("this program runs in the Linux container of a void hook");
    std::process::exit(1);
}
