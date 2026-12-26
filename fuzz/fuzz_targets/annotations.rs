//! The technician's drawings, drawn on the controlled computer. Input: `Annotation`
//! messages, each prefixed by its length (one byte).
#![no_main]

use std::time::{Duration, Instant};

use libfuzzer_sys::fuzz_target;
use nuvira_annotate::Board;
use nuvira_proto::v1::Annotation;
use prost::Message;

fuzz_target!(|data: &[u8]| {
    let mut board = Board::new();
    let mut now = Instant::now();
    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let n = usize::from(len).min(tail.len());
        let (message, after) = tail.split_at(n);
        if let Ok(a) = Annotation::decode(message) {
            board.apply(&a, now);
        }
        now += Duration::from_millis(u64::from(len) * 4);
        rest = after;
    }
    let _ = board.next_change(now);
    for (w, h) in [(160, 90), (1, 1), (0, 0)] {
        board.render(w, h, now);
    }
    board.prune(now);
});
