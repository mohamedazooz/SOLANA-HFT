//! Merge events from multiple account feeds with round-robin fairness.

use crate::{DataFeedProvider, FeedEvent};
use arb_errors::ArbResult;
use solana_pubkey::Pubkey;
use std::time::Duration;

/// Fan-in over multiple feeds; disconnect on any leg marks the composite unhealthy.
pub struct CompositeDataFeed {
    feeds: Vec<Box<dyn DataFeedProvider>>,
    healthy: Vec<bool>,
    cursor: usize,
}

impl CompositeDataFeed {
    pub fn new(feeds: Vec<Box<dyn DataFeedProvider>>) -> Self {
        let healthy = vec![true; feeds.len()];
        Self {
            feeds,
            healthy,
            cursor: 0,
        }
    }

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
