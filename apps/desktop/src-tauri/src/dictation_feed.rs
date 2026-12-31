//! Drain the capture tap while the socket connects or stops accepting data.
//! One reader advances by sample offset. Pending PCM is bounded by samples,
//! not callback count (device callback sizes vary widely).
use lumen_asr::LiveChunk;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tokio::sync::{mpsc as channel, OwnedSemaphorePermit, Semaphore};

// 30 s at 48 kHz. Charge at least 256 samples per packet to bound metadata.
const CAPACITY: usize = 30 * 48_000;

struct Frame {
    offset: usize,
    chunk: LiveChunk,
    _permit: OwnedSemaphorePermit,
}

pub(super) struct Feed {
    rx: channel::UnboundedReceiver<Result<Frame, &'static str>>,
    offset: usize,
}

impl Feed {
    pub fn start(
        tap: mpsc::Receiver<LiveChunk>,
        clock: Option<super::realtime_asr::StreamClock>,
    ) -> Self {
        let (tx, rx) = channel::unbounded_channel();
        std::thread::spawn(move || {
            drain(tap, &tx, CAPACITY, clock);
        });
        Self { rx, offset: 0 }
    }

    pub async fn recv(&mut self) -> Result<Option<LiveChunk>, String> {
        let Some(frame) = self.rx.recv().await else {
            return Ok(None);
        };
        let frame = frame?;
        if frame.offset != self.offset {
            return Err("non-contiguous realtime audio".into());
        }
        self.offset += frame.chunk.samples.len();
        Ok(Some(frame.chunk))
    }
}

fn drain(
    tap: mpsc::Receiver<LiveChunk>,
    tx: &channel::UnboundedSender<Result<Frame, &'static str>>,
    capacity: usize,
    clock: Option<super::realtime_asr::StreamClock>,
) -> (usize, usize, bool) {
    let mut overflow = false;
    let budget = Arc::new(Semaphore::new(capacity));
    let (mut offset, mut peak) = (0, 0);
    while !tx.is_closed() {
        let chunk = match tap.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => chunk,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let n = chunk.samples.len();
        if n == 0 {
            continue;
        }
        let cost = n.max(256);
        let permit = if cost <= capacity {
            budget.clone().try_acquire_many_owned(cost as u32).ok()
        } else {
            None
        };
        let Some(permit) = permit else {
            // The full recording remains authoritative. Never send a final
            // packet for a stream with a hole, even in single-pass mode.
            overflow = true;
            break;
        };
        peak = peak.max(capacity - budget.available_permits());
        if tx
            .send(Ok(Frame {
                offset,
                chunk,
                _permit: permit,
            }))
            .is_err()
        {
            break;
        }
        offset += n;
    }
    if let Some(clock) = clock {
        clock.feed_finished(offset, peak, overflow);
    }
    if overflow {
        let _ = tx.send(Err(
            "realtime audio backlog exceeded; use complete recording",
        ));
    }
    (offset, peak, overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(i: usize) -> LiveChunk {
        LiveChunk {
            sample_rate: 44_100,
            samples: vec![i as f32; 512],
        }
    }

    #[tokio::test]
    async fn slow_connect_preserves_every_sample_and_final_packet() {
        let (tx, rx) = mpsc::sync_channel(64);
        let mut feed = Feed::start(rx, None);
        // The network does not read anything until capture has finished.
        let sender = std::thread::spawn(move || {
            for i in 0..1024 {
                tx.send(chunk(i)).unwrap();
            }
        });
        sender.join().unwrap();
        for i in 0..1024 {
            let next = feed.recv().await.unwrap().unwrap();
            assert_eq!(next.samples, chunk(i).samples);
        }
        assert!(feed.recv().await.unwrap().is_none());
        assert_eq!(feed.offset, 1024 * 512);
    }

    #[tokio::test]
    async fn overload_is_an_explicit_failure_and_cancel_releases_the_tap() {
        let (tx, tap) = mpsc::sync_channel(4);
        for i in 0..3 {
            tx.send(chunk(i)).unwrap();
        }
        let (queue, rx) = channel::unbounded_channel();
        assert_eq!(drain(tap, &queue, 1024, None), (1024, 1024, true));
        let mut feed = Feed { rx, offset: 0 };
        assert!(feed.recv().await.unwrap().is_some());
        assert!(feed.recv().await.unwrap().is_some());
        assert!(feed.recv().await.is_err());
        assert!(tx.send(chunk(4)).is_err());
        drop(feed);
        let (_tx, tap) = mpsc::sync_channel(1);
        assert_eq!(drain(tap, &queue, 1024, None), (0, 0, false));
    }
}
