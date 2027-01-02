// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_core::llm::{
    Currency, LongContextPricing, ModelPricing, MoneyAmount, ProviderInstanceId, ReportedCost,
    RequestUsage,
};

use super::{
    SideRequestKind, SideRequestUsageEntry, UsageAccountingEntry, fold_session_accounting,
};

fn multi_modality_pricing(version: &str, currency: Currency, input_rate: i128) -> ModelPricing {
    ModelPricing {
        currency,
        price_version: version.to_owned(),
        input_per_token: Some(MoneyAmount::from_picos(input_rate)),
        output_per_token: Some(MoneyAmount::from_picos(input_rate * 2)),
        cached_input_per_token: Some(MoneyAmount::from_picos(input_rate / 2)),
        cache_write_per_token: Some(MoneyAmount::from_picos(input_rate * 3)),
        audio_input_per_token: Some(MoneyAmount::from_picos(input_rate * 4)),
        image_input_per_token: Some(MoneyAmount::from_picos(input_rate * 5)),
        cached_audio_input_per_token: Some(MoneyAmount::from_picos(input_rate)),
        cached_image_input_per_token: Some(MoneyAmount::from_picos(input_rate * 2)),
        audio_output_per_token: Some(MoneyAmount::from_picos(input_rate * 6)),
        per_request: None,
        long_context: Some(LongContextPricing {
            boundary_tokens: 200_000,
            input_per_token: Some(MoneyAmount::from_picos(input_rate * 2)),
            output_per_token: Some(MoneyAmount::from_picos(input_rate * 4)),
            cached_input_per_token: Some(MoneyAmount::from_picos(input_rate)),
            cache_write_per_token: None,
        }),
    }
}

#[test]
fn fold_session_accounting_separates_context_gauge_from_side_requests_and_carves_modalities()
-> Result<(), Box<dyn std::error::Error>> {
    let prov = ProviderInstanceId::parse("native-main")?;
    let pricing_v1 = multi_modality_pricing("v1", Currency::Usd, 10);

    let conv_usage = UsageAccountingEntry {
        provider_instance_id: Some(prov.clone()),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 1_000,
            output_tokens: 200,
            cached_input: Some(300),
            audio_input: Some(100),
            image_input: Some(100),
            cached_audio_input: Some(40),
            cached_image_input: Some(60),
            audio_output: Some(50),
            history_characters: Some(4_000),
            price_version: Some(String::from("v1")),
            ..RequestUsage::default()
        },
    };
    let compaction_side = SideRequestUsageEntry {
        kind: SideRequestKind::CompactionSummary,
        provider_instance_id: Some(prov.clone()),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 5_000,
            output_tokens: 400,
            history_characters: Some(50_000),
            price_version: Some(String::from("v1")),
            ..RequestUsage::default()
        },
    };
    let title_side = SideRequestUsageEntry {
        kind: SideRequestKind::TitleGeneration,
        provider_instance_id: Some(prov),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 100,
            output_tokens: 20,
            reported_cost: Some(ReportedCost {
                currency: Currency::Eur,
                amount: MoneyAmount::from_picos(999),
            }),
            ..RequestUsage::default()
        },
    };

    let snap = fold_session_accounting(
        8_000,
        &[conv_usage],
        &[compaction_side, title_side],
        |_prov, _model, version| (version == Some("v1")).then(|| pricing_v1.clone()),
        Some(1_000_000),
        Some(200_000),
    );

    assert_eq!(snap.context_usage.last_input_tokens, Some(1_000));
    assert_eq!(snap.context_usage.last_history_characters, Some(4_000));
    assert_eq!(snap.context_usage.estimated_tokens, Some(2_000));
    assert_eq!(snap.context_usage.compaction_threshold, Some(200_000));
    assert_eq!(snap.conversational_request_count, 1);
    assert_eq!(snap.side_request_count, 2);
    assert!(!snap.session_spend.incomplete);

    let expected_conv_input: i128 = 600 * 10 + 200 * 5 + 60 * 40 + 40 * 10 + 40 * 50 + 60 * 20;
    let expected_conv_output: i128 = 150 * 20 + 50 * 60;
    let expected_compaction: i128 = 5_000 * 10 + 400 * 20;
    let expected_usd =
        MoneyAmount::from_picos(expected_conv_input + expected_conv_output + expected_compaction);
    assert_eq!(
        snap.session_spend.by_currency,
        BTreeMap::from([
            (Currency::Usd, expected_usd),
            (Currency::Eur, MoneyAmount::from_picos(999)),
        ])
    );
    Ok(())
}

#[test]
fn fold_session_accounting_prefers_reported_cost_and_honors_pinned_price_version()
-> Result<(), Box<dyn std::error::Error>> {
    let prov = ProviderInstanceId::parse("openrouter-main")?;
    let pricing_v1 = multi_modality_pricing("v1", Currency::Usd, 10);
    let pricing_v2 = multi_modality_pricing("v2", Currency::Usd, 99);

    let reported_entry = UsageAccountingEntry {
        provider_instance_id: Some(prov.clone()),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            reported_cost: Some(ReportedCost {
                currency: Currency::Credits,
                amount: MoneyAmount::from_picos(42_000),
            }),
            price_version: Some(String::from("stale-version")),
            ..RequestUsage::default()
        },
    };
    let pinned_v1 = UsageAccountingEntry {
        provider_instance_id: Some(prov.clone()),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 100,
            output_tokens: 50,
            price_version: Some(String::from("v1")),
            ..RequestUsage::default()
        },
    };
    let mismatched_version = UsageAccountingEntry {
        provider_instance_id: Some(prov),
        model_id: Some(String::from("m1")),
        usage: RequestUsage {
            input_tokens: 100,
            output_tokens: 50,
            price_version: Some(String::from("v0-missing")),
            ..RequestUsage::default()
        },
    };

    let stable = fold_session_accounting(
        2_000,
        &[reported_entry.clone(), pinned_v1.clone()],
        &[],
        |_prov, _model, version| match version {
            Some("v1") => Some(pricing_v1.clone()),
            _ => Some(pricing_v2.clone()),
        },
        None,
        None,
    );
    assert!(!stable.session_spend.incomplete);
    assert_eq!(stable.context_usage.estimated_tokens, None);
    assert_eq!(
        stable.session_spend.by_currency,
        BTreeMap::from([
            (Currency::Usd, MoneyAmount::from_picos(100 * 10 + 50 * 20)),
            (Currency::Credits, MoneyAmount::from_picos(42_000)),
        ])
    );

    let with_mismatch = fold_session_accounting(
        2_000,
        &[reported_entry, pinned_v1, mismatched_version],
        &[],
        |_prov, _model, version| match version {
            Some("v1") => Some(pricing_v1.clone()),
            _ => Some(pricing_v2.clone()),
        },
        None,
        None,
    );
    assert!(with_mismatch.session_spend.incomplete);
    Ok(())
}

#[test]
fn fold_session_accounting_marks_underdetermined_modality_splits_incomplete()
-> Result<(), Box<dyn std::error::Error>> {
    let prov = ProviderInstanceId::parse("native-audio")?;
    let pricing = multi_modality_pricing("v1", Currency::Usd, 10);

    let underdetermined = UsageAccountingEntry {
        provider_instance_id: Some(prov),
        model_id: Some(String::from("m-audio")),
        usage: RequestUsage {
            input_tokens: 1_000,
            output_tokens: 100,
            cached_input: Some(200),
            audio_input: Some(300),
            cached_audio_input: None,
            history_characters: Some(3_000),
            price_version: Some(String::from("v1")),
            ..RequestUsage::default()
        },
    };

    let snap = fold_session_accounting(
        3_000,
        &[underdetermined],
        &[],
        |_, _, _| Some(pricing.clone()),
        Some(128_000),
        None,
    );
    assert!(snap.session_spend.incomplete);
    assert_eq!(
        snap.session_spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(100 * 20))
    );
    assert_eq!(snap.context_usage.estimated_tokens, Some(1_000));
    Ok(())
}

#[test]
fn side_requests_never_calibrate_context_gauge_when_no_conversational_usage_exists() {
    let side_only = SideRequestUsageEntry {
        kind: SideRequestKind::SystemOneDecision,
        provider_instance_id: None,
        model_id: None,
        usage: RequestUsage {
            input_tokens: 500,
            output_tokens: 20,
            history_characters: Some(2_000),
            reported_cost: Some(ReportedCost {
                currency: Currency::Usd,
                amount: MoneyAmount::from_picos(500),
            }),
            ..RequestUsage::default()
        },
    };

    let snap = fold_session_accounting(
        10_000,
        &[],
        &[side_only],
        |_, _, _| None,
        Some(200_000),
        None,
    );
    assert_eq!(snap.context_usage.estimated_tokens, None);
    assert_eq!(snap.context_usage.last_input_tokens, None);
    assert_eq!(snap.context_usage.last_history_characters, None);
    assert_eq!(
        snap.session_spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(500))
    );
    assert!(!snap.session_spend.incomplete);
}
