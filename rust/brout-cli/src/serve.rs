//! brout serve: the gateway on a listener of its own.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use brout::gateway::{self, DEFAULT_ATTEMPT_TIMEOUT, Env, Gateway};
use brout::golang::os_error;
use brout::provider;
use brout::server::{Life, Options, Server};
use brout_cli::requestlog;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::flags::Flags;
use crate::{config, print};

pub async fn serve(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("serve");
    flags.parse(args)?;
    let path = flags.config();
    let config = config::load_client(&path)?;
    let gateway = Arc::new(load_gateway(&path, Some(Arc::new(|name| std::env::var(name).ok()))).await?);

    let mut options = Options::new(gateway.clone());
    options.manage = Some(gateway.clone());
    options.failover = Some(Arc::new(|line| eprintln!("{line}")));
    if config.log.enabled {
        let log = requestlog::Writer::new(config.log.dir.clone(), Box::new(|line| eprintln!("{line}")));
        options.finish = Some(Arc::new(move |exchange| log.finish(exchange)));
    }
    let server = Arc::new(Server::new(options));
    let failed = |err: io::Error| format!("listen on {} (config listen): listen tcp {}: {}", config.listen, config.listen, os_error(&err));
    let listener = listen(&config.listen).await.map_err(failed)?;
    print(&format!("brout listening on http://{}\n", listener.local_addr().map_err(failed)?));
    if config.log.enabled {
        print(&format!("brout logging requests to {}\n", config.log.dir.display()));
    }

    let (life, connections) = (Life::default(), TaskTracker::new());
    tokio::select! {
        err = accept(&listener, &server, &life, &connections) => return Err(format!("accept tcp {}: {}", config.listen, os_error(&err))),
        () = ctx.cancelled() => {}
    }
    drop(listener);
    life.stopping.cancel();
    connections.close();
    life.requests.close();
    let finished = async {
        connections.wait().await;
        life.requests.wait().await;
    };
    // An in-flight request ends within one attempt timeout per routing model.
    let doc = gateway.config();
    let timeout = match u64::try_from(doc.attempt_timeout.0) {
        Ok(nanos @ 1..) => Duration::from_nanos(nanos),
        _ => DEFAULT_ATTEMPT_TIMEOUT,
    };
    let grace = timeout.saturating_mul(doc.routing.len() as u32 + 1);
    tokio::time::timeout(grace, finished).await.map_err(|_| "context deadline exceeded".into())
}

/// Returns a gateway on the config file at path, loaded and checked. env resolves
/// api_key_env and headers_env; None refuses them. Every error about the file names
/// path.
pub async fn load_gateway(path: &Path, env: Option<Env>) -> Result<Gateway, String> {
    let options = gateway::Options { store: Some(gateway::file(path)), env, client: Some(provider::client()?), clock: None };
    let gateway = Gateway::new(options);
    gateway.reload().await.map_err(|err| format!("{}: {err}", path.display()))?;
    Ok(gateway)
}

/// Listens on host:port as Go does: no host, or an address that stands for every
/// one, is every address of this machine, IPv4 and IPv6.
async fn listen(address: &str) -> io::Result<TcpListener> {
    let (host, port) = address.rsplit_once(':').ok_or_else(|| io::Error::other("missing port in address"))?;
    let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
    let every = host.is_empty() || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified());
    if !every {
        return TcpListener::bind(address).await;
    }
    let port = port.parse::<u16>().map_err(io::Error::other)?;
    match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
        // A machine with no IPv6.
        Err(err) if matches!(err.kind(), io::ErrorKind::Unsupported | io::ErrorKind::AddrNotAvailable) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await,
        bound => bound,
    }
}

/// Serves each connection in a task on connections. It returns only an error that
/// ends the listener.
async fn accept(listener: &TcpListener, server: &Arc<Server>, life: &Life, connections: &TaskTracker) -> io::Error {
    let mut delay = Duration::ZERO;
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(err) if passes(&err) => {
                // Out of files, most often: wait for connections to end, as Go's
                // server does, from 5 ms to 1 s.
                delay = (delay * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                eprintln!("accept error: {}; retrying in {delay:?}", os_error(&err));
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(err) => return err,
        };
        delay = Duration::ZERO;
        // A connection that is gone already has no address and needs no answer.
        let Ok(local) = configure(&stream) else { continue };
        connections.spawn(server.clone().serve(stream, local, life.clone()));
    }
}

/// Sets up a connection as Go's net does, so a caller whose machine vanished does
/// not hold one forever: 9 probes, 15 s apart.
fn configure(stream: &TcpStream) -> io::Result<std::net::SocketAddr> {
    let every = Duration::from_secs(15);
    stream.set_nodelay(true)?;
    SockRef::from(stream).set_tcp_keepalive(&TcpKeepalive::new().with_time(every).with_interval(every).with_retries(9))?;
    stream.local_addr()
}

/// Whether accept can work again after this error.
fn passes(err: &io::Error) -> bool {
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    matches!(err.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset | io::ErrorKind::Interrupted) || matches!(err.raw_os_error(), Some(ENFILE | EMFILE))
}
