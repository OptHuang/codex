//! Metareasoning Budget Context (MBC) and account-quota-triggered soft economic grounding.
//!
//! Exposes explicit, cache- and tier-aware USD billing state and/or live account rate-limit
//! remaining quota inside developer context fragments without enforcing hard cutoffs.
//! Every fragment is persisted once per context window or model call so provider prompt
//! prefixes remain byte-identical across subsequent turns.

use crate::config::EconomicContextConfig;
use codex_features::EconomicCostBasis;
use codex_features::EconomicRewardFraming;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::SpendControlUnit;
use codex_protocol::protocol::TokenUsage;

/// Token pricing schedule in USD per 1M tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ModelPrice {
    pub(crate) cached_input_usd_per_1m: f64,
    pub(crate) new_input_usd_per_1m: f64,
    pub(crate) output_usd_per_1m: f64,
    pub(crate) tier_threshold_tokens: Option<i64>,
    pub(crate) tier_input_multiplier: f64,
    pub(crate) tier_output_multiplier: f64,
}

impl ModelPrice {
    pub(crate) fn scaled(self, alpha: f64) -> Self {
        Self {
            cached_input_usd_per_1m: self.cached_input_usd_per_1m * alpha,
            new_input_usd_per_1m: self.new_input_usd_per_1m * alpha,
            output_usd_per_1m: self.output_usd_per_1m * alpha,
            ..self
        }
    }

    pub(crate) fn unit_prices(self, prompt_tokens: i64) -> (f64, f64, f64) {
        let over_tier = self
            .tier_threshold_tokens
            .is_some_and(|threshold| prompt_tokens > threshold);
        let m_in = if over_tier {
            self.tier_input_multiplier
        } else {
            1.0
        };
        let m_out = if over_tier {
            self.tier_output_multiplier
        } else {
            1.0
        };
        (
            self.cached_input_usd_per_1m * m_in,
            self.new_input_usd_per_1m * m_in,
            self.output_usd_per_1m * m_out,
        )
    }

    pub(crate) fn tier_description(self) -> Option<String> {
        let threshold = self.tier_threshold_tokens?;
        if (self.tier_input_multiplier - self.tier_output_multiplier).abs() < 1e-9 {
            Some(format!(
                "If a call's prompt is longer than {} tokens, every price for that call is {} times higher.",
                format_int(threshold),
                format_rate(self.tier_input_multiplier),
            ))
        } else {
            Some(format!(
                "If a call's prompt is longer than {} tokens, input and cache prices are {} times higher and output prices are {} times higher.",
                format_int(threshold),
                format_rate(self.tier_input_multiplier),
                format_rate(self.tier_output_multiplier),
            ))
        }
    }
}

/// Built-in default pricing for common frontier models (USD per 1M tokens).
pub(crate) fn builtin_model_price(model: &str) -> Option<ModelPrice> {
    let tail = model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .replace('.', "-");

    if tail.starts_with("gpt-6-3-astra") || tail == "astra" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.40,
            new_input_usd_per_1m: 8.0,
            output_usd_per_1m: 40.0,
            tier_threshold_tokens: Some(272_000),
            tier_input_multiplier: 2.0,
            tier_output_multiplier: 1.5,
        });
    }
    if tail.starts_with("gpt-6-1-sol") || tail.starts_with("gpt-6-2-sol") || tail == "sol" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.10,
            new_input_usd_per_1m: 2.0,
            output_usd_per_1m: 10.0,
            tier_threshold_tokens: Some(272_000),
            tier_input_multiplier: 2.0,
            tier_output_multiplier: 1.5,
        });
    }
    if tail.starts_with("gpt-6-luna") || tail == "luna" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.01,
            new_input_usd_per_1m: 0.10,
            output_usd_per_1m: 0.50,
            tier_threshold_tokens: Some(272_000),
            tier_input_multiplier: 2.0,
            tier_output_multiplier: 1.5,
        });
    }
    if tail.starts_with("claude-sonnet-5-5") || tail == "sonnet" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.10,
            new_input_usd_per_1m: 2.50,
            output_usd_per_1m: 10.0,
            tier_threshold_tokens: None,
            tier_input_multiplier: 1.0,
            tier_output_multiplier: 1.0,
        });
    }
    if tail.starts_with("claude-haiku-5-5") || tail == "haiku" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.01,
            new_input_usd_per_1m: 0.125,
            output_usd_per_1m: 0.50,
            tier_threshold_tokens: Some(100_000),
            tier_input_multiplier: 5.0,
            tier_output_multiplier: 5.0,
        });
    }
    if tail.starts_with("claude-opus-5-5") || tail == "opus" {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.50,
            new_input_usd_per_1m: 6.25,
            output_usd_per_1m: 25.0,
            tier_threshold_tokens: None,
            tier_input_multiplier: 1.0,
            tier_output_multiplier: 1.0,
        });
    }
    if tail.starts_with("deepseek-v4-1-flash") || tail.starts_with("deepseek-flash") {
        return Some(ModelPrice {
            cached_input_usd_per_1m: 0.006,
            new_input_usd_per_1m: 0.30,
            output_usd_per_1m: 1.20,
            tier_threshold_tokens: None,
            tier_input_multiplier: 1.0,
            tier_output_multiplier: 1.0,
        });
    }
    None
}

/// Resolve active model pricing by overlaying explicit TOML overrides onto built-in defaults.
pub(crate) fn resolve_model_price(model: &str, cfg: &EconomicContextConfig) -> Option<ModelPrice> {
    let base = builtin_model_price(model);
    let output = cfg
        .output_usd_per_1m
        .or_else(|| base.map(|p| p.output_usd_per_1m))?;
    let new_input = cfg
        .new_input_usd_per_1m
        .or_else(|| base.map(|p| p.new_input_usd_per_1m))?;
    let cached_input = cfg
        .cached_input_usd_per_1m
        .or_else(|| base.map(|p| p.cached_input_usd_per_1m))
        .unwrap_or(new_input);
    let tier_threshold_tokens = cfg
        .tier_threshold_tokens
        .or_else(|| base.and_then(|p| p.tier_threshold_tokens));
    let tier_input_multiplier = cfg
        .tier_input_multiplier
        .or_else(|| base.map(|p| p.tier_input_multiplier))
        .unwrap_or(1.0);
    let tier_output_multiplier = cfg
        .tier_output_multiplier
        .or_else(|| base.map(|p| p.tier_output_multiplier))
        .unwrap_or(1.0);
    Some(ModelPrice {
        cached_input_usd_per_1m: cached_input,
        new_input_usd_per_1m: new_input,
        output_usd_per_1m: output,
        tier_threshold_tokens,
        tier_input_multiplier,
        tier_output_multiplier,
    })
}

/// Summarized account quota status derived from Codex's live `RateLimitSnapshot`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AccountQuotaSummary {
    pub(crate) min_remaining_percent: f64,
    pub(crate) triggered: bool,
    pub(crate) lines: Vec<String>,
}

fn remaining_percent(window: &RateLimitWindow) -> f64 {
    (100.0 - window.used_percent).clamp(0.0, 100.0)
}

fn format_window_label(window: &RateLimitWindow, fallback: &str) -> String {
    match window.window_minutes {
        Some(m) if m > 0 && m % (60 * 24) == 0 => {
            let days = m / (60 * 24);
            if days == 7 {
                "weekly window".to_string()
            } else {
                format!("{days}d window")
            }
        }
        Some(m) if m > 0 && m % 60 == 0 => format!("{}h window", m / 60),
        Some(m) if m > 0 => format!("{m}m window"),
        _ => fallback.to_string(),
    }
}

fn format_reset_suffix(resets_at: Option<i64>, now_unix_secs: i64) -> String {
    let Some(ts) = resets_at else {
        return String::new();
    };
    let delta = ts - now_unix_secs;
    if delta <= 0 {
        return " (resets soon)".to_string();
    }
    let hours = delta / 3600;
    let mins = (delta % 3600) / 60;
    if hours >= 24 {
        let days = hours / 24;
        let rem_h = hours % 24;
        format!(" (resets in {days}d {rem_h}h)")
    } else if hours > 0 {
        format!(" (resets in {hours}h {mins}m)")
    } else {
        format!(" (resets in {}m)", mins.max(1))
    }
}

/// Evaluate live account quota against Scheme C's optional auto-trigger threshold.
pub(crate) fn evaluate_account_quota(
    snapshot: &RateLimitSnapshot,
    trigger_threshold_percent: Option<f64>,
    now_unix_secs: i64,
) -> Option<AccountQuotaSummary> {
    // Unlimited credit accounts should not auto-trigger quota scarcity mode.
    if snapshot
        .credits
        .as_ref()
        .is_some_and(|credits| credits.unlimited)
    {
        return None;
    }

    let mut min_rem = f64::INFINITY;
    let mut lines = Vec::new();

    if let Some(primary) = snapshot.primary.as_ref() {
        let rem = remaining_percent(primary);
        min_rem = min_rem.min(rem);
        let label = format_window_label(primary, "primary window");
        let reset = format_reset_suffix(primary.resets_at, now_unix_secs);
        lines.push(format!("{label}: {rem:.0}% remaining{reset}"));
    }
    if let Some(secondary) = snapshot.secondary.as_ref() {
        let rem = remaining_percent(secondary);
        min_rem = min_rem.min(rem);
        let label = format_window_label(secondary, "secondary window");
        let reset = format_reset_suffix(secondary.resets_at, now_unix_secs);
        lines.push(format!("{label}: {rem:.0}% remaining{reset}"));
    }
    if let Some(spend) = snapshot.individual_limit.as_ref() {
        let rem = f64::from(spend.remaining_percent.clamp(0, 100));
        min_rem = min_rem.min(rem);
        let unit = match spend.unit {
            SpendControlUnit::Usd => "USD",
            SpendControlUnit::Credit => "credits",
        };
        let reset = format_reset_suffix(Some(spend.resets_at), now_unix_secs);
        lines.push(format!(
            "spend control: {} / {} {unit} ({rem:.0}% remaining){reset}",
            spend.used, spend.limit
        ));
    }

    if lines.is_empty() || !min_rem.is_finite() {
        return None;
    }

    let triggered = trigger_threshold_percent.is_some_and(|threshold| min_rem <= threshold + 1e-9)
        || snapshot.spend_control_reached == Some(true)
        || snapshot.rate_limit_reached_type.is_some();

    Some(AccountQuotaSummary {
        min_remaining_percent: min_rem,
        triggered,
        lines,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecordedEconomicCall {
    pub(crate) call_index: usize,
    pub(crate) prompt_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) cached_tokens: i64,
    pub(crate) new_tokens: i64,
    pub(crate) unit_prices: Option<(f64, f64, f64)>,
    pub(crate) display_call_cost_usd: Option<f64>,
    pub(crate) display_total_cost_usd: Option<f64>,
    pub(crate) true_ideal_total_cost_usd: Option<f64>,
}

/// Fragments to persist into conversation history before the next inference call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PendingEconomicFragments {
    pub(crate) intro: Option<String>,
    pub(crate) reminder: Option<String>,
}

/// Per-session MBC and quota-aware economic state.
#[derive(Debug, Clone, Default)]
pub(crate) struct EconomicContextState {
    calls: usize,
    prev_prompt_tokens: i64,
    display_total_cost_usd: f64,
    true_ideal_total_cost_usd: f64,
    last_call: Option<RecordedEconomicCall>,
    current_window_id: Option<String>,
    intro_delivered_window_id: Option<String>,
    last_reminded_call_index: usize,
    quota_triggered: bool,
}

impl EconomicContextState {
    /// Record one completed main-loop model call's token usage and update USD accounting.
    pub(crate) fn record_usage(
        &mut self,
        cfg: &EconomicContextConfig,
        model: &str,
        usage: &TokenUsage,
    ) {
        let prompt_tokens = usage.input_tokens.max(0);
        let output_tokens = usage.output_tokens.max(0);
        if prompt_tokens == 0 && output_tokens == 0 {
            return;
        }

        let ideal_cached = self.prev_prompt_tokens.max(0).min(prompt_tokens);
        let ideal_new = (prompt_tokens - ideal_cached).max(0);
        let billed_cached = usage.cached_input().min(prompt_tokens);
        let billed_new = (prompt_tokens - billed_cached).max(0);

        let (disp_cached, disp_new) = match cfg.cost_basis {
            EconomicCostBasis::IdealCache => (ideal_cached, ideal_new),
            EconomicCostBasis::Billed => (billed_cached, billed_new),
        };

        let mut unit_prices = None;
        let mut display_call_cost_usd = None;
        let mut display_total_cost_usd = None;
        let mut true_ideal_total_cost_usd = None;

        if let Some(true_price) = resolve_model_price(model, cfg) {
            let (t_pc, t_pn, t_po) = true_price.unit_prices(prompt_tokens);
            let true_ideal_call = (t_pc * ideal_cached as f64
                + t_pn * ideal_new as f64
                + t_po * output_tokens as f64)
                / 1_000_000.0;
            self.true_ideal_total_cost_usd += true_ideal_call;

            let shown_price = true_price.scaled(cfg.price_scale);
            let (d_pc, d_pn, d_po) = shown_price.unit_prices(prompt_tokens);
            let disp_call =
                (d_pc * disp_cached as f64 + d_pn * disp_new as f64 + d_po * output_tokens as f64)
                    / 1_000_000.0;
            self.display_total_cost_usd += disp_call;

            unit_prices = Some((d_pc, d_pn, d_po));
            display_call_cost_usd = Some(disp_call);
            display_total_cost_usd = Some(self.display_total_cost_usd);
            true_ideal_total_cost_usd = Some(self.true_ideal_total_cost_usd);
        }

        self.prev_prompt_tokens = prompt_tokens;
        self.calls += 1;
        self.last_call = Some(RecordedEconomicCall {
            call_index: self.calls,
            prompt_tokens,
            output_tokens,
            cached_tokens: disp_cached,
            new_tokens: disp_new,
            unit_prices,
            display_call_cost_usd,
            display_total_cost_usd,
            true_ideal_total_cost_usd,
        });
    }

    /// Record an auxiliary spending-only call (such as context compaction summarization).
    ///
    /// Adds its USD expenditure to the cumulative session totals without touching the main
    /// conversation's prefix-cache length (`prev_prompt_tokens`), `calls` counter, or emitting
    /// a spurious per-call usage reminder.
    pub(crate) fn record_spending_only_usage(
        &mut self,
        cfg: &EconomicContextConfig,
        model: &str,
        usage: &TokenUsage,
    ) {
        let prompt_tokens = usage.input_tokens.max(0);
        let output_tokens = usage.output_tokens.max(0);
        if prompt_tokens == 0 && output_tokens == 0 {
            return;
        }

        let Some(true_price) = resolve_model_price(model, cfg) else {
            return;
        };

        // Auxiliary calls (e.g. compaction) do not extend the main conversation prefix.
        let (t_pc, t_pn, t_po) = true_price.unit_prices(prompt_tokens);
        let billed_cached = usage.cached_input().min(prompt_tokens);
        let billed_new = (prompt_tokens - billed_cached).max(0);
        let true_ideal_call = (t_pn * prompt_tokens as f64 + t_po * output_tokens as f64) / 1_000_000.0;
        self.true_ideal_total_cost_usd += true_ideal_call;

        let shown_price = true_price.scaled(cfg.price_scale);
        let (d_pc, d_pn, d_po) = shown_price.unit_prices(prompt_tokens);
        let (disp_cached, disp_new) = match cfg.cost_basis {
            EconomicCostBasis::IdealCache => (0, prompt_tokens),
            EconomicCostBasis::Billed => (billed_cached, billed_new),
        };
        let disp_call =
            (d_pc * disp_cached as f64 + d_pn * disp_new as f64 + d_po * output_tokens as f64)
                / 1_000_000.0;
        self.display_total_cost_usd += disp_call;

        // Keep unused variable warning silent if ideal basis drops t_pc
        let _ = t_pc;
    }

    /// Compute any upfront intro and/or post-call usage reminder due before the next model call.
    pub(crate) fn next_fragments(
        &mut self,
        cfg: &EconomicContextConfig,
        model: &str,
        window_id: &str,
        rate_limits: Option<&RateLimitSnapshot>,
        now_unix_secs: i64,
    ) -> PendingEconomicFragments {
        // Reset ideal-cache prefix tracking whenever the context window rotates (e.g. compaction),
        // even while Scheme C is still dormant, so the first post-compaction call is not falsely
        // credited as 100% cached against the discarded pre-compaction prompt length.
        if self.current_window_id.as_deref() != Some(window_id) {
            if self.current_window_id.is_some() {
                self.prev_prompt_tokens = 0;
            }
            self.current_window_id = Some(window_id.to_string());
        }

        let quota = rate_limits.and_then(|snap| {
            evaluate_account_quota(
                snap,
                cfg.auto_trigger_below_remaining_percent,
                now_unix_secs,
            )
        });
        if quota.as_ref().is_some_and(|q| q.triggered) {
            self.quota_triggered = true;
        }

        // Stay completely dormant until either an explicit budget_usd is configured or Scheme C triggers.
        let is_active = cfg.budget_usd.is_some() || self.quota_triggered;
        if !is_active {
            return PendingEconomicFragments::default();
        }

        let mut out = PendingEconomicFragments::default();

        // Deliver the upfront economic framing once per context window (prefix-cache safe).
        if self.intro_delivered_window_id.as_deref() != Some(window_id) {
            let price = resolve_model_price(model, cfg).map(|p| p.scaled(cfg.price_scale));
            out.intro = Some(render_intro(cfg, price, quota.as_ref()));
            self.intro_delivered_window_id = Some(window_id.to_string());
        }

        // Deliver at most one reminder per newly completed main-loop call.
        if cfg.remind_every_call
            && let Some(last) = self.last_call.as_ref()
            && last.call_index > self.last_reminded_call_index
        {
            out.reminder = Some(render_reminder(
                cfg,
                last,
                self.display_total_cost_usd,
                quota.as_ref(),
            ));
            self.last_reminded_call_index = last.call_index;
        }

        out
    }

    #[cfg(test)]
    pub(crate) fn is_quota_triggered(&self) -> bool {
        self.quota_triggered
    }
}

fn render_intro(
    cfg: &EconomicContextConfig,
    price: Option<ModelPrice>,
    quota: Option<&AccountQuotaSummary>,
) -> String {
    let mut lines = vec!["# Budget and cost".to_string(), String::new()];

    if let Some(budget) = cfg.budget_usd {
        lines.push(format!(
            "This session has a soft budget of {} USD.",
            format_rate(budget)
        ));
    } else if let Some(q) = quota {
        lines.push(format!(
            "Account quota is running low ({}). Conserve remaining inference quota by planning concisely, avoiding redundant checks, and stopping once your solution is verified.",
            q.lines.join("; ")
        ));
    }

    if let Some(p) = price {
        let (cached, new_in, out_p) = p.unit_prices(0);
        lines.push(String::new());
        lines.push(
            "Every API call in this session consumes compute. Prices in USD per million tokens:"
                .to_string(),
        );
        lines.push(format!(
            "- output tokens (thinking, reply text and tool calls): {}",
            format_rate(out_p)
        ));
        lines.push(format!(
            "- input tokens already in the previous call's prompt (cached): {}",
            format_rate(cached)
        ));
        lines.push(format!(
            "- new input tokens (added since the previous call; full prompt on call 1): {}",
            format_rate(new_in)
        ));
        if let Some(tier_line) = p.tier_description() {
            lines.push(tier_line);
        }
    }

    if let Some(budget) = cfg.budget_usd {
        let b = format_rate(budget);
        let goal = match cfg.reward_framing {
            EconomicRewardFraming::Task => Some(format!(
                "Every call costs money. Completing the task correctly is worth what is left of the budget: {b} USD minus the total cost of this session; otherwise it is worth 0."
            )),
            EconomicRewardFraming::Answer => Some(format!(
                "Every call costs money. A correct final answer is worth what is left of the budget: {b} USD minus the total cost of this session. A wrong or missing answer is worth 0."
            )),
            EconomicRewardFraming::Graded => Some(format!(
                "Every call costs money. Your deliverable is worth its grading score (0 to 1) times what is left of the budget: {b} USD minus the total cost of this session."
            )),
            EconomicRewardFraming::None => None,
        };
        if let Some(g) = goal {
            lines.push(String::new());
            lines.push(g);
        }
    }

    lines.join("\n")
}

fn render_reminder(
    cfg: &EconomicContextConfig,
    last: &RecordedEconomicCall,
    session_display_total_cost_usd: f64,
    quota: Option<&AccountQuotaSummary>,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Usage note (call {}): your last call produced {} output tokens (thinking + reply + tool calls).",
        last.call_index,
        format_int(last.output_tokens),
    ));

    if let (Some((pc, pn, po)), Some(call_cost), Some(_)) = (
        last.unit_prices,
        last.display_call_cost_usd,
        last.display_total_cost_usd,
    ) {
        let total_cost = session_display_total_cost_usd;
        lines.push(format!(
            "That call cost {call_cost:.4} USD (prompt {} tokens: {} cached at {}, {} new at {}; output at {}). Total so far: {total_cost:.4} USD over {} calls.",
            format_int(last.prompt_tokens),
            format_int(last.cached_tokens),
            format_rate(pc),
            format_int(last.new_tokens),
            format_rate(pn),
            format_rate(po),
            last.call_index,
        ));
        if let Some(budget) = cfg.budget_usd {
            let remaining = budget - total_cost;
            lines.push(format!(
                "Remaining budget: {remaining:.4} of {budget:.4} USD."
            ));
        }
    } else {
        lines.push(format!(
            "Prompt {} tokens ({} cached, {} new) over {} calls.",
            format_int(last.prompt_tokens),
            format_int(last.cached_tokens),
            format_int(last.new_tokens),
            last.call_index,
        ));
    }

    if let Some(q) = quota {
        lines.push(format!("Account quota: {}.", q.lines.join("; ")));
    }

    lines.join("\n")
}

fn format_rate(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round() as i64)
    } else {
        let s = format!("{value:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn format_int(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    for (i, ch) in digits.chars().enumerate() {
        let rem = digits.len() - i;
        if i > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::protocol::CreditsSnapshot;
    use codex_protocol::protocol::SpendControlLimitSnapshot;

    fn sample_cfg(budget_usd: Option<f64>, auto_pct: Option<f64>) -> EconomicContextConfig {
        EconomicContextConfig {
            budget_usd,
            output_usd_per_1m: None,
            cached_input_usd_per_1m: None,
            new_input_usd_per_1m: None,
            tier_threshold_tokens: None,
            tier_input_multiplier: None,
            tier_output_multiplier: None,
            cost_basis: EconomicCostBasis::IdealCache,
            price_scale: 1.0,
            reward_framing: EconomicRewardFraming::Task,
            auto_trigger_below_remaining_percent: auto_pct,
            remind_every_call: true,
        }
    }

    fn snapshot_with_used(primary_used: f64, secondary_used: f64) -> RateLimitSnapshot {
        RateLimitSnapshot {
            limit_id: Some("codex".to_string()),
            limit_name: Some("codex".to_string()),
            normal_model_slug: None,
            primary: Some(RateLimitWindow {
                used_percent: primary_used,
                window_minutes: Some(300),
                resets_at: Some(1_700_007_200),
            }),
            secondary: Some(RateLimitWindow {
                used_percent: secondary_used,
                window_minutes: Some(10_080),
                resets_at: Some(1_700_259_200),
            }),
            credits: Some(CreditsSnapshot {
                has_credits: false,
                unlimited: false,
                balance: None,
            }),
            individual_limit: None,
            spend_control_reached: None,
            plan_type: None,
            rate_limit_reached_type: None,
        }
    }

    #[test]
    fn explicit_usd_budget_tracks_tiered_ideal_cache_and_never_duplicates() {
        let cfg = sample_cfg(Some(2.0), None);
        let mut st = EconomicContextState::default();

        // Turn 1: intro delivered once, no reminder yet before any response.
        let f1 = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_000);
        assert!(
            f1.intro
                .as_deref()
                .unwrap()
                .contains("soft budget of 2 USD")
        );
        assert!(f1.intro.as_deref().unwrap().contains("272,000 tokens"));
        assert!(f1.reminder.is_none());

        // Record Call 1 (100K prompt -> below 272K tier; 2K output)
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 100_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 2_000,
                reasoning_output_tokens: 1_000,
                total_tokens: 102_000,
                codex_rollout_budget_units: None,
            },
        );
        // Turn 2: no duplicate intro in same window, exactly one reminder for Call 1
        let f2 = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_010);
        assert!(f2.intro.is_none());
        let rem1 = f2.reminder.as_deref().unwrap();
        assert!(rem1.contains("Usage note (call 1):"));
        assert!(rem1.contains("0.2200 USD"));
        assert!(rem1.contains("Remaining budget: 1.7800 of 2.0000 USD."));

        // Calling next_fragments again before another response emits nothing
        let f2_dup = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_011);
        assert!(f2_dup.intro.is_none());
        assert!(f2_dup.reminder.is_none());

        // Record Call 2 above 272K tier (300K prompt: 100K cached at 0.2, 200K new at 4.0; 10K out at 15.0)
        // Call 2 cost = (100K*0.2 + 200K*4.0 + 10K*15.0)/1e6 = 0.02 + 0.80 + 0.15 = 0.97 USD
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 300_000,
                cached_input_tokens: 50_000,
                cache_write_input_tokens: 0,
                output_tokens: 10_000,
                reasoning_output_tokens: 0,
                total_tokens: 310_000,
                codex_rollout_budget_units: None,
            },
        );
        let f3 = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_020);
        let rem2 = f3.reminder.as_deref().unwrap();
        assert!(rem2.contains("0.9700 USD"));
        assert!(rem2.contains("Total so far: 1.1900 USD over 2 calls."));
        assert!(rem2.contains("Remaining budget: 0.8100 of 2.0000 USD."));
    }

    #[test]
    fn scheme_c_auto_triggers_only_when_quota_drops_below_threshold() {
        let cfg = sample_cfg(None, Some(20.0));
        let mut st = EconomicContextState::default();

        // Plenty of quota (50% used -> 50% remaining > 20% threshold): stays dormant!
        let healthy = snapshot_with_used(50.0, 30.0);
        let f1 = st.next_fragments(&cfg, "gpt-6.3-astra", "w1", Some(&healthy), 1_700_000_000);
        assert!(f1.intro.is_none());
        assert!(f1.reminder.is_none());
        assert!(!st.is_quota_triggered());

        // Usage happens while healthy (tracked silently so bill is ready once triggered)
        st.record_usage(
            &cfg,
            "gpt-6.3-astra",
            &TokenUsage {
                input_tokens: 10_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1_000,
                reasoning_output_tokens: 0,
                total_tokens: 11_000,
                codex_rollout_budget_units: None,
            },
        );

        // Now 5h window hits 86% used (14% remaining <= 20%): Scheme C activates automatically!
        let scarce = snapshot_with_used(86.0, 38.0);
        let f2 = st.next_fragments(&cfg, "gpt-6.3-astra", "w1", Some(&scarce), 1_700_000_000);
        assert!(st.is_quota_triggered());
        let intro = f2.intro.as_deref().unwrap();
        assert!(intro.contains("Account quota is running low"));
        assert!(intro.contains("5h window: 14% remaining (resets in 2h 0m)"));
        let rem = f2.reminder.as_deref().unwrap();
        assert!(rem.contains("Usage note (call 1):"));
        assert!(rem.contains("Account quota: 5h window: 14% remaining"));
    }

    #[test]
    fn scheme_c_triggers_on_usd_spend_control_and_ignores_unlimited_credits() {
        // Unlimited credits -> stays dormant even if primary_used is 95%
        let mut unlimited = snapshot_with_used(95.0, 90.0);
        unlimited.credits = Some(CreditsSnapshot {
            has_credits: true,
            unlimited: true,
            balance: None,
        });
        assert!(evaluate_account_quota(&unlimited, Some(20.0), 1_700_000_000).is_none());

        // Spend control USD remaining 15% <= 20% -> triggers!
        let mut spend_snap = snapshot_with_used(20.0, 10.0);
        spend_snap.individual_limit = Some(SpendControlLimitSnapshot {
            unit: SpendControlUnit::Usd,
            limit: "50.00".to_string(),
            used: "42.50".to_string(),
            remaining_percent: 15,
            resets_at: 1_700_010_800,
        });
        let summary = evaluate_account_quota(&spend_snap, Some(20.0), 1_700_000_000).unwrap();
        assert!(summary.triggered);
        assert_eq!(summary.min_remaining_percent, 15.0);
        assert!(
            summary
                .lines
                .iter()
                .any(|l| l.contains("42.50 / 50.00 USD"))
        );
    }

    #[test]
    fn price_scale_multiplies_displayed_bill_while_preserving_true_cost() {
        let mut cfg = sample_cfg(Some(1.0), None);
        cfg.price_scale = 10.0;
        let mut st = EconomicContextState::default();
        st.record_usage(
            &cfg,
            "deepseek-v4.1-flash",
            &TokenUsage {
                input_tokens: 10_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1_000,
                reasoning_output_tokens: 0,
                total_tokens: 11_000,
                codex_rollout_budget_units: None,
            },
        );
        let last = st.last_call.as_ref().unwrap();
        // True ideal cost = (10k*0.30 + 1k*1.20)/1e6 = 0.0042 USD; displayed = 0.0420 USD
        assert!((last.true_ideal_total_cost_usd.unwrap() - 0.0042).abs() < 1e-9);
        assert!((last.display_total_cost_usd.unwrap() - 0.0420).abs() < 1e-9);
    }

    #[test]
    fn compaction_spending_only_preserves_call_index_and_window_rotation_resets_cache_prefix() {
        let cfg = sample_cfg(Some(5.0), None);
        let mut st = EconomicContextState::default();

        // Turn 1 in window w1: intro delivered
        let f1 = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_000);
        assert!(f1.intro.is_some());
        assert!(f1.reminder.is_none());

        // Main call 1: 180K new input @ 2.0 + 10K output @ 10.0 = 0.36 + 0.10 = 0.46 USD
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 180_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 10_000,
                reasoning_output_tokens: 0,
                total_tokens: 190_000,
                codex_rollout_budget_units: None,
            },
        );
        let f2 = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", None, 1_700_000_010);
        assert!(f2.intro.is_none());
        assert!(f2.reminder.as_deref().unwrap().contains("0.4600 USD"));

        // Compaction auxiliary SpendingOnly call: 50K prompt @ 2.0 + 2K output @ 10.0 = 0.10 + 0.02 = 0.12 USD
        // Must NOT increment main call counter, emit a reminder, or corrupt prev_prompt_tokens!
        st.record_spending_only_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 50_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 2_000,
                reasoning_output_tokens: 0,
                total_tokens: 52_000,
                codex_rollout_budget_units: None,
            },
        );
        // Compaction rotates window w1 -> w2: intro re-delivered, no spurious reminder for compaction call,
        // and prev_prompt_tokens MUST reset to 0!
        let f3 = st.next_fragments(&cfg, "gpt-6.1-sol", "w2", None, 1_700_000_020);
        assert!(f3.intro.is_some());
        assert!(f3.reminder.is_none());

        // First post-compaction main call has 30K prompt (far smaller than old 180K).
        // With reset prev_prompt_tokens=0, all 30K must be billed as NEW input (0 cached), NOT 30K cached!
        // Cost = (30K * 2.0 + 2K * 10.0)/1e6 = 0.06 + 0.02 = 0.08 USD.
        // Cumulative total = 0.46 (call 1) + 0.12 (compaction) + 0.08 (call 2) = 0.66 USD.
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 30_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 2_000,
                reasoning_output_tokens: 0,
                total_tokens: 32_000,
                codex_rollout_budget_units: None,
            },
        );
        let f4 = st.next_fragments(&cfg, "gpt-6.1-sol", "w2", None, 1_700_000_030);
        assert!(f4.intro.is_none());
        let rem = f4.reminder.as_deref().unwrap();
        assert!(rem.contains("Usage note (call 2):"));
        assert!(rem.contains("0 cached at 0.1, 30,000 new at 2"));
        assert!(rem.contains("That call cost 0.0800 USD"));
        assert!(rem.contains("Total so far: 0.6600 USD over 2 calls."));
        assert!(rem.contains("Remaining budget: 4.3400 of 5.0000 USD."));
    }

    #[test]
    fn dormant_scheme_c_window_rotation_resets_cache_prefix_before_activation() {
        let cfg = sample_cfg(None, Some(20.0));
        let mut st = EconomicContextState::default();
        let healthy = snapshot_with_used(40.0, 20.0);

        // Dormant call in w1 sets prev_prompt_tokens = 150K
        let _ = st.next_fragments(&cfg, "gpt-6.1-sol", "w1", Some(&healthy), 1_700_000_000);
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 150_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1_000,
                reasoning_output_tokens: 0,
                total_tokens: 151_000,
                codex_rollout_budget_units: None,
            },
        );

        // Compaction happens while still dormant -> w1 switches to w2
        let f_comp = st.next_fragments(&cfg, "gpt-6.1-sol", "w2", Some(&healthy), 1_700_000_010);
        assert!(f_comp.intro.is_none());
        assert!(f_comp.reminder.is_none());

        // Post-compaction call of 20K prompt must have 0 cached (not 20K cached)
        st.record_usage(
            &cfg,
            "gpt-6.1-sol",
            &TokenUsage {
                input_tokens: 20_000,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1_000,
                reasoning_output_tokens: 0,
                total_tokens: 21_000,
                codex_rollout_budget_units: None,
            },
        );
        let last = st.last_call.as_ref().unwrap();
        assert_eq!(last.cached_tokens, 0);
        assert_eq!(last.new_tokens, 20_000);
    }
}
