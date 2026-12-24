use super::*;
use crate::model::Remote;

/// A server that accepts the connection but never speaks SSH.
#[tokio::test(start_paused = true)]
async fn handshake_gives_up_on_a_silent_server() {
    let (stream, _server) = tokio::io::duplex(1024);
    let profile = SshProfile::quick("t".into(), Remote::new("example.com".into(), 22, "alice".into()));
    let (mut io, _input, _output, _events) = TermIo::detached((80, 24));
    let result = handshake(&profile, 0, HopOptions::jump_host(), stream, &mut io).await;
    let error = Error::from(result.err().unwrap());
    assert_eq!(error.code(), "ssh.handshakeTimeout");
}

/// A server that sends its version line, then nothing. russh has started its connection
/// task by then; giving up on the handshake (the tab closing, here) must end it too, or the
/// connection stays open.
#[tokio::test]
async fn giving_up_on_a_handshake_closes_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (stream, mut server) = tokio::io::duplex(1 << 16);
    server.write_all(b"SSH-2.0-silent\r\n").await.unwrap();
    let profile = SshProfile::quick("t".into(), Remote::new("example.com".into(), 22, "alice".into()));
    let (mut io, _input, _output, _events) = TermIo::detached((80, 24));
    let mut buf = vec![0; 4096];
    tokio::select! {
        _ = handshake(&profile, 0, HopOptions::jump_host(), stream, &mut io) => panic!("the handshake ended"),
        // The client's version line and key exchange offer.
        read = server.read(&mut buf) => assert!(read.unwrap() > 0),
    }
    let closed = tokio::time::timeout(Duration::from_secs(5), async { while server.read(&mut buf).await.is_ok_and(|n| n > 0) {} }).await;
    assert!(closed.is_ok(), "the connection is still open");
}

/// A connection whose transport stalls, as one to a peer gone silently does once the send
/// buffer is full, ends after a while: russh's connection task waits on a write by then, and
/// sends no more keepalives.
#[tokio::test]
async fn a_stalled_connection_ends() {
    let (connection, stall) = testing::connect_stalling(testing::Anyone, Duration::from_millis(100)).await;
    let mut reason = connection.disconnect_reason();
    stall.now();
    let ended = tokio::time::timeout(Duration::from_secs(5), reason.wait_for(Option::is_some)).await;
    assert!(ended.is_ok(), "the connection is still open");
}

/// A connection not yet signed in, as one waiting for the user to answer a prompt, stays open
/// however long it waits, though it sends keepalives.
#[tokio::test]
async fn a_connection_waiting_to_sign_in_stays_open() {
    let config = testing::server_config();
    let (client_side, server_side) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        if let Ok(session) = russh::server::run_stream(Arc::new(config), server_side, testing::Anyone).await {
            let _ = session.await;
        }
    });
    let keepalive = Some(Duration::from_millis(100));
    let (client_side, _guard) = abortable::abortable(client_side, stall_limit(keepalive));
    let (queries, _) = mpsc::channel(1);
    let handler =
        ClientHandler::new(0, "localhost".into(), 22, false, queries, RemoteRoutes::default(), watch::channel(None).0).with_any_host_key();
    let handle = client::connect_stream(Arc::new(client_config(keepalive)), client_side, handler).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!handle.is_closed());
}

/// A server whose shell prints without end if `flood` (and nothing otherwise), and that
/// reports what it is sent: window changes and typed data.
struct Server {
    flood: bool,
    channel: Option<Channel<russh::server::Msg>>,
    sizes: mpsc::UnboundedSender<(u32, u32)>,
    typed: mpsc::UnboundedSender<Vec<u8>>,
}

impl russh::server::Handler for Server {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.channel = Some(channel);
        reply.accept().await;
        Ok(())
    }

    async fn shell_request(&mut self, _channel: russh::ChannelId, _session: &mut russh::server::Session) -> Result<(), Self::Error> {
        // Not kept otherwise: what is typed comes to `data`, and a channel kept unread would
        // give no window back.
        if let Some(channel) = self.channel.take().filter(|_| self.flood) {
            testing::flood(channel);
        }
        Ok(())
    }

    async fn data(&mut self, channel: russh::ChannelId, data: &[u8], session: &mut russh::server::Session) -> Result<(), Self::Error> {
        // The shell is killed, or exits.
        match data {
            b"kill" => {
                session.exit_signal_request(channel, russh::Sig::KILL, false, "", "")?;
                session.close(channel)?;
            }
            b"exit" => {
                session.exit_status_request(channel, 3)?;
                session.close(channel)?;
            }
            // Many small packets of output at once, then the end.
            b"burst" => {
                for i in 0..BURST {
                    session.data(channel, format!("{i}\n").into_bytes())?;
                }
                session.exit_status_request(channel, 0)?;
                session.close(channel)?;
            }
            _ => {}
        }
        let _ = self.typed.send(data.to_vec());
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        _channel: russh::ChannelId,
        cols: u32,
        rows: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.sizes.send((cols, rows));
        Ok(())
    }
}

/// Packets of output the test server sends for `burst`.
const BURST: usize = 2000;

/// A shell on a [`Server`], bridged to a terminal that acknowledges nothing by itself.
struct Shell {
    input: mpsc::UnboundedSender<SessionInput>,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    flow: Arc<crate::session::Flow>,
    sizes: mpsc::UnboundedReceiver<(u32, u32)>,
    typed: mpsc::UnboundedReceiver<Vec<u8>>,
    bridge: tokio::task::JoinHandle<Outcome>,
}

impl Shell {
    async fn start(flood: bool) -> Self {
        let (sizes_tx, sizes) = mpsc::unbounded_channel();
        let (typed_tx, typed) = mpsc::unbounded_channel();
        let server = Server { flood, channel: None, sizes: sizes_tx, typed: typed_tx };
        Self::on(testing::connect(server, "").await, sizes, typed).await
    }

    /// A shell on `connection`, whose server reports to `sizes` and `typed`.
    async fn on(connection: Arc<Connection>, sizes: mpsc::UnboundedReceiver<(u32, u32)>, typed: mpsc::UnboundedReceiver<Vec<u8>>) -> Self {
        let channel = connection.handle().channel_open_session().await.unwrap();
        channel.request_shell(false).await.unwrap();
        let (mut io, input, output, _events) = TermIo::detached((80, 24));
        let flow = io.sink().flow();
        let bridge = tokio::spawn(async move { bridge(channel, &mut io, connection.disconnect_reason(), connection.liveness()).await });
        Self { input, output, flow, sizes, typed, bridge }
    }

    /// Waits until the terminal is so far behind that its output is paused, and then until the
    /// server has filled the channel's window.
    async fn paused(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.flow.is_paused() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("output never paused");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    /// Acknowledges the output shown so far; returns how much there was.
    fn catch_up(&self) -> usize {
        let shown = self.output.try_iter().map(|bytes| bytes.len()).sum();
        self.flow.ack(shown);
        shown
    }

    /// Keeps up with the output until the server has got `typed` and the latest size is
    /// `size`, and output has been shown if `output`; fails after a while.
    async fn expect(&mut self, typed: &[u8], size: (u32, u32), output: bool) {
        let (mut got, mut latest, mut shown) = (Vec::new(), None, 0);
        tokio::time::timeout(Duration::from_secs(10), async {
            while got != typed || latest != Some(size) || (output && shown == 0) {
                shown += self.catch_up();
                while let Ok(bytes) = self.typed.try_recv() {
                    got.extend(bytes);
                }
                while let Ok(size) = self.sizes.try_recv() {
                    latest = Some(size);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let same = got.iter().zip(typed).take_while(|(a, b)| a == b).count();
            panic!(
                "the connection is stuck: got {} of {} bytes (same up to {same}), size {latest:?}, {shown} bytes shown",
                got.len(),
                typed.len()
            )
        });
    }
}

/// Resizing the window while output is paused: output goes on once the terminal catches up, and
/// the server gets the latest size.
#[tokio::test]
async fn window_changes_while_output_is_paused() {
    let mut shell = Shell::start(true).await;
    shell.paused().await;
    // More window changes than russh queues for the connection task, and a keystroke.
    for cols in 100..150 {
        shell.input.send(SessionInput::Resize { cols, rows: 30 }).unwrap();
    }
    shell.input.send(SessionInput::Data(b"q".to_vec())).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    shell.expect(b"q", (149, 30), true).await;
    shell.bridge.abort();
}

/// Typing while output is paused gets no echo, but the hold-up is on this side: the connection
/// is not taken for a dead one.
#[tokio::test]
async fn typing_while_output_is_paused_keeps_the_connection() {
    let mut shell = Shell::start(true).await;
    shell.paused().await;
    shell.input.send(SessionInput::Data(b"q".to_vec())).unwrap();
    shell.input.send(SessionInput::Resize { cols: 100, rows: 30 }).unwrap();
    // Longer than a check after typing takes, in tests.
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(!shell.bridge.is_finished(), "the connection ended");
    shell.expect(b"q", (100, 30), true).await;
    shell.bridge.abort();
}

/// While the main thread waits for files dragged out of the window, it shows no output and
/// acknowledges none: output is read on rather than paused, which would stop the connection
/// the download runs on until its requests time out.
#[tokio::test]
async fn output_is_read_on_while_the_main_thread_waits_for_a_download() {
    let shell = Shell::start(true).await;
    shell.paused().await;
    let _ = shell.output.try_iter().count();

    let reading = KeepReading::hold();
    let read: usize = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let read = shell.output.try_iter().map(|bytes| bytes.len()).sum();
            if read > 0 {
                break read;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("output stayed paused");
    drop(reading);
    assert!(read > 0 && shell.flow.is_paused());
    shell.bridge.abort();
}

/// A terminal behind on its output holds up only itself: files are copied and connections
/// forwarded meanwhile, more than a channel's window each way. Before russh 0.67, a channel not
/// read stopped the whole connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_terminal_holds_up_only_itself() {
    use crate::session::Viewers;
    use crate::sftp::channels::Channels;
    use crate::sftp::testing::{Counts, SftpServer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let root = std::env::temp_dir().join(format!("zshell-paused-terminal-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let connection = testing::connect(SftpServer::new(&root, &Counts::default()), "").await;
    let shell = Shell::on(connection.clone(), mpsc::unbounded_channel().1, mpsc::unbounded_channel().1).await;
    shell.paused().await;

    let sent: Vec<u8> = (0..5u32 << 20).map(|i| (i % 251) as u8).collect();
    let copied = tokio::time::timeout(Duration::from_secs(20), async {
        let sftp = Channels::new(connection.info(), Viewers::default()).browse(&connection).await.unwrap();
        sftp.write("/file", &sent).await.unwrap();
        sftp.read("/file").await.unwrap()
    })
    .await;
    let forwarded = tokio::time::timeout(Duration::from_secs(20), async {
        let channel = connection.handle().channel_open_direct_tcpip("target", 80, "127.0.0.1", 50000).await.unwrap();
        let mut stream = channel.into_stream();
        let mut echo = vec![0; sent.len()];
        // In turns: russh reads nothing while it writes, and both ends are russh ones.
        for (sent, echo) in sent.chunks(16 << 10).zip(echo.chunks_mut(16 << 10)) {
            stream.write_all(sent).await.unwrap();
            stream.read_exact(echo).await.unwrap();
        }
        echo
    })
    .await;
    std::fs::remove_dir_all(&root).unwrap();
    assert!(copied.expect("SFTP is held up") == sent);
    assert!(forwarded.expect("the forward is held up") == sent);
    assert!(shell.flow.is_paused());
    shell.bridge.abort();
}

/// A server that adjusts a channel's window once at most, then never again (russh adjusts it as
/// the channel is read, with the target the handler returns after the first time):
/// as one whose own connection to a forwarding target is stuck. It reads every `direct-tcpip`
/// channel and sends back what comes through the later ones; the first, it closes once
/// nothing has come for a while if `close_first`.
struct Stingy {
    opened: usize,
    close_first: bool,
}

impl russh::server::Handler for Stingy {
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
        self.opened += 1;
        if self.opened > 1 {
            tokio::spawn(async move {
                let (mut reader, mut writer) = tokio::io::split(channel.into_stream());
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
            return Ok(());
        }
        let close = self.close_first;
        tokio::spawn(async move {
            loop {
                match tokio::time::timeout(Duration::from_millis(500), channel.wait()).await {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) if close => {
                        let _ = channel.close().await;
                        break;
                    }
                    Err(_) => {}
                }
            }
            // Kept open, unread, if closed above; else until the client lets go.
            let _ = channel.wait().await;
        });
        Ok(())
    }

    fn adjust_window(&mut self, _channel: russh::ChannelId, _current: u32) -> u32 {
        // With a target of 1, no window left is ever below half of it.
        1
    }
}

/// A channel the server gives no more window to (or then closes) holds up only itself: the
/// connection still opens channels and sends on them. Before russh 0.65 the window was
/// miscounted after an adjust, and the data russh kept back for the peer's window stopped the
/// whole connection (Eugeny/russh#789).
async fn one_channel_out_of_window(close_first: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let connection = testing::connect(Stingy { opened: 0, close_first }, "").await;
    let channel = connection.handle().channel_open_direct_tcpip("target", 80, "127.0.0.1", 50000).await.unwrap();
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writer = tokio::spawn({
        let written = written.clone();
        async move {
            let mut stream = channel.into_stream();
            let chunk = vec![b'x'; 32 * 1024];
            while stream.write_all(&chunk).await.is_ok() {
                written.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
            }
        }
    });
    // Until the writer is out of window.
    let mut last = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = written.load(std::sync::atomic::Ordering::Relaxed);
        if now == last && now > 0 {
            break;
        }
        assert!(now < 64 << 20, "the server keeps adjusting the window");
        last = now;
    }
    if close_first {
        tokio::time::sleep(Duration::from_millis(800)).await;
    }

    let other = tokio::time::timeout(Duration::from_secs(5), async {
        let channel = connection.handle().channel_open_direct_tcpip("target", 81, "127.0.0.1", 50001).await.unwrap();
        let mut stream = channel.into_stream();
        stream.write_all(b"ping").await.unwrap();
        let mut echo = [0; 4];
        stream.read_exact(&mut echo).await.unwrap();
        echo
    })
    .await;
    assert_eq!(other.expect("the connection sends nothing more"), *b"ping");
    writer.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_out_of_window_holds_up_only_itself() {
    one_channel_out_of_window(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_closed_while_out_of_window_holds_up_only_itself() {
    one_channel_out_of_window(true).await;
}

/// A channel whose opening nobody waits for any more (the session's task aborted as its tab
/// closed) is closed once the server opens it, rather than kept open on the server, counting
/// against its `MaxSessions`.
#[tokio::test]
async fn a_channel_opened_after_its_caller_gave_up_is_closed() {
    let (server, closed) = testing::Unanswering::new(Some(Duration::from_millis(300)));
    let connection = testing::connect(server, "").await;
    let handle = connection.handle().clone();
    let given_up = tokio::time::timeout(Duration::from_millis(50), open_closing(async move { handle.channel_open_session().await })).await;
    assert!(given_up.is_err(), "opened at once");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while closed.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the channel stays open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A shell the server reports as killed by a signal is told apart from one that exited.
#[tokio::test]
async fn a_shell_ended_by_a_signal_is_reported_as_such() {
    let shell = Shell::start(false).await;
    shell.input.send(SessionInput::Data(b"kill".to_vec())).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), shell.bridge).await.unwrap().unwrap();
    assert!(matches!(&outcome, Outcome::Signaled(signal) if signal == "SIGKILL"));

    let shell = Shell::start(false).await;
    shell.input.send(SessionInput::Data(b"exit".to_vec())).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), shell.bridge).await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Exited(Some(3))));
}

/// Window adjustments between the data of channels nobody reads, as a server sends them that
/// answers all along what is sent to it, hold up nothing else (see `client_config`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_adjustments_on_unread_channels_hold_up_nothing_else() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // One adjustment for every few bytes it reads.
    let mut config = testing::server_config();
    config.window_size = 1024;
    let queries = mpsc::channel(1).0;
    let handler = ClientHandler::new(0, "localhost".into(), 22, false, queries, RemoteRoutes::default(), watch::channel(None).0);
    let handle = signed_in(config, testing::Echoing, handler.with_any_host_key()).await;
    let open = |port| handle.channel_open_direct_tcpip("target", port, "127.0.0.1", 50000);
    // Several: only data coming after an adjustment that took the last place has to wait.
    let unread = futures_util::future::join_all((1..=4).map(open)).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    let others = async {
        // Too little for an adjustment, so that they come last on some of the channels.
        for channel in unread.iter().step_by(2) {
            channel.data_bytes(vec![b'x'; 40]).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        for _ in 0..150 {
            for channel in &unread {
                channel.data_bytes(vec![b'x'; 200]).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut stream = open(80).await.unwrap().into_stream();
        stream.write_all(b"ping").await.unwrap();
        let mut echo = [0; 4];
        stream.read_exact(&mut echo).await.unwrap();
        echo
    };
    let echo = tokio::time::timeout(Duration::from_secs(20), others).await;
    assert_eq!(echo.expect("the connection waits for the unread channels"), *b"ping");
}

/// Output that waited while the terminal was behind comes in pieces: russh hands over all of it
/// at once.
#[tokio::test]
async fn output_that_waited_comes_in_pieces() {
    let shell = Shell::start(true).await;
    for _ in 0..3 {
        shell.paused().await;
        let pieces: Vec<usize> = shell.output.try_iter().map(|bytes| bytes.len()).collect();
        assert!(pieces.iter().all(|len| *len <= PIECE), "{pieces:?}");
        shell.flow.ack(pieces.iter().sum());
    }
    shell.bridge.abort();
}

/// Output in many small packets reaches the terminal whole and in order, and before the
/// shell's end. (How many messages it takes depends on how fast it is read.)
#[tokio::test]
async fn output_waiting_is_passed_on_together() {
    let shell = Shell::start(false).await;
    shell.input.send(SessionInput::Data(b"burst".to_vec())).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), shell.bridge).await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Exited(Some(0))));
    let messages: Vec<Vec<u8>> = shell.output.try_iter().collect();
    let expected: String = (0..BURST).map(|i| format!("{i}\n")).collect();
    assert_eq!(String::from_utf8(messages.concat()).unwrap(), expected);
}

/// Typing and pastes reach the shell whole and in order, with window changes in between.
#[tokio::test]
async fn typing_reaches_the_shell_in_order() {
    let mut shell = Shell::start(false).await;
    let mut typed = Vec::new();
    for i in 0..200u16 {
        let line = format!("line {i}\r").into_bytes();
        typed.extend(&line);
        shell.input.send(SessionInput::Data(line)).unwrap();
        if i % 7 == 0 {
            shell.input.send(SessionInput::Resize { cols: 80 + i, rows: 24 }).unwrap();
        }
    }
    let paste = vec![b'p'; 1 << 20];
    typed.extend(&paste);
    shell.input.send(SessionInput::Data(paste)).unwrap();
    shell.input.send(SessionInput::Resize { cols: 120, rows: 40 }).unwrap();
    shell.expect(&typed, (120, 40), false).await;
    shell.bridge.abort();
}

/// Signs in with `handler` to `server`, run with `config` in this process.
async fn signed_in<S, C>(config: russh::server::Config, server: S, handler: C) -> client::Handle<C>
where
    S: russh::server::Handler + Send + 'static,
    C: client::Handler<Error = russh::Error> + 'static,
{
    let (client_side, server_side) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        if let Ok(session) = russh::server::run_stream(Arc::new(config), server_side, server).await {
            let _ = session.await;
        }
    });
    let mut handle = client::connect_stream(Arc::new(client_config(None)), client_side, handler).await.unwrap();
    assert!(handle.authenticate_none("alice").await.unwrap().success());
    handle
}

/// ZShell's handler, counting the key exchanges after the first, in which the server seems to
/// have presented `before` until then, if given (russh's server can't change its key).
struct Rekeyed {
    handler: ClientHandler,
    before: Option<russh::keys::PublicKeyOrCertificate>,
    exchanges: Arc<std::sync::atomic::AtomicUsize>,
}

impl client::Handler for Rekeyed {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_key: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        self.handler.check_server_key(server_key).await
    }

    async fn check_server_key_rekey(&mut self, server_key: client::RekeyServerKey<'_>) -> Result<bool, Self::Error> {
        self.exchanges.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut server_key = server_key;
        if let Some(before) = &self.before {
            server_key.previous = before;
        }
        self.handler.check_server_key_rekey(server_key).await
    }

    async fn disconnected(&mut self, reason: client::DisconnectReason<Self::Error>) -> Result<(), Self::Error> {
        self.handler.disconnected(reason).await
    }
}

/// Exchanges keys anew on a connection to a server that presented `before` until then, if given.
/// Returns whether the connection still answers, and why it ended.
async fn exchange_keys_anew(before: Option<russh::keys::PublicKeyOrCertificate>) -> (bool, Option<EndReason>) {
    let (disconnect, mut ended) = watch::channel(None);
    let handler = ClientHandler::new(0, "localhost".into(), 22, false, mpsc::channel(1).0, RemoteRoutes::default(), disconnect);
    let exchanges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = Rekeyed { handler: handler.with_any_host_key(), before, exchanges: exchanges.clone() };
    let handle = signed_in(testing::server_config(), testing::Anyone, handler).await;
    handle.rekey_soon().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while exchanges.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no keys exchanged");
    let answers = tokio::time::timeout(Duration::from_secs(5), handle.send_ping()).await.is_ok_and(|sent| sent.is_ok());
    if !answers {
        let _ = tokio::time::timeout(Duration::from_secs(5), ended.wait_for(Option::is_some)).await;
    }
    let reason = ended.borrow().clone();
    (answers, reason)
}

/// Keys exchanged anew, as every GiB or hour, leave the connection alone while the server
/// presents the same host key, and end it when it presents another.
#[tokio::test]
async fn a_host_key_changed_during_the_session_ends_it() {
    let (answers, reason) = exchange_keys_anew(None).await;
    assert!(answers, "{reason:?}");

    let other = russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[7; 32]));
    let (answers, reason) = exchange_keys_anew(Some(other.public_key().clone().into())).await;
    assert!(!answers);
    let detail = reason.expect("no reason given").detail;
    assert!(detail.contains("host key changed during the session"), "{detail}");
}

/// Since russh 0.66 the optional algorithms are behind features (see `Cargo.toml`), and one
/// left out drops out of the offer without any build error: servers that allow only AES, the
/// NIST curves or finite-field Diffie-Hellman could no longer be reached.
#[test]
fn preferred_algorithms() {
    fn missing<T: AsRef<str>>(offered: &[T], wanted: &[&str]) -> Vec<String> {
        let offered: Vec<&str> = offered.iter().map(AsRef::as_ref).collect();
        wanted.iter().filter(|name| !offered.contains(name)).map(|name| name.to_string()).collect()
    }
    let preferred = preferred();
    let kex = [
        "mlkem768x25519-sha256",
        "curve25519-sha256",
        "curve25519-sha256@libssh.org",
        "diffie-hellman-group-exchange-sha256",
        "diffie-hellman-group16-sha512",
        "diffie-hellman-group18-sha512",
        "diffie-hellman-group14-sha256",
        "kex-strict-c-v00@openssh.com",
    ];
    assert_eq!(missing(&preferred.kex, &kex), Vec::<String>::new());
    // Only the finite-field groups OpenSSH's client offers, in its order.
    let groups: Vec<&str> = preferred.kex.iter().map(AsRef::as_ref).filter(|name| name.starts_with("diffie-hellman-")).collect();
    assert_eq!(groups, kex[3..7]);
    let ciphers = ["chacha20-poly1305@openssh.com", "aes256-gcm@openssh.com", "aes256-ctr", "aes192-ctr", "aes128-ctr"];
    assert_eq!(missing(&preferred.cipher, &ciphers), Vec::<String>::new());
    let macs = ["hmac-sha2-512-etm@openssh.com", "hmac-sha2-256-etm@openssh.com", "hmac-sha2-512", "hmac-sha2-256"];
    assert_eq!(missing(&preferred.mac, &macs), Vec::<String>::new());
    let compression = ["none", "zlib@openssh.com"];
    assert_eq!(missing(&preferred.compression, &compression), Vec::<String>::new());
    let keys: Vec<String> = preferred.key.iter().map(ToString::to_string).collect();
    let keys_wanted = ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521", "rsa-sha2-512", "rsa-sha2-256"];
    assert_eq!(missing(&keys, &keys_wanted), Vec::<String>::new());
}
