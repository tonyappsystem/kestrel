//! GPUI user interface shell for Anvil.

use gpui_kit::{App, KeyBinding};

use crate::panels::mongo_panel::{RunMongoQuery, StopMongoQuery};
use crate::panels::result_table::{CancelCellEdit, CopyCell, CopyRow, SetCellNull, StartCellEdit};
use crate::panels::sql_panel::{
    CancelQuery, ExpandSnippet, PreviewForeignKeyRow, ResultNavigateBack, ResultNavigateForward,
    RunQuery, ShowCompletions, ShowObjectInfo,
};

gpui_kit::actions!(anvil, [NewQueryConsole]);

pub mod connection_color;
pub mod connections;
pub mod consoles;
pub mod copilot;
pub mod dialogs;
pub mod dock_skin;
pub mod env_style;
pub mod explorer;
pub mod graph;
pub mod icons;
pub mod islands;
pub mod motion;
pub mod panels;
pub mod runtime;
pub mod service_menu;
pub mod session;
pub mod state;
pub mod status_bar;
pub mod syntax;
#[cfg(test)]
pub mod test_support;
pub mod theme;
pub mod workspace_view;

pub use workspace_view::{
    CloseActiveTab, ForceCloseActiveTab, NewConnection, ToggleCopilot, ToggleSidebar, ToggleTheme,
    WorkspaceView,
};

/// OS-aware modifier label for UI hints (`Cmd` on macOS, `Ctrl` elsewhere).
pub fn mod_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}

/// Replace leading/inline `Ctrl` with platform modifier for display.
pub fn display_shortcut(s: &str) -> String {
    if cfg!(target_os = "macos") {
        s.replace("Ctrl", "Cmd")
    } else {
        s.to_string()
    }
}

/// Registers global UI behavior (keybindings and the saved theme).
pub fn init(cx: &mut App) {
    syntax::ensure_languages_registered();
    #[cfg(target_os = "macos")]
    let bindings = vec![
        KeyBinding::new("cmd-n", NewConnection, None),
        KeyBinding::new("cmd-shift-q", NewQueryConsole, None),
        KeyBinding::new("cmd-shift-t", ToggleTheme, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-shift-i", ToggleCopilot, None),
        KeyBinding::new("cmd-w", CloseActiveTab, None),
        KeyBinding::new("cmd-shift-w", ForceCloseActiveTab, None),
        KeyBinding::new("cmd-enter", RunQuery, Some("SqlPanel")),
        KeyBinding::new("escape", CancelQuery, Some("SqlPanel")),
        KeyBinding::new("cmd-enter", RunMongoQuery, Some("MongoPanel")),
        KeyBinding::new("escape", StopMongoQuery, Some("MongoPanel")),
        KeyBinding::new("cmd-c", CopyCell, Some("SqlResultGrid")),
        KeyBinding::new("cmd-shift-c", CopyRow, Some("SqlResultGrid")),
        KeyBinding::new("f2", StartCellEdit, Some("SqlResultGrid")),
        KeyBinding::new("cmd-backspace", SetCellNull, Some("SqlResultGrid")),
        KeyBinding::new("alt-left", ResultNavigateBack, Some("SqlResultGrid")),
        KeyBinding::new("alt-right", ResultNavigateForward, Some("SqlResultGrid")),
        KeyBinding::new("alt-q", PreviewForeignKeyRow, Some("SqlResultGrid")),
        KeyBinding::new("escape", CancelCellEdit, Some("ResultCellEditor > Input")),
        KeyBinding::new("tab", ExpandSnippet, Some("SqlEditor > Input")),
        KeyBinding::new("ctrl-space", ShowCompletions, Some("SqlEditor > Input")),
        KeyBinding::new("alt-f1", ShowObjectInfo, Some("SqlEditor > Input")),
        KeyBinding::new("alt-f1", ShowObjectInfo, Some("SqlEditor")),
    ];
    #[cfg(not(target_os = "macos"))]
    let bindings = vec![
        KeyBinding::new("ctrl-n", NewConnection, None),
        KeyBinding::new("ctrl-shift-q", NewQueryConsole, None),
        KeyBinding::new("ctrl-shift-t", ToggleTheme, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-i", ToggleCopilot, None),
        KeyBinding::new("ctrl-w", CloseActiveTab, None),
        KeyBinding::new("ctrl-shift-w", ForceCloseActiveTab, None),
        KeyBinding::new("ctrl-enter", RunQuery, Some("SqlPanel")),
        KeyBinding::new("escape", CancelQuery, Some("SqlPanel")),
        KeyBinding::new("ctrl-enter", RunMongoQuery, Some("MongoPanel")),
        KeyBinding::new("escape", StopMongoQuery, Some("MongoPanel")),
        KeyBinding::new("ctrl-c", CopyCell, Some("SqlResultGrid")),
        KeyBinding::new("ctrl-shift-c", CopyRow, Some("SqlResultGrid")),
        KeyBinding::new("f2", StartCellEdit, Some("SqlResultGrid")),
        KeyBinding::new("ctrl-delete", SetCellNull, Some("SqlResultGrid")),
        KeyBinding::new("alt-left", ResultNavigateBack, Some("SqlResultGrid")),
        KeyBinding::new("alt-right", ResultNavigateForward, Some("SqlResultGrid")),
        KeyBinding::new("ctrl-q", PreviewForeignKeyRow, Some("SqlResultGrid")),
        KeyBinding::new("escape", CancelCellEdit, Some("ResultCellEditor > Input")),
        KeyBinding::new("tab", ExpandSnippet, Some("SqlEditor > Input")),
        KeyBinding::new("ctrl-space", ShowCompletions, Some("SqlEditor > Input")),
        KeyBinding::new("alt-f1", ShowObjectInfo, Some("SqlEditor > Input")),
        KeyBinding::new("alt-f1", ShowObjectInfo, Some("SqlEditor")),
    ];
    cx.bind_keys(bindings);
    theme::restore_theme(cx);
}
