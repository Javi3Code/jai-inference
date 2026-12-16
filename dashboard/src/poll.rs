//! The bounded poller: a dedicated thread scrapes `GET /stats` on the
//! settings interval and pushes snapshots through a channel. The UI thread
//! never blocks on the network (task requirement 5): the thread does the
//! IO, the view consumes the latest snapshot on the main thread.
//!
//! Unavailable is never zero: a failed scrape is pushed as
//! [`Snapshot::unavailable`] — the view renders "sin conexión", never a
//! fabricated 0.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use postage::{
    mpsc,
    sink::{Sink as _, TrySendError},
};

use crate::client::GatewayClient;
use crate::stats::Snapshot;

/// Spawn the poller thread. Returns the receiver the view consumes and the
/// thread handle. The thread stops when the receiver is dropped (window
/// closed) or when `stop` is set. The channel holds at most one snapshot:
/// a slow consumer never makes the poller pile up — a full channel skips
/// the tick, the next one brings the latest reading.
pub fn spawn_poller(
    client: Arc<dyn GatewayClient>,
    interval: Duration,
    stop: Arc<AtomicBool>,
) -> (
    postage::mpsc::Receiver<Snapshot>,
    std::thread::JoinHandle<()>,
) {
    let (mut tx, rx) = mpsc::channel::<Snapshot>(1);
    let handle = std::thread::spawn(move || {
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let snapshot = match client.fetch_stats() {
                Ok(snapshot) => snapshot,
                Err(err) => Snapshot::unavailable(err.to_string()),
            };
            match tx.try_send(snapshot) {
                Ok(()) => {}
                // Full: the view has not consumed the previous reading yet.
                // Skip this tick — the next one carries the latest state.
                Err(TrySendError::Pending(_)) => {}
                // Rejected: the view is gone. Stop the thread.
                Err(TrySendError::Rejected(_)) => break,
            }
            // Sleep in small increments so stop / receiver-drop is noticed
            // promptly instead of after a full interval.
            let deadline = Instant::now() + interval;
            while Instant::now() < deadline {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    (rx, handle)
}
