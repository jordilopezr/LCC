//! Local TCP listener that bridges accepted connections to IAP relay sessions.

use crate::gcp_rest_client::GcpAuthClient;
use crate::iap_tunnel::error::TunnelError;
use crate::iap_tunnel::session::{probe, run_session, TunnelTarget};
use std::future::Future;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

/// How long the accept loop waits for its sessions to say goodbye to the
/// relay before it drops them.
///
/// Long enough for a Close frame over a WebSocket that is already open, which
/// is one round trip, and short enough that a relay which never answers does
/// not keep a tunnel entry alive. The session's own close is bounded tighter
/// still (1 s), so this is the outer bound, not the expected cost.
const GRACE_BEFORE_ABORT: std::time::Duration = std::time::Duration::from_secs(2);

pub struct NativeTunnel {
    pub local_port: u16,
    shutdown: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl NativeTunnel {
    /// Stop accepting AND end every session that is live right now.
    ///
    /// Sessions belong to the accept loop's own `JoinSet`. On the signal the
    /// loop stops accepting, releases the local port at once, and gives each
    /// live session up to [`GRACE_BEFORE_ABORT`] to send the relay a WebSocket
    /// Close with status 1000; then it drops the set, which aborts whatever is
    /// still running (a session in its token, connect or resume phase).
    ///
    /// It used to leave live sessions running until their client closed. LCC
    /// never closes Remmina or the VNC viewer on disconnect, so that meant an
    /// authenticated path to the VM that outlived the order to close it,
    /// indefinitely, with no tunnel entry or sweep left that could see it. It
    /// also made the same "disconnect" mean two things: the gcloud engine has
    /// always cut its sessions (SIGKILL to the process group).
    ///
    /// Later it cut them by aborting the loop: the relay saw its TCP
    /// connection drop with no Close frame and, measured on a real VM on
    /// 2026-11-02, kept the VM side of the session up for minutes.
    pub fn stop(&self) {
        let _ = self.shutdown.send(true);
        // No abort here any more. Aborting in the same breath as the signal
        // meant no session ever reached a point where it could say goodbye,
        // and the relay kept its connection to the VM alive for minutes.
        //
        // The accept loop owns the sessions, so it is the one that gives them
        // their grace and then drops the set, which aborts whatever is left.
        // This call stays non-blocking on purpose: `stop_tunnel` is
        // synchronous and runs on the bridge's pool with the UI behind it.
    }

    pub fn is_running(&self) -> bool {
        !self.handle.is_finished() && !*self.shutdown.borrow()
    }
}

/// Bind a local port, probe the relay, and start accepting. Returns once the
/// socket is listening AND a throwaway probe connection has proven that a
/// real session would succeed (auth, permission, firewall, VM reachability) —
/// mirroring gcloud's own start-iap-tunnel validation before it prints
/// "Listening". If the probe fails, the (already-bound) listener is dropped,
/// freeing the port, and the probe's typed error is returned so callers such
/// as `tunnel.rs::start_native` can fall back to gcloud.
///
/// Cost: the first tunnel open now makes a probe connection to the relay in
/// addition to the real per-client connection. This matches gcloud's own
/// behavior and is the whole point of the fix — session failures that used
/// to be silently logged from inside a spawned per-connection task now
/// surface before `start` returns.
pub async fn start(target: TunnelTarget, local_port: Option<u16>) -> Result<NativeTunnel, TunnelError> {
    let listener = bind_local_port(local_port).await?;
    let local_port = listener
        .local_addr()
        .map_err(|_| TunnelError::LocalPortUnavailable { port: 0 })?
        .port();

    let token = fetch_token().await?;
    if let Err(err) = probe(&target, &token).await {
        // The caller turns this into an opaque anyhow error and the UI shows a
        // generic "tunnel could not be established", so this is the only place
        // the failure is attributable to a target and a cause.
        tracing::error!(
            code = err.code(),
            detail = ?err.detail(),
            project = %target.project,
            zone = %target.zone,
            instance = %target.instance,
            remote_port = target.remote_port,
            "native IAP tunnel probe failed"
        );
        return Err(err);
    }

    tracing::info!(
        project = %target.project,
        instance = %target.instance,
        remote_port = target.remote_port,
        local_port,
        "native IAP tunnel probe succeeded"
    );
    Ok(spawn_accept_loop(target, listener, local_port))
}

async fn bind_local_port(local_port: Option<u16>) -> Result<TcpListener, TunnelError> {
    let requested = local_port.unwrap_or(0);
    TcpListener::bind(("127.0.0.1", requested))
        .await
        .map_err(|_| TunnelError::LocalPortUnavailable { port: requested })
}

/// Bind a local port and start accepting WITHOUT the eager relay probe.
///
/// Only used by tests: the probe requires a live relay, real credentials and
/// a real GCP instance to succeed, none of which are available in a unit
/// test sandbox. Production code always goes through [`start`], which
/// probes before spawning the accept loop.
#[cfg(test)]
async fn start_without_probe(target: TunnelTarget) -> Result<NativeTunnel, TunnelError> {
    let listener = bind_local_port(None).await?;
    let local_port = listener
        .local_addr()
        .map_err(|_| TunnelError::LocalPortUnavailable { port: 0 })?
        .port();
    Ok(spawn_accept_loop(target, listener, local_port))
}

fn spawn_accept_loop(target: TunnelTarget, listener: TcpListener, local_port: u16) -> NativeTunnel {
    spawn_accept_loop_with(listener, local_port, move |socket, shutdown| {
        serve_connection(target.clone(), socket, shutdown)
    })
}

/// The accept loop, with what to do for each accepted socket passed in, so
/// the loop's own lifecycle can be exercised without a token or a relay.
fn spawn_accept_loop_with<F, Fut>(listener: TcpListener, local_port: u16, serve: F) -> NativeTunnel
where
    F: Fn(TcpStream, watch::Receiver<bool>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (shutdown, mut rx) = watch::channel(false);

    let handle = tokio::spawn(async move {
        // Owned by this task, so the sessions die with it: when the task
        // ends, dropping the set aborts every session still in it.
        let mut sessions: JoinSet<()> = JoinSet::new();
        loop {
            let accepted = tokio::select! {
                _ = rx.changed() => break,
                // Reap finished sessions so the set does not grow for the
                // tunnel's whole lifetime. NOT COVERED BY ANY TEST (checked by
                // mutation): deleting this arm leaves every test green, since
                // an unreaped set is only a slow leak of one entry per
                // finished connection, invisible from outside. The
                // `is_empty` guard is not load-bearing either: on an empty
                // set `join_next` yields `None`, which `select!` treats as a
                // disabled arm; the guard just skips that pointless poll.
                Some(_) = sessions.join_next(), if !sessions.is_empty() => continue,
                accepted = listener.accept() => accepted,
            };
            let (socket, _peer) = match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed on native tunnel");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };

            sessions.spawn(serve(socket, rx.clone()));
        }

        // Told to stop: stop accepting, and give the live sessions their
        // grace to send the relay a Close frame. Dropping the set at the end
        // aborts whatever did not finish, which is what used to happen to
        // every session immediately.
        //
        // The port goes first, not at the end of the grace: a tunnel on a
        // fixed local port that is reconnected within those 2 s would
        // otherwise find it still bound and fail with LocalPortUnavailable.
        drop(listener);
        let _ = tokio::time::timeout(GRACE_BEFORE_ABORT, async {
            while sessions.join_next().await.is_some() {}
        })
        .await;
    });

    NativeTunnel { local_port, shutdown, handle }
}

/// One accepted local connection: a fresh token, then a relay session until
/// either side closes.
async fn serve_connection(
    target: TunnelTarget,
    socket: TcpStream,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let token = match fetch_token().await {
        Ok(token) => token,
        Err(err) => {
            tracing::error!(error = %err, "no access token for tunnel session");
            return;
        }
    };
    if let Err(err) = run_session(target, socket, token, &mut shutdown).await {
        tracing::error!(code = err.code(), detail = ?err.detail(), "tunnel session ended with error");
    }
}

async fn fetch_token() -> Result<String, TunnelError> {
    let client = GcpAuthClient::get_or_init().map_err(|_| TunnelError::NotAuthenticated)?;
    client
        .get_access_token()
        .await
        .map_err(|_| TunnelError::NotAuthenticated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream as StdTcpStream;

    // These exercise the bind/accept-loop mechanics only. `start` itself now
    // also probes the relay (auth + permission + firewall + VM reachability)
    // before returning, which needs a live relay and a real GCP instance —
    // neither available in a unit test sandbox. `start_without_probe` skips
    // just the probe step; everything else (bind, accept loop, shutdown) is
    // identical to production code.
    #[tokio::test]
    async fn start_binds_a_local_port_immediately() {
        let target = TunnelTarget::new("p", "z", "vm", 22);
        let tunnel = start_without_probe(target).await.expect("listener starts");
        assert!(tunnel.local_port > 0);
        // The port must accept connections right away — no sleep/poll needed.
        StdTcpStream::connect(("127.0.0.1", tunnel.local_port))
            .expect("local port accepts connections");
        assert!(tunnel.is_running());
        tunnel.stop();
    }

    #[tokio::test]
    async fn stop_marks_the_tunnel_not_running() {
        let tunnel = start_without_probe(TunnelTarget::new("p", "z", "vm", 22))
            .await
            .expect("listener starts");
        tunnel.stop();
        // Give the accept loop a tick to observe the shutdown signal.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!tunnel.is_running());
    }

    #[tokio::test]
    async fn bind_local_port_honors_a_specific_free_port() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let listener = super::bind_local_port(Some(port)).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), port);
    }

    #[tokio::test]
    async fn bind_local_port_reports_unavailable_when_taken() {
        let held = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = held.local_addr().unwrap().port();
        let err = super::bind_local_port(Some(port)).await.unwrap_err();
        assert!(matches!(err, TunnelError::LocalPortUnavailable { port: p } if p == port));
    }

    use crate::iap_tunnel::session::test_relay::serve_with_echo_relay;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// How one session's relay WebSocket ended, once it has.
    type EndReason = Arc<Mutex<Option<&'static str>>>;

    /// A tunnel whose every accepted socket is served by the real `pump`
    /// against `echo_relay`. One cell per session, in accept order, filled
    /// with the reason that session's relay WebSocket ended.
    async fn echo_tunnel() -> (NativeTunnel, Arc<Mutex<Vec<EndReason>>>) {
        let listener = bind_local_port(None).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cells: Arc<Mutex<Vec<EndReason>>> = Arc::default();
        let registry = cells.clone();
        let tunnel = spawn_accept_loop_with(listener, port, move |socket, shutdown| {
            let ended: EndReason = Arc::default();
            registry.lock().unwrap().push(ended.clone());
            serve_with_echo_relay(socket, ended, shutdown)
        });
        (tunnel, cells)
    }

    async fn echoes(app: &mut TcpStream, msg: &[u8]) -> bool {
        if app.write_all(msg).await.is_err() {
            return false;
        }
        let mut buf = vec![0u8; msg.len()];
        matches!(
            tokio::time::timeout(Duration::from_secs(2), app.read_exact(&mut buf)).await,
            Ok(Ok(_))
        ) && buf == msg
    }

    /// The reason that session's relay WebSocket ended, or `None` if it had
    /// not ended within `within`.
    async fn wait_for_end(cell: &EndReason, within: Duration) -> Option<&'static str> {
        let t0 = Instant::now();
        loop {
            if let Some(reason) = *cell.lock().unwrap() {
                return Some(reason);
            }
            if t0.elapsed() > within {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The defect: "disconnect" stopped accepting but left every live session
    /// forwarding, its relay WebSocket open, for as long as the client kept its
    /// socket — and LCC never closes Remmina or the VNC viewer, so that was
    /// indefinitely, with no tunnel entry left to show for it. The gcloud
    /// engine already cut them (SIGKILL to the process group).
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_cuts_the_sessions_that_are_live() {
        let (tunnel, relay_ended) = echo_tunnel().await;
        let mut app = TcpStream::connect(("127.0.0.1", tunnel.local_port)).await.unwrap();
        assert!(echoes(&mut app, b"hola").await, "the session never worked");

        tunnel.stop();

        let ended = relay_ended.lock().unwrap()[0].clone();
        assert_eq!(
            wait_for_end(&ended, Duration::from_secs(2)).await,
            Some("close 1000"),
            "the relay did not get gcloud's goodbye: a Close with status 1000. \
             Measured 2026-11-04, an empty Close left the VM-side connection \
             up for ten minutes, the same as no Close at all"
        );
        assert!(
            !echoes(&mut app, b"tras-stop").await,
            "the session kept forwarding after stop()"
        );
    }

    /// The grace for goodbyes must not hold the local port: a tunnel on a
    /// fixed port, reconnected right after a disconnect, binds it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_releases_the_local_port_before_the_grace_ends() {
        let listener = bind_local_port(None).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // A session that never answers the stop signal keeps the loop in its
        // grace for the whole GRACE_BEFORE_ABORT.
        let tunnel = spawn_accept_loop_with(listener, port, |socket, _shutdown| async move {
            let _held = socket;
            std::future::pending::<()>().await
        });
        let _client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        tunnel.stop();

        let t0 = Instant::now();
        let rebound = loop {
            match bind_local_port(Some(port)).await {
                Ok(listener) => break Some(listener),
                Err(_) if t0.elapsed() < Duration::from_millis(500) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(_) => break None,
            }
        };
        assert!(
            rebound.is_some(),
            "port {port} still bound 500 ms after stop(): the grace for goodbyes holds it"
        );
    }

    /// The other direction: while the tunnel runs, one client leaving must
    /// not take anyone else's session with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_client_leaving_does_not_end_the_other_sessions() {
        let (tunnel, relay_ended) = echo_tunnel().await;
        let mut first = TcpStream::connect(("127.0.0.1", tunnel.local_port)).await.unwrap();
        let mut second = TcpStream::connect(("127.0.0.1", tunnel.local_port)).await.unwrap();
        assert!(echoes(&mut first, b"uno").await);
        assert!(echoes(&mut second, b"dos").await);

        drop(first);
        let first_ended = relay_ended.lock().unwrap()[0].clone();
        assert!(
            wait_for_end(&first_ended, Duration::from_secs(2)).await.is_some(),
            "the first session never ended"
        );
        // Give the accept loop time to notice the finished session.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(echoes(&mut second, b"sigo").await, "the second session died with the first");
        assert!(tunnel.is_running());
        tunnel.stop();
    }
}
