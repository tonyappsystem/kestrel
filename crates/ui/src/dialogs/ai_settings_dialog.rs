//! AI assistant settings dialog.
//!
//! The form logic lives in [`AiSettingsForm`], which has no GPUI dependency and can be tested
//! headlessly. The view binds those fields to the dialog widgets and persists the non-secret
//! config through the [`AiAssistant`] trait off the UI thread. The API key is masked and never
//! read back from the secret store; leaving it blank keeps the existing keyring entry.

use std::sync::Arc;

use anvil_core::{AiAssistant, AiConfig, CancellationToken, ToolCallingSupport};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogFooter, DialogId};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::{Tag, TagVariant};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::runtime;
use crate::state::AppServices;

/// Pure form state of the AI settings dialog.
#[derive(Clone, PartialEq, Eq)]
pub struct AiSettingsForm {
    /// Selected provider/backend.
    pub provider: anvil_core::AiProviderKind,
    /// Whether AI actions are enabled.
    pub enabled: bool,
    /// OpenAI-compatible endpoint base URL.
    pub endpoint_url: String,
    /// Model name.
    pub model: String,
    /// Local CLI command/binary path.
    pub command: String,
    /// New API key typed by the user. Blank keeps the existing keyring secret.
    pub api_key: String,
    /// When true, row values must never be sent to the AI model.
    pub never_send_row_values: bool,
    /// Whether redacted Copilot conversations are saved locally for later review.
    pub save_history: bool,
}

impl std::fmt::Debug for AiSettingsForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiSettingsForm")
            .field("provider", &self.provider)
            .field("enabled", &self.enabled)
            .field("endpoint_url", &self.endpoint_url)
            .field("model", &self.model)
            .field("command", &self.command)
            .field("never_send_row_values", &self.never_send_row_values)
            .field("save_history", &self.save_history)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl AiSettingsForm {
    /// Builds a form pre-filled from the persisted config, with an empty API key field.
    pub fn from_config(config: &AiConfig) -> Self {
        Self {
            provider: config.provider,
            enabled: config.enabled,
            endpoint_url: config.endpoint_url.clone(),
            model: config.model.clone(),
            command: config.command.clone(),
            api_key: String::new(),
            never_send_row_values: config.never_send_row_values,
            save_history: config.save_history,
        }
    }

    /// Validates the form and returns the config plus an optional new API key.
    pub fn build(&self) -> Result<(AiConfig, Option<String>), String> {
        let endpoint_url = self.endpoint_url.trim().trim_end_matches('/').to_string();
        let model = self.model.trim().to_string();
        let command = self.command.trim().to_string();
        let api_key = self.api_key.trim();

        match self.provider {
            anvil_core::AiProviderKind::OpenAiCompatible => {
                if endpoint_url.is_empty() {
                    return Err("Endpoint URL is required.".to_string());
                }
                if !(endpoint_url.starts_with("http://") || endpoint_url.starts_with("https://")) {
                    return Err("Endpoint URL must start with http:// or https://.".to_string());
                }
                if model.is_empty() {
                    return Err("Model name is required.".to_string());
                }
            }
            anvil_core::AiProviderKind::Codex
            | anvil_core::AiProviderKind::Claude
            | anvil_core::AiProviderKind::Gemini => {
                let effective = if command.is_empty() {
                    self.provider.default_command().to_string()
                } else {
                    command.clone()
                };
                if effective.is_empty() {
                    return Err("CLI command is required.".to_string());
                }
            }
        }

        Ok((
            AiConfig {
                provider: self.provider,
                endpoint_url,
                model,
                command,
                enabled: self.enabled,
                never_send_row_values: self.never_send_row_values,
                save_history: self.save_history,
                ..AiConfig::default()
            },
            (!api_key.is_empty()).then(|| api_key.to_string()),
        ))
    }
}

fn build_saved_config(
    current: &AiConfig,
    form: &AiSettingsForm,
    tool_calling: ToolCallingSupport,
) -> Result<(AiConfig, Option<String>), String> {
    let (mut config, new_api_key) = form.build()?;
    let changed = current.provider != config.provider
        || current.endpoint_url.trim().trim_end_matches('/') != config.endpoint_url
        || current.model.trim() != config.model
        || current.command.trim() != config.command;
    config.tool_calling = if changed {
        ToolCallingSupport::Unknown
    } else {
        tool_calling
    };
    Ok((config, new_api_key))
}

/// Dialog view for editing AI settings.
pub struct AiSettingsDialogView {
    ai: Arc<dyn AiAssistant>,
    form: AiSettingsForm,
    endpoint: Entity<InputState>,
    model: Entity<InputState>,
    command: Entity<InputState>,
    api_key: Entity<InputState>,
    tool_calling: ToolCallingSupport,
    testing_tool_calling: bool,
    tool_calling_error: Option<String>,
    saving: bool,
    save_error: Option<String>,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
}

impl AiSettingsDialogView {
    /// Builds the dialog from the currently active AI configuration.
    pub fn new(ai: Arc<dyn AiAssistant>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = ai.config();
        let form = AiSettingsForm::from_config(&config);
        let tool_calling = config.tool_calling;
        let endpoint = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://api.openai.com/v1")
                .default_value(form.endpoint_url.clone())
        });
        let model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("gpt-4o-mini")
                .default_value(form.model.clone())
        });
        let command = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("codex / claude / gemini or full path")
                .default_value(form.command.clone())
        });
        let api_key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("API key (leave blank to keep existing)")
                .masked(true)
        });
        Self {
            ai,
            form,
            endpoint,
            model,
            command,
            api_key,
            tool_calling,
            testing_tool_calling: false,
            tool_calling_error: None,
            saving: false,
            save_error: None,
            dialog_id: None,
            focus_handle: cx.focus_handle(),
        }
    }

    fn sync_form(&mut self, cx: &App) {
        self.form.endpoint_url = self.endpoint.read(cx).value().to_string();
        self.form.model = self.model.read(cx).value().to_string();
        self.form.command = self.command.read(cx).value().to_string();
        self.form.api_key = self.api_key.read(cx).value().to_string();
    }

    /// Validates the form and saves it off the UI thread, closing the dialog on success.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.sync_form(cx);
        self.save_error = None;

        let (config, new_api_key) =
            match build_saved_config(&self.ai.config(), &self.form, self.tool_calling) {
                Ok(values) => values,
                Err(message) => {
                    self.save_error = Some(message);
                    cx.notify();
                    return;
                }
            };

        self.saving = true;
        cx.notify();

        let ai = self.ai.clone();
        let task = runtime::spawn_io(
            cx,
            async move { ai.update_config(config, new_api_key).await },
        );
        let dialog_id = self.dialog_id;
        let window_handle = window.window_handle();

        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = window_handle.update(cx, |_, window, cx| match dialog_id {
                    Some(id) => window.close_dialog_by_id(id, cx),
                    None => window.close_dialog(cx),
                });
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    this.form.api_key.clear();
                    cx.notify();
                });
            }
            Err(err) => {
                let message = err.to_string();
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    this.save_error = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Probes the configured endpoint for tool-calling support.
    pub fn test_tool_calling(&mut self, cx: &mut Context<Self>) {
        if self.testing_tool_calling {
            return;
        }
        self.testing_tool_calling = true;
        self.tool_calling_error = None;
        cx.notify();

        let ai = self.ai.clone();
        let cancel = CancellationToken::new();
        let task = runtime::spawn_io(cx, async move { ai.test_tool_calling(cancel).await });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.testing_tool_calling = false;
                match outcome {
                    Ok(support) => {
                        this.tool_calling = support;
                        this.tool_calling_error = None;
                    }
                    Err(anvil_core::CoreError::Cancelled) => {}
                    Err(err) => {
                        this.tool_calling_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Focusable for AiSettingsDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn section_label(label: &'static str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

impl Render for AiSettingsDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let provider = self.form.provider;
        let is_http = provider == anvil_core::AiProviderKind::OpenAiCompatible;

        let provider_button = |kind: anvil_core::AiProviderKind, cx: &mut Context<Self>| {
            let selected = provider == kind;
            let mut btn = Button::new(format!("ai-provider-{}", kind.id()))
                .small()
                .label(kind.label())
                .debug_selector(move || format!("ai-provider-{}", kind.id()));
            btn = if selected {
                btn.primary()
            } else {
                btn.outline()
            };
            btn.on_click(cx.listener(move |this, _, _, cx| {
                this.form.provider = kind;
                this.tool_calling_error = None;
                cx.notify();
            }))
        };

        let intro = if is_http {
            "Connect Anvil to an OpenAI-compatible endpoint (OpenAI, Azure OpenAI, Ollama, vLLM, LiteLLM, gateway). API key is stored in system keyring."
        } else {
            "Use a local AI CLI binary (Codex / Claude / Gemini). Anvil runs the command locally and sends the prompt as text. No API key is stored for CLI providers."
        };

        let mut root = v_flex()
            .id("ai-settings-dialog")
            .debug_selector(|| "ai-settings-dialog".to_string())
            .gap_3()
            .p_1()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(intro),
            )
            .child(
                v_flex()
                    .gap_1()
                    .w_full()
                    .child(section_label("Provider", cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(provider_button(anvil_core::AiProviderKind::OpenAiCompatible, cx))
                            .child(provider_button(anvil_core::AiProviderKind::Codex, cx))
                            .child(provider_button(anvil_core::AiProviderKind::Claude, cx))
                            .child(provider_button(anvil_core::AiProviderKind::Gemini, cx)),
                    ),
            )
            .child(
                Checkbox::new("ai-enabled")
                    .checked(self.form.enabled)
                    .label("Enable AI assistant")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.form.enabled = *checked;
                        cx.notify();
                    })),
            )
            .child(
                v_flex()
                    .gap_1()
                    .w_full()
                    .child(
                        Checkbox::new("ai-never-send-row-values")
                            .checked(self.form.never_send_row_values)
                            .label("Metadata-only mode (never send row values to AI)")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.form.never_send_row_values = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("On by default: Copilot reads schema/metadata only. Uncheck to allow sample row/document values; credentials/PII still redacted."),
                    ),
            )
            .child(
                Checkbox::new("ai-save-history")
                    .checked(self.form.save_history)
                    .label("Save local Copilot history (redacted)")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.form.save_history = *checked;
                        cx.notify();
                    })),
            );

        if is_http {
            root = root
                .child(
                    v_flex().gap_1().w_full().min_w_0()
                        .child(section_label("Endpoint URL", cx))
                        .child(Input::new(&self.endpoint).w_full()),
                )
                .child(
                    v_flex().gap_1().w_full().min_w_0()
                        .child(section_label("Model", cx))
                        .child(Input::new(&self.model).w_full()),
                )
                .child(
                    v_flex().gap_1().w_full().min_w_0()
                        .child(section_label("API Key", cx))
                        .child(Input::new(&self.api_key).w_full().mask_toggle())
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Leave blank to keep the stored key. Local endpoints may not need a key.",
                        )),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .w_full()
                        .min_w_0()
                        .child(section_label("Tool calling", cx))
                        .child(
                            h_flex()
                                .id("ai-tool-calling-row")
                                .debug_selector(|| "ai-tool-calling-row".to_string())
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .id("ai-tool-calling-badge")
                                        .debug_selector(|| "ai-tool-calling-badge".to_string())
                                        .child(tool_calling_badge(self.tool_calling)),
                                )
                                .when(self.testing_tool_calling, |this| this.child(Spinner::new().xsmall()))
                                .child(div().flex_1())
                                .child(
                                    Button::new("ai-test-tool-calling")
                                        .outline()
                                        .small()
                                        .label("Test tool calling")
                                        .loading(self.testing_tool_calling)
                                        .disabled(self.testing_tool_calling)
                                        .debug_selector(|| "ai-test-tool-calling".to_string())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.test_tool_calling(cx);
                                        })),
                                ),
                        )
                        .when_some(self.tool_calling_error.clone(), |this, error| {
                            this.child(
                                div()
                                    .id("ai-tool-calling-error")
                                    .debug_selector(|| "ai-tool-calling-error".to_string())
                                    .w_full()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.danger)
                                    .child(error),
                            )
                        }),
                );
        } else {
            let placeholder = provider.default_command();
            root = root
                .child(
                    v_flex().gap_1().w_full().min_w_0()
                        .child(section_label("CLI command / binary path", cx))
                        .child(Input::new(&self.command).w_full())
                        .child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                            "Default: {placeholder}. You can set full path (e.g. /usr/local/bin/{placeholder})."
                        ))),
                )
                .child(
                    v_flex().gap_1().w_full().min_w_0()
                        .child(section_label("Model (optional)", cx))
                        .child(Input::new(&self.model).w_full())
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Leave empty to use the CLI default model/config.",
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.muted.opacity(0.35))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("CLI providers run locally. Tool-calling agent mode is not available; SQL/log assist uses text completion."),
                );
        }

        root.when_some(self.save_error.clone(), |this, error| {
            this.child(
                div()
                    .id("ai-settings-error")
                    .debug_selector(|| "ai-settings-error".to_string())
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(theme.danger.opacity(0.1))
                    .text_sm()
                    .text_color(theme.danger)
                    .child(error),
            )
        })
    }
}

fn tool_calling_badge(support: ToolCallingSupport) -> AnyElement {
    match support {
        ToolCallingSupport::Native => Tag::new()
            .with_variant(TagVariant::Success)
            .small()
            .child("Native")
            .into_any_element(),
        ToolCallingSupport::Unsupported => Tag::new()
            .with_variant(TagVariant::Warning)
            .small()
            .child("Unsupported (SQL-only fallback)")
            .into_any_element(),
        ToolCallingSupport::Unknown => Tag::new()
            .with_variant(TagVariant::Secondary)
            .small()
            .outline()
            .child("Unknown")
            .into_any_element(),
    }
}

/// Opens the AI settings dialog.
pub fn open_ai_settings_dialog(window: &mut Window, cx: &mut App) {
    let ai = AppServices::global(cx).ai.clone();
    let view = cx.new(|cx| AiSettingsDialogView::new(ai, window, cx));
    let dialog_view = view.clone();

    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let save_view = dialog_view.clone();
        let saving = save_view.read(cx).saving;
        dialog
            .title("AI Settings")
            .w(px(560.))
            .child(dialog_view.clone())
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label("Cancel")))
                    .child(
                        Button::new("ai-settings-save")
                            .primary()
                            .label("Save")
                            .loading(saving)
                            .disabled(saving)
                            .on_click(move |_, window, cx| {
                                save_view.update(cx, |this, cx| this.save(window, cx));
                            }),
                    ),
            )
    });

    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use anvil_core::{AiAssistant as _, AiConfig, ToolCallingSupport};
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};

    use super::{AiSettingsDialogView, AiSettingsForm, build_saved_config};
    use crate::runtime::TokioRuntime;

    fn render(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        for _ in 0..3 {
            cx.update(|window, cx| window.render_frame(cx));
            cx.run_until_parked();
        }
    }

    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "timed out waiting for the dialog condition");
    }

    #[test]
    fn form_prefills_config_without_the_secret() {
        let config = AiConfig {
            endpoint_url: "http://localhost:11434/v1".to_string(),
            model: "llama3".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        let form = AiSettingsForm::from_config(&config);
        assert!(form.enabled);
        assert_eq!(form.endpoint_url, config.endpoint_url);
        assert_eq!(form.model, config.model);
        assert!(form.api_key.is_empty());
        assert_eq!(form.never_send_row_values, config.never_send_row_values);
        assert_eq!(form.save_history, config.save_history);
    }

    #[test]
    fn never_send_row_values_round_trips_in_the_form() {
        let config = AiConfig {
            never_send_row_values: true,
            ..AiConfig::default()
        };
        let form = AiSettingsForm::from_config(&config);
        assert!(form.never_send_row_values);
        let (built, _) = form.build().expect("valid form");
        assert!(built.never_send_row_values);

        let disabled = AiSettingsForm {
            never_send_row_values: false,
            ..AiSettingsForm::from_config(&config)
        };
        let (built, _) = disabled.build().expect("valid form");
        assert!(!built.never_send_row_values);
    }

    #[test]
    fn save_history_round_trips_in_the_form() {
        let config = AiConfig {
            save_history: false,
            ..AiConfig::default()
        };
        let form = AiSettingsForm::from_config(&config);
        assert!(!form.save_history);
        let (built, _) = form.build().expect("valid form");
        assert!(!built.save_history);

        let enabled = AiSettingsForm {
            save_history: true,
            ..AiSettingsForm::from_config(&config)
        };
        let (built, _) = enabled.build().expect("valid form");
        assert!(built.save_history);
    }

    #[test]
    fn blank_api_key_is_kept_as_none() {
        let form = AiSettingsForm {
            provider: anvil_core::AiProviderKind::OpenAiCompatible,
            enabled: true,
            endpoint_url: " https://api.openai.com/v1/ ".to_string(),
            model: " gpt-4o-mini ".to_string(),
            command: String::new(),
            api_key: "   ".to_string(),
            never_send_row_values: false,
            save_history: true,
        };
        let (config, key) = form.build().unwrap();
        assert_eq!(config.endpoint_url, "https://api.openai.com/v1");
        assert_eq!(config.model, "gpt-4o-mini");
        assert!(config.enabled);
        assert_eq!(key, None);
    }

    #[test]
    fn api_key_is_trimmed_and_returned_when_typed() {
        let form = AiSettingsForm {
            provider: anvil_core::AiProviderKind::OpenAiCompatible,
            enabled: false,
            endpoint_url: "https://gateway.internal/v1/".to_string(),
            model: "custom".to_string(),
            command: String::new(),
            api_key: "  sk-typed  ".to_string(),
            never_send_row_values: false,
            save_history: true,
        };
        let (config, key) = form.build().unwrap();
        assert_eq!(config.endpoint_url, "https://gateway.internal/v1");
        assert_eq!(key.as_deref(), Some("sk-typed"));
    }

    #[test]
    fn debug_output_redacts_the_api_key() {
        let form = AiSettingsForm {
            provider: anvil_core::AiProviderKind::OpenAiCompatible,
            enabled: true,
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            command: String::new(),
            api_key: "sk-super-secret".to_string(),
            never_send_row_values: false,
            save_history: true,
        };
        let debug = format!("{form:?}");
        assert!(debug.contains("endpoint_url"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("sk-super-secret"));
    }

    #[test]
    fn invalid_endpoint_or_model_is_rejected() {
        let base = AiSettingsForm {
            provider: anvil_core::AiProviderKind::OpenAiCompatible,
            enabled: true,
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            command: String::new(),
            api_key: String::new(),
            never_send_row_values: false,
            save_history: true,
        };

        let mut empty_endpoint = base.clone();
        empty_endpoint.endpoint_url = "   ".to_string();
        assert!(empty_endpoint.build().is_err());

        let mut bad_scheme = base.clone();
        bad_scheme.endpoint_url = "ftp://example.test/v1".to_string();
        assert!(bad_scheme.build().is_err());

        let mut empty_model = base;
        empty_model.model = "  ".to_string();
        assert!(empty_model.build().is_err());
    }

    #[test]
    fn saving_preserves_tool_calling_when_unchanged_and_resets_when_target_changes() {
        let current = AiConfig {
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            tool_calling: ToolCallingSupport::Native,
            never_send_row_values: true,
            save_history: true,
        };
        let form = AiSettingsForm::from_config(&current);
        let (saved, _) = build_saved_config(&current, &form, ToolCallingSupport::Native).unwrap();
        assert_eq!(saved.tool_calling, ToolCallingSupport::Native);
        assert!(saved.never_send_row_values);

        let mut changed_model = AiSettingsForm::from_config(&current);
        changed_model.model = "gpt-4.1-mini".to_string();
        let (saved, _) =
            build_saved_config(&current, &changed_model, ToolCallingSupport::Native).unwrap();
        assert_eq!(saved.tool_calling, ToolCallingSupport::Unknown);

        let mut changed_endpoint = AiSettingsForm::from_config(&current);
        changed_endpoint.endpoint_url = "https://gateway.internal/v1".to_string();
        let (saved, _) =
            build_saved_config(&current, &changed_endpoint, ToolCallingSupport::Native).unwrap();
        assert_eq!(saved.tool_calling, ToolCallingSupport::Unknown);
    }

    #[gpui_kit::test]
    fn dialog_shows_privacy_checkbox_and_tests_tool_calling(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let ai = Arc::new(crate::test_support::TestAiAssistant::new());
        ai.set_tool_calling_probe(Ok(ToolCallingSupport::Unsupported));
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        });
        let captured: Rc<RefCell<Option<Entity<AiSettingsDialogView>>>> = Rc::default();
        let capture = captured.clone();
        let ai_for_view = ai.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| AiSettingsDialogView::new(ai_for_view.clone(), window, cx));
            *capture.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = captured
            .borrow_mut()
            .take()
            .expect("the window builds the AI settings dialog");

        render(vcx);
        assert!(vcx.debug_bounds("ai-settings-dialog").is_some());
        assert!(vcx.debug_bounds("ai-tool-calling-badge").is_some());
        assert!(vcx.debug_bounds("ai-never-send-row-values-help").is_some());
        assert!(
            view.read_with(vcx, |view, _| view.form.never_send_row_values),
            "metadata-only mode is on by default"
        );

        vcx.update(|window, cx| {
            window.click("ai-never-send-row-values", cx);
        });
        vcx.run_until_parked();
        assert!(
            !view.read_with(vcx, |view, _| view.form.never_send_row_values),
            "the privacy checkbox can opt into row values"
        );

        vcx.update(|window, cx| {
            window.click("ai-save-history", cx);
        });
        vcx.run_until_parked();
        assert!(
            !view.read_with(vcx, |view, _| view.form.save_history),
            "the history checkbox updates the form"
        );

        vcx.update(|window, cx| {
            window.click("ai-test-tool-calling", cx);
        });
        settle(vcx, |vcx| {
            view.read_with(vcx, |view, _| {
                !view.testing_tool_calling && view.tool_calling == ToolCallingSupport::Unsupported
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("ai-tool-calling-badge").is_some());
        assert_eq!(ai.config().tool_calling, ToolCallingSupport::Unsupported);

        ai.set_tool_calling_probe(Err("endpoint rejected probe".to_string()));
        render(vcx);
        vcx.update(|window, cx| {
            window.click("ai-test-tool-calling", cx);
        });
        settle(vcx, |vcx| {
            view.read_with(vcx, |view, _| {
                !view.testing_tool_calling && view.tool_calling_error.is_some()
            })
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("ai-tool-calling-error").is_some(),
            "probe failures render inline next to the badge"
        );
    }
}
