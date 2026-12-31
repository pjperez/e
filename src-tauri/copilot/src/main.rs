//! Optional single-turn, private stdio host for the official Copilot SDK.

mod auth;
mod byok;
mod package;
mod runtime;
mod turn;
mod wire;

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use wire::{Command, Event, Failure};

fn publish(event: &Event) -> Result<(), Failure> {
    wire::write(&mut std::io::stdout().lock(), &wire::encode(event)?)
}

async fn serve() -> Result<Event, Failure> {
    package::contain()?;
    let program = package::program()?;
    let mut input = wire::input(std::io::stdin())?;
    publish(&Event::Hello {
        protocol: wire::PROTOCOL,
        sdk: wire::SDK.into(),
        runtime: wire::RUNTIME.into(),
        arch: std::env::consts::ARCH.into(),
    })?;
    let request = tokio::time::timeout(Duration::from_secs(10), input.recv())
        .await
        .map_err(|_| Failure::Timeout)?
        .ok_or(Failure::Interrupted)??;
    let Command::Start(start) = request else {
        return Err(Failure::Protocol);
    };
    runtime::run(&program, start, &mut input).await
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let outcome = match args.as_slice() {
        [mode] if mode == "serve" => {
            let result = Box::pin(serve()).await;
            let success = result.is_ok();
            let event = result.unwrap_or_else(|reason| Event::Failed { reason });
            return if publish(&event).is_ok() && success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        [mode, archive] if mode == "install" => match package::contain() {
            Ok(()) => Box::pin(package::install(Path::new(archive))).await,
            Err(reason) => Err(reason),
        },
        [mode, client_id] if mode == "sign-in" => {
            auth::sign_in(client_id.to_str().unwrap_or_default()).await
        }
        [mode] if mode == "sign-out" => auth::sign_out(),
        _ => {
            eprintln!(
                "Usage: e-copilot.exe install <release.tgz> | sign-in <approved GitHub OAuth client ID> | sign-out"
            );
            return ExitCode::FAILURE;
        }
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("{reason}");
            ExitCode::FAILURE
        }
    }
}
