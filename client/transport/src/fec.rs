//! Video over QUIC datagrams with forward error correction (prototype, opt-in).
//!
//! On the reliable video stream a lost packet holds every frame after it until it is
//! retransmitted, at least one round trip: on a link with 2% loss and 100 ms of RTT
//! that was most of the remaining 95th percentile (2026-11-01). Here each frame is
//! cut into shards that each fit a datagram, and every block of up to [`MAX_DATA`]
//! shards gets Reed-Solomon parity shards: any `k` of the `k + m` shards of a block
//! rebuild it, with no retransmission. A frame that cannot be rebuilt is lost (the
//! viewer then asks for a keyframe).
//!
//! Shard: [`HEADER`] bytes, then `shard_len` bytes of data or parity.
//! `version u8, seq u64, block u8, blocks u8, index u8, data u8, parity u8, frame_len u32, shard_len u16`
//! (little endian). The frame is laid out shard after shard, the last one padded.
//!
//! Frames are numbered from 1: seq 0 is reserved, the [`Receiver`] starts as if frame
//! 0 had been delivered and ignores it as late. A peer may send any other seq, up to
//! `u64::MAX`, and any header field: the receiver checks them all.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, bail, ensure};
use reed_solomon_erasure::galois_8::ReedSolomon;

const VERSION: u8 = 1;
pub const HEADER: usize = 20;
/// Data shards per block: a 1080p keyframe (~150 kB) is a few blocks.
const MAX_DATA: usize = 32;
/// Frames still incomplete this far behind the newest one are dropped.
const KEEP_BEHIND: u64 = 64;

/// Parity shards for `data` data shards: at least two when losses are measured. With
/// one, a small frame (2–4 shards) was lost whenever two of its shards were: with 2%
/// random loss, about one frame in 400, a freeze every 8 s at 50 fps. Without losses
/// one is enough, and two doubled small frames: on a 2 Mbit/s link, frames of ~2 kB
/// and half the link was parity.
fn parity_for(data: usize, ratio: f64) -> usize {
    let min = if ratio < LOSSLESS_RATIO { 1 } else { MIN_PARITY };
    ((data as f64 * ratio).ceil() as usize).clamp(min, 255 - data)
}

const MIN_PARITY: usize = 2;
/// Below this ratio no losses are being measured (the agent asks 0.1 + 3 × the share
/// of shards lost: 0.12 is 0.7% lost).
const LOSSLESS_RATIO: f64 = 0.12;

/// Reed-Solomon codecs kept by an [`Encoder`]. `ReedSolomon::new` builds and inverts
/// the encoding matrix (about half of the time of a 500 kB frame, review NET-9); the
/// sender's `(data, parity)` pairs repeat from frame to frame. With `data <= MAX_DATA`
/// only the ratio makes them vary: past this many the cache starts again.
const MAX_CODECS: usize = 64;

/// [`encode`] with the Reed-Solomon codecs kept from one frame to the next: the
/// agent's video sender owns one for its session. Same output as [`encode`].
#[derive(Default)]
pub struct Encoder {
    codecs: HashMap<(usize, usize), ReedSolomon>,
}

impl Encoder {
    fn codec(&mut self, data: usize, parity: usize) -> Result<&ReedSolomon> {
        if self.codecs.len() >= MAX_CODECS && !self.codecs.contains_key(&(data, parity)) {
            self.codecs.clear();
        }
        Ok(match self.codecs.entry((data, parity)) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(ReedSolomon::new(data, parity)?),
        })
    }

    /// The datagrams carrying frame `seq`, as [`encode`].
    pub fn encode(
        &mut self,
        seq: u64,
        frame: &[u8],
        max_datagram: usize,
        ratio: f64,
    ) -> Result<Vec<Vec<u8>>> {
        ensure!(max_datagram > HEADER + 16, "datagrams too small: {max_datagram} bytes");
        ensure!(frame.len() <= u32::MAX as usize, "frame too large");
        let max_payload = (max_datagram - HEADER).min(u16::MAX as usize);
        let shards = frame.len().div_ceil(max_payload).max(1);
        let blocks = shards.div_ceil(MAX_DATA);
        if blocks > 255 {
            bail!("frame of {} bytes too large for the datagrams", frame.len());
        }
        // Shards of equal size, as small as the frame allows, but more than half a
        // datagram: QUIC puts as many DATAGRAM frames in one packet as fit (quinn fills
        // the packet), so the shards of a small frame (one data shard and its parity,
        // a few hundred bytes each) travelled in ONE UDP packet and a single lost packet
        // lost the whole frame, parity included. Longer than half, no two share a packet.
        // The receiver truncates the frame to its length: the padding is never seen.
        let shard_len = frame.len().div_ceil(shards).max(max_payload / 2 + 1).min(max_payload);
        let mut out = Vec::new();
        let mut offset = 0;
        for block in 0..blocks {
            // Shards spread evenly over the blocks.
            let data = shards / blocks + usize::from(block < shards % blocks);
            let parity = parity_for(data, ratio);
            let mut set = vec![vec![0u8; shard_len]; data + parity];
            for shard in set.iter_mut().take(data) {
                let end = (offset + shard_len).min(frame.len());
                if offset < end {
                    shard[..end - offset].copy_from_slice(&frame[offset..end]);
                }
                offset += shard_len;
            }
            self.codec(data, parity)?.encode(&mut set)?;
            for (index, shard) in set.into_iter().enumerate() {
                let mut packet = Vec::with_capacity(HEADER + shard_len);
                packet.push(VERSION);
                packet.extend_from_slice(&seq.to_le_bytes());
                packet.extend_from_slice(&[block as u8, blocks as u8, index as u8, data as u8, parity as u8]);
                packet.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                packet.extend_from_slice(&(shard_len as u16).to_le_bytes());
                packet.extend_from_slice(&shard);
                out.push(packet);
            }
        }
        Ok(out)
    }
}

/// The datagrams carrying frame `seq`, each at most `max_datagram` bytes, with
/// `ratio` parity shards per data shard (0.2 = 20% more). Builds its codecs anew: a
/// sender of many frames keeps an [`Encoder`] instead.
pub fn encode(seq: u64, frame: &[u8], max_datagram: usize, ratio: f64) -> Result<Vec<Vec<u8>>> {
    Encoder::default().encode(seq, frame, max_datagram, ratio)
}

struct Block {
    data: usize,
    parity: usize,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    /// The data shards, once rebuilt.
    done: Option<Vec<Vec<u8>>>,
    /// Indices of the data shards rebuilt from parity that have not arrived since.
    rebuilt: Vec<u8>,
}

struct Partial {
    frame_len: usize,
    shard_len: usize,
    blocks: Vec<Option<Block>>,
}

/// Shards seen of a recent frame, to count the lost ones.
struct Count {
    /// Shards of each block (data + parity), 0 while none of the block has arrived.
    blocks: Vec<usize>,
    got: usize,
}

/// Rebuilds frames from their datagrams, and counts the shards lost.
#[derive(Default)]
pub struct Receiver {
    frames: BTreeMap<u64, Partial>,
    /// Last frame returned: older shards are late and ignored.
    last: u64,
    counts: BTreeMap<u64, Count>,
    newest: u64,
    shards: u64,
    shards_lost: u64,
    /// Frames completed thanks to parity (a data shard of theirs was lost).
    rebuilt: u64,
    /// Frames returned with data shards rebuilt from parity, by seq: `(block, index)`
    /// of those shards. A shard that arrives late after all (reordered, not lost) is
    /// taken off; a frame still listed when it closes (two behind the newest, as for
    /// the loss) counts as rebuilt (review NET-6, K4).
    repaired: BTreeMap<u64, Vec<(u8, u8)>>,
    /// The codec of the last block rebuilt, kept for the next one with the same
    /// `(data, parity)` (the sender's blocks mostly repeat them). Only one: a peer picks
    /// both freely, and each codec keeps a cache of decode matrices (review NET-9).
    codec: Option<((usize, usize), ReedSolomon)>,
}

impl Receiver {
    /// A datagram received: returns `(seq, frame)` when it completes a frame. Frames
    /// older than the one completed that are still incomplete are lost (shards arrive
    /// in order and are never retransmitted).
    pub fn push(&mut self, packet: &[u8]) -> Result<Option<(u64, Vec<u8>)>> {
        ensure!(packet.len() > HEADER && packet[0] == VERSION, "not a video shard");
        let seq = u64::from_le_bytes(packet[1..9].try_into()?);
        let (block, blocks, index, data, parity) = (
            packet[9] as usize,
            packet[10] as usize,
            packet[11] as usize,
            packet[12] as usize,
            packet[13] as usize,
        );
        let frame_len = u32::from_le_bytes(packet[14..18].try_into()?) as usize;
        let shard_len = u16::from_le_bytes(packet[18..20].try_into()?) as usize;
        let shard = &packet[HEADER..];
        ensure!(
            block < blocks && index < data + parity && data > 0 && shard.len() == shard_len,
            "malformed video shard"
        );
        self.count(seq, block, blocks, data + parity);
        if seq <= self.last {
            if let Some(shards) = self.repaired.get_mut(&seq) {
                shards.retain(|&s| s != (block as u8, index as u8));
                if shards.is_empty() {
                    self.repaired.remove(&seq);
                }
            }
            return Ok(None);
        }
        // As old as the frames dropped by `count`: not started again, or a peer
        // sending old numbers after a very new one would pile them up without end
        // (they are only dropped when a newer frame comes).
        if self.newest.saturating_sub(seq) >= KEEP_BEHIND {
            return Ok(None);
        }
        let partial = self.frames.entry(seq).or_insert_with(|| Partial {
            frame_len,
            shard_len,
            blocks: (0..blocks).map(|_| None).collect(),
        });
        ensure!(
            partial.frame_len == frame_len
                && partial.shard_len == shard_len
                && partial.blocks.len() == blocks,
            "inconsistent video shards"
        );
        let state = partial.blocks[block].get_or_insert_with(|| Block {
            data,
            parity,
            shards: vec![None; data + parity],
            received: 0,
            done: None,
            rebuilt: Vec::new(),
        });
        ensure!(state.data == data && state.parity == parity, "inconsistent video block");
        if state.done.is_some() {
            // A data shard rebuilt already, arriving late: it was not lost.
            state.rebuilt.retain(|&i| usize::from(i) != index);
            return Ok(None);
        }
        if state.shards[index].is_some() {
            return Ok(None);
        }
        state.shards[index] = Some(shard.to_vec());
        state.received += 1;
        if state.received < data {
            return Ok(None);
        }
        state.rebuilt = (0..data).filter(|&i| state.shards[i].is_none()).map(|i| i as u8).collect();
        let codec = match self.codec.take() {
            Some((key, codec)) if key == (data, parity) => codec,
            _ => ReedSolomon::new(data, parity)?,
        };
        let rebuilt = codec.reconstruct_data(&mut state.shards).context("rebuilding a video block");
        self.codec = Some(((data, parity), codec));
        rebuilt?;
        state.done = Some(state.shards.drain(..data).map(|s| s.expect("rebuilt")).collect());
        state.shards.clear();

        if !partial.blocks.iter().all(|b| b.as_ref().is_some_and(|b| b.done.is_some())) {
            return Ok(None);
        }
        let partial = self.frames.remove(&seq).expect("present");
        self.last = seq;
        self.frames.retain(|&s, _| s > seq);
        // `frame_len` comes from the peer: never more than the data shards received
        // hold, so that nothing larger than them is reserved (review NET-6: up to 4 GiB
        // before). Such a frame is dropped, and the viewer counts it as lost.
        let len = partial.blocks.iter().flatten().map(|b| b.data).sum::<usize>() * partial.shard_len;
        ensure!(partial.frame_len <= len, "video frame longer than its shards");
        let rebuilt: Vec<(u8, u8)> = partial
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(n, b)| Some((n as u8, b.as_ref()?)))
            .flat_map(|(n, b)| b.rebuilt.iter().map(move |&i| (n, i)))
            .collect();
        if !rebuilt.is_empty() {
            self.repaired.insert(seq, rebuilt);
        }
        let mut frame = Vec::with_capacity(len);
        for block in partial.blocks.into_iter().flatten() {
            for shard in block.done.into_iter().flatten() {
                frame.extend_from_slice(&shard);
            }
        }
        frame.truncate(partial.frame_len);
        Ok(Some((seq, frame)))
    }

    /// Shards expected and lost since the previous call, for the frames that can get no
    /// more of them.
    pub fn take_loss(&mut self) -> (u64, u64) {
        (std::mem::take(&mut self.shards), std::mem::take(&mut self.shards_lost))
    }

    /// Frames completed thanks to parity since the previous call (statistics only),
    /// counted once they can get no more shards, as [`Receiver::take_loss`]: a data
    /// shard that was only reordered behind a parity shard does not count.
    pub fn take_rebuilt(&mut self) -> u64 {
        std::mem::take(&mut self.rebuilt)
    }

    fn count(&mut self, seq: u64, block: usize, blocks: usize, total: usize) {
        // Saturating: a peer may send any seq, up to u64::MAX (review NET-6).
        if self.newest.saturating_sub(seq) >= KEEP_BEHIND {
            return;
        }
        let count = self.counts.entry(seq).or_insert_with(|| Count { blocks: vec![0; blocks], got: 0 });
        if let Some(n) = count.blocks.get_mut(block) {
            *n = total;
        }
        count.got += 1;
        if seq <= self.newest {
            return;
        }
        self.newest = seq;
        // Shards arrive in order: a frame two behind the newest has all it will get.
        let closed: Vec<u64> = self.counts.range(..seq.saturating_sub(1)).map(|(s, _)| *s).collect();
        for s in closed {
            let count = self.counts.remove(&s).expect("present");
            // Blocks of which nothing arrived: as large as the others.
            let known: Vec<usize> = count.blocks.iter().copied().filter(|&n| n > 0).collect();
            let typical = known.iter().sum::<usize>() / known.len().max(1);
            let expected: usize = count.blocks.iter().map(|&n| if n > 0 { n } else { typical }).sum();
            self.shards += expected as u64;
            self.shards_lost += expected.saturating_sub(count.got) as u64;
        }
        let closed: Vec<u64> = self.repaired.range(..seq.saturating_sub(1)).map(|(s, _)| *s).collect();
        for s in closed {
            self.repaired.remove(&s);
            self.rebuilt += 1;
        }
        // Memory bound when many frames are lost.
        self.frames.retain(|&s, _| s.saturating_add(KEEP_BEHIND) > seq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One shard as a peer can send it, for a frame that never completes.
    fn lone_shard(seq: u64) -> Vec<u8> {
        let mut p = vec![VERSION];
        p.extend_from_slice(&seq.to_le_bytes());
        p.extend_from_slice(&[0, 255, 0, 255, 255]);
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&1u16.to_le_bytes());
        p.push(0);
        p
    }

    #[test]
    fn old_incomplete_frames_do_not_pile_up() {
        // A very new frame, then any number of old ones, each larger in memory than
        // its datagram (fuzzing, 2026-12).
        let mut rx = Receiver::default();
        rx.push(&lone_shard(1 << 60)).unwrap();
        for seq in 1..=1000 {
            assert_eq!(rx.push(&lone_shard(seq)).unwrap(), None);
        }
        assert!(rx.frames.len() <= 1, "{} frames held", rx.frames.len());
        // Around the newest one, only a few.
        for seq in (1u64 << 60) - 1000..(1 << 60) + 1000 {
            let _ = rx.push(&lone_shard(seq));
            assert!(rx.frames.len() as u64 <= KEEP_BEHIND, "{} frames held", rx.frames.len());
        }
    }

    fn frame(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn a_kept_encoder_gives_the_same_datagrams() {
        // Many ratios: more (data, parity) pairs than the cache keeps.
        let mut enc = Encoder::default();
        for i in 0..300u64 {
            let f = frame(100 + (i as usize * 977) % 60_000);
            let ratio = (i % 97) as f64 / 40.0;
            assert_eq!(enc.encode(i + 1, &f, 1200, ratio).unwrap(), encode(i + 1, &f, 1200, ratio).unwrap());
            assert!(enc.codecs.len() <= MAX_CODECS);
        }
    }

    #[test]
    fn round_trip_without_losses() {
        let mut rx = Receiver::default();
        for (seq, len) in [(1, 10), (2, 1200), (3, 150_000)] {
            let f = frame(len);
            let mut got = None;
            for p in encode(seq, &f, 1200, 0.2).unwrap() {
                assert!(p.len() <= 1200);
                if let Some(done) = rx.push(&p).unwrap() {
                    got = Some(done);
                }
            }
            assert_eq!(got, Some((seq, f)));
        }
        assert_eq!(rx.take_rebuilt(), 0);
    }

    #[test]
    fn rebuilds_with_lost_shards_up_to_the_parity() {
        let f = frame(5000);
        let packets = encode(7, &f, 1200, 0.25).unwrap();
        // 5 data shards, 2 parity (25%, and the minimum): lose two data shards.
        assert_eq!(packets.len(), 7);
        let mut rx = Receiver::default();
        let mut got = None;
        for (i, p) in packets.iter().enumerate() {
            if i == 0 || i == 3 {
                continue;
            }
            if let Some(done) = rx.push(p).unwrap() {
                got = Some(done);
            }
        }
        assert_eq!(got, Some((7, f)));
        // Counted once frame 7 can get no more shards (two behind the newest).
        assert_eq!(rx.take_rebuilt(), 0);
        // Only parity lost: nothing to rebuild.
        for p in &encode(8, &frame(5000), 1200, 0.25).unwrap()[..5] {
            rx.push(p).unwrap();
        }
        assert_eq!(rx.take_rebuilt(), 0);
        for p in encode(9, &frame(10), 1200, 0.25).unwrap() {
            rx.push(&p).unwrap();
        }
        assert_eq!(rx.take_rebuilt(), 1, "frame 7 closed");
        assert_eq!(rx.take_rebuilt(), 0);
        for p in encode(10, &frame(10), 1200, 0.25).unwrap() {
            rx.push(&p).unwrap();
        }
        assert_eq!(rx.take_rebuilt(), 0, "frame 8 closed, only parity lost");
    }

    #[test]
    fn no_two_shards_fit_in_one_datagram() {
        // A small frame (one data shard): its shards must not share a QUIC packet, or
        // one lost packet loses the frame and its parity together.
        let max = 1200;
        for len in [1, 40, 300, 599, 1179, 1181, 5000] {
            let packets = encode(7, &frame(len), max, 0.2).unwrap();
            assert!(packets.len() >= 2, "{len}: parity");
            for p in &packets {
                assert!(p.len() <= max, "{len}: {} bytes", p.len());
                assert!(2 * p.len() > max, "{len}: two shards of {} bytes fit in {max}", p.len());
            }
            if packets[0][12] == 1 {
                // One data shard: the last parity shard alone rebuilds it, padding cut off.
                let mut rx = Receiver::default();
                let got = rx.push(packets.last().unwrap()).unwrap();
                assert_eq!(got, Some((7, frame(len))), "{len}");
            }
        }
    }

    #[test]
    fn counts_the_lost_shards() {
        let mut rx = Receiver::default();
        // 5 data + 2 parity, two lost: the frame is rebuilt, the loss is counted.
        for (i, p) in encode(1, &frame(5000), 1200, 0.25).unwrap().iter().enumerate() {
            if i != 1 && i != 4 {
                rx.push(p).unwrap();
            }
        }
        assert_eq!(rx.take_loss(), (0, 0), "frame 1 may still get shards");
        for seq in [2, 3] {
            for p in encode(seq, &frame(100), 1200, 0.25).unwrap() {
                rx.push(&p).unwrap();
            }
        }
        assert_eq!(rx.take_loss(), (7, 2));
        assert_eq!(rx.take_loss(), (0, 0));
    }

    #[test]
    fn a_frame_that_cannot_be_rebuilt_is_skipped() {
        let mut rx = Receiver::default();
        let lost = encode(1, &frame(3000), 1200, 0.2).unwrap();
        // Three shards, two parity: three lost.
        for p in &lost[3..] {
            assert_eq!(rx.push(p).unwrap(), None);
        }
        let next = frame(800);
        let mut got = None;
        for p in encode(2, &next, 1200, 0.2).unwrap() {
            if let Some(done) = rx.push(&p).unwrap() {
                got = Some(done);
            }
        }
        assert_eq!(got, Some((2, next)));
        // The late shards of frame 1 change nothing.
        assert_eq!(rx.push(&lost[0]).unwrap(), None);
    }
}
