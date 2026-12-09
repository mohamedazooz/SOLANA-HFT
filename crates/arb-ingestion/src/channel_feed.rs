//! Account updates pushed into a bounded crossbeam channel (e.g. Yellowstone gRPC worker).

use crate::{AccountUpdate, DataFeedProvider, FeedEvent};
use arb_errors::{ArbError, ArbResult};
use crossbeam_channel::Receiver;
use solana_pubkey::Pubkey;
use std::collections::BTreeSet;
use std::time::Duration;

/// Drains `AccountUpdate` values from a worker thread and exposes them as feed events.
pub struct ChannelAccountFeed {
    receiver: Receiver<AccountUpdate>,
    subscribed: BTreeSet<Pubkey>,
    label: String,
}

impl ChannelAccountFeed {
    pub fn new(receiver: Receiver<AccountUpdate>, label: impl Into<String>) -> Self {
        Self {
            receiver,
            subscribed: BTreeSet::new(),
            label: label.into(),
        }
    }
}

impl DataFeedProvider for ChannelAccountFeed {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        self.subscribed.extend(keys.iter().copied());
        Ok(())
    }

    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(update) => {
                if !self.subscribed.is_empty() && !self.subscribed.contains(&update.pubkey) {
                    return Ok(None);
                }
                Ok(Some(FeedEvent::Account(update)))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(ArbError::Ingestion(
                arb_errors::IngestionError::ChannelClosed,
            )),
        }
    }

    fn describe(&self) -> String {
        format!("channel-account-feed({})", self.label)
    }
}
