//! The relay that runs inside the sandbox beside `llama-server`.
//!
//! It reads frames from stdin, writes frames to stdout, and connects every channel the Worker opens to the
//! model server on `127.0.0.1:<port>`. It does nothing else. Inside the sandbox the only network it can reach
//! is that loopback address, because the sandbox has no network capability.

use std::net::{Ipv4Addr, SocketAddr};
use std::process::ExitCode;

use hivemind_llm_runtime::mux;

fn main() -> ExitCode {
    let port = match parse_port(std::env::args().skip(1)) {
        Ok(port) => port,
        Err(message) => {
            eprintln!("llm-sandbox-bridge: {message}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("llm-sandbox-bridge: {error}");
            return ExitCode::FAILURE;
        }
    };
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match runtime.block_on(mux::run_bridge(
        tokio::io::stdin(),
        tokio::io::stdout(),
        target,
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("llm-sandbox-bridge: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_port(mut args: impl Iterator<Item = String>) -> Result<u16, String> {
    match (args.next().as_deref(), args.next()) {
        (Some("--port"), Some(value)) => value
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("--port needs a number from 1 to 65535, got `{value}`")),
        _ => Err("usage: llm-sandbox-bridge --port <1-65535>".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_port;

    fn args<'a>(values: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
        values.iter().map(|value| (*value).to_owned())
    }

    #[test]
    fn the_port_is_read_and_checked() {
        assert_eq!(parse_port(args(&["--port", "8080"])), Ok(8080));
        assert!(parse_port(args(&["--port", "0"])).is_err());
        assert!(parse_port(args(&["--port", "70000"])).is_err());
        assert!(parse_port(args(&["--host", "8080"])).is_err());
        assert!(parse_port(args(&[])).is_err());
    }
}
