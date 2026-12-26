//! Local P13 accounting for one call, not a provider billing guarantee.

use super::ModelIdentity;
use crate::provider_adapter::ProviderUsage;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallReservation {
    pub identity: ModelIdentity,
    pub price_revision: String,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub input_nusd_per_token: u64,
    pub output_nusd_per_token: u64,
    pub cache_read_nusd_per_token: u64,
    pub cache_write_nusd_per_token: u64,
    pub max_cost_nusd: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSettlement {
    pub charged_nusd: u64,
    pub usage_uncertain: bool,
    pub cache_estimated: bool,
    pub overrun: bool,
}

impl CallReservation {
    pub fn reserved_nusd(&self, remaining_tokens: u64) -> Option<u64> {
        if self.max_input_tokens == 0
            || self.max_output_tokens == 0
            || self.max_input_tokens.checked_add(self.max_output_tokens)? > remaining_tokens
            || !safe_id(&self.identity.provider_id)
            || !safe_id(&self.identity.endpoint_id)
            || !safe_id(&self.identity.model_id)
            || !safe_id(&self.price_revision)
        {
            return None;
        }
        let input = self.max_input_tokens.checked_mul(self.max_input_rate())?;
        let output = self
            .max_output_tokens
            .checked_mul(self.output_nusd_per_token)?;
        let cost = input.checked_add(output)?;
        (cost > 0 && cost <= self.max_cost_nusd).then_some(cost)
    }

    /// Pass None for an uncertain outcome. Never reapply a post-call budget
    /// limit to a debit. Arithmetic failure requires reconciliation, not a refund.
    pub fn settle(&self, usage: Option<&ProviderUsage>) -> Option<CallSettlement> {
        let reserved = self.reserved_nusd(u64::MAX)?;
        let Some(usage) = usage else {
            return Some(CallSettlement {
                charged_nusd: reserved,
                usage_uncertain: true,
                cache_estimated: false,
                overrun: false,
            });
        };
        // Infer only a missing direction for pricing. A smaller reported total
        // must never reduce a known count, and inference is not a measurement.
        let total = usage.total_tokens.unwrap_or_default();
        let (input, output) = match (usage.prompt_tokens, usage.completion_tokens) {
            (Some(input), None) => (input, total.saturating_sub(input)),
            (None, Some(output)) => (total.saturating_sub(output), output),
            (input, output) => (input.unwrap_or_default(), output.unwrap_or_default()),
        };
        let unallocated = total.saturating_sub(input.checked_add(output)?);
        // Cache counters are subsets of inclusive input. A missing breakdown
        // must not be interpreted as a free hit or a zero-price cache write.
        let read = usage.cache_read_tokens.unwrap_or_default();
        let write = usage.cache_write_tokens.unwrap_or_default();
        let cached = read.checked_add(write)?;
        let reasoning = usage.reasoning_tokens.unwrap_or_default();
        let uncertain = usage.prompt_tokens.is_none()
            || usage.completion_tokens.is_none()
            || usage.has_token_conflict()
            || reasoning > output
            || cached > input;
        let cache_estimated = cached > input
            || usage.cache_read_tokens.is_none()
            || usage.cache_write_tokens.is_none();
        let input_cost = if cache_estimated {
            input.checked_mul(self.max_input_rate())?
        } else {
            (input - cached)
                .checked_mul(self.input_nusd_per_token)?
                .checked_add(read.checked_mul(self.cache_read_nusd_per_token)?)?
                .checked_add(write.checked_mul(self.cache_write_nusd_per_token)?)?
        };
        // A total alone or a contradictory surplus has no reliable direction.
        let highest_rate = self.max_input_rate().max(self.output_nusd_per_token);
        let cost = input_cost
            .checked_add(output.checked_mul(self.output_nusd_per_token)?)?
            .checked_add(unallocated.checked_mul(highest_rate)?)?;
        // A relay may omit or contradict a parent count while still reporting
        // billable components. Compare independent bounds, never add cached
        // tokens to inclusive input or reasoning to inclusive output.
        let cost = if cached > input || reasoning > output {
            let cache_cost = read
                .checked_mul(self.cache_read_nusd_per_token)?
                .checked_add(write.checked_mul(self.cache_write_nusd_per_token)?)?;
            let output_floor = output
                .max(reasoning)
                .checked_mul(self.output_nusd_per_token)?;
            cost.max(input_cost.max(cache_cost).checked_add(output_floor)?)
        } else {
            cost
        };
        Some(CallSettlement {
            charged_nusd: if uncertain { reserved.max(cost) } else { cost },
            usage_uncertain: uncertain,
            cache_estimated,
            overrun: cost > reserved
                || input.max(cached) > self.max_input_tokens
                || output.max(reasoning) > self.max_output_tokens
                || total > self.max_input_tokens.checked_add(self.max_output_tokens)?,
        })
    }

    fn max_input_rate(&self) -> u64 {
        self.input_nusd_per_token
            .max(self.cache_read_nusd_per_token)
            .max(self.cache_write_nusd_per_token)
    }
}

fn safe_id(value: &str) -> bool {
    value.len() <= 128
        && value.split(':').all(|part| {
            let lower = part.to_ascii_lowercase();
            part.as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && !matches!(
                    lower.as_str(),
                    "env" | "keychain" | "secret-ref" | "http" | "https"
                )
                && !["sk-", "pk-", "rk-"].iter().any(|p| lower.starts_with(p))
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        && crate::redaction::redact_text(value).is_ok_and(|clean| clean == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reservation() -> CallReservation {
        CallReservation {
            identity: ModelIdentity {
                provider_id: "fixture".into(),
                endpoint_id: "foreground:small".into(),
                model_id: "small".into(),
            },
            price_revision: "tariff-v1".into(),
            max_input_tokens: 10,
            max_output_tokens: 4,
            input_nusd_per_token: 3,
            output_nusd_per_token: 7,
            cache_read_nusd_per_token: 1,
            cache_write_nusd_per_token: 5,
            max_cost_nusd: 80,
        }
    }

    fn usage(input: u64, output: u64) -> ProviderUsage {
        ProviderUsage {
            prompt_tokens: Some(input),
            completion_tokens: Some(output),
            total_tokens: None,
            reasoning_tokens: None,
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
        }
    }

    #[test]
    fn reserves_worst_input_rate_within_both_limits() {
        let mut r = reservation();
        assert_eq!(r.reserved_nusd(13), None);
        assert_eq!(r.reserved_nusd(14), Some(78));
        r.max_cost_nusd = 77;
        assert_eq!(r.reserved_nusd(14), None);
        r.max_cost_nusd = 78;
        r.cache_write_nusd_per_token = 0;
        assert_eq!(r.reserved_nusd(14), Some(58));
        r.cache_read_nusd_per_token = 5;
        assert_eq!(r.reserved_nusd(14), Some(78));
    }

    #[test]
    fn rejects_bad_bindings_zero_bounds_and_zero_total() {
        let changes: &[fn(&mut CallReservation)] = &[
            |r| r.identity.provider_id.clear(),
            |r| r.identity.endpoint_id = "foreground:env:private".into(),
            |r| r.identity.model_id = "../other".into(),
            |r| r.price_revision = "x".repeat(129),
            |r| r.price_revision = "two words".into(),
            |r| r.max_input_tokens = 0,
            |r| r.max_output_tokens = 0,
            |r| r.max_cost_nusd = 0,
            |r| {
                r.input_nusd_per_token = 0;
                r.cache_write_nusd_per_token = 0;
                r.cache_read_nusd_per_token = 0;
                r.output_nusd_per_token = 0;
            },
        ];
        for change in changes {
            let mut r = reservation();
            change(&mut r);
            assert_eq!(r.reserved_nusd(14), None);
            assert_eq!(r.settle(None), None);
        }
    }

    #[test]
    fn all_four_rates_are_required_and_unknown_fields_fail_closed() {
        let encoded = serde_json::to_value(reservation()).unwrap();
        let decode = serde_json::from_value::<CallReservation>;
        assert_eq!(decode(encoded.clone()).unwrap(), reservation());
        for key in [
            "input_nusd_per_token",
            "output_nusd_per_token",
            "cache_read_nusd_per_token",
            "cache_write_nusd_per_token",
        ] {
            let mut row = encoded.clone();
            row.as_object_mut().unwrap().remove(key);
            assert!(decode(row).is_err());
        }
        let mut extra = encoded;
        extra["unknown"] = serde_json::json!(1);
        assert!(decode(extra).is_err());
    }

    #[test]
    fn settles_inclusive_cache_counts_and_prices_unknown_cache_conservatively() {
        let r = reservation();
        let mut u = usage(10, 4);
        u.reasoning_tokens = Some(3);
        u.cache_read_tokens = Some(2);
        u.cache_write_tokens = Some(1);
        assert_eq!(
            r.settle(Some(&u)),
            Some(CallSettlement {
                charged_nusd: 7 * 3 + 2 + 5 + 4 * 7,
                usage_uncertain: false,
                cache_estimated: false,
                overrun: false,
            })
        );
        for (read, write) in [(None, Some(1)), (Some(2), None), (None, None)] {
            let mut partial = usage(6, 2);
            partial.cache_read_tokens = read;
            partial.cache_write_tokens = write;
            let debit = r.settle(Some(&partial)).unwrap();
            assert_eq!(debit.charged_nusd, 44);
            assert!(debit.cache_estimated);
        }
    }

    #[test]
    fn uncertain_usage_retains_the_reservation_but_never_caps_known_overruns() {
        let r = reservation();
        assert_eq!(r.settle(Some(&usage(0, 0))).unwrap().charged_nusd, 0);
        let mut missing = usage(1, 1);
        missing.prompt_tokens = None;
        let mut conflict = usage(1, 1);
        conflict.total_tokens = Some(3);
        let mut invalid_cache = usage(1, 1);
        invalid_cache.cache_read_tokens = Some(2);
        for report in [None, Some(&missing), Some(&conflict), Some(&invalid_cache)] {
            let debit = r.settle(report).unwrap();
            assert_eq!(debit.charged_nusd, 78);
            assert!(debit.usage_uncertain);
        }
        let mut excess = usage(30, 10);
        let debit = r.settle(Some(&excess)).unwrap();
        assert_eq!(debit.charged_nusd, 160);
        assert!(debit.overrun && !debit.usage_uncertain);
        excess.completion_tokens = None;
        let debit = r.settle(Some(&excess)).unwrap();
        assert_eq!(debit.charged_nusd, 90);
        assert!(debit.overrun && debit.usage_uncertain);
    }

    #[test]
    fn reported_subsets_bound_uncertain_overruns_without_double_charging_totals() {
        let r = reservation();
        let mut u = usage(1, 2);
        u.cache_write_tokens = Some(30);
        let debit = r.settle(Some(&u)).unwrap();
        assert_eq!(debit.charged_nusd, 30 * 5 + 2 * 7);
        assert!(debit.overrun && debit.usage_uncertain && debit.cache_estimated);
        u.prompt_tokens = None;
        assert_eq!(r.settle(Some(&u)).unwrap().charged_nusd, 164);
        u.cache_write_tokens = Some(0);
        u.cache_read_tokens = Some(30);
        let read = r.settle(Some(&u)).unwrap();
        assert_eq!(read.charged_nusd, 78);
        assert!(read.overrun);
        u.cache_write_tokens = Some(30);
        u.cache_read_tokens = Some(0);
        u.completion_tokens = None;
        u.reasoning_tokens = Some(20);
        let debit = r.settle(Some(&u)).unwrap();
        assert_eq!(debit.charged_nusd, 30 * 5 + 20 * 7);
        assert!(debit.overrun && debit.usage_uncertain);
        u.total_tokens = Some(50);
        // The total already covers these subsets. Keep the conservative
        // unknown-direction estimate, without adding subsets a second time.
        assert_eq!(r.settle(Some(&u)).unwrap().charged_nusd, 50 * 7);
        u.reasoning_tokens = Some(u64::MAX);
        assert!(r.settle(Some(&u)).is_none());
    }

    #[test]
    fn total_prices_the_missing_direction_without_claiming_measured_usage() {
        let r = reservation();
        for (input, output, charge) in [(Some(10), None, 730), (None, Some(10), 370)] {
            let mut u = usage(0, 0);
            u.prompt_tokens = input;
            u.completion_tokens = output;
            u.total_tokens = Some(110);
            let debit = r.settle(Some(&u)).unwrap();
            assert_eq!(debit.charged_nusd, charge);
            assert!(debit.overrun && debit.usage_uncertain);
        }
        let mut u = usage(0, 4);
        u.prompt_tokens = None;
        u.total_tokens = Some(104);
        u.cache_write_tokens = None;
        let debit = r.settle(Some(&u)).unwrap();
        assert_eq!(debit.charged_nusd, 528);
        assert!(debit.overrun && debit.usage_uncertain && debit.cache_estimated);
    }

    #[test]
    fn only_unallocated_tokens_use_the_highest_rate_and_lower_totals_never_discount() {
        let r = reservation();
        for (input, output, total, charge) in [
            (None, None, 110, 770),
            (Some(10), Some(4), 114, 758),
            (Some(30), Some(10), 5, 160),
            (Some(30), None, 5, 90),
        ] {
            let mut u = usage(0, 0);
            u.prompt_tokens = input;
            u.completion_tokens = output;
            u.total_tokens = Some(total);
            let debit = r.settle(Some(&u)).unwrap();
            assert_eq!(debit.charged_nusd, charge);
            assert!(debit.overrun && debit.usage_uncertain);
        }
        let mut cheaper_output = r;
        cheaper_output.output_nusd_per_token = 2;
        let mut u = usage(1, 1);
        u.total_tokens = Some(22);
        assert_eq!(cheaper_output.settle(Some(&u)).unwrap().charged_nusd, 105);
    }

    #[test]
    fn token_overruns_are_independent_of_the_reservation_floor() {
        let r = reservation();
        let mut u = usage(10, 4);
        u.total_tokens = Some(14);
        let exact = r.settle(Some(&u)).unwrap();
        assert_eq!(exact.charged_nusd, 58);
        assert!(!exact.overrun && !exact.usage_uncertain);
        u.total_tokens = Some(15);
        let excess = r.settle(Some(&u)).unwrap();
        assert_eq!(excess.charged_nusd, 78);
        assert!(excess.overrun && excess.usage_uncertain);

        let mut partial = usage(1, 0);
        partial.completion_tokens = None;
        partial.total_tokens = Some(6);
        let inferred = r.settle(Some(&partial)).unwrap();
        assert_eq!(inferred.charged_nusd, 78);
        assert!(inferred.overrun && inferred.usage_uncertain);
    }

    #[test]
    fn inferred_and_unallocated_costs_reject_overflow() {
        let r = reservation();
        let mut u = usage(0, 0);
        u.total_tokens = Some(u64::MAX / 7 + 1);
        u.completion_tokens = None;
        assert_eq!(r.settle(Some(&u)), None);
        u.prompt_tokens = None;
        assert_eq!(r.settle(Some(&u)), None);
        // The surplus product fits, but adding the known input charge does not.
        u.prompt_tokens = Some(1);
        u.completion_tokens = Some(0);
        assert_eq!(r.settle(Some(&u)), None);
    }

    #[test]
    fn token_and_cost_arithmetic_never_wraps() {
        let mut r = reservation();
        r.max_cost_nusd = u64::MAX;
        r.max_input_tokens = u64::MAX;
        assert_eq!(r.reserved_nusd(u64::MAX), None);
        r.max_input_tokens = u64::MAX / 5 + 1;
        assert_eq!(r.reserved_nusd(u64::MAX), None);
        r.max_input_tokens -= 1;
        assert_eq!(r.reserved_nusd(u64::MAX), None);
        let r = reservation();
        assert_eq!(r.settle(Some(&usage(u64::MAX, 1))), None);
        assert_eq!(r.settle(Some(&usage(0, u64::MAX))), None);
        assert_eq!(r.settle(Some(&usage(u64::MAX / 3, 1))), None);
    }
}
