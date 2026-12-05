#![cfg(all(
    feature = "signed-approval",
    feature = "local",
    any(target_os = "linux", target_os = "macos")
))]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use futures_executor::block_on;
use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};
use octoii_sandbox::approval::ApprovalGate;
use octoii_sandbox::remote::{
    AuthenticatedExecSession, MAX_REMOTE_FRAME_LEN, ManagedExecConfig, ManagedExecError,
    ManagedExecServer, ManagedExecutor, ManagedLaunch, ManagedOutput, ManagedState, OutputStream,
    OutputWatermarks, RemoteEffectKey, RemoteError, RemoteExecClient, RemoteExecConnection,
    RemoteExecTransport, RemoteOutputEvent, VolatileExecJournal, managed_action_digest,
};
use octoii_sandbox::{
    self as sandbox, CommandSpec, LocalExecutor, PathPolicy, PlatformSandbox, ProcessExit,
};

const KEY: RemoteEffectKey = RemoteEffectKey {
    scope_id: [41; 16],
    effect_id: [42; 16],
    idempotency_key: [43; 16],
    fencing_epoch: 7,
};
const NOW_MS: u64 = 20;
const CAPACITY: usize = 48;
const MAX_WAIT: Duration = Duration::from_secs(8);

type Server = ManagedExecServer<LocalExecutor, ApprovalGate, VolatileExecJournal>;

struct Loopback<'a> {
    server: &'a mut Server,
    connection: RemoteExecConnection,
    client_socket: TcpStream,
    server_socket: TcpStream,
}

impl<'a> Loopback<'a> {
    fn connect(server: &'a mut Server, epoch: u64) -> RemoteExecClient<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client_socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_socket, _) = listener.accept().unwrap();
        for stream in [&client_socket, &server_socket] {
            stream.set_read_timeout(Some(MAX_WAIT)).unwrap();
            stream.set_write_timeout(Some(MAX_WAIT)).unwrap();
            stream.set_nodelay(true).unwrap();
        }
        RemoteExecClient::new(Self {
            server,
            connection: RemoteExecConnection::new(AuthenticatedExecSession {
                scope_id: KEY.scope_id,
                fencing_epoch: epoch,
            }),
            client_socket,
            server_socket,
        })
    }

    fn deliver(&mut self, frame: Bytes) -> sandbox::Result<Bytes> {
        self.server_socket.write_all(&frame)?;
        read_frame(&mut self.client_socket)
    }
}

fn read_frame(socket: &mut TcpStream) -> sandbox::Result<Bytes> {
    let mut header = [0; 8];
    socket.read_exact(&mut header)?;
    assert_eq!(&header[..3], b"RE\x03");
    let body_len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let size = header.len() + body_len;
    assert!(size <= MAX_REMOTE_FRAME_LEN);
    let mut wire = vec![0; size];
    wire[..header.len()].copy_from_slice(&header);
    socket.read_exact(&mut wire[header.len()..])?;
    Ok(wire.into())
}

impl RemoteExecTransport for Loopback<'_> {
    async fn exchange(&mut self, request: Bytes) -> sandbox::Result<Bytes> {
        self.client_socket.write_all(&request)?;
        let request = read_frame(&mut self.server_socket)?;
        let reply = self
            .server
            .receive(&mut self.connection, request, NOW_MS)
            .await?;
        self.deliver(reply)
    }

    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<sandbox::Result<Bytes>> {
        self.connection
            .poll_output(cx)
            .map(|frame| self.deliver(frame.encode()?))
    }
}

struct WakeThread(thread::Thread);

impl Wake for WakeThread {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn next_output(client: &mut impl ManagedExecutor) -> ManagedOutput {
    let waker = Waker::from(Arc::new(WakeThread(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + MAX_WAIT;
    loop {
        if let Poll::Ready(event) = client.poll_output(&mut cx) {
            return event.unwrap();
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "output subscription never became ready"
        );
        thread::park_timeout(remaining);
    }
}

const STREAMS: [OutputStream; 2] = [OutputStream::Stdout, OutputStream::Stderr];
const SUBSCRIPTIONS: [u64; 2] = [100, 101];

fn collect_prefixes(
    client: &mut impl ManagedExecutor,
    seen: &mut [Vec<u8>; 2],
    credits: [usize; 2],
) {
    while seen
        .iter()
        .zip(credits)
        .any(|(data, credit)| data.len() < credit)
    {
        let ManagedOutput {
            subscription,
            event: RemoteOutputEvent::Chunk(chunk),
        } = next_output(client)
        else {
            panic!("expected live process output");
        };
        let stream = STREAMS
            .iter()
            .position(|&stream| stream == chunk.stream)
            .unwrap();
        assert_eq!(subscription, SUBSCRIPTIONS[stream]);
        assert_eq!(chunk.offset, seen[stream].len() as u64);
        assert_eq!(chunk.base_offset, 0);
        assert!(!chunk.data.is_empty() && !chunk.eof);
        seen[stream].extend_from_slice(&chunk.data);
        assert_eq!(chunk.next_offset, seen[stream].len() as u64);
        assert!(seen[stream].len() <= credits[stream]);
    }
    assert!(
        client
            .poll_output(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "the transport sent more bytes than the peer authorized"
    );
}

#[test]
fn signed_managed_output_survives_disconnect_and_fences_the_old_epoch() {
    block_on(async {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let launch = ManagedLaunch::pipes(CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                concat!(
                    "set -e; printf 'out-ready'; printf 'err-ready' >&2; ",
                    "while [ ! -f produce ]; do /bin/sleep 0.01; done; ",
                    "/usr/bin/head -c 131072 /dev/zero; printf 'out-final'; ",
                    "/usr/bin/head -c 98304 /dev/zero >&2; printf 'err-final' >&2; ",
                    "while [ ! -f finish ]; do /bin/sleep 0.01; done",
                )
                .into(),
            ],
            env: BTreeMap::new(),
            cwd: Some(cwd.clone()),
        });
        let human = SigningKey::from_bytes(&[45; 32]);
        let writer = DeviceId::from_ed25519_key(&human.verifying_key());
        let scope = ScopeId(KEY.scope_id);
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: scope,
            epoch: KEY.fencing_epoch,
            effect_id: KEY.effect_id,
            action_digest: managed_action_digest(&KEY, &launch).unwrap(),
            expires_at: NOW_MS + 1,
            writer,
            signature: [0; 64],
        };
        approval.sign(&human).unwrap();
        let executor = LocalExecutor::new(
            PathPolicy::new([cwd.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        let mut server = ManagedExecServer::new(
            ManagedExecConfig {
                scope_id: KEY.scope_id,
                fencing_epoch: KEY.fencing_epoch,
                max_records: NonZeroUsize::new(4).unwrap(),
                output_capacity: NonZeroUsize::new(CAPACITY).unwrap(),
            },
            executor,
            ApprovalGate::new(scope, writer),
            VolatileExecJournal,
        );

        let (process, cursors) = {
            let mut client = Loopback::connect(&mut server, KEY.fencing_epoch);
            let status = client
                .start(KEY, launch, Bytes::from(approval.encode().unwrap()))
                .await
                .unwrap();
            let ManagedState::Running(process) = status.state else {
                panic!("the signed process should start and wait for produce");
            };
            let initial = [2, 3];
            for ((stream, id), credit) in STREAMS.into_iter().zip(SUBSCRIPTIONS).zip(initial) {
                client
                    .subscribe_output(KEY, stream, 0, id, credit as u32)
                    .await
                    .unwrap();
            }
            let mut seen = [Vec::new(), Vec::new()];
            collect_prefixes(&mut client, &mut seen, initial);
            let granted = [5, 6];
            for (id, allowance) in SUBSCRIPTIONS.into_iter().zip(granted) {
                client.grant_output(id, allowance as u64).await.unwrap();
            }
            collect_prefixes(&mut client, &mut seen, granted);
            assert_eq!(&seen[0], b"out-r");
            assert_eq!(&seen[1], b"err-re");
            (process, granted.map(|count| count as u64))
        };

        // The host keeps capturing while the first connection is gone.
        std::fs::write(cwd.join("produce"), b"").unwrap();
        let mut client = Loopback::connect(&mut server, KEY.fencing_epoch);
        assert_eq!(
            client.attach(KEY).await.unwrap().state,
            ManagedState::Running(process)
        );
        const TOTALS: [u64; 2] = [9 + 131_072 + 9, 9 + 98_304 + 9];
        const OUTPUT: OutputWatermarks = OutputWatermarks {
            stdout_bytes: TOTALS[0],
            stderr_bytes: TOTALS[1],
            terminal_bytes: 0,
        };
        let tails = [b"out-final", b"err-final"]
            .map(|suffix| [&[0; CAPACITY - 9][..], &suffix[..]].concat());
        let deadline = Instant::now() + MAX_WAIT;
        loop {
            let status = client.poll(KEY).await.unwrap();
            assert_eq!(status.state, ManagedState::Running(process));
            if status.output == OUTPUT {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "host did not capture the disconnected output"
            );
            thread::sleep(Duration::from_millis(2));
        }
        for index in 0..STREAMS.len() {
            let first = client
                .read_output(KEY, STREAMS[index], cursors[index], 7)
                .await
                .unwrap();
            let base = TOTALS[index] - CAPACITY as u64;
            assert!(base > cursors[index]);
            assert_eq!(
                (first.offset, first.base_offset, first.next_offset),
                (base, base, base + 7)
            );
            assert_eq!(first.data.as_ref(), &tails[index][..7]);
            let rest = client
                .read_output(KEY, STREAMS[index], first.next_offset, CAPACITY as u32)
                .await
                .unwrap();
            assert_eq!(rest.data.as_ref(), &tails[index][7..]);
            assert_eq!(
                (rest.next_offset, rest.total_bytes),
                (TOTALS[index], TOTALS[index])
            );
            assert!(!rest.eof);
        }

        std::fs::write(cwd.join("finish"), b"").unwrap();
        let deadline = Instant::now() + MAX_WAIT;
        let exited = loop {
            let status = client.poll(KEY).await.unwrap();
            if matches!(status.state, ManagedState::Exited { .. }) {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "the released process did not exit"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(
            exited.state,
            ManagedState::Exited {
                process,
                exit: ProcessExit {
                    code: Some(0),
                    signal: None
                },
            }
        );
        assert_eq!(exited.output, OUTPUT);
        for (stream, tail) in STREAMS.into_iter().zip(tails) {
            let last = client
                .read_output(KEY, stream, 0, CAPACITY as u32)
                .await
                .unwrap();
            assert_eq!(last.data.as_ref(), tail);
            assert!(last.eof);
        }
        assert_eq!(client.reap(KEY, process).await.unwrap(), exited);
        let discarded = client
            .read_output(KEY, OutputStream::Stdout, 0, 64)
            .await
            .unwrap();
        assert_eq!(
            (discarded.base_offset, discarded.next_offset),
            (TOTALS[0], TOTALS[0])
        );
        assert!(discarded.data.is_empty() && discarded.eof);

        let transport = client.into_transport();
        let current_epoch = KEY.fencing_epoch + 1;
        transport.server.advance_epoch(current_epoch).unwrap();
        let mut stale_client = RemoteExecClient::new(transport);
        assert!(matches!(
            stale_client.attach(KEY).await,
            Err(ManagedExecError::Remote(RemoteError::Fenced { current_epoch: observed }))
                if observed == current_epoch
        ));
    });
}
