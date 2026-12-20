//! xkb keymap construction and the per-session key state.

use xkbcommon::xkb;

use crate::{Error, Result};

#[derive(Debug, Clone, Default)]
pub struct KeymapNames {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
}

/// Compile a keymap from RMLVO names and return its text (format v1).
pub fn keymap_from_names(names: &KeymapNames) -> Result<String> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &ctx,
        &names.rules,
        &names.model,
        &names.layout,
        &names.variant,
        names.options.clone(),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| Error::Xkb(format!("cannot compile keymap {names:?}")))?;
    Ok(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1))
}

/// Name of the keysym `evdev_code` gives on its first level in the first
/// layout, e.g. `Control_L`.
pub fn key_name(text: &str, evdev_code: u32) -> Result<String> {
    let keymap = KeyState::from_text(text)?.keymap;
    let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(evdev_code + 8), 0, 0);
    Ok(syms
        .first()
        .map_or_else(String::new, |s| xkb::keysym_get_name(*s)))
}

/// Tracks modifier state for the virtual keyboard from raw key events.
pub struct KeyState {
    pub keymap: xkb::Keymap,
    state: xkb::State,
    pub text: String,
    /// Original unstripped keymap text when compiled with repeat disabled, so
    /// unchanged `SetKeymap` updates can still be skipped.
    raw_text: Option<String>,
    last_mods: (u32, u32, u32, u32),
}

impl KeyState {
    pub fn from_text(text: &str) -> Result<Self> {
        Self::compile(text, false)
    }

    pub fn compile(text: &str, disable_repeat: bool) -> Result<Self> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let mut keymap = xkb::Keymap::new_from_string(
            &ctx,
            text.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| Error::Xkb("cannot compile keymap text".into()))?;
        let (compiled, raw_text) = if disable_repeat {
            keymap = disable_key_repeat(&ctx, &keymap)?;
            (
                keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
                Some(text.to_owned()),
            )
        } else {
            (text.to_owned(), None)
        };
        let state = xkb::State::new(&keymap);
        Ok(Self {
            keymap,
            state,
            text: compiled,
            raw_text,
            last_mods: (0, 0, 0, 0),
        })
    }

    pub fn matches(&self, text: &str) -> bool {
        self.raw_text.as_deref() == Some(text) || self.text == text
    }

    #[cfg(test)]
    pub fn default_us() -> Result<Self> {
        Self::load(None, false)
    }

    pub fn load(text: Option<&str>, disable_repeat: bool) -> Result<Self> {
        match text {
            Some(t) => Self::compile(t, disable_repeat),
            None => Self::compile(
                &keymap_from_names(&KeymapNames {
                    layout: "us".into(),
                    ..Default::default()
                })?,
                disable_repeat,
            ),
        }
    }

    /// Apply a key event. Returns the new `(depressed, latched, locked, group)`
    /// when it changed.
    pub fn update(&mut self, evdev_code: u32, pressed: bool) -> Option<(u32, u32, u32, u32)> {
        let dir = if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        };
        self.state
            .update_key(xkb::Keycode::new(evdev_code.saturating_add(8)), dir);
        let mods = self.mods();
        if mods != self.last_mods {
            self.last_mods = mods;
            Some(mods)
        } else {
            None
        }
    }

    /// Take over the state of `old`, a different keymap: its locked layout,
    /// the keys still `held`, then its locked modifiers (matched by name).
    /// Returns the resulting `(depressed, latched, locked, group)`.
    pub fn carry_over(
        &mut self,
        old: &KeyState,
        held: impl IntoIterator<Item = u32>,
    ) -> (u32, u32, u32, u32) {
        let layout = old.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED);
        let layout = if layout < self.keymap.num_layouts() {
            layout
        } else {
            0
        };
        // Held keys are replayed in the carried layout, and before the
        // locked modifiers are set, so a held lock key does not count them
        // as its own and clear them on release.
        self.state.update_mask(0, 0, 0, 0, 0, layout);
        for code in held {
            self.state.update_key(
                xkb::Keycode::new(code.saturating_add(8)),
                xkb::KeyDirection::Down,
            );
        }
        let old_locked = old.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let mut locked = 0;
        for i in 0..old.keymap.num_mods() {
            if old_locked & (1 << i) == 0 {
                continue;
            }
            let index = self.keymap.mod_get_index(old.keymap.mod_get_name(i));
            if index != xkb::MOD_INVALID {
                locked |= 1 << index;
            }
        }
        self.state.update_mask(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            self.state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            layout,
        );
        self.last_mods = self.mods();
        self.last_mods
    }

    /// Lock or unlock Caps Lock and Num Lock, leaving the other modifiers
    /// and the layout alone. Returns the new `(depressed, latched, locked,
    /// group)`, to send even when unchanged here: Hyprland's
    /// `numlock_by_default` locks Num Lock on a new virtual keyboard.
    pub fn set_locks(&mut self, caps: bool, num: bool) -> (u32, u32, u32, u32) {
        let mut locked = self.state.serialize_mods(xkb::STATE_MODS_LOCKED);
        for (name, on) in [(xkb::MOD_NAME_CAPS, caps), (xkb::MOD_NAME_NUM, num)] {
            let index = self.keymap.mod_get_index(name);
            if index == xkb::MOD_INVALID {
                continue;
            }
            if on {
                locked |= 1 << index;
            } else {
                locked &= !(1 << index);
            }
        }
        self.state.update_mask(
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked,
            self.state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_LOCKED),
        );
        self.last_mods = self.mods();
        self.last_mods
    }

    fn mods(&self) -> (u32, u32, u32, u32) {
        (
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        )
    }

    pub fn reset(&mut self) {
        self.state = xkb::State::new(&self.keymap);
        self.last_mods = (0, 0, 0, 0);
    }
}

/// Rewrite libxkbcommon's canonical XKB v1 keymap so auto-repeat is disabled on
/// every key (`xkb_keymap_key_repeats` is false for all keys).
fn disable_key_repeat(ctx: &xkb::Context, keymap: &xkb::Keymap) -> Result<xkb::Keymap> {
    let canonical = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    let mut out = String::with_capacity(canonical.len() + 32);
    let mut in_symbols = false;
    let mut found_symbols = false;

    for line in canonical.lines() {
        if !in_symbols && line.starts_with("xkb_symbols ") && line.ends_with('{') {
            in_symbols = true;
            found_symbols = true;
            out.push_str(line);
            out.push_str("\n\tkey.repeat = false;\n");
            continue;
        }
        if in_symbols {
            if line == "};" {
                in_symbols = false;
            } else if is_repeat_true(line) {
                out.push_str("\t\trepeat= No");
                if line.trim_end().ends_with(',') {
                    out.push(',');
                }
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !found_symbols {
        return Err(Error::Xkb("keymap has no xkb_symbols section".into()));
    }

    let stripped = xkb::Keymap::new_from_string(
        ctx,
        out,
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or_else(|| Error::Xkb("cannot compile non-repeating keymap".into()))?;
    for raw in stripped.min_keycode().raw()..=stripped.max_keycode().raw() {
        if stripped.key_repeats(xkb::Keycode::new(raw)) {
            return Err(Error::Xkb(format!(
                "keycode {raw} still repeats after stripping repeat"
            )));
        }
    }
    Ok(stripped)
}

fn is_repeat_true(line: &str) -> bool {
    let Some(val) = line
        .trim()
        .strip_prefix("repeat")
        .and_then(|r| r.trim_start().strip_prefix('='))
    else {
        return false;
    };
    let val = val.trim_end_matches(',').trim();
    val.eq_ignore_ascii_case("yes") || val.eq_ignore_ascii_case("true")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_us_keymap_text() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(text.contains("xkb_keymap"));
        assert!(text.contains("xkb_symbols"));
    }

    #[test]
    fn shift_changes_modifiers() {
        let mut ks = KeyState::default_us().unwrap();
        const KEY_LEFTSHIFT: u32 = 42;
        let mods = ks
            .update(KEY_LEFTSHIFT, true)
            .expect("shift press changes mods");
        assert_ne!(mods.0, 0);
        assert!(ks.update(35, true).is_none());
        assert!(ks.update(35, false).is_none());
        let mods = ks
            .update(KEY_LEFTSHIFT, false)
            .expect("shift release changes mods");
        assert_eq!(mods.0, 0);
    }

    #[test]
    fn uploaded_keymap_options_apply() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            options: Some("ctrl:nocaps".into()),
            ..Default::default()
        })
        .unwrap();
        let mut ks = KeyState::from_text(&text).unwrap();
        let control = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        const KEY_CAPSLOCK: u32 = 58;
        let mods = ks
            .update(KEY_CAPSLOCK, true)
            .expect("caps press changes mods");
        assert_eq!(mods.0, control);
        assert_eq!(mods.2, 0);
    }

    #[test]
    fn set_locks_sets_num_lock_and_a_lock_key_still_toggles_it() {
        const KEY_NUMLOCK: u32 = 69;
        const KEY_LEFTCTRL: u32 = 29;
        let mut ks = KeyState::default_us().unwrap();
        let num = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_NUM);
        let control = 1 << ks.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        ks.update(KEY_LEFTCTRL, true);
        let mods = ks.set_locks(false, true);
        assert_eq!((mods.0, mods.2), (control, num));
        assert_eq!(ks.set_locks(false, true), mods);
        ks.update(KEY_NUMLOCK, true);
        let mods = ks.update(KEY_NUMLOCK, false).expect("num lock release");
        assert_eq!(mods.2, 0);
    }

    #[test]
    fn set_locks_clears_and_leaves_other_locks_and_the_layout() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut ks = KeyState::from_text(&text).unwrap();
        let bit = |ks: &KeyState, name| 1 << ks.keymap.mod_get_index(name);
        let (caps, num, mod5) = (
            bit(&ks, xkb::MOD_NAME_CAPS),
            bit(&ks, xkb::MOD_NAME_NUM),
            bit(&ks, "Mod5"),
        );
        ks.state.update_mask(0, 0, mod5, 0, 0, 1);
        let mods = ks.set_locks(true, true);
        assert_eq!((mods.2, mods.3), (caps | num | mod5, 1));
        let mods = ks.set_locks(false, false);
        assert_eq!((mods.2, mods.3), (mod5, 1));
    }

    #[test]
    fn carry_over_keeps_locks_and_held_keys() {
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_LEFTCTRL: u32 = 29;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        old.update(KEY_CAPSLOCK, false);
        old.update(KEY_LEFTCTRL, true);
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, locked, _) = new.carry_over(&old, [KEY_LEFTCTRL]);
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let control = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CTRL);
        assert_eq!(locked, lock);
        assert_eq!(depressed, control);
        let mods = new.update(KEY_LEFTCTRL, false).expect("ctrl release");
        assert_eq!((mods.0, mods.2), (0, lock));
    }

    #[test]
    fn carry_over_replays_held_keys_in_the_locked_layout() {
        const KEY_RIGHTALT: u32 = 100;
        let text = keymap_from_names(&KeymapNames {
            layout: "us,de".into(),
            ..Default::default()
        })
        .unwrap();
        let mut old = KeyState::from_text(&text).unwrap();
        old.state.update_mask(0, 0, 0, 0, 0, 1);
        old.update(KEY_RIGHTALT, true);
        let mut new = KeyState::from_text(&text).unwrap();
        let (depressed, _, _, group) = new.carry_over(&old, [KEY_RIGHTALT]);
        let level3 = 1 << new.keymap.mod_get_index("Mod5");
        assert_eq!(group, 1);
        assert_eq!(depressed, level3);
    }

    #[test]
    fn carry_over_keeps_the_lock_of_a_held_lock_key() {
        const KEY_CAPSLOCK: u32 = 58;
        let mut old = KeyState::default_us().unwrap();
        old.update(KEY_CAPSLOCK, true);
        let mut new = KeyState::default_us().unwrap();
        let lock = 1 << new.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        assert_eq!(new.carry_over(&old, [KEY_CAPSLOCK]).2, lock);
        new.update(KEY_CAPSLOCK, false);
        assert_eq!(new.mods().2, lock);
    }

    #[test]
    fn disable_key_repeat_clears_all_keys_and_preserves_symbols() {
        for (layout, variant, options) in [
            ("us", "", Some("ctrl:nocaps")),
            ("dk", "", None),
            ("de", "", None),
            ("tr", "us", None),
            ("jp", "", None),
            ("us,ru", "", None),
        ] {
            let text = keymap_from_names(&KeymapNames {
                layout: layout.into(),
                variant: variant.into(),
                options: options.map(Into::into),
                ..Default::default()
            })
            .unwrap();
            let normal = KeyState::from_text(&text).unwrap();
            let no_repeat = KeyState::compile(&text, true).unwrap();
            let roundtrip = KeyState::from_text(&no_repeat.text).unwrap();

            assert!(normal.keymap.key_repeats(xkb::Keycode::new(39)));
            for raw in roundtrip.keymap.min_keycode().raw()..=roundtrip.keymap.max_keycode().raw() {
                assert!(!roundtrip.keymap.key_repeats(xkb::Keycode::new(raw)));
            }
            assert_eq!(no_repeat.keymap.num_layouts(), normal.keymap.num_layouts());
            assert_eq!(
                no_repeat
                    .keymap
                    .key_get_syms_by_level(xkb::Keycode::new(39), 0, 0),
                normal
                    .keymap
                    .key_get_syms_by_level(xkb::Keycode::new(39), 0, 0)
            );
            if layout == "tr" {
                assert!(text.contains('ı'));
                assert!(no_repeat.text.contains('ı'));
            }
        }
    }

    #[test]
    fn disable_key_repeat_neutralizes_explicit_repeat_without_touching_strings() {
        let text = keymap_from_names(&KeymapNames {
            layout: "us".into(),
            ..Default::default()
        })
        .unwrap();
        let sym = text.find("xkb_symbols").expect("xkb_symbols section");
        let sym_brace = text[sym..].find('{').expect("xkb_symbols brace") + sym;
        let mut with_repeat = format!(
            "{}\n\tname[2]=\"Turkish ı repeat= Yes\";{}",
            &text[..=sym_brace],
            &text[sym_brace + 1..]
        );
        let ad01 = with_repeat.find("key <AD01>").expect("key <AD01>");
        let ad01_brace = with_repeat[ad01..].find('{').expect("<AD01> brace") + ad01;
        with_repeat.insert_str(ad01_brace + 1, " repeat = yes,");

        assert!(KeyState::from_text(&with_repeat)
            .unwrap()
            .keymap
            .key_repeats(xkb::Keycode::new(24)));
        let no_repeat = KeyState::compile(&with_repeat, true).unwrap();
        assert!(no_repeat
            .text
            .contains("name[2]=\"Turkish ı repeat= Yes\";"));
        assert!(!no_repeat.keymap.key_repeats(xkb::Keycode::new(24)));
    }
}
