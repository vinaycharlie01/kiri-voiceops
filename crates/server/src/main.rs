//! `kiri-voiceops-server`: Kiri VoiceOps as a service.
//!
//! The composition root for servers (a cloud VM): the same domain,
//! application and adapters as the desktop app, wired by the bootstrap
//! crate, without a window or a sound device. It watches the Docker engine,
//! investigates failures, calls the owner (Twilio or Asterisk) and serves a
//! web dashboard.
//!
//!   kiri-voiceops-server [--socket PATH] [--listen ADDR]
//!
//! Settings: the environment, then `~/.kiri/voiceops.env` (or
//! `KIRI_VOICEOPS_ENV_FILE`). Web settings: `KIRI_WEB_LISTEN` (default
//! `127.0.0.1:8080`), `KIRI_WEB_USER` (default `admin`) and
//! `KIRI_WEB_PASSWORD`, required whenever the dashboard listens beyond
//! localhost.

mod pages;
mod web;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use kai_adapter_kiri::KiriEngine;
use kai_application::{ActivityFeed, ContainerService};
use kiri_voiceops_bootstrap::{self as bootstrap, Settings, SystemClock};

const USAGE: &str = "usage: kiri-voiceops-server [--socket PATH] [--listen ADDR]";

fn log(line: &str) {
    eprintln!("kiri-voiceops: {line}");
}

#[derive(Debug, PartialEq)]
struct Args {
    socket: Option<PathBuf>,
    listen: Option<SocketAddr>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut out = Args {
        socket: None,
        listen: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = || it.clone().next().cloned();
        match flag.as_str() {
            "--socket" => out.socket = Some(PathBuf::from(value().ok_or(USAGE)?)),
            "--listen" => {
                let v = value().ok_or(USAGE)?;
                out.listen = Some(v.parse().map_err(|_| format!("--listen: bad address {v}"))?);
            }
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
        it.next();
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let settings = Settings::load(&|l| log(l));

    // Docker: --socket, else KIRI_DOCKER_ENDPOINT, else the standard socket.
    let socket = args
        .socket
        .or_else(|| bootstrap::docker_endpoint(&settings))
        .unwrap_or_else(|| PathBuf::from("/var/run/docker.sock"));
    log(&format!("docker engine at {}", socket.display()));
    let engine = KiriEngine::at(socket);

    let shared_engine = Arc::new(engine.clone());
    let activity = Arc::new(ActivityFeed::new(200));
    let containers = Arc::new(ContainerService::new(
        shared_engine.clone(),
        shared_engine,
        activity,
        Arc::new(SystemClock),
    ));
    let service = bootstrap::start(
        &settings,
        &engine,
        containers,
        Arc::new(SystemClock),
        Arc::new(|line: String| log(&line)),
        None,
    );

    let web = match web::WebConfig::from_settings(&settings, args.listen) {
        Ok(w) => w,
        Err(e) => {
            log(&e);
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("kiri-web")
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            log(&format!("cannot start the web runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(web::serve(web, service)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(&e);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Result<Args, String> {
        parse_args(&a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn flags_parse() {
        let a = args(&["--socket", "/var/run/docker.sock", "--listen", "0.0.0.0:8080"]).unwrap();
        assert_eq!(a.socket, Some(PathBuf::from("/var/run/docker.sock")));
        assert_eq!(a.listen, Some("0.0.0.0:8080".parse().unwrap()));
        assert!(args(&["--listen", "nope"]).is_err());
        assert!(args(&["--socket"]).is_err());
        assert!(args(&["--what"]).is_err());
        assert_eq!(args(&[]).unwrap(), Args { socket: None, listen: None });
    }
}
