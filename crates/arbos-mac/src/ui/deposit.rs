//! Settings → Credits › Add credits: pay for credits by sending TAO to the relay's deposit
//! address (`GET /me/credits/deposit`). The relay credits whoever linked the sending wallet.
//!
//! This module is the pure half (what the rows say, when to ask again); `profiles/me.rs`
//! draws them with the pane kit and `Shell::ensure_deposit_poll` runs the loop.

use std::time::Duration;

use crate::model::Deposit;

/// How often the open page asks again while [`should_poll`] says so.
pub const POLL_MS: u64 = 5_000;
/// How long after the address was copied the page keeps asking: the time to send from a
/// wallet and for the relay to see the block.
pub const AFTER_COPY: Duration = Duration::from_secs(180);

/// A price shown beside a typed amount is read again once it is this old (the relay's own
/// quote is at most a minute old when read).
pub const QUOTE_MAX_AGE: Duration = Duration::from_secs(60);

/// Where a deposit stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Waiting,
    Credited,
    Held,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Waiting => "Waiting for the network",
            Status::Credited => "Credited",
            Status::Held => "Held for review",
        }
    }
}

/// Credited wins: a held deposit a person granted is credited.
pub fn status(d: &Deposit) -> Status {
    match (d.credited_at, d.held) {
        (Some(_), _) => Status::Credited,
        (None, true) => Status::Held,
        (None, false) => Status::Waiting,
    }
}

/// rao → "0.25 τ", exact (no float).
pub fn tao(rao: i64) -> String {
    arbos_wallet::format_tao(rao.max(0) as u128)
}

/// "$77.13": what a deposit was credited as.
pub fn usd(usd: f64) -> String {
    format!("${usd:.2}")
}

/// What the typed TAO amount is worth at the relay's quote: "≈ $9.26". None without a quote
/// or without an amount that reads as TAO, so no number is ever made up.
pub fn usd_estimate(amount: &str, tao_usd: Option<f64>) -> Option<String> {
    let rao = arbos_wallet::parse_tao(amount).ok()?;
    let value = rao as f64 / 1e9 * tao_usd?;
    value.is_finite().then(|| format!("≈ {}", usd(value)))
}

/// "5Grwva…GKutQY": the linked wallet, short enough for a row's value.
pub fn short_address(address: &str) -> String {
    let chars: Vec<char> = address.chars().collect();
    if chars.len() <= 14 {
        return address.to_string();
    }
    let (head, tail) = (&chars[..6], &chars[chars.len() - 6..]);
    format!(
        "{}…{}",
        head.iter().collect::<String>(),
        tail.iter().collect::<String>()
    )
}

/// Ask the relay again on this tick? Only while a deposit is waiting for the network, for
/// [`AFTER_COPY`] after the address was copied (`copied_ago`), or when a conversion is on
/// screen at a price [`QUOTE_MAX_AGE`] old (`shown_quote_age`: none when no conversion is
/// shown). An open page with none of these asks nothing.
pub fn should_poll(
    deposits: &[Deposit],
    copied_ago: Option<Duration>,
    shown_quote_age: Option<Duration>,
) -> bool {
    deposits.iter().any(|d| status(d) == Status::Waiting)
        || copied_ago.is_some_and(|ago| ago < AFTER_COPY)
        || shown_quote_age.is_some_and(|age| age >= QUOTE_MAX_AGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deposit(credited_at: Option<i64>, held: bool) -> Deposit {
        Deposit {
            block: 1,
            rao: 1_000_000_000,
            usd: credited_at.map(|_| 308.5),
            credited_at,
            held,
        }
    }

    #[test]
    fn a_deposit_is_waiting_until_credited_and_held_when_above_the_cap() {
        assert_eq!(status(&deposit(None, false)), Status::Waiting);
        assert_eq!(status(&deposit(Some(1), false)), Status::Credited);
        assert_eq!(status(&deposit(None, true)), Status::Held);
        assert_eq!(
            status(&deposit(Some(1), true)),
            Status::Credited,
            "granted by hand"
        );
        assert_eq!(Status::Waiting.label(), "Waiting for the network");
        assert_eq!(Status::Credited.label(), "Credited");
        assert_eq!(Status::Held.label(), "Held for review");
    }

    #[test]
    fn rao_reads_as_exact_tao() {
        assert_eq!(tao(1_000_000_000), "1 τ");
        assert_eq!(tao(250_000_000), "0.25 τ");
        assert_eq!(tao(1), "0.000000001 τ");
        assert_eq!(tao(40_000_000_000), "40 τ");
        assert_eq!(tao(1_234_567_891), "1.234567891 τ");
        assert_eq!(tao(0), "0 τ");
        assert_eq!(
            tao(-5),
            "0 τ",
            "a negative amount from the relay is not shown"
        );
    }

    #[test]
    fn the_typed_amount_is_converted_only_with_a_quote_and_a_real_amount() {
        assert_eq!(
            usd_estimate("0.03", Some(308.67)).as_deref(),
            Some("≈ $9.26")
        );
        assert_eq!(
            usd_estimate(" 1 ", Some(308.5)).as_deref(),
            Some("≈ $308.50")
        );
        assert_eq!(
            usd_estimate("2.5", Some(100.0)).as_deref(),
            Some("≈ $250.00")
        );
        assert_eq!(usd_estimate("0.03", None), None, "no quote, no number");
        for not_an_amount in ["", "0", "abc", "-1", "1,5", "1.0000000001", "1e3"] {
            assert_eq!(
                usd_estimate(not_an_amount, Some(308.5)),
                None,
                "{not_an_amount:?}"
            );
        }
        assert_eq!(usd(77.129), "$77.13");
    }

    #[test]
    fn a_long_address_is_shortened_from_both_ends() {
        assert_eq!(
            short_address("5GrwvaEF5zXb26Fz9rcQpDWS57CtERHpNehXCPcNoHGKutQY"),
            "5Grwva…GKutQY"
        );
        assert_eq!(short_address("short"), "short");
    }

    #[test]
    fn the_page_asks_again_only_while_waiting_or_soon_after_a_copy() {
        let waiting = [deposit(Some(1), false), deposit(None, false)];
        let settled = [deposit(Some(1), false), deposit(None, true)];
        assert!(should_poll(&waiting, None, None));
        assert!(
            !should_poll(&settled, None, None),
            "held and credited do not move"
        );
        assert!(!should_poll(&[], None, None));
        assert!(should_poll(&[], Some(Duration::ZERO), None));
        assert!(should_poll(&settled, Some(Duration::from_secs(179)), None));
        assert!(
            !should_poll(&settled, Some(AFTER_COPY), None),
            "three minutes, then quiet"
        );
        assert!(
            !should_poll(&[], None, Some(Duration::from_secs(59))),
            "a fresh price beside the amount is left alone"
        );
        assert!(
            should_poll(&[], None, Some(QUOTE_MAX_AGE)),
            "a price shown at a minute old is read again"
        );
    }
}
