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
    filter_subscriptions: bool,
    label: String,
}

impl ChannelAccountFeed {
    /// Create a feed draining `receiver`, labelled `label` in `describe`.
    /// Subscription filtering stays off until `subscribe` is first called.
    pub fn new(receiver: Receiver<AccountUpdate>, label: impl Into<String>) -> Self {
        Self {
            receiver,
            subscribed: BTreeSet::new(),
            filter_subscriptions: false,
            label: label.into(),
        }
    }
}

impl DataFeedProvider for ChannelAccountFeed {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        self.filter_subscriptions = true;
        self.subscribed.extend(keys.iter().copied());
        Ok(())
    }

    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        for key in keys {
            self.subscribed.remove(key);
        }
        Ok(())
    }

    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>> {
        match self.receiver.recv_timeout(timeout) {
            Ok(update) => {
                if self.filter_subscriptions && !self.subscribed.contains(&update.pubkey) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AccountUpdate;
    use arb_types::ProviderId;
    use std::sync::Arc;

    fn account_update(pubkey: Pubkey) -> AccountUpdate {
        AccountUpdate {
            pubkey,
            owner: Pubkey::default(),
            data: Arc::from([1u8; 4]),
            slot: 1,
            write_version: 1,
            provider: ProviderId::new("channel-test"),
            received_at_ns: arb_types::UnixTimestampNs(1),
        }
    }

    #[test]
    fn unsubscribing_all_keys_does_not_disable_the_subscription_filter() {
        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut feed = ChannelAccountFeed::new(receiver, "test");
        let key = Pubkey::new_unique();
        feed.subscribe(&[key]).unwrap();
        feed.unsubscribe(&[key]).unwrap();
        sender.send(account_update(key)).unwrap();

        assert!(feed.next_event(Duration::ZERO).unwrap().is_none());
    }
}
