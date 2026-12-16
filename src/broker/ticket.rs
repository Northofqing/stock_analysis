//! A fresh execution price is required when each intent is consumed, including
//! after earlier trades in the same batch have held the ledger lock.
use super::{ExecutionQuote, QuoteProvider};
use chrono::{DateTime, Utc};
use std::collections::HashMap;

pub(crate) struct TicketQuotes<'a> {
    provider: &'a dyn QuoteProvider,
    quotes: Result<HashMap<String, ExecutionQuote>, String>,
}

impl<'a> TicketQuotes<'a> {
    pub(crate) fn new(provider: &'a dyn QuoteProvider, codes: &[String]) -> Self {
        Self {
            provider,
            quotes: provider.get_execution_batch(codes),
        }
    }

    pub(crate) fn take(
        &mut self,
        code: &str,
        created_at: DateTime<Utc>,
        clock: impl Fn() -> DateTime<Utc>,
    ) -> Result<ExecutionQuote, String> {
        let quotes = self.quotes.as_mut().map_err(|error| error.clone())?;
        if let Some(quote) = quotes.remove(code) {
            let now = clock();
            if quote.observed_at > now {
                return Err(format!("future quote for {code}"));
            }
            if quote.observed_at >= created_at && quote.check_age(code, now).is_ok() {
                return Ok(quote);
            }
        }
        // One independent read before claim. Never poll for a better price.
        let quote = self.provider.get_execution_quote(code)?;
        quote.check_age(code, clock())?;
        if quote.observed_at < created_at {
            return Err(format!("quote for {code} precedes ticket intent"));
        }
        Ok(quote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Feed {
        now: DateTime<Utc>,
        calls: AtomicUsize,
        refresh_age: i64,
    }

    impl Feed {
        fn quote(&self, age: i64) -> ExecutionQuote {
            ExecutionQuote {
                price: 10.0,
                limit_down_price: 9.0,
                limit_up_price: 11.0,
                observed_at: self.now - Duration::milliseconds(age),
            }
        }
    }

    impl QuoteProvider for Feed {
        fn get_execution_quote(&self, _: &str) -> Result<ExecutionQuote, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.quote(self.refresh_age))
        }

        fn get_execution_batch(
            &self,
            codes: &[String],
        ) -> Result<HashMap<String, ExecutionQuote>, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(codes
                .iter()
                .map(|code| {
                    let age = if code == "late" { 5288 } else { 1000 };
                    (code.clone(), self.quote(age))
                })
                .collect())
        }
    }

    #[test]
    fn fifty_intents_share_a_batch_and_only_stale_price_is_refetched() {
        let now = Utc::now();
        let feed = Feed {
            now,
            calls: AtomicUsize::new(0),
            refresh_age: 100,
        };
        let mut codes: Vec<_> = (1..50).map(|i| i.to_string()).collect();
        codes.push("late".into());
        let mut quotes = TicketQuotes::new(&feed, &codes);
        for code in &codes {
            let price = quotes
                .take(code, now - Duration::seconds(30), || now)
                .unwrap();
            assert!(price.observed_at >= now - Duration::seconds(5));
        }
        assert_eq!(feed.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn repeated_staleness_does_not_reject_an_unrelated_quote() {
        let now = Utc::now();
        let feed = Feed {
            now,
            calls: AtomicUsize::new(0),
            refresh_age: 8035,
        };
        let mut quotes = TicketQuotes::new(&feed, &["late".into(), "ok".into()]);
        let created = now - Duration::seconds(10);
        let error = quotes.take("late", created, || now).unwrap_err();
        assert!(error.contains("age_ms=8035"));
        assert!(quotes.take("ok", created, || now).is_ok());
        assert_eq!(feed.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn queue_delay_pre_trigger_and_future_quotes_are_checked_at_use() {
        let now = Utc::now();
        let feed = Feed {
            now,
            calls: AtomicUsize::new(0),
            refresh_age: 600,
        };
        let mut quotes = TicketQuotes::new(&feed, &["a".into(), "b".into(), "c".into()]);
        let created = now - Duration::milliseconds(500);
        assert!(quotes
            .take("a", created, || now)
            .unwrap_err()
            .contains("precedes"));
        let prior = now - Duration::seconds(12);
        assert!(quotes
            .take("b", prior, || now - Duration::seconds(2))
            .unwrap_err()
            .contains("future"));
        assert!(quotes
            .take("c", prior, || now + Duration::seconds(5))
            .is_err());
        assert_eq!(feed.calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn exact_five_second_boundary_and_future_submillisecond() {
        let now = Utc::now();
        let feed = Feed {
            now,
            calls: AtomicUsize::new(0),
            refresh_age: 0,
        };
        let quote = feed.quote(5000);
        assert!(quote.check_age("a", now).is_ok());
        assert!(quote
            .check_age("a", now + Duration::nanoseconds(1))
            .is_err());
        assert!(feed
            .quote(0)
            .check_age("a", now - Duration::nanoseconds(1))
            .is_err());
    }

    #[test]
    fn provider_outage_does_not_fan_out_into_single_requests() {
        struct Offline;
        impl QuoteProvider for Offline {
            fn get_execution_batch(
                &self,
                _: &[String],
            ) -> Result<HashMap<String, ExecutionQuote>, String> {
                Err("offline".into())
            }
            fn get_execution_quote(&self, _: &str) -> Result<ExecutionQuote, String> {
                panic!("outage fan-out");
            }
        }
        let mut quotes = TicketQuotes::new(&Offline, &["a".into(), "b".into()]);
        for code in ["a", "b"] {
            assert_eq!(
                quotes.take(code, Utc::now(), Utc::now).unwrap_err(),
                "offline"
            );
        }
    }
}
