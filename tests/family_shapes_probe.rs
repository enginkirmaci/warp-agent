//! The family's shapes stay in the kit.
//!
//! Every app used to carry its own copy of the title bar's window control, the
//! card, and the primary button. They drifted — one height ignored the text
//! size, two cards used two fills, a button's disabled opacity differed — and
//! the copies were only found by reading all five trees by hand.
//!
//! This probe scans this app's own sources for the *geometry* of a shape the
//! kit already draws. It is a source scan rather than a rendered check, for the
//! same reason the kit's `palette_follows_probe` is: gpui reports bounds, not
//! intent, and "someone wrote a second window control" is intent.
//!
//! A thin wrapper that only resolves an asset path is fine and does not trip
//! these rules; re-declaring the box is what does.

/// This app's drawing code, as it ships.
const APP_SOURCES: [(&str, &str); 1] = [("ui/window.rs", include_str!("../src/ui/window.rs"))];

/// The bar control's geometry, written out by hand.
const WINDOW_CONTROL_WIDTH: &str = ".w(px(36.))";
const WINDOW_CONTROL_HEIGHT: &str = ".h(px(theme::TITLEBAR_H))";

/// Definitions that must not exist beside the kit's.
const FORBIDDEN_DEFINITIONS: [(&str, &str); 4] = [
    ("shell::window_control", "fn window_button_glyph"),
    ("shell::window_control", "fn window_control"),
    ("shell::card", "fn card_head"),
    ("controls::button", "fn primary_button"),
];

fn code_lines(source: &str) -> impl Iterator<Item = &str> {
    source.lines().filter(|line| {
        let t = line.trim_start();
        // a doc comment may name a helper it delegates to; a definition may not
        !t.starts_with("//") && !t.starts_with("///") && !t.starts_with("*")
    })
}

#[test]
fn the_window_control_is_not_drawn_by_hand() {
    let mut offenders = Vec::new();
    for (file, source) in APP_SOURCES {
        let width = source.contains(WINDOW_CONTROL_WIDTH);
        let height = source.contains(WINDOW_CONTROL_HEIGHT);
        if width && height {
            offenders.push(format!(
                "{file}: declares the bar control's own box ({WINDOW_CONTROL_WIDTH} + \
                 {WINDOW_CONTROL_HEIGHT}); use shell::window_button"
            ));
        }
        for line in code_lines(source) {
            for (kit_shape, definition) in FORBIDDEN_DEFINITIONS {
                if line.trim_start().starts_with(definition) {
                    offenders.push(format!("{file}: {} re-implements {kit_shape}", line.trim()));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "these re-implement a shape the kit owns:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_titlebar_uses_the_shared_family_row() {
    let titlebar = include_str!("../src/ui/window.rs");
    assert!(
        titlebar.contains("shell::family_links"),
        "the title bar uses shell::family_links instead of a local sibling row"
    );
}
