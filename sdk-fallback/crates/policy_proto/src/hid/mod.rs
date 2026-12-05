//! The wire's control vocabulary: USB HID extended usages, the usage page in
//! the high 16 bits of a `u32` and the usage id in the low 16. The code space
//! keyboards and mice put on the bus, that the W3C UI Events `code` names are
//! defined against, and that SDL, IOKit and evdev map to. A keyboard usage
//! names a key *position* (`KeyA` is the key where A sits on a US keyboard).
//! Keys are opaque integers to the protocol: only the two places that turn a
//! usage into something else, the injector and the recorder, need to know
//! which key one is. What is named here is what a receiver recognises by
//! identity: the mouse's axes and buttons, and the device kinds.

mod names;

pub const GENERIC_DESKTOP_PAGE: u16 = 0x01;
pub const KEYBOARD_PAGE: u16 = 0x07;
pub const BUTTON_PAGE: u16 = 0x09;
pub const CONSUMER_PAGE: u16 = 0x0C;

/// The extended usage of `id` on `page`.
pub const fn usage(page: u16, id: u16) -> u32 {
    ((page as u32) << 16) | id as u32
}

pub const fn page(usage: u32) -> u16 {
    (usage >> 16) as u16
}

pub const fn id(usage: u32) -> u16 {
    usage as u16
}

/// Pointer motion, relative counts.
pub const MOUSE_X: u32 = usage(GENERIC_DESKTOP_PAGE, 0x30);
pub const MOUSE_Y: u32 = usage(GENERIC_DESKTOP_PAGE, 0x31);
/// The wheel, in notches, + is up.
pub const WHEEL: u32 = usage(GENERIC_DESKTOP_PAGE, 0x38);
/// Horizontal scrolling, in notches, + is right.
pub const AC_PAN: u32 = usage(CONSUMER_PAGE, 0x238);
/// The mouse buttons: primary (left), secondary (right), tertiary (middle),
/// then the side buttons, back and forward.
pub const BUTTON_1: u32 = usage(BUTTON_PAGE, 1);
pub const BUTTON_2: u32 = usage(BUTTON_PAGE, 2);
pub const BUTTON_3: u32 = usage(BUTTON_PAGE, 3);
pub const BUTTON_4: u32 = usage(BUTTON_PAGE, 4);
pub const BUTTON_5: u32 = usage(BUTTON_PAGE, 5);
/// Device kinds: the HID application usages of a keyboard and a mouse.
pub const KEYBOARD: u32 = usage(GENERIC_DESKTOP_PAGE, 0x06);
pub const MOUSE: u32 = usage(GENERIC_DESKTOP_PAGE, 0x02);

/// A usage's display name, for logs and dashboards: the UI Events `code`
/// name of a key, `MouseLeft` and the like for the buttons, the axes and
/// the device kinds by their names here. `None` for a usage the table
/// lacks; [`describe`] always says something.
pub fn name(usage: u32) -> Option<&'static str> {
    names::NAMES
        .binary_search_by_key(&usage, |(u, _)| *u)
        .ok()
        .map(|i| names::NAMES[i].1)
}

/// The usage's name, or its page and id in hex.
pub fn describe(usage: u32) -> String {
    match name(usage) {
        Some(name) => name.to_owned(),
        None => format!("{:#04x}/{:#06x}", page(usage), id(usage)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usages_split_into_page_and_id() {
        assert_eq!(usage(0x07, 0x04), 0x0007_0004);
        assert_eq!((page(MOUSE_X), id(MOUSE_X)), (GENERIC_DESKTOP_PAGE, 0x30));
        assert_eq!((page(AC_PAN), id(AC_PAN)), (CONSUMER_PAGE, 0x238));
    }

    #[test]
    fn names_are_sorted_and_name_the_controls_here() {
        assert!(names::NAMES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(name(usage(KEYBOARD_PAGE, 0x04)), Some("KeyA"));
        assert_eq!(name(BUTTON_1), Some("MouseLeft"));
        assert_eq!(name(BUTTON_5), Some("MouseX2"));
        assert_eq!(name(MOUSE_X), Some("MouseX"));
        assert_eq!(name(WHEEL), Some("Wheel"));
        assert_eq!(name(AC_PAN), Some("AcPan"));
        assert_eq!(name(KEYBOARD), Some("Keyboard"));
        assert_eq!(name(MOUSE), Some("Mouse"));
        assert_eq!(name(usage(KEYBOARD_PAGE, 0xffff)), None);
        assert_eq!(describe(usage(KEYBOARD_PAGE, 0xffff)), "0x07/0xffff");
    }
}
