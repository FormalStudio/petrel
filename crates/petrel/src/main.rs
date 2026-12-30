mod act;
mod api;
mod app;
mod bench;
mod chatdb;
mod config;
mod contacts;
mod doors;
mod driver;
mod findmy;
mod journal;
mod link;
mod listener;
mod maps;
mod media;
mod outbox;
mod reads;
mod runner;
mod script;
mod stream;
mod watch;
mod webhooks;

use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum_server::tls_rustls::RustlsConfig;
use clap::{Parser, Subcommand};

use crate::app::App;
use crate::chatdb::ChatDb;
use crate::config::{Identity, Paths};
use crate::journal::Journal;

/// An iMessage server for the Mac, with System Integrity Protection on.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server. This is what happens without a command.
    Serve,
    /// Print the link that connects a client. It holds the token: treat it like a password.
    Pair {
        /// The name or address the client reaches this Mac by.
        #[arg(long)]
        host: Option<String>,
    },
    /// The Mac's connection to Apple.
    Link {
        #[command(subcommand)]
        command: LinkCommand,
    },
    /// Measure the performance budget on a copy of this Mac's messages.
    Bench,
    /// Ask Apple Maps something. The server does this in a process of its own.
    #[command(hide = true)]
    Maps,
}

#[derive(Subcommand)]
enum LinkCommand {
    /// Show whether it is up and how often it is kept alive.
    Status,
    /// Keep it alive behind routers that forget idle connections. Needs sudo.
    Setup,
    /// Take back what setup did. Needs sudo.
    Undo,
}

fn main() -> Result<()> {
    let command = Cli::parse().command.unwrap_or(Command::Serve);
    match command {
        Command::Link { command: LinkCommand::Status } => return link::print_status(),
        Command::Link { command: LinkCommand::Setup } => return link::set_up(),
        Command::Link { command: LinkCommand::Undo } => return link::undo(),
        Command::Maps => return maps::answer(),
        _ => {}
    }
    // SQLite makes files beside its database, and everything here is private.
    // SAFETY: no other thread runs yet.
    unsafe { libc::umask(0o077) };
    let paths = Paths::new()?;
    match command {
        Command::Pair { host } => {
            let config = paths.config()?;
            let host = host.or_else(|| config.host.clone()).or_else(host_name).context("which --host?")?;
            let host = if host.parse::<Ipv6Addr>().is_ok() { format!("[{host}]") } else { host };
            let port = listener::pairing_port(&paths, &config)?;
            println!("{}", Identity::load(&paths, &config)?.pairing(format!("{host}:{port}")));
            Ok(())
        }
        Command::Bench => bench::run(&paths),
        _ => {
            let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
            tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
            tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?.block_on(serve(paths))
        }
    }
}

fn host_name() -> Option<String> {
    let output = std::process::Command::new("/bin/hostname").output().ok()?;
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned()).filter(|name| !name.is_empty())
}

/// How long a connection may take to its first request, and to answer when it is asked for a sign of life.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long a connection stays open for another request.
const IDLE: Duration = Duration::from_secs(90);

async fn serve(paths: Paths) -> Result<()> {
    doors::allow_files();
    let config = paths.config()?;
    let _instance = listener::lock(&paths)?;
    let identity = Identity::load(&paths, &config)?;
    // Before anything else, so that a missing permission is the one thing that is said.
    ChatDb::open(&paths.messages(), &paths.home).with_context(|| {
        format!(
            "{} cannot be read. Give Petrel Full Disk Access in System Settings, Privacy & Security, and start it again",
            paths.messages().display()
        )
    })?;
    let listener = listener::bind(&paths, &config)?;
    let address = listener.local_addr()?;
    let journal = Journal::open(&paths.journal())?;
    let near = chatdb::near(paths.messages(), paths.home.clone());
    let hands = act::Hands::new(move || driver::open(Box::new(near.clone())))?;
    let macos = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").output();
    let macos = macos.map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned()).unwrap_or_default();
    let tls = RustlsConfig::from_config(Arc::new(identity.tls()?));
    let app = App::new(
        paths,
        journal,
        hands,
        identity.token.clone(),
        macos,
        webhooks::Courier::new(config.webhook_hosts.clone())?,
    );
    app.set_link(link::read());
    app.set_mute(script::obstacle());
    std::thread::spawn(script::keep_asking);

    let (stopped, mut has_stopped) = tokio::sync::oneshot::channel();
    let watching = app.clone();
    std::thread::Builder::new().name("watcher".into()).spawn(move || {
        let _ = stopped.send(runner::run(&watching));
    })?;
    let linked = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if let Ok(link) = tokio::task::spawn_blocking(link::read).await {
                linked.set_link(link);
            }
            if let Ok(reason) = tokio::task::spawn_blocking(script::obstacle).await {
                linked.set_mute(reason);
            }
            let cache = linked.paths.cache.clone();
            let _ = tokio::task::spawn_blocking(move || media::trim(&cache, 1_000_000_000)).await;
        }
    });
    let sending = tokio::spawn(outbox::run(app.clone()));
    tokio::spawn(webhooks::run(app.clone()));
    tokio::spawn(reads::run(app.clone()));
    let (finding, runtime) = (app.clone(), tokio::runtime::Handle::current());
    std::thread::Builder::new().name("find my".into()).spawn(move || findmy::run(&finding, &runtime))?;

    // Whoever came before that would find nobody's name.
    tokio::select! {
        _ = tokio::time::timeout(PATIENCE, app.ready.notified()) => {}
        result = &mut has_stopped => return result.context("the watcher stopped")?.context("the watcher stopped"),
    }
    tracing::info!(%address, version = env!("CARGO_PKG_VERSION"), "listening");
    let mut server =
        axum_server::from_tcp_rustls(listener, tls)?.first_request_timeout(PATIENCE).map(doors::Doors::new);
    let http = server.http_builder();
    http.http1().header_read_timeout(IDLE);
    // Finds out when the other end is gone without a word.
    http.http2().keep_alive_interval(Some(Duration::from_secs(30))).keep_alive_timeout(PATIENCE);
    let server = server.serve(api::router(app).into_make_service());
    // launchd starts it again, which is better than a server that looks alive and sees nothing.
    tokio::select! {
        result = server => result.with_context(|| format!("{address} cannot be used")),
        result = has_stopped => result.context("the watcher stopped")?.context("the watcher stopped"),
        result = sending => result.context("the outbox stopped"),
        _ = terminated() => Ok(()),
    }
}

async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
        (Ok(mut terminate), Ok(mut interrupt)) => {
            tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
        }
        _ => std::future::pending().await,
    }
}
