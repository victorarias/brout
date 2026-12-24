//! brout serve: the gateway on a listener of its own.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use brout::gateway::{self, DEFAULT_ATTEMPT_TIMEOUT, Env, Gateway};
use brout::golang::os_error;
use brout::provider;
use brout::server::{Life, Options, Server, split_host_port};
use brout_cli::requestlog;
use rustix::io::Errno;
use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::flags::Flags;
use crate::{complain, config, print};

pub async fn serve(ctx: &CancellationToken, args: &[String]) -> Result<(), String> {
    let mut flags = Flags::new("serve");
    flags.parse(args)?;
    let path = flags.config();
    let config = config::load_client(&path)?;
    let gateway = Arc::new(load_gateway(&path, Some(Arc::new(|name| std::env::var(name).ok()))).await?);

    let mut options = Options::new(gateway.clone());
    options.manage = Some(gateway.clone());
    options.failover = Some(Arc::new(|line| complain(&format!("{line}\n"))));
    if config.log.enabled {
        let log = requestlog::Writer::new(config.log.dir.clone(), Box::new(|line| complain(&format!("{line}\n"))));
        options.finish = Some(Arc::new(move |exchange| log.finish(exchange)));
    }
    let server = Arc::new(Server::new(options));
    let failed = |err: String| format!("listen on {} (config listen): listen {err}", config.listen);
    let listener = listen(&config.listen).await.map_err(failed)?;
    print(&format!("brout listening on http://{}\n", listener.local_addr().map_err(|err| failed(os_error(&err)))?));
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
/// one, is every address of this machine, IPv4 and IPv6. A name is its first IPv4
/// address, or its first address when it has no IPv4.
async fn listen(address: &str) -> Result<TcpListener, String> {
    let Some((host, port)) = split_host_port(address) else {
        let wrong = if address.contains(':') { "too many colons" } else { "missing port" };
        return Err(format!("tcp: address {address}: {wrong} in address"));
    };
    let Ok(port) = (if port.is_empty() { "0" } else { port }).parse::<u16>() else {
        return Err(format!("tcp: lookup tcp/{port}: unknown port"));
    };
    let bind = async |address: SocketAddr| TcpListener::bind(address).await.map_err(|err| (address, err));
    let every = host.is_empty() || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified());
    let bound = if every {
        match bind((Ipv6Addr::UNSPECIFIED, port).into()).await {
            // A machine with no IPv6.
            Err((_, err)) if matches!(Errno::from_io_error(&err), Some(Errno::AFNOSUPPORT | Errno::ADDRNOTAVAIL)) => bind((Ipv4Addr::UNSPECIFIED, port).into()).await,
            bound => bound,
        }
    } else {
        let found: Vec<SocketAddr> = match tokio::net::lookup_host((host, port)).await {
            Ok(found) => found.collect(),
            Err(err) => return Err(format!("tcp: lookup {host}: {}", os_error(&err))),
        };
        let first = found.iter().find(|address| address.is_ipv4()).or(found.first());
        bind(*first.ok_or_else(|| format!("tcp: lookup {host}: no such host"))?).await
    };
    bound.map_err(|(address, err)| format!("tcp {address}: bind: {}", os_error(&err)))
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
                complain(&format!("accept error: {}; retrying in {delay:?}\n", os_error(&err)));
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
fn configure(stream: &TcpStream) -> io::Result<SocketAddr> {
    let every = Duration::from_secs(15);
    stream.set_nodelay(true)?;
    SockRef::from(stream).set_tcp_keepalive(&TcpKeepalive::new().with_time(every).with_interval(every).with_retries(9))?;
    stream.local_addr()
}

/// Whether accept can work again after this error.
fn passes(err: &io::Error) -> bool {
    matches!(Errno::from_io_error(err), Some(Errno::CONNABORTED | Errno::CONNRESET | Errno::INTR | Errno::NFILE | Errno::MFILE))
}
