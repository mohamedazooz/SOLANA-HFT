//! Merge events from multiple account feeds with round-robin fairness.

use crate::{DataFeedProvider, FeedEvent};
use arb_errors::ArbResult;
use solana_pubkey::Pubkey;
use std::time::Duration;

/// Redundant fan-in over multiple feeds.
///
/// A failed leg is removed from rotation; the composite remains healthy while
/// at least one feed can still deliver events and becomes unhealthy only after
/// every leg has failed. All legs receive the same subscriptions.
pub struct CompositeDataFeed {
    feeds: Vec<Box<dyn DataFeedProvider>>,
    healthy: Vec<bool>,
    cursor: usize,
}

impl CompositeDataFeed {
    /// Create a composite over `feeds`, initially healthy with every leg in rotation.
    pub fn new(feeds: Vec<Box<dyn DataFeedProvider>>) -> Self {
        let healthy = vec![true; feeds.len()];
        Self {
            feeds,
            healthy,
            cursor: 0,
        }
    }

    /// True while at least one leg has not yet failed; a single failed leg
    /// does not make the composite unhealthy.
    pub fn is_healthy(&self) -> bool {
        self.healthy.iter().any(|h| *h)
    }
}

impl DataFeedProvider for CompositeDataFeed {
    fn subscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        for feed in &mut self.feeds {
            feed.subscribe(keys)?;
        }
        Ok(())
    }

    fn unsubscribe(&mut self, keys: &[Pubkey]) -> ArbResult<()> {
        for feed in &mut self.feeds {
            feed.unsubscribe(keys)?;
        }
        Ok(())
    }

    fn next_event(&mut self, timeout: Duration) -> ArbResult<Option<FeedEvent>> {
        if self.feeds.is_empty() {
            return Ok(None);
        }
        let legs = self.feeds.len();
        let wait = timeout;
        for offset in 0..legs {
            let index = (self.cursor + offset) % legs;
            if !self.healthy[index] {
                continue;
            }
            match self.feeds[index].next_event(wait) {
                Ok(Some(event)) => {
                    self.cursor = (index + 1) % legs;
                    return Ok(Some(event));
                }
                Ok(None) => {}
                Err(err) => {
                    self.healthy[index] = false;
                    if self.healthy.iter().all(|healthy| !healthy) {
                        return Err(err);
                    }
                }
            }
        }
        Ok(None)
    }

    fn describe(&self) -> String {
        format!(
            "composite({})",
            self.feeds
                .iter()
                .map(|feed| feed.describe())
                .collect::<Vec<_>>()
                .join("+")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_errors::{ArbError, IngestionError};
    use std::collections::VecDeque;

    struct ScriptedFeed {
        events: VecDeque<ArbResult<Option<FeedEvent>>>,
    }

    impl ScriptedFeed {
        fn new(events: Vec<ArbResult<Option<FeedEvent>>>) -> Self {
            Self {
                events: events.into(),
            }
        }
    }

    impl DataFeedProvider for ScriptedFeed {
        fn subscribe(&mut self, _keys: &[Pubkey]) -> ArbResult<()> {
            Ok(())
        }

        fn unsubscribe(&mut self, _keys: &[Pubkey]) -> ArbResult<()> {
            Ok(())
        }

        fn next_event(&mut self, _timeout: Duration) -> ArbResult<Option<FeedEvent>> {
            self.events.pop_front().unwrap_or(Ok(None))
        }

        fn describe(&self) -> String {
            "scripted-feed".into()
        }
    }

    #[test]
    fn one_failed_leg_is_removed_while_a_healthy_leg_keeps_the_composite_live() {
        let failed = ScriptedFeed::new(vec![Err(ArbError::Ingestion(
            IngestionError::ChannelClosed,
        ))]);
        let surviving = ScriptedFeed::new(vec![Ok(Some(FeedEvent::Slot { slot: 7 }))]);
        let mut composite = CompositeDataFeed::new(vec![Box::new(failed), Box::new(surviving)]);

        assert!(composite.is_healthy());
        assert!(matches!(
            composite.next_event(Duration::ZERO).unwrap(),
            Some(FeedEvent::Slot { slot: 7 })
        ));
        assert!(composite.is_healthy());
        assert!(composite.next_event(Duration::ZERO).unwrap().is_none());
        assert!(composite.is_healthy());
    }

    #[test]
    fn composite_becomes_unhealthy_only_after_every_leg_fails() {
        let first = ScriptedFeed::new(vec![Err(ArbError::Ingestion(
            IngestionError::ChannelClosed,
        ))]);
        let second = ScriptedFeed::new(vec![Err(ArbError::Ingestion(
            IngestionError::ChannelClosed,
        ))]);
        let mut composite = CompositeDataFeed::new(vec![Box::new(first), Box::new(second)]);

        assert!(composite.next_event(Duration::ZERO).is_err());
        assert!(!composite.is_healthy());
        assert!(composite.next_event(Duration::ZERO).unwrap().is_none());
    }
}
