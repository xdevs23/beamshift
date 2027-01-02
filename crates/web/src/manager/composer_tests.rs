// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, HarnessId, InvalidHarnessId,
    ManagerCatalogResponse, ManagerModelDto, MessageDeliveryMode, ReasoningEffortLevel,
    SendManagerMessageRequest,
};

use super::{
    ComposerSubmitLayout, KeyModifiers, PointerPrecision, composer_submit_layout,
    enter_sends_message, insert_newline_at_utf16_selection, is_newline_shortcut, is_steer_shortcut,
    model_trigger_aria_label, model_trigger_meta, model_trigger_title, resolve_active_model,
    steer_shortcut_label_for_platform,
};

fn test_model(
    harness: &HarnessId,
    id: &str,
    name: &str,
    provider: Option<&str>,
    context: Option<&str>,
    default_effort: ReasoningEffortLevel,
    supported_efforts: Vec<ReasoningEffortLevel>,
) -> ManagerModelDto {
    ManagerModelDto {
        id: id.to_owned(),
        name: name.to_owned(),
        harness: harness.clone(),
        provider: provider.map(str::to_owned),
        context: context.map(str::to_owned),
        default_effort,
        supported_efforts,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    }
}

#[test]
fn model_trigger_helpers_include_provider_and_context() -> Result<(), InvalidHarnessId> {
    assert_eq!(
        model_trigger_meta(Some("openrouter"), Some("1M")).as_deref(),
        Some("· openrouter · 1M")
    );
    assert_eq!(
        model_trigger_meta(Some("openrouter"), None).as_deref(),
        Some("· openrouter")
    );
    assert_eq!(
        model_trigger_meta(None, Some("1M")).as_deref(),
        Some("· 1M")
    );
    assert_eq!(model_trigger_meta(None, None), None);
    assert_eq!(model_trigger_meta(Some("   "), Some("")), None);

    let pi = HarnessId::parse("pi")?;
    let with_provider = test_model(
        &pi,
        "openrouter/minimax/minimax-m2.5",
        "MiniMax M2.5",
        Some("openrouter"),
        Some("1M"),
        ReasoningEffortLevel::High,
        vec![ReasoningEffortLevel::High],
    );
    assert_eq!(
        model_trigger_aria_label(Some(&with_provider)),
        "Select model: MiniMax M2.5 (openrouter)"
    );
    assert_eq!(
        model_trigger_title(Some(&with_provider)).as_deref(),
        Some("MiniMax M2.5 · openrouter · 1M")
    );

    let without_provider = test_model(
        &pi,
        "gemini-neon",
        "Gemini Neon",
        None,
        Some("1M"),
        ReasoningEffortLevel::Medium,
        vec![ReasoningEffortLevel::Medium],
    );
    assert_eq!(
        model_trigger_aria_label(Some(&without_provider)),
        "Select model: Gemini Neon"
    );
    assert_eq!(
        model_trigger_title(Some(&without_provider)).as_deref(),
        Some("Gemini Neon · 1M")
    );

    let minimal = test_model(
        &pi,
        "codex",
        "Codex",
        None,
        None,
        ReasoningEffortLevel::Medium,
        vec![ReasoningEffortLevel::Medium],
    );
    assert_eq!(
        model_trigger_title(Some(&minimal)).as_deref(),
        Some("Codex")
    );
    assert_eq!(model_trigger_aria_label(None), "Select model");
    assert_eq!(model_trigger_title(None), None);
    Ok(())
}

#[test]
fn resolves_custom_model_slug_with_harness_derived_efforts() -> Result<(), InvalidHarnessId> {
    let cc = HarnessId::parse("cc")?;
    let efforts = vec![
        ReasoningEffortLevel::Low,
        ReasoningEffortLevel::Medium,
        ReasoningEffortLevel::High,
    ];
    let catalog = ManagerCatalogResponse {
        harnesses: Vec::new(),
        models: vec![test_model(
            &cc,
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            None,
            Some("200k"),
            ReasoningEffortLevel::High,
            efforts.clone(),
        )],
        discovering_harnesses: Vec::new(),
        discovery_statuses: Vec::new(),
        enforce_allowlist: false,
        disabled_models: Vec::new(),
    };

    let custom = resolve_active_model(
        Some(&catalog),
        Some(&cc),
        "deepseek/deepseek-v4.1-flash-1214",
    );
    assert_eq!(
        custom,
        Some(test_model(
            &cc,
            "deepseek/deepseek-v4.1-flash-1214",
            "deepseek/deepseek-v4.1-flash-1214",
            None,
            None,
            ReasoningEffortLevel::High,
            efforts
        ))
    );

    let without_catalog =
        resolve_active_model(None, Some(&cc), "deepseek/deepseek-v4.1-flash-1214");
    assert_eq!(
        without_catalog,
        Some(test_model(
            &cc,
            "deepseek/deepseek-v4.1-flash-1214",
            "deepseek/deepseek-v4.1-flash-1214",
            None,
            None,
            CUSTOM_MODEL_DEFAULT_EFFORT,
            CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec(),
        ))
    );

    assert_eq!(resolve_active_model(Some(&catalog), Some(&cc), ""), None);
    assert_eq!(
        resolve_active_model(Some(&catalog), Some(&cc), "bad slug"),
        None
    );
    assert_eq!(
        resolve_active_model(Some(&catalog), None, "deepseek/deepseek-v4.1-flash-1214"),
        None
    );
    Ok(())
}

#[test]
fn steer_shortcut_matches_alt_m_and_macos_option_m_code() {
    assert!(is_steer_shortcut("m", "KeyM", KeyModifiers::ALT));
    assert!(is_steer_shortcut("M", "KeyM", KeyModifiers::ALT));
    assert!(is_steer_shortcut("µ", "KeyM", KeyModifiers::ALT));
    assert!(is_steer_shortcut("m", "", KeyModifiers::ALT));
    assert!(!is_steer_shortcut("m", "KeyM", KeyModifiers::default()));
    assert!(!is_steer_shortcut(
        "m",
        "KeyM",
        KeyModifiers::ALT.union(KeyModifiers::CTRL)
    ));
    assert!(!is_steer_shortcut(
        "m",
        "KeyM",
        KeyModifiers::ALT.union(KeyModifiers::META)
    ));
    assert!(!is_steer_shortcut("Enter", "Enter", KeyModifiers::ALT));
}

#[test]
fn composer_submit_layout_switches_between_idle_stop_only_and_queue_steer() {
    assert_eq!(
        composer_submit_layout(false, false),
        ComposerSubmitLayout::IdleSend
    );
    assert_eq!(
        composer_submit_layout(false, true),
        ComposerSubmitLayout::IdleSend
    );
    assert_eq!(
        composer_submit_layout(true, false),
        ComposerSubmitLayout::RunningStopOnly
    );
    assert_eq!(
        composer_submit_layout(true, true),
        ComposerSubmitLayout::RunningQueueAndSteer
    );
}

#[test]
fn send_manager_message_request_serializes_queue_and_steer_modes() -> Result<(), serde_json::Error>
{
    let queue_req = SendManagerMessageRequest {
        conversation_id: Some(7),
        content: String::from("after turn"),
        attachment_ids: Vec::new(),
        harness: None,
        model: None,
        reasoning_effort: None,
        delivery_mode: MessageDeliveryMode::Queue,
        draft_target_id: None,
        draft_revision: None,
    };
    let steer_req = SendManagerMessageRequest {
        delivery_mode: MessageDeliveryMode::Steer,
        ..queue_req.clone()
    };
    assert!(serde_json::to_string(&queue_req)?.contains(r#""delivery_mode":"queue""#));
    assert!(serde_json::to_string(&steer_req)?.contains(r#""delivery_mode":"steer""#));
    Ok(())
}

#[test]
fn steer_shortcut_label_formats_macos_and_other_platforms() {
    assert_eq!(steer_shortcut_label_for_platform("MacIntel", ""), "⌥M");
    assert_eq!(
        steer_shortcut_label_for_platform("", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"),
        "⌥M"
    );
    assert_eq!(
        steer_shortcut_label_for_platform("Linux x86_64", "Mozilla/5.0 (X11; Linux x86_64)"),
        "Alt+M"
    );
    assert_eq!(steer_shortcut_label_for_platform("Win32", ""), "Alt+M");
}

#[test]
fn enter_send_disabled_on_coarse_pointer_and_modified_enter() {
    assert!(enter_sends_message(
        KeyModifiers::default(),
        PointerPrecision::Fine
    ));
    assert!(!enter_sends_message(
        KeyModifiers::default(),
        PointerPrecision::Coarse
    ));
    assert!(!enter_sends_message(
        KeyModifiers::SHIFT,
        PointerPrecision::Fine
    ));
    assert!(!enter_sends_message(
        KeyModifiers::CTRL,
        PointerPrecision::Fine
    ));
    assert!(!enter_sends_message(
        KeyModifiers::META,
        PointerPrecision::Fine
    ));
    assert!(!enter_sends_message(
        KeyModifiers::ALT,
        PointerPrecision::Fine
    ));
}

#[test]
fn ctrl_j_shortcut_matches_only_unmodified_ctrl_j() {
    assert!(is_newline_shortcut("j", "KeyJ", KeyModifiers::CTRL));
    assert!(is_newline_shortcut("J", "KeyJ", KeyModifiers::CTRL));
    assert!(is_newline_shortcut("\n", "KeyJ", KeyModifiers::CTRL));
    assert!(!is_newline_shortcut("j", "KeyJ", KeyModifiers::default()));
    assert!(!is_newline_shortcut(
        "j",
        "KeyJ",
        KeyModifiers::CTRL.union(KeyModifiers::META)
    ));
    assert!(!is_newline_shortcut(
        "j",
        "KeyJ",
        KeyModifiers::CTRL.union(KeyModifiers::ALT)
    ));
    assert!(!is_newline_shortcut(
        "j",
        "KeyJ",
        KeyModifiers::CTRL.union(KeyModifiers::SHIFT)
    ));
    assert!(!is_newline_shortcut("k", "KeyK", KeyModifiers::CTRL));
}

#[test]
fn insert_newline_at_utf16_selection_handles_caret_ranges_and_emojis() {
    assert_eq!(
        insert_newline_at_utf16_selection("", 0, 0),
        (String::from("\n"), 1)
    );
    assert_eq!(
        insert_newline_at_utf16_selection("hello world", 5, 5),
        (String::from("hello\n world"), 6)
    );
    assert_eq!(
        insert_newline_at_utf16_selection("hello world", 5, 6),
        (String::from("hello\nworld"), 6)
    );
    assert_eq!(
        insert_newline_at_utf16_selection("hello world", 11, 5),
        (String::from("hello\n"), 6)
    );
    assert_eq!(
        insert_newline_at_utf16_selection("hi 🚀 there", 5, 5),
        (String::from("hi 🚀\n there"), 6)
    );
    assert_eq!(
        insert_newline_at_utf16_selection("hi 🚀 there", 4, 6),
        (String::from("hi 🚀\nthere"), 6)
    );
}
