//! Shared accept-loop plumbing for terminal dial-in TCP server adapters.
//!
//! GB/T 32960 and JT/T 808 both listen for connections that vehicles open
//! themselves, so both face the same three hazards: an accept loop that dies
//! without telling the channel supervisor, a peer that opens connections or
//! holds them silent without bound, and a rebind that collides with the
//! channel's own still-listening socket. The plumbing lives here so the two
//! servers cannot drift apart on any of them.

use std::future::Future;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use aether_core::PointType;
use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::protocols::core::data::{DataBatch, DataPoint, Value};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{
    ConnectionState, DataEvent, DataEventReceiver, DataEventSender, Diagnostics, data_event_channel,
};

/// Concurrent terminal connections one server channel will hold open.
const MAX_CONNECTIONS: usize = 64;

/// How long a terminal that has proven its identity may stay silent.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a terminal that has not yet proven its identity may stay silent.
const UNIDENTIFIED_TIMEOUT: Duration = Duration::from_secs(15);

/// Read bounds applied to a single terminal connection.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReadDeadlines {
    unidentified: Duration,
    idle: Duration,
}

impl ReadDeadlines {
    /// Bounds used by a running channel.
    pub(super) const DEFAULT: Self = Self {
        unidentified: UNIDENTIFIED_TIMEOUT,
        idle: IDLE_TIMEOUT,
    };

    #[cfg(test)]
    pub(super) const fn new(unidentified: Duration, idle: Duration) -> Self {
        Self { unidentified, idle }
    }

    /// An unproven peer gets the shorter bound: its connection is the only one
    /// an attacker can open without holding a provisioned credential.
    const fn for_connection(self, identified: bool) -> Duration {
        if identified {
            self.idle
        } else {
            self.unidentified
        }
    }
}

/// Each connection keeps the cancellation token of the listener that accepted it.
#[derive(Clone)]
pub(super) struct ServerContext {
    state: Arc<AtomicU8>,
    event_tx: DataEventSender,
    pub(super) diagnostics: Arc<AtomicDiagnostics>,
    max_connections: usize,
    pub(super) cancellation: CancellationToken,
    deadlines: ReadDeadlines,
}

impl ServerContext {
    pub(super) fn new(max_connections: usize) -> (Self, DataEventReceiver) {
        let (event_tx, event_rx) = data_event_channel();
        (
            Self {
                state: Arc::new(AtomicU8::new(ConnectionState::Disconnected.into())),
                event_tx,
                diagnostics: Arc::new(AtomicDiagnostics::new()),
                max_connections,
                cancellation: CancellationToken::new(),
                deadlines: ReadDeadlines::DEFAULT,
            },
            event_rx,
        )
    }

    fn set_state(&self, state: ConnectionState) {
        self.state.store(state.into(), Ordering::SeqCst);
        let _ = self.event_tx.try_send(DataEvent::ConnectionChanged(state));
    }

    fn report_error(&self, error: String) {
        self.diagnostics.record_error(error.clone());
        let _ = self.event_tx.try_send(DataEvent::Error(error));
    }

    pub(super) fn publish(&self, batch: DataBatch) {
        if !batch.is_empty() {
            self.diagnostics.add_read(batch.len() as u64);
            let _ = self.event_tx.try_send(DataEvent::DataUpdate(batch));
        }
    }

    pub(super) async fn reply(&self, stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
        stream.write_all(bytes).await?;
        self.diagnostics.inc_write();
        Ok(())
    }

    pub(super) async fn read(
        &self,
        stream: &mut TcpStream,
        buffer: &mut BytesMut,
        identified: bool,
        timeout_error: &str,
    ) -> Result<bool> {
        match read_bounded(
            stream,
            buffer,
            self.deadlines,
            identified,
            &self.cancellation,
        )
        .await?
        {
            ReadOutcome::Bytes => Ok(true),
            ReadOutcome::TimedOut if !identified => {
                Err(GatewayError::Protocol(timeout_error.to_owned()))
            },
            ReadOutcome::TimedOut | ReadOutcome::Closed => Ok(false),
        }
    }
}

/// The channel owns the listener and receiver. Connection tasks only get the context.
pub(super) struct TerminalServer {
    context: ServerContext,
    listener: Option<TcpListener>,
    event_rx: Option<DataEventReceiver>,
    task: Option<JoinHandle<()>>,
}

impl TerminalServer {
    pub(super) fn new() -> Self {
        let (context, events) = ServerContext::new(MAX_CONNECTIONS);
        Self {
            context,
            listener: None,
            event_rx: Some(events),
            task: None,
        }
    }

    pub(super) fn take_event_receiver(&mut self) -> Option<DataEventReceiver> {
        self.event_rx.take()
    }

    pub(super) async fn connect(&mut self, bind: &str) -> Result<()> {
        self.context.set_state(ConnectionState::Connecting);
        // A supervisor can reconnect without disconnecting first. Release both
        // the running accept loop and any not-yet-started listener before bind.
        self.release_listener().await;
        let listener = TcpListener::bind(bind).await.map_err(|error| {
            self.context.set_state(ConnectionState::Error);
            GatewayError::Connection(error.to_string())
        })?;
        self.listener = Some(listener);
        self.context.cancellation = CancellationToken::new();
        self.context.set_state(ConnectionState::Connected);
        Ok(())
    }

    async fn release_listener(&mut self) {
        self.stop_events().await;
        self.listener = None;
    }

    pub(super) async fn disconnect(&mut self) {
        self.release_listener().await;
        self.context.set_state(ConnectionState::Disconnected);
    }

    pub(super) fn start_events<F, Fut>(&mut self, handle: F) -> Result<()>
    where
        F: Fn(TcpStream, Arc<ServerContext>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        if self.task.as_ref().is_some_and(|task| !task.is_finished()) {
            return Ok(());
        }
        let listener = self.listener.take().ok_or(GatewayError::NotConnected)?;
        self.task = Some(tokio::spawn(run_accept_loop(
            listener,
            self.context.clone(),
            handle,
        )));
        Ok(())
    }

    pub(super) async fn stop_events(&mut self) {
        self.context.cancellation.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    pub(super) fn connection_state(&self) -> ConnectionState {
        ConnectionState::from(self.context.state.load(Ordering::SeqCst))
    }

    pub(super) fn diagnostics(&self, protocol: &str, extra: serde_json::Value) -> Diagnostics {
        let snapshot = self.context.diagnostics.snapshot();
        Diagnostics {
            protocol: protocol.to_owned(),
            connection_state: self.connection_state(),
            read_count: snapshot.read_count,
            write_count: snapshot.write_count,
            error_count: snapshot.error_count,
            last_error: snapshot.last_error,
            extra,
        }
    }
}

pub(super) fn project_points<A>(
    protocol: &str,
    points: &[PointConfig<A>],
    diagnostics: &AtomicDiagnostics,
    lookup: impl Fn(&A) -> Option<f64>,
) -> DataBatch {
    let mut batch = DataBatch::with_capacity(points.len());
    for point in points {
        let Some(raw) = lookup(&point.address) else {
            continue;
        };
        let value = if point.point_type == PointType::Signal {
            Value::Bool(point.transform.apply_bool(raw != 0.0))
        } else {
            let transformed = point.transform.apply(raw);
            if !transformed.is_finite() {
                diagnostics.record_error(format!(
                    "{protocol} point {} transformed to a non-finite value",
                    point.id
                ));
                continue;
            }
            Value::Float(transformed)
        };
        batch.add(DataPoint::new(point.id, point.point_type, value));
    }
    batch
}

/// Accepts terminal connections until cancelled or until accept fails fatally.
///
/// `handle` owns everything one connection needs; the loop only bounds how
/// many of them may run at once.
async fn run_accept_loop<F, Fut>(listener: TcpListener, context: ServerContext, handle: F)
where
    F: Fn(TcpStream, Arc<ServerContext>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let context = Arc::new(context);
    let slots = Arc::new(Semaphore::new(context.max_connections));
    loop {
        tokio::select! {
            _ = context.cancellation.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => {
                    // Refusing at the door is what keeps one hostile peer from
                    // spending the whole process's descriptors and task budget.
                    let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                        context
                            .diagnostics
                            .record_error("terminal refused: connection limit reached");
                        continue;
                    };
                    let connection = handle(stream, Arc::clone(&context));
                    let context = Arc::clone(&context);
                    tokio::spawn(async move {
                        if let Err(error) = connection.await {
                            context.report_error(error.to_string());
                        }
                        drop(slot);
                    });
                },
                Err(error) if !accept_error_is_fatal(error.kind()) => {
                    // A peer that resets between SYN and accept must not take
                    // the listener down for every other terminal in the fleet.
                    context.diagnostics.record_error(error.to_string());
                },
                Err(error) => {
                    report_server_failure(&context, &error.to_string());
                    return;
                },
            },
        }
    }
}

/// Classifies an `accept` failure as fatal to the listener or local to a peer.
const fn accept_error_is_fatal(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
    )
}

/// Publishes the accept loop's death so the channel supervisor can rebuild it.
fn report_server_failure(context: &ServerContext, error: &str) {
    context.report_error(error.to_owned());
    // A dead listener must become visible to the reconnect supervisor.
    context.set_state(ConnectionState::Error);
}

/// Why a bounded read stopped.
#[derive(Debug, PartialEq, Eq)]
enum ReadOutcome {
    /// The peer delivered bytes into the buffer.
    Bytes,
    /// The peer closed, or the channel is shutting down.
    Closed,
    /// The peer held the connection open past its deadline.
    TimedOut,
}

/// Reads into `buffer` under the deadline this connection has earned.
async fn read_bounded(
    stream: &mut TcpStream,
    buffer: &mut BytesMut,
    deadlines: ReadDeadlines,
    identified: bool,
    cancellation: &CancellationToken,
) -> Result<ReadOutcome> {
    tokio::select! {
        _ = cancellation.cancelled() => Ok(ReadOutcome::Closed),
        read = tokio::time::timeout(
            deadlines.for_connection(identified),
            stream.read_buf(buffer),
        ) => match read {
            Ok(Ok(0)) => Ok(ReadOutcome::Closed),
            Ok(Ok(_)) => Ok(ReadOutcome::Bytes),
            Ok(Err(error)) => Err(GatewayError::Io(error)),
            Err(_) => Ok(ReadOutcome::TimedOut),
        },
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::protocols::runtime::ChannelRuntime;
    use anyhow::Context;
    use tokio::time::timeout;

    pub(crate) async fn free_port() -> anyhow::Result<String> {
        let probe = TcpListener::bind("127.0.0.1:0").await?;
        Ok(probe.local_addr()?.to_string())
    }

    pub(crate) async fn reconnect(
        channel: &mut impl ChannelRuntime,
    ) -> anyhow::Result<DataEventReceiver> {
        let events = channel.take_event_receiver().context("event receiver")?;
        channel.connect().await?;
        channel.start_events().await?;
        // The supervisor may reconnect directly, while the old listener is still active.
        channel.connect().await.context("reclaim listener")?;
        channel.start_events().await?;
        Ok(events)
    }

    pub(crate) async fn next_data_update(
        receiver: &mut DataEventReceiver,
    ) -> anyhow::Result<DataBatch> {
        loop {
            let event = timeout(Duration::from_secs(5), receiver.recv())
                .await?
                .context("event")?;
            if let DataEvent::DataUpdate(batch) = event {
                return Ok(batch);
            }
        }
    }

    pub(crate) async fn check_bind_failure<C: ChannelRuntime>(
        make_channel: fn(&str) -> Result<C>,
    ) -> anyhow::Result<()> {
        let occupied = TcpListener::bind("127.0.0.1:0").await?;
        let mut channel = make_channel(&occupied.local_addr()?.to_string())?;
        assert!(channel.connect().await.is_err());
        assert!(
            !channel.connection_state().is_connected(),
            "a channel left on Connecting is never rebuilt"
        );
        assert_eq!(channel.connection_state(), ConnectionState::Error);
        Ok(())
    }

    pub(crate) fn short_deadline(server: &mut TerminalServer) {
        server.context.deadlines =
            ReadDeadlines::new(Duration::from_millis(50), Duration::from_secs(600));
    }

    pub(crate) async fn check_silent_peer(
        mut channel: impl ChannelRuntime,
        bind: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        channel.connect().await?;
        channel.start_events().await?;
        let mut peer = TcpStream::connect(bind).await?;
        let mut scratch = [0_u8; 1];
        let read = timeout(Duration::from_secs(5), peer.read(&mut scratch)).await??;
        assert_eq!(read, 0, "silent peer must see EOF");
        assert!(
            channel
                .diagnostics()
                .await?
                .last_error
                .is_some_and(|error| error.contains(reason)),
            "an unearned connection slot must be visible to an operator"
        );
        channel.disconnect().await?;
        Ok(())
    }

    pub(crate) async fn check_lifecycle(
        mut channel: impl ChannelRuntime,
        protocol: &str,
        count_key: &str,
    ) -> anyhow::Result<()> {
        let mut events = channel
            .take_event_receiver()
            .ok_or(GatewayError::NotConnected)?;
        assert!(channel.take_event_receiver().is_none());
        assert!(channel.is_event_driven());
        assert!(matches!(
            channel.start_events().await,
            Err(GatewayError::NotConnected)
        ));
        for _ in 0..2 {
            channel.connect().await?;
            channel.start_events().await?;
            channel.start_events().await?;
            let diagnostics = channel.diagnostics().await?;
            assert_eq!(diagnostics.protocol, protocol);
            assert_eq!(diagnostics.connection_state, ConnectionState::Connected);
            assert_eq!(
                diagnostics.extra,
                serde_json::json!({
                    "channel_id":1,"bind":"127.0.0.1:0","point_count":1,(count_key):1,
                })
            );
            assert_eq!(
                (
                    diagnostics.read_count,
                    diagnostics.write_count,
                    diagnostics.error_count
                ),
                (0, 0, 0)
            );
            channel.stop_events().await?;
            channel.stop_events().await?;
            channel.disconnect().await?;
            for expected in [
                ConnectionState::Connecting,
                ConnectionState::Connected,
                ConnectionState::Disconnected,
            ] {
                assert!(
                    matches!(events.try_recv(), Ok(DataEvent::ConnectionChanged(state)) if state == expected)
                );
            }
        }
        Ok(())
    }

    fn server_context(max_connections: usize) -> (ServerContext, DataEventReceiver) {
        let (context, events) = ServerContext::new(max_connections);
        context
            .state
            .store(ConnectionState::Connected.into(), Ordering::SeqCst);
        (context, events)
    }

    #[test]
    fn a_peer_that_dies_before_accept_does_not_kill_the_listener() {
        // ECONNABORTED is produced by a remote peer resetting between SYN and
        // accept, so treating it as fatal would hand any host on the network a
        // one-packet shutdown of the whole channel.
        assert!(!accept_error_is_fatal(ErrorKind::ConnectionAborted));
        assert!(!accept_error_is_fatal(ErrorKind::ConnectionReset));
        assert!(!accept_error_is_fatal(ErrorKind::ConnectionRefused));
        assert!(!accept_error_is_fatal(ErrorKind::Interrupted));
        assert!(accept_error_is_fatal(ErrorKind::Other));
        assert!(accept_error_is_fatal(ErrorKind::InvalidInput));
    }

    #[tokio::test]
    async fn a_fatal_accept_failure_leaves_a_state_the_supervisor_will_reconnect() {
        let (context, mut event_rx) = server_context(MAX_CONNECTIONS);
        let state = Arc::clone(&context.state);

        report_server_failure(&context, "listener is gone");

        assert_eq!(
            ConnectionState::from(state.load(Ordering::SeqCst)),
            ConnectionState::Error,
            "a state that stays Connected is never rebuilt"
        );
        assert!(!ConnectionState::from(state.load(Ordering::SeqCst)).is_connected());
        assert_eq!(context.diagnostics.error_count(), 1);
        assert!(matches!(event_rx.recv().await, Some(DataEvent::Error(_))));
        assert!(matches!(
            event_rx.recv().await,
            Some(DataEvent::ConnectionChanged(ConnectionState::Error))
        ));
    }

    #[tokio::test]
    async fn the_accept_loop_refuses_peers_past_the_connection_limit() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (context, _event_rx) = server_context(2);
        let diagnostics = Arc::clone(&context.diagnostics);
        let cancellation = context.cancellation.clone();
        let server = tokio::spawn(run_accept_loop(
            listener,
            context,
            move |mut stream, _| async move {
                // Hold the slot for as long as the peer holds the connection.
                let mut scratch = [0_u8; 1];
                while stream.read(&mut scratch).await.unwrap_or(0) > 0 {}
                Ok(())
            },
        ));

        let mut held = Vec::new();
        for _ in 0..2 {
            let mut client = TcpStream::connect(address).await?;
            client.write_all(b"x").await?;
            held.push(client);
        }
        // Both slots are taken only once both handlers have been spawned; the
        // refusal counter is the observable proof the third never got one.
        let mut refused = TcpStream::connect(address).await?;
        let mut scratch = [0_u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(5), refused.read(&mut scratch)).await?;
        assert_eq!(read?, 0, "refused peer must see EOF");
        assert!(
            diagnostics
                .last_error()
                .is_some_and(|error| error.contains("connection limit")),
            "the refusal must be visible to an operator"
        );

        cancellation.cancel();
        server.await?;
        drop(held);
        Ok(())
    }

    async fn read_session(
        deadlines: ReadDeadlines,
        identified: bool,
    ) -> anyhow::Result<(TcpStream, JoinHandle<Result<ReadOutcome>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut buffer = BytesMut::new();
            read_bounded(
                &mut stream,
                &mut buffer,
                deadlines,
                identified,
                &CancellationToken::new(),
            )
            .await
        });
        Ok((TcpStream::connect(address).await?, server))
    }

    #[tokio::test]
    async fn a_silent_peer_is_dropped_at_its_deadline() -> anyhow::Result<()> {
        let deadlines = ReadDeadlines::new(Duration::from_millis(50), Duration::from_secs(600));
        let (_client, server) = read_session(deadlines, false).await?;
        let read = timeout(Duration::from_secs(5), server).await??;
        let outcome = read?;
        assert_eq!(outcome, ReadOutcome::TimedOut);
        Ok(())
    }

    #[tokio::test]
    async fn an_identified_peer_keeps_the_longer_deadline() -> anyhow::Result<()> {
        let deadlines = ReadDeadlines::new(Duration::from_millis(50), Duration::from_secs(600));
        assert_eq!(
            deadlines.for_connection(false),
            Duration::from_millis(50),
            "an unproven peer must not hold a slot on the identified bound"
        );
        assert_eq!(deadlines.for_connection(true), Duration::from_secs(600));
        let (mut client, server) = read_session(deadlines, true).await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        client.write_all(b"late").await?;
        let read = timeout(Duration::from_secs(5), server).await??;
        let outcome = read?;
        assert_eq!(outcome, ReadOutcome::Bytes);
        Ok(())
    }

    #[tokio::test]
    async fn a_closed_peer_reports_a_clean_close() -> anyhow::Result<()> {
        let (client, server) = read_session(ReadDeadlines::DEFAULT, true).await?;
        drop(client);
        assert_eq!(server.await??, ReadOutcome::Closed);
        Ok(())
    }
}
