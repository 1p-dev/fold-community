//! Provider token count normalisation and deterministic fallback estimates.

/// Provider-reported usage fields. Providers may omit some or all counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportedTokenUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

/// Normalised counts persisted for one successful provider call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NormalizedTokenUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub estimated: bool,
}

/// Estimate tokens deterministically as one token per four UTF-8 bytes, rounded up.
///
/// This deliberately simple fallback is provider-neutral, stable across restarts, and does not
/// expose model or provider identity. Provider-reported counts always take precedence.
pub fn estimate_tokens(text: &str) -> i64 {
    if text.is_empty() {
        0
    } else {
        ((text.len() as i64).saturating_add(3)) / 4
    }
}

/// Resolve partial provider usage, deriving missing components from a consistent reported total
/// where possible and otherwise using the deterministic estimate. The persisted total is always
/// normalised to input plus output, including when a provider reports an inconsistent total.
pub fn normalize_token_usage(
    estimated_input_tokens: i64,
    estimated_output_tokens: i64,
    reported: ReportedTokenUsage,
) -> NormalizedTokenUsage {
    let reported_input = non_negative(reported.input_tokens);
    let reported_output = non_negative(reported.output_tokens);
    let reported_total = non_negative(reported.total_tokens);

    let (input_tokens, input_estimated) = match (reported_input, reported_output, reported_total) {
        (Some(input), _, _) => (input, false),
        (None, Some(output), Some(total)) if total >= output => (total - output, false),
        (None, None, Some(total)) if estimated_output_tokens == 0 => (total, false),
        _ => (estimated_input_tokens.max(0), true),
    };

    let (output_tokens, output_estimated) = match (reported_output, reported_input, reported_total)
    {
        (Some(output), _, _) => (output, false),
        (None, Some(input), Some(total)) if total >= input => (total - input, false),
        (None, None, Some(_)) if estimated_output_tokens == 0 => (0, false),
        _ => (estimated_output_tokens.max(0), true),
    };

    NormalizedTokenUsage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens.saturating_add(output_tokens),
        estimated: input_estimated || output_estimated,
    }
}

fn non_negative(value: Option<i64>) -> Option<i64> {
    value.filter(|value| *value >= 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_is_deterministic_and_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("abcde"), estimate_tokens("abcde"));
    }

    #[test]
    fn reported_components_win_and_inconsistent_total_is_normalised() {
        let usage = normalize_token_usage(
            999,
            999,
            ReportedTokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
                total_tokens: Some(999),
            },
        );

        assert_eq!(
            usage,
            NormalizedTokenUsage {
                input_tokens: 10,
                output_tokens: 4,
                total_tokens: 14,
                estimated: false,
            }
        );
    }

    #[test]
    fn consistent_total_can_supply_a_missing_component() {
        let usage = normalize_token_usage(
            999,
            999,
            ReportedTokenUsage {
                input_tokens: Some(10),
                output_tokens: None,
                total_tokens: Some(14),
            },
        );

        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.total_tokens, 14);
        assert!(!usage.estimated);
    }

    #[test]
    fn absent_usage_uses_documented_estimates() {
        let usage = normalize_token_usage(12, 3, ReportedTokenUsage::default());

        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.total_tokens, 15);
        assert!(usage.estimated);
    }

    #[test]
    fn total_only_semantic_usage_is_treated_as_input() {
        let usage = normalize_token_usage(
            99,
            0,
            ReportedTokenUsage {
                input_tokens: None,
                output_tokens: None,
                total_tokens: Some(17),
            },
        );

        assert_eq!(usage.input_tokens, 17);
        assert_eq!(usage.output_tokens, 0);
        assert_eq!(usage.total_tokens, 17);
        assert!(!usage.estimated);
    }
}
