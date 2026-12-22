//! Pure CPU + heap allocation microbenchmarks for `duthub` hot paths.
//!
//! Uses `codspeed-divan-compat` with `divan::AllocProfiler::system()` so local
//! runs report both wall-clock timing and allocation counts/bytes while CI runs
//! under `CodSpeed` instrumentation with zero code changes.

#![forbid(unsafe_code)]

use divan::Bencher;
use duthub_bench::{
    sample_ansi_boot_log, sample_duts_file, sample_garbled_rx, sample_highlight_corpus,
};
use duthub_core::DutsFile;
use duthub_core::ipc::{ChunkStyle, EventEnvelope, UiEvent};
use duthub_core::node::{DutNode, NodeRecipe, plan_recipe, validate_node_resources};
use duthub_device::garbled::GarbleMeter;
use duthub_device::highlight::{
    RowMatches, SearchHit, row_segments_with_selection, search_row, terminal_search,
};
use duthub_device::term::{TermGrid, TerminalEmulator, render_screen_text};
use duthub_proto::{
    ClientFrame, IPC_PROTO_VERSION, Method, ServerEvent, ServerFrame, decode_client_frame,
    decode_server_frame, encode_client_frame, encode_server_frame,
};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}

#[divan::bench(args = [4096, 32768])]
fn term_feed_and_snapshot(bencher: Bencher<'_, '_>, payload_bytes: usize) {
    let payload = sample_ansi_boot_log(payload_bytes);
    bencher
        .counter(divan::counter::BytesCount::new(payload.len()))
        .bench_local(|| {
            let mut term = TerminalEmulator::with_scrollback(2_000);
            term.feed(divan::black_box(&payload));
            let snap = term.snapshot_scrollback(400);
            divan::black_box(render_screen_text(&snap))
        });
}

#[divan::bench]
fn term_resize_reflow(bencher: Bencher<'_, '_>) {
    let payload = sample_ansi_boot_log(16_384);
    let mut term = TerminalEmulator::with_grid(TermGrid::new(100, 30), 2_000);
    term.feed(&payload);
    bencher.bench_local(|| {
        term.resize(TermGrid::new(60, 30));
        term.resize(TermGrid::new(120, 30));
        term.resize(TermGrid::new(100, 30));
        divan::black_box(term.columns())
    });
}

#[divan::bench]
fn term_contents_formatted(bencher: Bencher<'_, '_>) {
    let payload = sample_ansi_boot_log(8_192);
    let mut term = TerminalEmulator::with_grid(TermGrid::new(100, 30), 2_000);
    term.feed(&payload);
    bencher.bench_local(|| {
        let vt = term.contents_formatted();
        let plain = term.contents_plain();
        divan::black_box((vt.len(), plain.len()))
    });
}

#[divan::bench(args = ["clean", "garbled"])]
fn garble_meter_observe(bencher: Bencher<'_, '_>, mode: &str) {
    let payload = if mode == "garbled" {
        sample_garbled_rx(4096)
    } else {
        sample_ansi_boot_log(4096)
    };
    bencher
        .counter(divan::counter::BytesCount::new(payload.len()))
        .bench_local(|| {
            let mut meter = GarbleMeter::default();
            meter.set_enabled(true);
            for chunk in payload.chunks(256) {
                meter.observe(divan::black_box(chunk));
            }
            divan::black_box(meter.stats())
        });
}

#[divan::bench]
fn proto_ndjson_codec(bencher: Bencher<'_, '_>) {
    let req = ClientFrame::Request {
        v: IPC_PROTO_VERSION,
        id: 42,
        method: Method::SessionWrite,
        params: serde_json::json!({
            "dutId": "board-01",
            "text": "dmesg | grep -i rockchip"
        }),
    };
    let evt = ServerFrame::Event {
        v: IPC_PROTO_VERSION,
        seq: 1024,
        event: ServerEvent::Serial(EventEnvelope {
            seq: 1024,
            ts_unix_ms: 1_796_000_000_000,
            session_id: Some("sess-board-01".into()),
            dut_id: Some("board-01".into()),
            event: UiEvent::SerialChunk {
                text: "[    1.234567] rk3576: boot complete\r\n".into(),
                style: ChunkStyle::Normal,
            },
        }),
    };

    bencher.bench_local(|| {
        let wire_req = encode_client_frame(divan::black_box(&req)).expect("encode req");
        let dec_req = decode_client_frame(divan::black_box(&wire_req)).expect("decode req");
        let wire_evt = encode_server_frame(divan::black_box(&evt)).expect("encode evt");
        let dec_evt = decode_server_frame(divan::black_box(&wire_evt)).expect("decode evt");
        divan::black_box((dec_req, dec_evt))
    });
}

#[divan::bench]
fn highlight_rules_and_search(bencher: Bencher<'_, '_>) {
    let (lines, rules) = sample_highlight_corpus();
    let query = terminal_search("ERROR|WARN", true).expect("valid search regex");
    bencher.bench_local(|| {
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut segment_count = 0usize;
        for (row, line) in lines.iter().enumerate() {
            hits.clear();
            search_row(&query, line, row, &mut hits).expect("search row");
            let segments = row_segments_with_selection(
                divan::black_box(line),
                &rules,
                None,
                None,
                RowMatches {
                    hits: &hits,
                    current: None,
                },
            );
            segment_count += segments.len();
        }
        divan::black_box(segment_count)
    });
}

#[divan::bench(args = [4, 16])]
fn config_roundtrip_and_node_validate(bencher: Bencher<'_, '_>, dut_count: usize) {
    let file = sample_duts_file(dut_count);
    bencher.bench_local(|| {
        let json = serde_json::to_string(divan::black_box(&file)).expect("serialize duts");
        let parsed: DutsFile = serde_json::from_str(divan::black_box(&json)).expect("parse duts");
        let conflicts = validate_node_resources(&parsed);
        let node = DutNode::new(&parsed, &parsed.duts[0]);
        let plan = plan_recipe(&node, NodeRecipe::RebootIntoDownload).expect("plan download");
        divan::black_box((conflicts.len(), plan.len()))
    });
}
