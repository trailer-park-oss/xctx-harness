//! What a model is and what it costs: the catalog facts shown in the `/model` picker and
//! `/status`, and the running total of tokens and dollars a session has used.

use hypo_core::ui;
use pi_ai::{Model, Usage};

/// Tokens and dollars used so far. The cost is the provider's billed figure when it reports
/// one, otherwise pi-ai's estimate from the catalog price; a provider with no price adds 0.
#[derive(Clone, Copy, Default)]
pub struct Spent {
    pub calls: u32,
    /// All prompt tokens, cached ones included.
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub cost: f64,
}

impl Spent {
    pub fn add(&mut self, usage: &Usage) {
        self.calls += 1;
        self.input += usage.input + usage.cache_read + usage.cache_write;
        self.cached += usage.cache_read;
        self.output += usage.output;
        self.cost += usage.cost.total;
    }

    /// Share of prompt tokens served from the provider's cache, 0-100.
    pub fn hit_percent(&self) -> u64 {
        (self.cached * 100).checked_div(self.input).unwrap_or(0)
    }

    /// What was used since `earlier`, a copy of these totals taken before.
    pub fn since(&self, earlier: &Spent) -> Spent {
        Spent {
            calls: self.calls - earlier.calls,
            input: self.input - earlier.input,
            cached: self.cached - earlier.cached,
            output: self.output - earlier.output,
            cost: self.cost - earlier.cost,
        }
    }

    /// ` · 12.4k in · 340 out · $0.0123`, or nothing when no model call happened.
    /// An unpriced model says that cost is unavailable instead of silently omitting it.
    pub fn summary(&self, priced: bool) -> String {
        if self.calls == 0 {
            return String::new();
        }
        let mut text = format!(" · {} in · {} out", short(self.input), short(self.output));
        if self.cost > 0.0 {
            text.push_str(&format!(" · {}", money(self.cost)));
        } else if !priced {
            text.push_str(" · cost unavailable");
        }
        text
    }
}

/// `200000` as `200k`, `1000000` as `1M`.
pub(crate) fn short(tokens: u64) -> String {
    let (value, suffix) = match tokens {
        1_000_000.. => (tokens as f64 / 1e6, "M"),
        1_000.. => (tokens as f64 / 1e3, "k"),
        _ => return tokens.to_string(),
    };
    format!("{}{suffix}", trim_zeros(format!("{value:.1}")))
}

/// A price in dollars per million tokens: `3`, `0.075`.
fn rate(dollars: f64) -> String {
    trim_zeros(format!("{dollars:.3}"))
}

/// `$0.0123` below ten cents, where a turn's cost needs the digits; `$1.50` above.
pub(crate) fn money(dollars: f64) -> String {
    if dollars >= 0.1 {
        format!("${dollars:.2}")
    } else {
        format!("${dollars:.4}")
    }
}

/// Drops trailing zeros after a decimal point; `number` always has one.
fn trim_zeros(number: String) -> String {
    number
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

pub(crate) fn priced(model: &Model) -> bool {
    model.cost.input > 0.0 || model.cost.output > 0.0
}

/// The picker note for one model: `✓ 200k · $5/$25`. Omits redundant display names
/// and omits pricing when a provider does not publish token rates.
pub fn note(model: &Model, connected: bool, current: bool) -> String {
    let mut parts = Vec::with_capacity(3);
    parts.push(short(model.context_window));
    if priced(model) {
        parts.push(format!(
            "${}/${}",
            rate(model.cost.input),
            rate(model.cost.output)
        ));
    }
    if current {
        parts.push("current".to_owned());
    }
    format!("{}{}", if connected { "✓ " } else { "" }, parts.join(" · "),)
}

/// The lines of `/status` and `harness status`: the model, and the session's usage when
/// there is a session (`spent`).
pub fn view(model: &Model, connected: bool, spent: Option<&Spent>) -> Vec<String> {
    let cost = &model.cost;
    let price = if priced(model) {
        let mut price = format!("${} in · ${} out", rate(cost.input), rate(cost.output));
        for (label, dollars) in [
            ("cache read", cost.cache_read),
            ("cache write", cost.cache_write),
        ] {
            if dollars > 0.0 {
                price.push_str(&format!(" · ${} {label}", rate(dollars)));
            }
        }
        price.push_str(" per million tokens");
        price
    } else {
        "no price listed".to_owned()
    };
    let mut input = model.input.join(", ");
    if model.reasoning {
        input.push_str(" · reasoning");
    }
    let used = spent.map(|spent| {
        if spent.calls == 0 {
            return "nothing yet".to_owned();
        }
        let mut used = format!(
            "{} model call{} · {} in ({} cached, {}% hit) · {} out",
            spent.calls,
            if spent.calls == 1 { "" } else { "s" },
            short(spent.input),
            short(spent.cached),
            spent.hit_percent(),
            short(spent.output),
        );
        if spent.cost > 0.0 {
            used.push_str(&format!(" · {}", money(spent.cost)));
        } else if !priced(model) {
            used.push_str(" · cost unavailable");
        }
        used
    });
    let mut rows = vec![
        (
            "Model",
            format!("{}/{} · {}", model.provider, model.id, model.name),
        ),
        (
            "Account",
            if connected {
                "✓ connected".to_owned()
            } else {
                "not signed in: /login or /key".to_owned()
            },
        ),
        (
            "Context",
            format!(
                "{} tokens · up to {} output",
                short(model.context_window),
                short(model.max_tokens)
            ),
        ),
        ("Input", input),
        ("Price", price),
    ];
    rows.extend(used.map(|used| ("Session", used)));
    rows.into_iter()
        .map(|(label, value)| format!("  {} {value}", ui::dim(&ui::pad(label, 8))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_percent_is_cached_share_of_input() {
        let spent = Spent { input: 200, cached: 150, ..Spent::default() };
        assert_eq!(spent.hit_percent(), 75);
        assert_eq!(Spent::default().hit_percent(), 0);
    }

    #[test]
    fn numbers_drop_trailing_zeros() {
        assert_eq!(short(200_000), "200k");
        assert_eq!(short(1_000_000), "1M");
        assert_eq!(short(1_500), "1.5k");
        assert_eq!(short(950), "950");
        assert_eq!(rate(3.0), "3");
        assert_eq!(rate(0.075), "0.075");
        assert_eq!(rate(15.0), "15");
        assert_eq!(money(0.0123), "$0.0123");
        assert_eq!(money(1.5), "$1.50");
    }

    #[test]
    fn the_turn_summary_counts_only_new_usage_and_hides_a_zero_cost() {
        let usage = |input, output, total| Usage {
            input,
            output,
            cost: pi_ai::Cost {
                total,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut spent = Spent::default();
        spent.add(&usage(1_000, 100, 0.5));
        let before = spent;
        assert_eq!(spent.since(&before).summary(true), "");
        spent.add(&usage(2_000, 300, 0.0));
        assert_eq!(
            spent.since(&before).summary(false),
            " · 2k in · 300 out · cost unavailable"
        );
        spent.add(&usage(4_000, 50, 0.25));
        assert_eq!(
            spent.since(&before).summary(true),
            " · 6k in · 350 out · $0.25"
        );
    }
}
