//! `kiri-demo`: controls for the VoiceOps demo environment
//! (`demo/voiceops/docker-compose.yml`).
//!
//!   kiri-demo [--socket PATH] [--dir demo/voiceops] trigger [--hard]
//!   kiri-demo [--socket PATH] [--dir demo/voiceops] restore
//!   kiri-demo [--socket PATH] status
//!
//! `trigger` only flips the demo's failure switch: payment-service then
//! really crashes (non-zero exits, real logs) until Docker gives up
//! restarting it. Kiri's monitoring, investigation and recovery never go
//! through this tool; they see the failure through the Docker Engine API
//! like any other. `--hard` makes every start fail, to show that Kiri
//! reports a failed recovery honestly. `restore` turns the failure off and
//! starts payment-service again for the next run.

use std::path::PathBuf;
use std::process::ExitCode;

use kai_adapter_kiri::KiriEngine;
use kai_domain::{ContainerAction, ContainerDiagnostics, ContainerRuntime, ContainerState};

const USAGE: &str =
    "usage: kiri-demo [--socket PATH] [--dir DIR] (trigger [--hard] | restore | status)";

/// Docker gives up after this many restarts (compose: `on-failure:4`), so
/// this many failing starts leave payment-service down until it is restarted.
const FAILING_STARTS: &str = "4";

struct Args {
    socket: Option<PathBuf>,
    dir: PathBuf,
    command: String,
    hard: bool,
}

/// The demo's Compose project: `KIRI_DEMO_PROJECT`, else `kiri-demo`.
fn demo_project() -> String {
    std::env::var("KIRI_DEMO_PROJECT")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "kiri-demo".into())
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        socket: None,
        dir: std::env::var_os("KIRI_DEMO_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("deploy/demo")),
        command: String::new(),
        hard: false,
    };
    let mut it = args.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--socket" => a.socket = Some(it.next().ok_or(USAGE)?.into()),
            "--dir" => a.dir = it.next().ok_or(USAGE)?.into(),
            "--hard" => a.hard = true,
            "trigger" | "restore" | "status" if a.command.is_empty() => a.command = x.clone(),
            _ => return Err(USAGE.into()),
        }
    }
    if a.command.is_empty() {
        return Err(USAGE.into());
    }
    Ok(a)
}

fn engine(socket: Option<PathBuf>) -> Result<KiriEngine, String> {
    if let Some(s) = socket {
        return Ok(KiriEngine::at(s));
    }
    if let Ok(e) = std::env::var("KIRI_DOCKER_ENDPOINT") {
        return Ok(KiriEngine::at(e.strip_prefix("unix://").unwrap_or(&e)));
    }
    KiriEngine::discover().ok_or_else(|| "cannot find the engine; pass --socket PATH".into())
}

fn status(engine: &KiriEngine) -> Result<(), String> {
    let mut list = engine.list_containers(true).map_err(|e| e.to_string())?;
    let project = demo_project();
    list.retain(|c| c.compose_project.as_deref() == Some(project.as_str()));
    if list.is_empty() {
        println!(
            "no kiri-demo containers; start them with: docker compose -f demo/voiceops/docker-compose.yml up -d"
        );
        return Ok(());
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    for c in list {
        let restarts = engine
            .inspection(&c.id)
            .map(|i| i.restart_count)
            .unwrap_or(0);
        println!(
            "{:<34} {:<10} restarts {:<3} {}",
            c.name, c.state, restarts, c.status
        );
    }
    Ok(())
}

fn run(a: Args) -> Result<(), String> {
    let engine = engine(a.socket)?;
    let switch = a.dir.join("control/payment.fail");
    match a.command.as_str() {
        "status" => status(&engine),
        "trigger" => {
            if !a.dir.join("docker-compose.yml").is_file() {
                return Err(format!(
                    "{} is not the demo directory (pass --dir)",
                    a.dir.display()
                ));
            }
            std::fs::create_dir_all(switch.parent().expect("has a parent"))
                .map_err(|e| e.to_string())?;
            let value = if a.hard { "always" } else { FAILING_STARTS };
            std::fs::write(&switch, value).map_err(|e| e.to_string())?;
            println!(
                "payment-service failure triggered ({}). It will crash with database timeouts and Docker will stop restarting it.",
                if a.hard {
                    "every start fails"
                } else {
                    "the next starts fail, then a restart recovers it"
                }
            );
            status(&engine)
        }
        "restore" => {
            match std::fs::remove_file(&switch) {
                Ok(()) => println!("failure switch removed"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("failure switch was not set")
                }
                Err(e) => return Err(e.to_string()),
            }
            let list = engine.list_containers(true).map_err(|e| e.to_string())?;
            for c in list.iter().filter(|c| {
                c.compose_project.as_deref() == Some(demo_project().as_str())
                    && c.name.contains("payment")
            }) {
                if c.state != ContainerState::Running {
                    engine
                        .perform(&c.id, ContainerAction::Start)
                        .map_err(|e| e.to_string())?;
                    println!("started {}", c.name);
                }
            }
            status(&engine)
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kiri-demo: {e}");
            ExitCode::FAILURE
        }
    }
}
