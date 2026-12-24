//! Every verb a window offers: the compositor's, the ones the app publishes
//! over `kora_app_commands_v1`, and its desktop entry's.
//!
//! The header and its command palette are two views of this one list, so a verb
//! cannot be pinnable in one and missing from the other.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use cosmic_settings_config::shortcuts;
use icetron_p::icetron_themes::{Icon, icons};
use icetron_p::prelude::{HaloCommand, HaloCommandGroup, PinOutcome};

use crate::dbus::notifications::Tone;
use crate::fl;
use crate::state::State;
use crate::utils::desktop_action::DesktopApp;
use crate::wayland::protocols::app_commands::catalog::{self, Catalog, QUICK_SETTING, STATEFUL};

use super::Message;

/// Prefix for a command that came from the window's desktop entry rather than
/// from the compositor. Keeps the two id spaces apart, so an entry declaring an
/// action called `close` cannot shadow the window verb.
pub const ACTION_PREFIX: &str = "action:";

/// The Window group's Move to Desktop row, which opens the chooser.
pub const MOVE_TO_DESKTOP: &str = "movews";

/// Prefix for a command the app published itself, for the same reason.
pub const APP_PREFIX: &str = "app:";

/// Prefix for one of the window's recent files, handed back to it on a pick.
pub const RECENT_PREFIX: &str = "recent:";

/// Pinned out of the box. The capture pair is the one worth a click: both are
/// about what is on screen *now*, on *this* window, without disturbing it.
const DEFAULT_PINS: [&str; 2] = ["shot", "record"];

/// The commands behind the integrated header's Capture button, in its menu's order.
pub const CAPTURE: [&str; 2] = DEFAULT_PINS;

/// The edit verbs a window may answer itself, with the chords apps bind them to.
fn edit_verbs() -> [(&'static str, String, &'static str, Icon); 7] {
    [
        ("undo", fl!("halo-undo"), "Ctrl+Z", icons::UNDO_2),
        ("redo", fl!("halo-redo"), "Ctrl+Shift+Z", icons::REDO_2),
        ("cut", fl!("halo-cut"), "Ctrl+X", icons::SCISSORS),
        ("copy", fl!("halo-copy"), "Ctrl+C", icons::COPY),
        ("paste", fl!("halo-paste"), "Ctrl+V", icons::CLIPBOARD_PASTE),
        (
            "selall",
            fl!("halo-select-all"),
            "Ctrl+A",
            icons::TEXT_SELECT,
        ),
        ("markv", fl!("halo-mark-version"), "Ctrl+S", icons::BOOKMARK),
    ]
}

/// Fill, named for what it does to this window; the search finds it by either half.
fn fill_command(facts: &WindowFacts) -> HaloCommand {
    if !facts.kora_artwork {
        return HaloCommand::new(
            "maximize",
            fl!("halo-fill-restore"),
            HaloCommandGroup::Window,
        );
    }
    let label = if facts.maximized || facts.fullscreen {
        fl!("halo-restore-window")
    } else {
        fl!("halo-fill-window")
    };
    HaloCommand::new("maximize", label, HaloCommandGroup::Window)
        .keywords([fl!("halo-fill"), fl!("halo-restore")])
}

/// What the window can currently do, as the compositor sees it.
pub struct WindowFacts<'a> {
    pub recording: bool,
    /// Maximized, or laid out to fill its zone.
    pub maximized: bool,
    pub fullscreen: bool,
    /// The theme draws Kora's artwork, whose header names Fill and Restore apart.
    pub kora_artwork: bool,
    /// The header has a Capture button, so Screenshot and Record are no pins there.
    pub capture_button: bool,
    /// A window whose minimum and maximum sizes agree cannot be resized, so
    /// filling the screen is not a shape it has — the same test the tiling
    /// layout uses to spot a dialog.
    pub resizable: bool,
    /// The window sits on a desktop, so it can move to another.
    pub on_desktop: bool,
    pub app: Option<&'a DesktopApp>,
    /// What the window published, when its app speaks `kora_app_commands_v1`.
    pub catalog: Option<&'a Catalog>,
}

impl WindowFacts<'_> {
    /// Whether the window answers standard verb `id` itself, and can right now.
    pub fn handles(&self, id: &str) -> Option<bool> {
        self.catalog
            .and_then(|catalog| catalog.handles.get(id).copied())
    }

    /// A second window comes from the app, or from its desktop entry.
    pub fn new_window(&self) -> Option<bool> {
        self.handles("neww").or(self
            .app
            .and_then(|app| app.new_window.as_ref())
            .map(|_| true))
    }
}

/// The glyph for a symbolic icon name an app gave. Names are a closed set the
/// compositor embeds; anything else wears the generic command mark.
pub fn app_icon(name: &str) -> Icon {
    match name {
        "plus" => icons::PLUS,
        "x" => icons::X,
        "trash" | "trash-2" => icons::TRASH_2,
        "search" => icons::SEARCH,
        "settings" => icons::SETTINGS,
        "zoom-in" => icons::ZOOM_IN,
        "zoom-out" => icons::ZOOM_OUT,
        "refresh-cw" => icons::REFRESH_CW,
        "rotate-cw" => icons::ROTATE_CW,
        "share" | "share-2" => icons::SHARE_2,
        "download" => icons::DOWNLOAD,
        "upload" => icons::UPLOAD,
        "file-plus" => icons::FILE_PLUS,
        "folder-open" => icons::FOLDER_OPEN,
        "message-square-plus" => icons::MESSAGE_SQUARE_PLUS,
        "pencil" => icons::PENCIL,
        "eraser" => icons::ERASER,
        "arrow-up" => icons::ARROW_UP,
        "arrow-down" => icons::ARROW_DOWN,
        "chevron-left" => icons::CHEVRON_LEFT,
        "chevron-right" => icons::CHEVRON_RIGHT,
        "panel-left" => icons::PANEL_LEFT,
        "printer" => icons::PRINTER,
        "star" => icons::STAR,
        "pin" => icons::PIN,
        "send" => icons::SEND,
        "sparkles" => icons::SPARKLES,
        "external-link" => icons::EXTERNAL_LINK,
        "link" => icons::LINK,
        "copy" => icons::COPY,
        "history" => icons::HISTORY,
        "info" => icons::INFO,
        "eye" => icons::EYE,
        "eye-off" => icons::EYE_OFF,
        _ => icons::COMMAND,
    }
}

/// The window's verbs, in the fixed group order every window shares.
pub fn commands(facts: &WindowFacts<'_>) -> Vec<HaloCommand> {
    let mut commands = vec![
        HaloCommand::new(
            "shot",
            fl!("halo-screenshot-window"),
            HaloCommandGroup::Capture,
        )
        .icon(icons::CAMERA)
        .pinnable(!facts.capture_button),
        HaloCommand::new(
            "record",
            if facts.recording {
                fl!("window-menu-stop-recording")
            } else {
                fl!("window-menu-record")
            },
            HaloCommandGroup::Capture,
        )
        .icon(icons::CIRCLE)
        .stateful(facts.recording)
        .pinnable(!facts.capture_button),
    ];

    // Edit is the window's own: only the verbs it says it answers.
    for (id, label, keys, icon) in edit_verbs() {
        if let Some(enabled) = facts.handles(id) {
            commands.push(
                HaloCommand::new(id, label, HaloCommandGroup::Edit)
                    .icon(icon)
                    .shortcut(keys)
                    .enabled(enabled),
            );
        }
    }

    // Only an app that opens windows offers another, as its `+` does.
    if let Some(enabled) = facts.new_window() {
        let neww = HaloCommand::new("neww", fl!("halo-new-window-row"), HaloCommandGroup::App)
            .icon(icons::PLUS)
            .enabled(enabled);
        commands.push(if facts.handles("neww").is_some() {
            neww.shortcut("Ctrl+N")
        } else {
            neww
        });
    }
    if let Some(enabled) = facts.handles("find") {
        commands.push(
            HaloCommand::new("find", fl!("halo-find"), HaloCommandGroup::App)
                .icon(icons::SEARCH)
                .shortcut("Ctrl+F")
                .enabled(enabled),
        );
    }
    // Only an app with a Settings window of its own.
    if let Some(enabled) = facts.handles("settings") {
        commands.push(
            HaloCommand::new("settings", fl!("halo-settings"), HaloCommandGroup::App)
                .icon(icons::SETTINGS)
                .shortcut("Ctrl+,")
                .enabled(enabled),
        );
    }

    commands.push(
        HaloCommand::new(
            "minimize",
            fl!("halo-minimize-window"),
            HaloCommandGroup::Window,
        )
        .icon(icons::MINUS),
    );
    commands.push(
        fill_command(facts)
            .icon(icons::MAXIMIZE_2)
            .enabled(facts.resizable || facts.maximized || facts.fullscreen),
    );
    commands.push(
        HaloCommand::new(
            "fullscreen",
            fl!("halo-fullscreen-toggle"),
            HaloCommandGroup::Window,
        )
        .icon(if facts.fullscreen {
            icons::SHRINK
        } else {
            icons::FULLSCREEN
        })
        .enabled(facts.resizable || facts.fullscreen),
    );
    commands.push(
        HaloCommand::new(
            MOVE_TO_DESKTOP,
            fl!("halo-move-desktop"),
            HaloCommandGroup::Window,
        )
        .icon(icons::MONITOR_SMARTPHONE)
        .enabled(facts.on_desktop),
    );
    commands.push(
        // Never pinnable: Close is the one control the pill never sheds, so a
        // pin would only ever be a second copy of a button already there.
        HaloCommand::new("close", fl!("halo-close-window"), HaloCommandGroup::Window)
            .icon(icons::X)
            .pinnable(false),
    );

    // The app's own block. A window that publishes nothing keeps its desktop
    // entry's actions there instead.
    if let Some(catalog) = facts.catalog {
        for command in &catalog.commands {
            let mut row = HaloCommand::new(
                format!("{APP_PREFIX}{}", command.id),
                command.name.clone(),
                HaloCommandGroup::Own,
            )
            .icon(app_icon(&command.icon))
            .enabled(command.enabled);
            if !command.keys.is_empty() {
                row = row.shortcut(command.keys.clone());
            }
            if !command.section.is_empty() {
                row = row.section(command.section.clone());
            }
            if command.flags & STATEFUL != 0 {
                row = row.stateful(command.active);
            }
            // It has its own button, so a pin would only be a second copy.
            if command.flags & QUICK_SETTING != 0 {
                row = row.pinnable(false);
            }
            commands.push(row);
        }
        // A file is no verb to keep on the header, so these never pin.
        for recent in catalog.recent_items() {
            commands.push(
                HaloCommand::new(
                    format!("{RECENT_PREFIX}{}", recent.id),
                    recent.label.clone(),
                    HaloCommandGroup::Own,
                )
                .icon(icons::FILE_TEXT)
                .section(fl!("halo-recent-files"))
                .pinnable(false),
            );
        }
    } else if let Some(app) = facts.app {
        for action in &app.actions {
            commands.push(
                HaloCommand::new(
                    format!("{ACTION_PREFIX}{}", action.id),
                    action.name.clone(),
                    HaloCommandGroup::Own,
                )
                // An entry's `Icon` key is a runtime name, not one of the marks
                // this widget set embeds, so these wear the generic command
                // glyph rather than a wrong one.
                .icon(icons::COMMAND),
            );
        }
    }
    commands
}

/// The command the window is sent for `id`: one of its own, or a standard verb it
/// declares. A verb it does not declare is never sent, as a command or as keys.
pub fn app_command<'a>(catalog: &Catalog, id: &'a str) -> Option<&'a str> {
    match id.strip_prefix(APP_PREFIX) {
        Some(own) => Some(own),
        None => catalog.handles.contains_key(id).then_some(id),
    }
}

/// The toggles an app put on its Halo, in its order.
pub fn quick_settings(catalog: &Catalog) -> impl Iterator<Item = &catalog::Command> {
    catalog
        .commands
        .iter()
        .filter(|command| command.flags & QUICK_SETTING != 0)
}

/// The compositor message a command id stands for, or `None` when the id names
/// one of the window's own commands or desktop-entry actions.
pub fn message_for(id: &str) -> Option<Message> {
    Some(match id {
        "shot" => Message::Screenshot,
        "record" => Message::Record,
        "neww" => Message::NewWindow,
        "minimize" => Message::Minimize,
        "maximize" => Message::Maximize,
        "fullscreen" => Message::Fullscreen,
        "close" => Message::Close,
        _ => return None,
    })
}

/// The desktop-entry action `id` names, if it is one.
pub fn desktop_action<'a>(
    app: Option<&'a DesktopApp>,
    id: &str,
) -> Option<&'a crate::utils::desktop_action::DesktopAction> {
    let action = id.strip_prefix(ACTION_PREFIX)?;
    app?.actions.iter().find(|candidate| candidate.id == action)
}

/// Tray pins, per app id.
///
/// Per APP, not per window: pinning Screenshot in one window of an app pins it
/// in every window of that app, because a pin is a statement about the app. The
/// stateful half — whether *this* window is recording — stays on the window and
/// never comes from here.
fn store() -> &'static Mutex<HashMap<String, Vec<String>>> {
    static PINS: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();
    PINS.get_or_init(Default::default)
}

/// This app's pins, or the default tray when it has none.
pub fn pins(app_id: &str) -> Vec<String> {
    store()
        .lock()
        .unwrap()
        .get(app_id)
        .cloned()
        .unwrap_or_else(|| DEFAULT_PINS.iter().map(|id| (*id).to_owned()).collect())
}

/// Pin or unpin `id` for `app_id`, honouring the tray cap. With a `capture_button` the
/// capture pair is no pin, so it takes none of the cap.
pub fn toggle_pin(app_id: &str, id: &str, capture_button: bool) -> PinOutcome {
    let (mut kept, mut current): (Vec<_>, Vec<_>) = pins(app_id)
        .into_iter()
        .partition(|pin| capture_button && CAPTURE.contains(&pin.as_str()));
    let outcome = icetron_p::prelude::toggle_pin(&mut current, id);
    if outcome != PinOutcome::Full {
        kept.append(&mut current);
        store().lock().unwrap().insert(app_id.to_owned(), kept);
    }
    outcome
}

/// What the shell says about a pin: the header shows the change, so only a
/// refusal is said (design #354, H07).
pub fn pin_receipt(outcome: PinOutcome) -> Option<(String, Tone)> {
    match outcome {
        PinOutcome::Pinned | PinOutcome::Unpinned => None,
        PinOutcome::Full => Some((
            fl!("halo-pin-full", cap = icetron_p::prelude::TRAY_CAP),
            Tone::NeedsYou,
        )),
    }
}

/// A binding as the Halo's hints show it, "Home+K" for `Super+k`: a letter key in capitals, and
/// `Super` under the name people see.
pub fn key_text(binding: &str) -> String {
    let (mods, key) = binding.rsplit_once('+').unwrap_or(("", binding));
    let shown = |part: &str| match part {
        "Super" => "Home".to_owned(),
        part if part.chars().count() == 1 => part.to_uppercase(),
        part => part.to_owned(),
    };
    let mods = mods.split('+').filter(|part| !part.is_empty());
    mods.chain([key]).map(shown).collect::<Vec<_>>().join("+")
}

/// The palette's binding as the glyph's tooltip names it, or none when it is unbound.
pub fn palette_binding(shortcuts: &cosmic_settings_config::Shortcuts) -> Option<String> {
    shortcuts
        .shortcut_for_action(&shortcuts::Action::WindowCommands)
        .map(|keys| key_text(&keys))
}

static PALETTE_KEYS: Mutex<Option<String>> = Mutex::new(None);

pub fn set_palette_keys(shortcuts: &cosmic_settings_config::Shortcuts) {
    *PALETTE_KEYS.lock().unwrap() = palette_binding(shortcuts);
}

pub fn palette_keys() -> Option<String> {
    PALETTE_KEYS.lock().unwrap().clone()
}

/// The chat panel's own command with `query` appended as one shell-quoted
/// argument, so a question typed into the palette arrives as the
/// conversation's opening line. An empty query adds nothing.
pub fn chat_command(base: &str, query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return base.to_owned();
    }
    match shlex::try_quote(query) {
        Ok(quoted) => format!("{base} {quoted}"),
        Err(_) => base.to_owned(),
    }
}

/// Ask Chat: the `ChatPanel` system action — the one Super+C is bound to —
/// run with the palette's query as its argument.
pub fn open_chat(state: &mut State, query: &str) {
    let Some(base) = state
        .common
        .config
        .system_actions
        .get(&shortcuts::action::System::ChatPanel)
        .cloned()
    else {
        tracing::warn!("no ChatPanel system action is configured, so Ask Chat has nowhere to go");
        return;
    };
    state.spawn_command(chat_command(&base, query));
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_chat_command_carries_the_query_as_one_argument() {
        use super::chat_command;
        assert_eq!(chat_command("agentos-chat-panel", ""), "agentos-chat-panel");
        assert_eq!(
            chat_command("agentos-chat-panel", "  "),
            "agentos-chat-panel"
        );
        assert_eq!(
            chat_command("agentos-chat-panel", "plain"),
            "agentos-chat-panel plain"
        );
        assert_eq!(
            chat_command("agentos-chat-panel", "how do I fill this window?"),
            "agentos-chat-panel 'how do I fill this window?'"
        );
    }

    use super::*;
    use crate::dbus::notifications::plain;
    use crate::utils::desktop_action::DesktopApp;
    use icetron_p::prelude::TRAY_CAP;

    #[test]
    fn hints_write_the_configured_binding_with_its_letter_in_capitals() {
        use cosmic_settings_config::{Binding, Shortcuts};
        use std::str::FromStr;

        assert_eq!(key_text("Super+k"), "Home+K");
        assert_eq!(key_text("Super+Shift+m"), "Home+Shift+M");
        assert_eq!(key_text("Super+F11"), "Home+F11");
        assert_eq!(key_text("Alt+F4"), "Alt+F4");
        assert_eq!(key_text("Super"), "Home");
        assert_eq!(key_text("Super+Ctrl+Up"), "Home+Ctrl+Up");

        let mut keys = Shortcuts::default();
        assert_eq!(palette_binding(&keys), None);
        keys.0.insert(
            Binding::from_str("Super+k").unwrap(),
            shortcuts::Action::WindowCommands,
        );
        assert_eq!(palette_binding(&keys).as_deref(), Some("Home+K"));
    }

    #[test]
    fn pin_receipts_read_as_the_prototype_writes_them() {
        let receipt = |outcome| pin_receipt(outcome).map(|(text, tone)| (plain(text), tone));
        assert_eq!(receipt(PinOutcome::Pinned), None);
        assert_eq!(receipt(PinOutcome::Unpinned), None);
        assert_eq!(
            receipt(PinOutcome::Full),
            Some((
                format!("Tray is full ({TRAY_CAP}) — the halo is a pill, not a toolbar"),
                Tone::NeedsYou
            ))
        );
    }

    fn facts<'a>(app: Option<&'a DesktopApp>) -> WindowFacts<'a> {
        WindowFacts {
            recording: false,
            maximized: false,
            fullscreen: false,
            kora_artwork: false,
            capture_button: false,
            resizable: true,
            on_desktop: true,
            app,
            catalog: None,
        }
    }

    fn app(entry: &str) -> DesktopApp {
        DesktopApp::from_content(std::path::Path::new("/apps/example.desktop"), entry).unwrap()
    }

    /// Design #388: Kora's palette names the half of Fill a click does, and finds it by
    /// either word; another theme keeps the toggle's one name.
    #[test]
    fn fill_is_named_for_what_it_does_and_found_by_either_half() {
        let mut facts = facts(None);
        let fill = |facts: &WindowFacts| {
            let list = commands(facts);
            let command = list.iter().find(|c| c.id == "maximize").unwrap().clone();
            let found = ["fill", "restore"].map(|query| {
                icetron_p::prelude::matching(std::slice::from_ref(&command), query).len()
            });
            (command.label, found)
        };
        assert_eq!(fill(&facts).0, "Fill / restore");
        facts.kora_artwork = true;
        assert_eq!(fill(&facts), ("Fill window".into(), [1, 1]));
        facts.maximized = true;
        assert_eq!(fill(&facts), ("Restore window".into(), [1, 1]));
        facts.maximized = false;
        facts.fullscreen = true;
        assert_eq!(fill(&facts).0, "Restore window");
    }

    /// A window that cannot be resized has no filled shape to go to, so the
    /// verbs that would put it in one say so rather than silently doing nothing.
    #[test]
    fn a_fixed_size_window_keeps_its_size_verbs_visible_but_dead() {
        let mut facts = facts(None);
        facts.resizable = false;
        let fixed = commands(&facts);
        for id in ["maximize", "fullscreen"] {
            let command = fixed.iter().find(|c| c.id == id).unwrap();
            assert!(!command.enabled, "{id}");
        }
        // Already in that state, leaving it is exactly what it needs.
        facts.fullscreen = true;
        let leaving = commands(&facts);
        assert!(
            leaving
                .iter()
                .find(|c| c.id == "fullscreen")
                .unwrap()
                .enabled
        );
    }

    /// Its block is headed by the app's name, as an app's own commands are.
    #[test]
    fn a_desktop_entry_contributes_its_own_actions_under_the_app_name() {
        let app = app(
            "[Desktop Entry]\nType=Application\nName=Example\nActions=compose;\n\
             [Desktop Action compose]\nName=Compose\nExec=example --compose\n",
        );
        let commands = commands(&facts(Some(&app)));
        let action = commands
            .iter()
            .find(|c| c.id == format!("{ACTION_PREFIX}compose"))
            .expect("the entry's action is offered");
        assert_eq!(action.label, "Compose");
        assert_eq!(action.group, HaloCommandGroup::Own);
        assert!(action.section.is_none());
        assert!(desktop_action(Some(&app), &action.id).is_some());
        // Namespaced, so an entry cannot shadow a window verb.
        assert!(message_for(&action.id).is_none());
        assert!(message_for("close").is_some());
    }

    #[test]
    fn move_to_desktop_sits_before_close_and_needs_a_desktop() {
        let mut facts = facts(None);
        let window: Vec<_> = commands(&facts)
            .into_iter()
            .filter(|c| c.group == HaloCommandGroup::Window)
            .collect();
        let ids: Vec<_> = window.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(&ids[ids.len() - 2..], [MOVE_TO_DESKTOP, "close"]);
        let row = &window[ids.len() - 2];
        assert_eq!(row.label, "Move to Desktop…");
        assert!(row.enabled && row.pinnable);
        facts.on_desktop = false;
        assert!(
            !commands(&facts)
                .iter()
                .find(|c| c.id == MOVE_TO_DESKTOP)
                .unwrap()
                .enabled
        );
    }

    /// Close is always in the pill, so a pin would only ever duplicate it.
    #[test]
    fn close_is_never_pinnable() {
        let commands = commands(&facts(None));
        assert!(!commands.iter().find(|c| c.id == "close").unwrap().pinnable);
        assert!(commands.iter().find(|c| c.id == "shot").unwrap().pinnable);
    }

    #[test]
    fn the_window_group_says_minimize_not_park() {
        let window: Vec<_> = commands(&facts(None))
            .into_iter()
            .filter(|c| c.group == HaloCommandGroup::Window)
            .map(|c| (c.id, c.label))
            .collect();
        assert_eq!(window[0], ("minimize".into(), "Minimize window".into()));
        assert!(matches!(message_for("minimize"), Some(Message::Minimize)));
        assert_eq!(fl!("halo-minimize"), "Minimize");
    }

    #[test]
    fn pins_start_at_the_capture_pair_and_are_kept_per_app() {
        assert_eq!(pins("pins-test-a"), DEFAULT_PINS);
        assert_eq!(
            toggle_pin("pins-test-a", "shot", false),
            PinOutcome::Unpinned
        );
        assert_eq!(pins("pins-test-a"), ["record"]);
        assert_eq!(pins("pins-test-b"), DEFAULT_PINS);
        assert_eq!(
            toggle_pin("pins-test-a", "minimize", false),
            PinOutcome::Pinned
        );
        assert_eq!(
            toggle_pin("pins-test-a", "maximize", false),
            PinOutcome::Pinned
        );
        assert_eq!(pins("pins-test-a").len(), TRAY_CAP);
        assert_eq!(
            toggle_pin("pins-test-a", "fullscreen", false),
            PinOutcome::Full
        );
        assert_eq!(pins("pins-test-a").len(), TRAY_CAP);
    }

    /// Design #429: behind a Capture button the pair is no pin and takes none of the cap.
    #[test]
    fn a_capture_button_leaves_the_whole_cap_to_other_pins() {
        let mut facts = facts(None);
        facts.capture_button = true;
        let list = commands(&facts);
        for id in CAPTURE {
            assert!(!list.iter().find(|c| c.id == id).unwrap().pinnable, "{id}");
        }
        for id in ["minimize", "maximize", "fullscreen"] {
            assert_eq!(toggle_pin("pins-test-c", id, true), PinOutcome::Pinned);
        }
        assert_eq!(toggle_pin("pins-test-c", "movews", true), PinOutcome::Full);
        let drawn = icetron_p::prelude::pinned_commands(&list, &pins("pins-test-c")).len();
        assert_eq!(drawn, TRAY_CAP);
    }

    fn catalog() -> Catalog {
        use crate::wayland::protocols::app_commands::catalog::{BOUND, Command};
        let mut catalog = Catalog::default();
        catalog.handle("copy".into(), 0).unwrap();
        catalog.handle("neww".into(), 1).unwrap();
        for (index, flags) in [0, 0, QUICK_SETTING | STATEFUL, 0, 0, 0, 0, BOUND]
            .into_iter()
            .enumerate()
        {
            catalog
                .add(Command {
                    id: format!("slate.c{index}"),
                    name: format!("Command {index}"),
                    keys: String::new(),
                    section: if index < 4 {
                        "File".into()
                    } else {
                        String::new()
                    },
                    icon: "zoom-in".into(),
                    flags,
                    enabled: true,
                    active: false,
                })
                .unwrap();
        }
        catalog.set_state("slate.c2", 1).unwrap();
        catalog
    }

    /// An undeclared verb is not listed, so nothing can pick it; a declared one goes to the app.
    #[test]
    fn edit_and_find_go_only_to_a_window_that_declares_them() {
        let catalog = catalog();
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let listed = commands(&facts);
        for id in ["undo", "redo", "cut", "paste", "selall", "markv", "find"] {
            assert!(listed.iter().all(|c| c.id != id), "{id} is listed");
            assert_eq!(app_command(&catalog, id), None, "{id} is sent");
        }
        assert!(message_for("copy").is_none());
        assert_eq!(app_command(&catalog, "copy"), Some("copy"));
        assert_eq!(
            app_command(&catalog, &format!("{APP_PREFIX}slate.c0")),
            Some("slate.c0")
        );
    }

    /// Edit lists only the verbs the window says it answers, as it can now.
    #[test]
    fn a_window_s_edit_group_is_the_verbs_it_handles() {
        let catalog = catalog();
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let listed = commands(&facts);
        let edit: Vec<_> = listed
            .iter()
            .filter(|c| c.group == HaloCommandGroup::Edit)
            .collect();
        assert_eq!(edit.len(), 1);
        assert_eq!(edit[0].id, "copy");
        assert!(!edit[0].enabled);
        assert_eq!(edit[0].shortcut.as_deref(), Some("Ctrl+C"));
        assert!(listed.iter().any(|c| c.id == "neww" && c.enabled));
        assert!(
            commands(&self::facts(None))
                .iter()
                .all(|c| c.group != HaloCommandGroup::Edit)
        );
    }

    /// The app's own commands make the last block, apart from the shell's ids.
    #[test]
    fn a_window_s_own_commands_follow_the_system_groups() {
        let catalog = catalog();
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let commands = commands(&facts);
        let own: Vec<_> = commands
            .iter()
            .filter(|c| c.group == HaloCommandGroup::Own)
            .collect();
        assert_eq!(own.len(), 8);
        assert_eq!(own[0].id, format!("{APP_PREFIX}slate.c0"));
        assert_eq!(own[0].section.as_deref(), Some("File"));
        assert_eq!(own[0].icon, Some(icons::ZOOM_IN));
        assert!(own[2].stateful && own[2].on);
        assert_eq!(commands.last().unwrap().group, HaloCommandGroup::Own);
        assert!(message_for(&own[0].id).is_none());
    }

    /// An app that publishes its own commands no longer gets its desktop entry's.
    #[test]
    fn desktop_entry_actions_stand_in_only_for_a_silent_window() {
        let app = app(
            "[Desktop Entry]\nType=Application\nName=Example\nActions=compose;\n\
             [Desktop Action compose]\nName=Compose\nExec=example --compose\n",
        );
        let silent = commands(&facts(Some(&app)));
        assert!(
            silent
                .iter()
                .any(|c| c.id == format!("{ACTION_PREFIX}compose")
                    && c.group == HaloCommandGroup::Own)
        );
        let catalog = catalog();
        let mut facts = facts(Some(&app));
        facts.catalog = Some(&catalog);
        assert!(
            commands(&facts)
                .iter()
                .all(|c| !c.id.starts_with(ACTION_PREFIX))
        );
    }

    /// A quick setting has its own button, so its palette row cannot be pinned too.
    #[test]
    fn a_quick_setting_is_on_the_halo_and_never_pinned() {
        let catalog = catalog();
        let quick: Vec<_> = quick_settings(&catalog).map(|c| c.id.as_str()).collect();
        assert_eq!(quick, ["slate.c2"]);
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let commands = commands(&facts);
        let row = |id: &str| {
            commands
                .iter()
                .find(|c| c.id == format!("{APP_PREFIX}{id}"))
                .unwrap()
        };
        assert!(!row("slate.c2").pinnable && row("slate.c2").stateful);
        assert!(row("slate.c0").pinnable);
    }

    /// The App group has no App info or Close all, and Settings and New window
    /// only for an app that has them.
    #[test]
    fn the_app_group_offers_only_what_the_app_does() {
        let silent = commands(&facts(None));
        for id in ["settings", "info", "closeall", "neww"] {
            assert!(silent.iter().all(|c| c.id != id), "{id} is listed");
        }
        let catalog = catalog();
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let listed = commands(&facts);
        assert!(listed.iter().any(|c| c.id == "neww"));
        assert!(listed.iter().all(|c| c.id != "settings"));

        let mut catalog = catalog.clone();
        catalog.handle("settings".into(), 1).unwrap();
        let mut facts = self::facts(None);
        facts.catalog = Some(&catalog);
        let listed = commands(&facts);
        let settings = listed.iter().find(|c| c.id == "settings").unwrap();
        assert_eq!(settings.group, HaloCommandGroup::App);
        assert_eq!(settings.shortcut.as_deref(), Some("Ctrl+,"));
        assert_eq!(app_command(&catalog, "settings"), Some("settings"));
    }

    /// The window's recent files follow its own commands, newest first, and never pin.
    #[test]
    fn recent_files_follow_the_apps_commands() {
        use crate::wayland::protocols::app_commands::catalog::Recent;
        let mut catalog = catalog();
        for (id, label, timestamp) in [("doc-a", "notes.md", 10), ("doc-b", "plan.md", 20)] {
            catalog
                .add_recent(Recent {
                    id: id.into(),
                    label: label.into(),
                    sublabel: String::new(),
                    timestamp,
                })
                .unwrap();
        }
        let mut facts = facts(None);
        facts.catalog = Some(&catalog);
        let listed = commands(&facts);
        let recents: Vec<_> = listed
            .iter()
            .skip_while(|c| !c.id.starts_with(RECENT_PREFIX))
            .collect();
        let shown: Vec<_> = recents.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(shown, ["plan.md", "notes.md"]);
        assert_eq!(recents[0].id, format!("{RECENT_PREFIX}doc-b"));
        assert!(recents.iter().all(|c| c.group == HaloCommandGroup::Own
            && c.section.as_deref() == Some(fl!("halo-recent-files").as_str())
            && !c.pinnable
            && message_for(&c.id).is_none()));
        assert!(
            commands(&self::facts(None))
                .iter()
                .all(|c| !c.id.starts_with(RECENT_PREFIX))
        );
    }

    #[test]
    fn an_unknown_icon_name_wears_the_generic_mark() {
        assert_eq!(app_icon("zoom-in"), icons::ZOOM_IN);
        assert_eq!(app_icon("eye-off"), icons::EYE_OFF);
        assert_eq!(app_icon("../../etc/passwd"), icons::COMMAND);
        assert_eq!(app_icon(""), icons::COMMAND);
    }
}
