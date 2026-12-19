//! Optional per-session backpressure across SCTP associations. A weak channel
//! list keeps completed transfers from extending the lifetime of a peer.
use super::*;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct BulkWindow {
    channels: std::sync::Mutex<Vec<Weak<RTCDataChannel>>>,
    limit: std::sync::Mutex<Option<(Instant, usize)>>,
    admission: Mutex<()>,
}

impl BulkWindow {
    pub fn attach(self: &Arc<Self>, channel: &Arc<RTCDataChannel>) {
        if channel.bulk.set(self.clone()).is_ok() {
            let mut channels = self.channels.lock().unwrap();
            channels.retain(|c| c.strong_count() != 0);
            channels.push(Arc::downgrade(channel));
        }
    }

    pub fn constrain(&self, bytes: usize, duration: Duration) {
        *self.limit.lock().unwrap() = Some((Instant::now() + duration, bytes));
    }

    /// Current shared byte limit, if it has not expired.
    pub fn limit(&self) -> Option<usize> {
        self.limit
            .lock()
            .unwrap()
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, bytes)| bytes)
    }
}

impl RTCDataChannel {
    pub fn bulk_window(&self) -> Option<&BulkWindow> {
        self.bulk.get().map(Arc::as_ref)
    }

    pub(super) async fn admit_bulk(
        &self,
        size: usize,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>> {
        let Some(window) = self.bulk_window() else {
            return Ok(None);
        };
        if size < 4096 || window.limit().is_none() {
            return Ok(None);
        }
        let turn = window.admission.lock().await;
        while let Some(limit) = window.limit() {
            self.ensure_open()?;
            let channels = window.channels.lock().unwrap().clone();
            let mut pending = 0usize;
            for channel in channels.iter().filter_map(Weak::upgrade) {
                if channel.ready_state() == RTCDataChannelState::Open {
                    pending = pending.saturating_add(channel.buffered_amount().await);
                }
            }
            // Even a message larger than the window must be able to make progress.
            if pending <= limit.saturating_sub(size) {
                return Ok(Some(turn));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(None)
    }
}
