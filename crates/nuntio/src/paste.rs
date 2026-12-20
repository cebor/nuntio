//! Where a paste goes and whether it needs confirmation, decided without
//! the window: `Core::clipboard_pasted` and `Core::paste` carry it out.

use nuntio_term::PasteSource;

use crate::event::Pasted;

/// The pane a paste was asked for, as it is now that the clipboard was read.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    /// The pane still exists.
    pub alive: bool,
    /// It is the focused pane of the active tab.
    pub focused: bool,
    /// The find bar is open.
    pub search_open: bool,
}

/// What to do with what the clipboard held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Nothing: the pane closed meanwhile, or the content can't go where
    /// the paste was asked for.
    Drop,
    /// The first line of the text extends the find bar's query.
    FindBar,
    /// Paste the text into the pane.
    Text,
    /// Paste the files as shell words, each with a space after it.
    Paths,
    /// An image: sent as a PNG paste event if `offer_png` (the program uses
    /// paste events), else saved and pasted as a path like a dropped file.
    /// `ctrl_v_on_error`: if that fails, send Ctrl+V so the program can read
    /// the clipboard itself.
    Image {
        offer_png: bool,
        ctrl_v_on_error: bool,
    },
    /// An image nuntio can't decode: Ctrl+V lets the program read it.
    CtrlV,
}

/// Where `content`, read for a paste from `source` into the pane `target`,
/// goes. The clipboard feeds the find bar while the pane is focused and the
/// bar open; the primary selection (middle click) always goes to the pane
/// clicked. Files and images can't go into the find bar. `paste_events` is
/// asked only for images (it queries the foreground process).
pub fn plan(
    content: &Pasted,
    source: PasteSource,
    target: Target,
    paste_events: impl FnOnce() -> bool,
) -> Plan {
    let Target {
        alive,
        focused,
        search_open,
    } = target;
    match content {
        Pasted::Nothing => Plan::Drop,
        Pasted::Text(_) if !alive => Plan::Drop,
        Pasted::Text(_) if source == PasteSource::Clipboard && focused && search_open => {
            Plan::FindBar
        }
        Pasted::Text(_) => Plan::Text,
        Pasted::Files(_) if search_open || !alive => Plan::Drop,
        Pasted::Files(_) => Plan::Paths,
        Pasted::Image(_) if !alive || search_open => Plan::Drop,
        Pasted::Image(_) => Plan::Image {
            offer_png: paste_events(),
            ctrl_v_on_error: focused,
        },
        Pasted::UnreadableImage if alive && focused && !search_open => Plan::CtrlV,
        Pasted::UnreadableImage => Plan::Drop,
    }
}

/// How pasted text reaches the program.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Write,
    /// Ask first, with this message: the same paste again goes through.
    Confirm(String),
}

/// Whether `text` is written at once. `guarded`: the program uses paste
/// events or bracketed paste, so line breaks don't run anything.
pub fn delivery(text: &str, confirm_paste: bool, guarded: bool) -> Delivery {
    match paste_warning(text) {
        Some(message) if confirm_paste && !guarded => Delivery::Confirm(message),
        _ => Delivery::Write,
    }
}

/// Why pasting `text` without bracketed paste needs confirmation: each
/// line break works like Enter, so the shell runs the lines at once.
fn paste_warning(text: &str) -> Option<String> {
    if !text.contains(['\n', '\r']) {
        return None;
    }
    let lines = text.lines().filter(|line| !line.trim().is_empty()).count();
    Some(if lines > 1 {
        format!("{lines} lines would run at once; paste again to run them")
    } else {
        "the text has a line break and would run at once; paste again to run it".into()
    })
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use PasteSource::{Clipboard, Primary};

    use super::*;

    fn target(alive: bool, focused: bool, search_open: bool) -> Target {
        Target {
            alive,
            focused,
            search_open,
        }
    }

    fn image() -> Pasted {
        Pasted::Image(arboard::ImageData {
            width: 1,
            height: 1,
            bytes: Cow::Owned(vec![0; 4]),
        })
    }

    fn text() -> Pasted {
        Pasted::Text("ls".into())
    }

    #[test]
    fn nothing_is_dropped() {
        let plan = plan(
            &Pasted::Nothing,
            Clipboard,
            target(true, true, false),
            || panic!("not an image"),
        );
        assert_eq!(plan, Plan::Drop);
    }

    #[test]
    fn text_goes_to_the_pane_asked_for() {
        let text_plan = |source, t| plan(&text(), source, t, || panic!("not an image"));
        assert_eq!(
            text_plan(Clipboard, target(false, true, true)),
            Plan::Drop,
            "pane gone"
        );
        assert_eq!(
            text_plan(Clipboard, target(true, true, true)),
            Plan::FindBar
        );
        assert_eq!(text_plan(Clipboard, target(true, true, false)), Plan::Text);
        assert_eq!(
            text_plan(Clipboard, target(true, false, true)),
            Plan::Text,
            "unfocused"
        );
        assert_eq!(
            text_plan(Primary, target(true, true, true)),
            Plan::Text,
            "middle click"
        );
    }

    #[test]
    fn files_are_dropped_in_the_find_bar_or_without_a_pane() {
        let files = Pasted::Files(vec!["/a b".into()]);
        let files_plan = |t| plan(&files, Clipboard, t, || panic!("not an image"));
        assert_eq!(files_plan(target(true, true, false)), Plan::Paths);
        assert_eq!(
            files_plan(target(true, false, false)),
            Plan::Paths,
            "unfocused"
        );
        assert_eq!(files_plan(target(true, true, true)), Plan::Drop, "find bar");
        assert_eq!(
            files_plan(target(false, true, false)),
            Plan::Drop,
            "pane gone"
        );
    }

    #[test]
    fn images_offer_png_only_with_paste_events() {
        assert_eq!(
            plan(&image(), Clipboard, target(true, true, false), || true),
            Plan::Image {
                offer_png: true,
                ctrl_v_on_error: true
            }
        );
        assert_eq!(
            plan(&image(), Clipboard, target(true, false, false), || false),
            Plan::Image {
                offer_png: false,
                ctrl_v_on_error: false
            },
            "unfocused: no Ctrl+V on failure"
        );
    }

    #[test]
    fn images_are_dropped_without_a_pane_or_with_the_find_bar() {
        for t in [target(false, true, false), target(true, true, true)] {
            assert_eq!(
                plan(&image(), Clipboard, t, || panic!("asked for paste events")),
                Plan::Drop
            );
        }
    }

    #[test]
    fn unreadable_images_send_ctrl_v_only_to_the_focused_pane() {
        let unreadable = |t| plan(&Pasted::UnreadableImage, Clipboard, t, || panic!());
        assert_eq!(unreadable(target(true, true, false)), Plan::CtrlV);
        assert_eq!(
            unreadable(target(true, false, false)),
            Plan::Drop,
            "unfocused"
        );
        assert_eq!(unreadable(target(true, true, true)), Plan::Drop, "find bar");
        assert_eq!(
            unreadable(target(false, true, false)),
            Plan::Drop,
            "pane gone"
        );
    }

    #[test]
    fn line_breaks_need_confirmation_without_guard() {
        assert_eq!(delivery("ls -la", true, false), Delivery::Write);
        assert_eq!(
            delivery("rm -rf build\n", true, false),
            Delivery::Confirm(
                "the text has a line break and would run at once; paste again to run it".into()
            )
        );
        assert_eq!(
            delivery("cd /tmp\r\nls\n\nmake\n", true, false),
            Delivery::Confirm("3 lines would run at once; paste again to run them".into())
        );
        assert_eq!(delivery("make\n", true, true), Delivery::Write, "guarded");
        assert_eq!(
            delivery("make\n", false, false),
            Delivery::Write,
            "no confirmation"
        );
    }
}
