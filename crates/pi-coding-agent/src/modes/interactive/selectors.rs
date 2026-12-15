//! Interactive selector state machines for the TUI panels (TS
//! `ModelSelectorComponent`, `ThinkingSelectorComponent`,
//! `ThemeSelectorComponent`, `SettingsSelectorComponent`,
//! `SessionSelectorComponent`).
//!
//! Rendering uses pi-tui's [`PanelState`] (framed panel with a searchable,
//! scrollable list). Key handling and side effects stay in the interactive
//! host so the selectors remain pure data and are easy to test.

use pi_tui::fuzzy::fuzzy_filter_indices;
use pi_tui::{PanelInput, PanelItem, PanelState};

/// One selectable row.
#[derive(Debug, Clone)]
pub(crate) struct SelectorItem {
    /// Value returned to the host on selection (`provider/id`, session id,
    /// thinking level, theme name, or setting id).
    pub value: String,
    /// Base display label (settings append `: <current value>`).
    pub label: String,
    /// Secondary description shown after the label.
    pub description: String,
    /// Extra searchable text (session preview / model name).
    pub keywords: String,
    /// Allowed values for settings rows (empty for normal selectors).
    pub choices: Vec<String>,
    /// Selected value index into `choices`.
    pub choice_index: usize,
}

impl SelectorItem {
    pub fn new(
        value: impl Into<String>,
        label: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            description: description.into(),
            keywords: String::new(),
            choices: Vec::new(),
            choice_index: 0,
        }
    }

    pub fn setting(
        id: &str,
        label: &str,
        description: &str,
        choices: &[&str],
        current: &str,
    ) -> Self {
        let choices: Vec<String> = choices.iter().map(|c| (*c).to_string()).collect();
        let choice_index = choices
            .iter()
            .position(|choice| choice == current)
            .unwrap_or(0);
        Self {
            value: id.to_string(),
            label: label.to_string(),
            description: description.to_string(),
            keywords: String::new(),
            choices,
            choice_index,
        }
    }

    fn display_label(&self) -> String {
        if let Some(choice) = self.choices.get(self.choice_index) {
            format!("{}: {choice}", self.label)
        } else {
            self.label.clone()
        }
    }

    fn search_text(&self) -> String {
        let current = self
            .choices
            .get(self.choice_index)
            .map(String::as_str)
            .unwrap_or("");
        format!(
            "{} {} {} {} {}",
            self.label, self.description, self.value, self.keywords, current
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ModelChoice {
    pub provider: String,
    pub id: String,
    pub scoped: bool,
    pub current: bool,
    pub default: bool,
}

impl ModelChoice {
    fn key(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    fn item(&self) -> SelectorItem {
        let marker = if self.current { "✓ " } else { "  " };
        let mut description = format!("[{}]", self.provider);
        if self.default {
            description.push_str(" · default");
        }
        let mut item = SelectorItem::new(self.key(), format!("{marker}{}", self.id), description);
        item.keywords = self.provider.clone();
        item
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SessionChoice {
    pub id: String,
    pub name: Option<String>,
    pub path: String,
    pub modified: String,
    pub message_count: usize,
    pub first_message: String,
    pub all_messages_text: String,
    pub cwd: String,
    pub current: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum SelectorKind {
    Model {
        has_scoped: bool,
        scope_scoped: bool,
        all: Vec<SelectorItem>,
        scoped: Vec<SelectorItem>,
        current: Option<String>,
    },
    Thinking,
    Theme {
        original: String,
    },
    Settings,
    Session,
}

#[derive(Debug, Clone)]
pub(crate) struct SelectorState {
    pub kind: SelectorKind,
    pub title: String,
    pub details: Vec<String>,
    pub footer: String,
    items: Vec<SelectorItem>,
    filtered: Vec<usize>,
    pub query: String,
    pub selected: usize,
    pub searchable: bool,
    pub empty: String,
}

/// Shorter session id used in labels (TS session selector shows a short id).
fn short_id(id: &str) -> &str {
    let last = id.rsplit('-').next().unwrap_or(id);
    if last.len() >= 8 {
        &last[..8]
    } else {
        last
    }
}

fn truncate_label(text: &str, max: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn thinking_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning (~1k tokens)",
        "low" => "Light reasoning (~2k tokens)",
        "medium" => "Moderate reasoning (~8k tokens)",
        "high" => "Deep reasoning (~16k tokens)",
        "xhigh" => "Extra-high reasoning (~32k tokens)",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

impl SelectorState {
    fn base(
        kind: SelectorKind,
        title: &str,
        details: Vec<String>,
        footer: &str,
        items: Vec<SelectorItem>,
        searchable: bool,
        query: String,
        empty: &str,
    ) -> Self {
        let mut state = Self {
            kind,
            title: title.to_string(),
            details,
            footer: footer.to_string(),
            items,
            filtered: Vec::new(),
            query,
            selected: 0,
            searchable,
            empty: empty.to_string(),
        };
        state.refilter();
        state
    }

    /// TS `ModelSelectorComponent`: searchable model list with current/default
    /// markers and optional scoped/all toggle.
    pub fn model(choices: Vec<ModelChoice>, initial_query: Option<String>) -> Self {
        let has_scoped = choices.iter().any(|c| c.scoped);
        let current = choices.iter().find(|c| c.current).map(ModelChoice::key);
        let sort_items = |mut raw: Vec<&ModelChoice>| {
            raw.sort_by(|a, b| {
                b.current
                    .cmp(&a.current)
                    .then_with(|| b.default.cmp(&a.default))
                    .then_with(|| a.provider.cmp(&b.provider))
                    .then_with(|| a.id.cmp(&b.id))
            });
            raw.into_iter().map(ModelChoice::item).collect::<Vec<_>>()
        };
        let all = sort_items(choices.iter().collect());
        let scoped = sort_items(choices.iter().filter(|c| c.scoped).collect());
        let scope_scoped = has_scoped;
        let items = if scope_scoped {
            scoped.clone()
        } else {
            all.clone()
        };
        let details = model_details(has_scoped, scope_scoped);
        let mut state = Self::base(
            SelectorKind::Model {
                has_scoped,
                scope_scoped,
                all,
                scoped,
                current,
            },
            "Select Model",
            details,
            "  Enter to select · Ctrl+S set as default · Tab scope · Esc to cancel",
            items,
            true,
            initial_query.unwrap_or_default(),
            "No models available. Use /login to add providers.",
        );
        state.select_current_model();
        state
    }

    /// TS `ThinkingSelectorComponent`: current level marker, descriptions and
    /// default marker, searchable.
    pub fn thinking(current: &str, levels: &[String], default_level: Option<&str>) -> Self {
        let items = levels
            .iter()
            .map(|level| {
                let marker = if level == current { "✓ " } else { "  " };
                let mut description = thinking_description(level).to_string();
                if default_level == Some(level.as_str()) {
                    if !description.is_empty() {
                        description.push_str(" · default");
                    } else {
                        description.push_str("default");
                    }
                }
                let mut item =
                    SelectorItem::new(level.clone(), format!("{marker}{level}"), description);
                if level == current {
                    item.keywords = "current".to_string();
                }
                if default_level == Some(level.as_str()) {
                    item.keywords.push_str(" default");
                }
                item
            })
            .collect();
        let mut state = Self::base(
            SelectorKind::Thinking,
            "Thinking Level",
            vec!["Shift+Tab cycles thinking levels in-session".to_string()],
            "  Enter to select · Ctrl+S set as default · Esc to cancel",
            items,
            true,
            String::new(),
            "No thinking levels available.",
        );
        if let Some(index) = state.items.iter().position(|item| item.value == current) {
            state.selected = index.min(state.filtered.len().saturating_sub(1));
        }
        state
    }

    /// TS `ThemeSelectorComponent`: built-in themes (dark/light), current
    /// marker, live preview on selection change.
    pub fn theme(current: &str) -> Self {
        let mut items = Vec::new();
        for name in ["dark", "light"] {
            let mut item =
                SelectorItem::new(name, name, if name == current { "(current)" } else { "" });
            if name == current {
                item.keywords = "current".to_string();
            }
            items.push(item);
        }
        let mut state = Self::base(
            SelectorKind::Theme {
                original: current.to_string(),
            },
            "Theme",
            Vec::new(),
            "  Enter to select · Esc to cancel",
            items,
            false,
            String::new(),
            "No themes available.",
        );
        if let Some(index) = state.items.iter().position(|item| item.value == current) {
            state.selected = index;
        }
        state
    }

    /// TS `SettingsSelectorComponent` (supported settings subset: every row
    /// persists immediately via the host).
    pub fn settings(items: Vec<SelectorItem>) -> Self {
        Self::base(
            SelectorKind::Settings,
            "Settings",
            vec!["Enter / ← / → changes the selected value".to_string()],
            "  Enter/←/→ to change · Esc to close",
            items,
            true,
            String::new(),
            "No settings available.",
        )
    }

    /// TS `SessionSelectorComponent` (searchable session list for `/resume`).
    pub fn session(choices: Vec<SessionChoice>) -> Self {
        let items = choices
            .into_iter()
            .map(|choice| {
                let label = choice
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .map(|name| format!("{name} · {}", short_id(&choice.id)))
                    .unwrap_or_else(|| {
                        if choice.first_message.trim().is_empty() {
                            short_id(&choice.id).to_string()
                        } else {
                            format!(
                                "{} · {}",
                                truncate_label(&choice.first_message, 48),
                                short_id(&choice.id)
                            )
                        }
                    });
                let mut description =
                    format!("{} · {} msgs", choice.modified, choice.message_count);
                if choice.current {
                    description.push_str(" · current");
                }
                let keywords = format!(
                    "{} {} {} {}",
                    choice.id, choice.path, choice.cwd, choice.all_messages_text
                );
                let mut item = SelectorItem::new(choice.id, label, description);
                item.keywords = keywords;
                item
            })
            .collect();
        Self::base(
            SelectorKind::Session,
            "Resume Session",
            Vec::new(),
            "  Enter to resume · Esc to cancel",
            items,
            true,
            String::new(),
            "No saved sessions.",
        )
    }

    fn select_current_model(&mut self) {
        let SelectorKind::Model {
            current: Some(current),
            ..
        } = &self.kind
        else {
            return;
        };
        if self.query.trim().is_empty() {
            let needle = current.clone();
            if let Some(pos) = self
                .filtered
                .iter()
                .position(|&idx| self.items.get(idx).is_some_and(|item| item.value == needle))
            {
                self.selected = pos;
            }
        }
    }

    /// Recompute the filtered list for the current query.
    pub fn refilter(&mut self) {
        self.filtered = fuzzy_filter_indices(&self.items, &self.query, SelectorItem::search_text)
            .into_iter()
            .map(|(index, _score)| index)
            .collect();
        if self.filtered.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
        if self.query.trim().is_empty() {
            self.select_current_model();
        } else {
            self.selected = 0;
        }
    }

    fn selected_item_index(&self) -> Option<usize> {
        self.filtered.get(self.selected).copied()
    }

    pub fn selected_item(&self) -> Option<&SelectorItem> {
        self.selected_item_index()
            .and_then(|index| self.items.get(index))
    }

    /// Move the selection by `delta`, wrapping at both ends (TS SelectList).
    pub fn move_selection(&mut self, delta: isize) -> bool {
        let len = self.filtered.len();
        if len == 0 {
            return false;
        }
        let current = self.selected.min(len - 1) as isize;
        let next = (current + delta).rem_euclid(len as isize) as usize;
        if next == self.selected {
            return false;
        }
        self.selected = next;
        true
    }

    pub fn push_char(&mut self, c: char) {
        if !self.searchable {
            return;
        }
        self.query.push(c);
        self.refilter();
    }

    pub fn backspace(&mut self) {
        if !self.searchable || self.query.is_empty() {
            return;
        }
        self.query.pop();
        self.refilter();
    }

    /// Model selector: Tab toggles all ↔ scoped when scoped models exist.
    pub fn toggle_model_scope(&mut self) -> bool {
        let SelectorKind::Model {
            has_scoped,
            scope_scoped,
            all,
            scoped,
            ..
        } = &mut self.kind
        else {
            return false;
        };
        if !*has_scoped {
            return false;
        }
        *scope_scoped = !*scope_scoped;
        self.items = if *scope_scoped {
            scoped.clone()
        } else {
            all.clone()
        };
        self.details = model_details(*has_scoped, *scope_scoped);
        self.selected = 0;
        self.refilter();
        true
    }

    /// Settings selector: cycle the selected row's value by `delta` and return
    /// `(setting id, new value)`.
    pub fn cycle_setting(&mut self, delta: isize) -> Option<(String, String)> {
        if !matches!(self.kind, SelectorKind::Settings) {
            return None;
        }
        let index = self.selected_item_index()?;
        let item = self.items.get_mut(index)?;
        if item.choices.is_empty() {
            return None;
        }
        let len = item.choices.len() as isize;
        let next = (item.choice_index as isize + delta).rem_euclid(len) as usize;
        item.choice_index = next;
        Some((item.value.clone(), item.choices[next].clone()))
    }

    /// Theme selector: the currently highlighted theme (for live preview).
    pub fn highlighted_theme(&self) -> Option<String> {
        if !matches!(self.kind, SelectorKind::Theme { .. }) {
            return None;
        }
        self.selected_item().map(|item| item.value.clone())
    }

    /// Theme selector: restore target when the selector is cancelled.
    pub fn theme_original(&self) -> Option<String> {
        match &self.kind {
            SelectorKind::Theme { original } => Some(original.clone()),
            _ => None,
        }
    }

    /// Render state for pi-tui's dock panel.
    pub fn panel(&self) -> PanelState {
        let items: Vec<PanelItem> = self
            .filtered
            .iter()
            .filter_map(|index| self.items.get(*index))
            .map(|item| PanelItem {
                label: item.display_label(),
                description: if item.description.is_empty() {
                    None
                } else {
                    Some(item.description.clone())
                },
            })
            .collect();
        let selected = if items.is_empty() {
            0
        } else {
            self.selected.min(items.len() - 1)
        };
        PanelState {
            title: self.title.clone(),
            details: self.details.clone(),
            error: None,
            items,
            selected,
            empty: Some(self.empty.clone()),
            footer: Some(self.footer.clone()),
            input: if self.searchable {
                Some(PanelInput {
                    label: "Search".to_string(),
                    value: self.query.clone(),
                })
            } else {
                None
            },
        }
    }
}

fn model_details(has_scoped: bool, scope_scoped: bool) -> Vec<String> {
    if !has_scoped {
        return vec![
            "Only showing models from configured providers. Use /login to add providers."
                .to_string(),
        ];
    }
    let all = if scope_scoped { "all" } else { "[all]" };
    let scoped = if scope_scoped { "[scoped]" } else { "scoped" };
    vec![format!("Scope: {all} | {scoped}  (Tab toggles)")]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;

    fn model_choice(
        provider: &str,
        id: &str,
        scoped: bool,
        current: bool,
        default: bool,
    ) -> ModelChoice {
        ModelChoice {
            provider: provider.to_string(),
            id: id.to_string(),
            scoped,
            current,
            default,
        }
    }

    #[test]
    fn model_selector_orders_current_then_default_and_filters_fuzzy() {
        let mut selector = SelectorState::model(
            vec![
                model_choice("openai", "gpt-4o", false, false, false),
                model_choice("anthropic", "claude-sonnet", true, true, false),
                model_choice("openai", "gpt-4o-mini", true, false, true),
            ],
            None,
        );
        // Scoped models exist → starts in scoped scope, current first.
        assert_eq!(
            selector.selected_item().expect("selected").value,
            "anthropic/claude-sonnet"
        );
        assert_eq!(
            selector.panel().details[0],
            "Scope: all | [scoped]  (Tab toggles)"
        );

        // Tab switches to all models: current first, then default, then provider.
        assert!(selector.toggle_model_scope());
        let order: Vec<String> = selector
            .items
            .iter()
            .map(|item| item.value.clone())
            .collect();
        assert_eq!(order[0], "anthropic/claude-sonnet");
        assert_eq!(order[1], "openai/gpt-4o-mini");
        assert_eq!(selector.panel().items.len(), 3);

        // Typing filters and resets selection to the first match.
        selector.push_char('4');
        selector.push_char('o');
        assert_eq!(selector.filtered.len(), 2, "both gpt-4o models match 4o");
        selector.push_char('m');
        assert_eq!(
            selector.selected_item().expect("filtered").value,
            "openai/gpt-4o-mini"
        );
        selector.backspace();
        selector.backspace();
        selector.backspace();
        assert_eq!(selector.filtered.len(), 3);
    }

    #[test]
    fn settings_selector_cycles_values_and_preserves_id() {
        let mut selector = SelectorState::settings(vec![
            SelectorItem::setting(
                "autocompact",
                "Auto-compact",
                "Automatically compact context",
                &["true", "false"],
                "true",
            ),
            SelectorItem::setting("theme", "Theme", "Color theme", &["dark", "light"], "dark"),
        ]);
        assert_eq!(
            selector.cycle_setting(1),
            Some(("autocompact".to_string(), "false".to_string()))
        );
        assert_eq!(
            selector.panel().items[0].label,
            "Auto-compact: false",
            "panel reflects the new value immediately"
        );
        // Wrapping backward lands on the last value.
        assert_eq!(
            selector.cycle_setting(-1),
            Some(("autocompact".to_string(), "true".to_string()))
        );
        selector.move_selection(1);
        assert_eq!(
            selector.cycle_setting(1),
            Some(("theme".to_string(), "light".to_string()))
        );
        assert!(selector.query.is_empty());
    }

    #[test]
    fn theme_selector_tracks_preview_and_original() {
        let mut selector = SelectorState::theme("dark");
        assert_eq!(selector.selected_item().expect("selected").value, "dark");
        assert_eq!(selector.highlighted_theme().as_deref(), Some("dark"));
        assert!(selector.move_selection(1));
        assert_eq!(selector.highlighted_theme().as_deref(), Some("light"));
        assert_eq!(selector.theme_original().as_deref(), Some("dark"));
        assert!(selector.panel().input.is_none());
    }

    #[test]
    fn session_selector_searches_all_messages_and_truncates_labels() {
        let selector = SelectorState::session(vec![SessionChoice {
            id: "0199-aaaa-bbbb-1234567890ab".to_string(),
            name: None,
            path: "/tmp/s.jsonl".to_string(),
            modified: "2026-01-01 10:00".to_string(),
            message_count: 4,
            first_message: "refactor the authentication module and add tests".to_string(),
            all_messages_text: "needle in conversation".to_string(),
            cwd: "/tmp/project".to_string(),
            current: true,
        }]);
        let panel = selector.panel();
        assert_eq!(panel.items.len(), 1);
        assert!(panel.items[0]
            .description
            .as_deref()
            .unwrap_or("")
            .contains("current"));
        assert!(panel.items[0].label.chars().count() <= 60);
        let filtered = fuzzy_filter_indices(&selector.items, "needle", SelectorItem::search_text);
        assert_eq!(filtered.len(), 1, "session list searches all message text");
    }
}
