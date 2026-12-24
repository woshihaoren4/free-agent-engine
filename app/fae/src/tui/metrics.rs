use fae_agent::protocol::ExecutionMetrics;
use unicode_width::UnicodeWidthStr;

fn thousands(tokens: u64, lower_bound: bool) -> String {
    let units = u128::from(tokens);
    let hundredths = (units + if lower_bound { 0 } else { 5 }) / 10;
    if hundredths == 0 && units != 0 && !lower_bound {
        return "<0.01k".into();
    }
    let whole = hundredths / 100;
    match hundredths % 100 {
        0 => format!("{whole}k"),
        fraction if fraction % 10 == 0 => format!("{whole}.{}k", fraction / 10),
        fraction => format!("{whole}.{fraction:02}k"),
    }
}

pub(super) fn lines(metrics: &ExecutionMetrics, width: u16) -> Vec<String> {
    let usage = match metrics.usage {
        Some(usage) if usage.complete => thousands(usage.total_tokens, false),
        Some(usage) => format!("≥{} (partial)", thousands(usage.total_tokens, true)),
        None => "N/A".into(),
    };
    let context = match metrics.next_context_tokens {
        Some(tokens) => {
            let share = match metrics.max_context_tokens.filter(|max| *max != 0) {
                Some(max) => {
                    let max = u128::from(max);
                    let tenths = (u128::from(tokens) * 1_000 + max / 2) / max;
                    format!("{}.{:01}%", tenths / 10, tenths % 10)
                }
                None => "N/A".into(),
            };
            format!("~{} ({share})", thousands(tokens, false))
        }
        None => "N/A".into(),
    };
    let width = usize::from(width);
    let wide = format!("Turn usage: {usage}    Context: {context}");
    let narrow = format!("Turn {usage} · Ctx {context}");
    if wide.width() <= width {
        vec![wide]
    } else if narrow.width() <= width {
        vec![narrow]
    } else {
        let turn = format!("Turn {usage}");
        let ctx = format!("Ctx {context}");
        if turn.width() <= width && ctx.width() <= width {
            vec![turn, ctx]
        } else {
            let usage = usage.strip_suffix(" (partial)").unwrap_or(&usage);
            let turn = format!("Turn {usage}");
            vec![
                if turn.width() <= width {
                    turn
                } else {
                    usage.into()
                },
                if ctx.width() <= width { ctx } else { context },
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fae_agent::ExecutionUsage;

    #[test]
    fn reports_provider_totals_and_uses_raw_context_for_percentage() {
        let mut metrics = ExecutionMetrics {
            usage: Some(ExecutionUsage {
                total_tokens: 18_429,
                complete: true,
                ..Default::default()
            }),
            next_context_tokens: Some(6_349),
            max_context_tokens: Some(128_000),
        };
        assert_eq!(
            lines(&metrics, 80),
            ["Turn usage: 18.43k    Context: ~6.35k (5.0%)"]
        );
        metrics.usage.as_mut().unwrap().complete = false;
        metrics.next_context_tokens = Some(1_004);
        metrics.max_context_tokens = Some(1_000);
        assert_eq!(
            lines(&metrics, 22),
            ["Turn ≥18.42k (partial)", "Ctx ~1k (100.4%)"]
        );
        metrics.max_context_tokens = None;
        metrics.usage = None;
        assert_eq!(
            lines(&metrics, 80),
            ["Turn usage: N/A    Context: ~1k (N/A)"]
        );
    }
}
