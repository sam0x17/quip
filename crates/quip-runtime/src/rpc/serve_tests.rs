//! The command loop against a fake daemon, with small stdin and stdout
//! budgets and a host that stops reading.

use super::*;
use crate::rpc::{
    input::MIN_RECORD_COST,
    test_daemon::{Fixture, fixture},
};
use tokio::io::{AsyncWriteExt, DuplexStream};

const LIMIT: Duration = Duration::from_secs(5);

/// What the loop shares, writing to `stdout` within a 1 KiB response
/// budget.
async fn shared(fixture: &Fixture, stdout: DuplexStream) -> Arc<Shared> {
    let (control, pid) = pool::handshake(&fixture.paths, LIMIT).await.unwrap();
    let tuning = RpcTuning {
        drain: Duration::from_millis(200),
        ..RpcTuning::default()
    };
    let binding = Binding::saved(SessionId::new(), pid, 0);
    let pool = Pool::new(fixture.paths.clone(), tuning, binding, control);
    let limits = OutputLimits {
        response_bytes: 1024,
        ..OutputLimits::default()
    };
    let (output, _writer) = Output::start(stdout, b"{\"type\":\"rpc_ready\"}".to_vec(), limits);
    Arc::new(Shared {
        pool,
        requests: Arc::default(),
        output,
        large: Arc::new(Semaphore::new(RPC_LARGE_RESULT_PERMITS)),
        hydrator: Hydrator::default(),
        capabilities: Mutex::new(Vec::new()),
        tuning,
    })
}

fn spawn_serve<R: AsyncBufRead + Unpin + Send + 'static>(
    shared: Arc<Shared>,
    input: Input<R>,
    mut signals: mpsc::Receiver<RpcSignal>,
) -> tokio::task::JoinHandle<(RpcExit, bool)> {
    tokio::spawn(async move { serve(&shared, input, &mut signals).await })
}

#[tokio::test]
async fn control_commands_hold_their_stdin_budget_until_their_responses_are_queued() {
    let fixture = fixture();
    // The host never reads stdout.
    let (rpc_stdout, _stdout) = tokio::io::duplex(64);
    let shared = shared(&fixture, rpc_stdout).await;
    let (mut stdin, rpc_stdin) = tokio::io::duplex(4096);
    let input = Input::with_limits(
        BufReader::with_capacity(4096, rpc_stdin),
        64 * 1024,
        4 * MIN_RECORD_COST,
    );
    let (_signals, receiver) = mpsc::channel(1);
    let serving = spawn_serve(shared, input, receiver);
    let line = b"{\"type\":\"cancel\",\"targetId\":\"x\"}\n";
    let mut sent = 0;
    while sent < 5000 {
        match tokio::time::timeout(Duration::from_millis(500), stdin.write_all(line)).await {
            Ok(written) => {
                written.unwrap();
                sent += 1;
            }
            Err(_) => break,
        }
    }
    // About 10 responses fit the budget and four commands wait for room,
    // holding the rest of stdin's budget; the pipes hold a few hundred more.
    assert!(
        sent < 1000,
        "{sent} cancel lines read from a host that reads nothing"
    );
    serving.abort();
}
