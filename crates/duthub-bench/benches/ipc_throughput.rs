//! In-memory IPC transport throughput and round-trip ping latency benchmarks.

#![forbid(unsafe_code)]

use divan::Bencher;
use duthub_ipc::{FrameStream, IpcClient};
use duthub_proto::{ClientFrame, IPC_PROTO_VERSION, ServerFrame};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}

#[divan::bench(args = [16, 128])]
fn ipc_duplex_ping_roundtrip(bencher: Bencher<'_, '_>, pings_per_iter: usize) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio bench runtime");

    let (client, _server_task) = rt.block_on(async {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server = tokio::spawn(async move {
            let mut framed = FrameStream::new(server_io);
            let _ = framed.read_client_frame().await;
            let _ = framed
                .write_server_frame(&ServerFrame::Hello {
                    v: IPC_PROTO_VERSION,
                    daemon: "duthubd-bench/0.2.0".into(),
                    epoch: 1,
                    proto: IPC_PROTO_VERSION,
                    revision: 1,
                    features: vec![],
                    host: None,
                    pending_alerts: vec![],
                })
                .await;
            while let Ok(Some(frame)) = framed.read_client_frame().await {
                if let ClientFrame::Ping { id, .. } = frame
                    && framed
                        .write_server_frame(&ServerFrame::Pong {
                            v: IPC_PROTO_VERSION,
                            id,
                            epoch: 1,
                        })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
        let client = IpcClient::connect_stream(client_io, "bench", "tok", "en-US")
            .await
            .expect("ipc handshake");
        (client, server)
    });

    bencher.bench_local(|| {
        rt.block_on(async {
            let mut sum = 0u64;
            for _ in 0..pings_per_iter {
                sum = sum.wrapping_add(client.ping().await.expect("ping"));
            }
            divan::black_box(sum)
        })
    });
}
