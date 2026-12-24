use russh::Channel;

use super::testing::{free_port, local_rule, until, Tab};
use super::*;
use crate::ssh::testing::{connect, Anyone};

/// The forwards of a new connection, and a tab of its session watching them.
async fn forwards() -> (Forwards, Tab) {
    let connection = connect(Anyone, "web").await;
    let forwards = Forwards::new(&connection, Arc::new(Hub::default()));
    let tab = Tab::new();
    forwards.attach(1, tab.io.sink());
    (forwards, tab)
}

/// Whether the task of rule `rule_id` has ended.
fn ended(forwards: &Forwards, rule_id: &str) -> bool {
    forwards.0.running.lock().unwrap().get(rule_id).is_some_and(|r| r.task.inner().is_finished())
}

#[tokio::test]
async fn starts_and_stops_a_rule() {
    let (forwards, tab) = forwards().await;
    forwards.start(local_rule("r1", 0), false);
    assert_eq!(tab.next_kind("r1").await, "starting");
    let active = tab.next_state("r1").await;
    assert_eq!(active["type"], "active");
    assert!(active["bound"].as_str().unwrap().starts_with("127.0.0.1:"));
    assert!(forwards.has("r1") && forwards.is_running("r1"));
    assert_eq!(forwards.running().len(), 1);

    forwards.stop("r1");
    assert_eq!(tab.next_kind("r1").await, "stopped");
    assert!(!forwards.has("r1") && !forwards.is_running("r1"));
    assert!(forwards.running().is_empty());
}

/// What a rule carries is counted, with the channels it is on, until the rule stops.
#[tokio::test]
async fn reports_what_a_rule_carries() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let connection = connect(crate::ssh::testing::Echoing, "web").await;
    let forwards = Forwards::new(&connection, Arc::new(Hub::default()));
    let port = free_port();
    forwards.start(local_rule("r1", port), false);
    until("the rule listens", || {
        forwards.0.hub.0.lock().unwrap().states.get("r1").is_some_and(|s| matches!(s, ForwardState::Active { .. }))
    })
    .await;
    let traffic = || forwards.0.hub.0.lock().unwrap().traffic.get("r1").cloned();
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    client.write_all(b"hello").await.unwrap();
    let mut echoed = [0; 5];
    client.read_exact(&mut echoed).await.unwrap();
    until("both ways are counted", || traffic().is_some_and(|t| (t.counts.sent, t.counts.received) == (5, 5))).await;
    let carried = traffic().unwrap();
    assert_eq!((carried.connection, carried.channel_count, carried.channels.len()), (connection.info(), 1, 1));

    drop(client);
    until("the channel is let go", || traffic().is_some_and(|t| t.channel_count == 0 && t.channels.is_empty())).await;
    forwards.stop("r1");
    assert!(traffic().is_none());
}

/// A rule started again on the same port: the new run binds it once the old one has let
/// it go, and the old one's reports no longer count.
#[tokio::test]
async fn restarting_a_rule_reuses_its_port() {
    let (forwards, tab) = forwards().await;
    let rule = local_rule("r1", free_port());
    forwards.start(rule.clone(), false);
    assert_eq!(tab.next_kind("r1").await, "starting");
    let first = tab.next_state("r1").await;
    assert_eq!(first["type"], "active");

    forwards.start(rule, false);
    assert_eq!(tab.next_kind("r1").await, "starting");
    let second = tab.next_state("r1").await;
    assert_eq!(second["type"], "active", "{second}");
    assert_eq!(second["bound"], first["bound"]);
    assert_eq!(forwards.running().len(), 1);

    // The replaced run's generation reports nothing; the current one's does.
    let ctx = |generation| Ctx { shared: forwards.0.clone(), rule_id: "r1".into(), generation, traffic: Arc::new(RuleTraffic::new()) };
    let current = forwards.0.next_generation.load(Ordering::Relaxed) - 1;
    assert!(tab.quiet());
    ctx(current - 1).report(ForwardState::Stopped);
    assert!(tab.quiet());
    ctx(current).report(ForwardState::Stopped);
    assert_eq!(tab.next_kind("r1").await, "stopped");
}

/// Each start takes a new generation, and a stopped rule's run reports nothing more.
#[tokio::test]
async fn a_stopped_run_no_longer_reports() {
    let (forwards, tab) = forwards().await;
    forwards.start(local_rule("r1", 0), false);
    forwards.start(local_rule("r2", 0), false);
    assert_eq!(forwards.0.next_generation.load(Ordering::Relaxed), 2);
    assert_eq!(tab.next_kind("r1").await, "starting");
    assert_eq!(tab.next_kind("r1").await, "active");

    forwards.stop("r1");
    assert_eq!(tab.next_kind("r1").await, "stopped");
    Ctx { shared: forwards.0.clone(), rule_id: "r1".into(), generation: 0, traffic: Arc::new(RuleTraffic::new()) }
        .report(ForwardState::Starting);
    until("the stopped run's end", || ended(&forwards, "r1")).await;
    // Its run has ended: nothing more can come.
    assert_eq!(tab.reported("r1"), Vec::<String>::new());
    assert!(forwards.running().iter().all(|rule| rule.id == "r2"));
}

/// Once the connection closes, its rules stop and none starts again.
#[tokio::test]
async fn nothing_starts_after_stop_all() {
    let (forwards, tab) = forwards().await;
    forwards.start(local_rule("r1", 0), false);
    assert_eq!(tab.next_kind("r1").await, "starting");
    assert_eq!(tab.next_kind("r1").await, "active");

    let (rules, tasks) = forwards.stop_all();
    assert_eq!(rules.iter().map(|rule| rule.id.as_str()).collect::<Vec<_>>(), ["r1"]);
    assert_eq!(tab.next_kind("r1").await, "stopped");
    for task in tasks {
        task.await.unwrap();
    }

    forwards.start(local_rule("r1", 0), false);
    assert_eq!(tab.next_kind("r1").await, "stopped");
    assert!(tab.quiet());
    assert!(!forwards.has("r1") && forwards.running().is_empty());
    assert!(forwards.0.running.lock().unwrap().is_empty());
}

/// A rule that failed to start is still had (until stopped), but no longer runs.
#[tokio::test]
async fn a_failed_rule_is_not_running() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let (forwards, tab) = forwards().await;
    forwards.start(local_rule("r1", port), false);
    assert_eq!(tab.next_kind("r1").await, "starting");
    let failed = tab.next_state("r1").await;
    assert_eq!(failed["type"], "failed", "{failed}");
    until("the failed run's end", || ended(&forwards, "r1")).await;
    assert!(forwards.has("r1"));
    assert!(!forwards.is_running("r1"));
    assert!(forwards.running().is_empty());
}

/// A server that listens at once when asked to (`tcpip-forward`), and sends a connection
/// through the listener right after its reply, as a client already retrying the port would:
/// what arrives at the other end goes to the test.
struct ListensAtOnce(tokio::sync::mpsc::UnboundedSender<Result<(), russh::Error>>);

impl russh::server::Handler for ListensAtOnce {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn tcpip_forward(&mut self, address: &str, port: &mut u32, session: &mut russh::server::Session) -> Result<bool, Self::Error> {
        let (handle, address, port, results) = (session.handle(), address.to_owned(), *port, self.0.clone());
        tokio::spawn(async move {
            let opened = handle.channel_open_forwarded_tcpip(address, port, "127.0.0.1", 50000).await;
            let sent = match opened {
                Ok(channel) => channel.data(&b"hello"[..]).await,
                Err(e) => Err(e),
            };
            let _ = results.send(sent);
        });
        Ok(true)
    }
}

/// A connection the server sends right after it starts listening for a remote rule (`-R`)
/// reaches the rule's target, rather than being refused for want of a route.
#[tokio::test]
async fn a_remote_rule_takes_connections_from_the_start() {
    use tokio::io::AsyncReadExt;

    let (results, mut result) = tokio::sync::mpsc::unbounded_channel();
    let connection = connect(ListensAtOnce(results), "web").await;
    let forwards = Forwards::new(&connection, Arc::new(Hub::default()));
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rule =
        ForwardRule { kind: ForwardKind::Remote, bind_port: 2022, target_port: target.local_addr().unwrap().port(), ..local_rule("r1", 0) };
    forwards.start(rule, false);
    let arrived = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut received = [0; 5];
        stream.read_exact(&mut received).await.unwrap();
        received
    });
    let opened = tokio::time::timeout(Duration::from_secs(5), result.recv()).await.unwrap().unwrap();
    assert!(opened.is_ok(), "{opened:?}");
    assert_eq!(&arrived.await.expect("nothing arrived"), b"hello");
}

/// A server whose connection to the target stops reading: it gives a `direct-tcpip` channel
/// no more window than the first, then closes the channel once nothing has come for a while,
/// as sshd does when its write to the target fails.
struct StopsReadingThenCloses;

impl russh::server::Handler for StopsReadingThenCloses {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        mut channel: Channel<russh::server::Msg>,
        _host: &str,
        _port: u32,
        _originator: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        tokio::spawn(async move {
            while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(300), channel.wait()).await {}
            let _ = channel.close().await;
            // Kept, unread.
            let _ = channel.wait().await;
        });
        Ok(())
    }

    fn adjust_window(&mut self, _channel: russh::ChannelId, _current: u32) -> u32 {
        // With a target of 1, no window left is ever below half of it.
        1
    }
}

/// A connection whose channel the server closes while what the client sends waits for
/// window ends, rather than waiting for window that never comes until the SSH connection
/// ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_ends_when_the_server_closes_its_channel_out_of_window() {
    use tokio::io::AsyncWriteExt;

    let connection = connect(StopsReadingThenCloses, "").await;
    let opener =
        Opener { handle: connection.handle().clone(), liveness: connection.liveness().clone(), traffic: Arc::new(RuleTraffic::new()) };
    let channel = opener.open("db".into(), 5432, SocketAddr::from(([127, 0, 0, 1], 50000))).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (ours, _) = listener.accept().await.unwrap();
    let bridged = tokio::spawn(bridge(ours, channel, opener.liveness.clone(), opener.traffic.clone()));
    // An upload the server stops taking.
    tokio::spawn(async move {
        let chunk = vec![b'x'; 64 << 10];
        while client.write_all(&chunk).await.is_ok() {}
    });
    assert!(tokio::time::timeout(Duration::from_secs(10), bridged).await.is_ok(), "the connection is still carried");
}

/// A client that sends all it has and shuts its side (a request, then waiting for the
/// answer) gets all of the answer, and the connection then ends.
#[tokio::test]
async fn a_client_done_sending_still_gets_the_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let connection = connect(crate::ssh::testing::Echoing, "").await;
    let opener =
        Opener { handle: connection.handle().clone(), liveness: connection.liveness().clone(), traffic: Arc::new(RuleTraffic::new()) };
    let channel = opener.open("db".into(), 5432, SocketAddr::from(([127, 0, 0, 1], 50000))).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (ours, _) = listener.accept().await.unwrap();
    let bridged = tokio::spawn(bridge(ours, channel, opener.liveness.clone(), opener.traffic.clone()));
    let (mut from_bridge, mut to_bridge) = client.into_split();
    // Read as it comes: the server echoes, and waits for its echo to be read.
    let answer = tokio::spawn(async move {
        let mut answer = Vec::new();
        from_bridge.read_to_end(&mut answer).await.map(|_| answer)
    });
    // Not much more: russh reads nothing while it writes, and with both ends a russh one, each
    // would wait for the other to read once the stream between them is full.
    let request = vec![b'x'; 64 << 10];
    to_bridge.write_all(&request).await.unwrap();
    to_bridge.shutdown().await.unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(10), answer).await.expect("the answer never ends").unwrap().unwrap();
    assert_eq!(answer.len(), request.len());
    assert!(tokio::time::timeout(Duration::from_secs(5), bridged).await.is_ok(), "the connection is still carried");
}

/// A server that answers no request for a `direct-tcpip` channel by itself, as one waiting
/// to connect to a target that drops packets: each request's channel and reply go to the
/// test.
struct Unanswering(tokio::sync::mpsc::UnboundedSender<(Channel<russh::server::Msg>, russh::server::ChannelOpenHandle)>);

impl russh::server::Handler for Unanswering {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<russh::server::Msg>,
        _host: &str,
        _port: u32,
        _originator: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.0.send((channel, reply));
        Ok(())
    }
}

/// A channel the server doesn't open in time is given up on, and closed if the server
/// opens it after all.
#[tokio::test(start_paused = true)]
async fn gives_up_on_a_channel_the_server_does_not_open_in_time() {
    let (requests, mut requested) = tokio::sync::mpsc::unbounded_channel();
    let connection = connect(Unanswering(requests), "").await;
    let opener =
        Opener { handle: connection.handle().clone(), liveness: connection.liveness().clone(), traffic: Arc::new(RuleTraffic::new()) };
    let opened = opener.open("db".into(), 5432, SocketAddr::from(([127, 0, 0, 1], 50000))).await;
    let Err(error) = opened else { panic!("the channel opened") };
    assert_eq!(error.downcast_ref::<Error>().map(Error::code), Some("forward.channelTimeout"), "{error:#}");

    let (mut channel, reply) = requested.recv().await.unwrap();
    reply.accept().await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match channel.wait().await {
                Some(russh::ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
    });
    assert!(closed.await.is_ok(), "the channel is still open");
}

/// A connection whose rule stops while its channel is being opened: the channel is closed
/// once the server opens it, rather than kept open with the server's connection to the target.
#[tokio::test]
async fn a_channel_opened_after_its_rule_stopped_is_closed() {
    let (requests, mut requested) = tokio::sync::mpsc::unbounded_channel();
    let connection = connect(Unanswering(requests), "").await;
    let opener =
        Opener { handle: connection.handle().clone(), liveness: connection.liveness().clone(), traffic: Arc::new(RuleTraffic::new()) };
    // As the rule's task is aborted.
    let opening = tokio::spawn(async move { opener.open("db".into(), 5432, SocketAddr::from(([127, 0, 0, 1], 50000))).await.map(drop) });
    let (mut channel, reply) = requested.recv().await.unwrap();
    opening.abort();
    let _ = opening.await;
    reply.accept().await;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match channel.wait().await {
                Some(russh::ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
    });
    assert!(closed.await.is_ok(), "the channel is still open");
}

/// A client sending through a carried connection once the SSH connection has gone dead
/// ends it soon, rather than when keepalives give up (an hour away here).
#[tokio::test]
async fn sending_on_a_dead_connection_ends_it() {
    use tokio::io::AsyncWriteExt;

    let (connection, stall) =
        crate::ssh::testing::connect_stalling(crate::ssh::testing::Accepting::default(), Duration::from_secs(3600)).await;
    let opener =
        Opener { handle: connection.handle().clone(), liveness: connection.liveness().clone(), traffic: Arc::new(RuleTraffic::new()) };
    let channel = opener.open("db".into(), 5432, SocketAddr::from(([127, 0, 0, 1], 50000))).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (ours, _) = listener.accept().await.unwrap();
    tokio::spawn(bridge(ours, channel, opener.liveness.clone(), opener.traffic.clone()));
    // Longer than the check of opening the channel takes, in tests.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut reason = connection.disconnect_reason();
    stall.now();
    client.write_all(b"SELECT 1;").await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), reason.wait_for(Option::is_some)).await;
    assert!(ended.is_ok(), "the connection is still open");
}

/// The first change is reported at once; those right after it together, once the
/// interval has passed.
#[tokio::test(start_paused = true)]
async fn reports_changes_at_most_once_an_interval() {
    let mut throttle = Throttle::default();
    let start = Instant::now();
    assert!(throttle.changed(start));
    assert_eq!(throttle.due(), None);
    assert!(!throttle.changed(start + Duration::from_millis(10)));
    assert!(!throttle.changed(start + Duration::from_millis(50)));
    assert_eq!(throttle.due(), Some(start + REPORT_INTERVAL));
    throttle.reported(start + REPORT_INTERVAL);
    assert_eq!(throttle.due(), None);
    // After a quiet interval, at once again.
    assert!(throttle.changed(start + REPORT_INTERVAL * 3));
}
