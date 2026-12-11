//! Global toggle-hotkey parsing, validation, and (de)registration.
//!
//! The shortcut is stored and transported everywhere as a Tauri *accelerator
//! string* (e.g. `"Control+Shift+KeyV"`): the non-modifier token is a
//! [`KeyboardEvent.code`] value, which is exactly what the frontend capture
//! reads off the keyboard *and* what [`Shortcut`]'s `FromStr` understands. That
//! lets the same string round-trip DB ⇄ IPC ⇄ display without a translation
//! table on either side.
//!
//! [`KeyboardEvent.code`]: https://developer.mozilla.org/docs/Web/API/KeyboardEvent/code

use std::str::FromStr;
use std::sync::Mutex;

use tauri::Runtime;
use tauri_plugin_global_shortcut::{GlobalShortcut, Modifiers, Shortcut};

/// Default global toggle hotkey (Ctrl+Shift+V). Kept in accelerator form so it
/// travels the same parse/display path as user-chosen bindings.
pub const DEFAULT_SHORTCUT: &str = "Control+Shift+KeyV";

/// The global toggle hotkey currently registered with the OS, so a rebind knows
/// which binding to release. Managed as Tauri state and swapped by `set_shortcut`.
pub struct ActiveShortcut(pub Mutex<Shortcut>);

/// The register/unregister surface `swap` needs, abstracted so its logic can be
/// exercised in tests against the raw OS hotkey manager (no Tauri runtime, no
/// WebView) as well as against the real plugin handle in production.
pub trait ShortcutRegistrar {
    fn register(&self, shortcut: Shortcut) -> Result<(), String>;
    fn unregister(&self, shortcut: Shortcut) -> Result<(), String>;
}

impl<R: Runtime> ShortcutRegistrar for GlobalShortcut<R> {
    fn register(&self, shortcut: Shortcut) -> Result<(), String> {
        GlobalShortcut::register(self, shortcut).map_err(|e| e.to_string())
    }

    fn unregister(&self, shortcut: Shortcut) -> Result<(), String> {
        GlobalShortcut::unregister(self, shortcut).map_err(|e| e.to_string())
    }
}

/// Parse and validate a user-supplied accelerator string.
///
/// Beyond plain syntax we require at least one "hard" modifier (Ctrl / Alt /
/// Win). A *global* hotkey with no modifier — or Shift only — would swallow that
/// key system-wide, so binding a bare `V` would make it impossible to type the
/// letter in any application. Obsidian applies the same guard to global hotkeys.
pub fn parse(accelerator: &str) -> Result<Shortcut, String> {
    let accelerator = accelerator.trim();
    if accelerator.is_empty() {
        return Err("Choose a key combination.".into());
    }
    let shortcut = Shortcut::from_str(accelerator)
        .map_err(|_| format!("\"{accelerator}\" isn't a valid shortcut."))?;
    if !shortcut
        .mods
        .intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER)
    {
        return Err("Include Ctrl, Alt, or the Windows key.".into());
    }
    Ok(shortcut)
}

/// Swap the registered global hotkey from `old` to `new`.
///
/// `new` is registered *first*, so if the OS refuses it (e.g. another app
/// already owns the combo) the previous binding keeps working and the error is
/// surfaced unchanged. Releasing `old` is best-effort — the new binding is
/// already live, and any straggler is cleared on the next launch. No-ops when
/// the binding is unchanged.
pub fn swap<T: ShortcutRegistrar>(
    registrar: &T,
    old: Shortcut,
    new: Shortcut,
) -> Result<(), String> {
    if old == new {
        return Ok(());
    }
    registrar.register(new).map_err(|e| {
        format!("That shortcut couldn't be registered - it may already be in use. ({e})")
    })?;
    if let Err(e) = registrar.unregister(old) {
        eprintln!("clipster: failed to release previous hotkey {old}: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use global_hotkey::GlobalHotKeyManager;
    use tauri_plugin_global_shortcut::Code;

    #[test]
    fn default_parses_to_ctrl_shift_v() {
        let sc = parse(DEFAULT_SHORTCUT).expect("default must parse");
        assert_eq!(sc.key, Code::KeyV);
        assert!(sc.mods.contains(Modifiers::CONTROL));
        assert!(sc.mods.contains(Modifiers::SHIFT));
    }

    #[test]
    fn accepts_valid_accelerators() {
        // Various modifier/key shapes, including friendly aliases and mixed case.
        for accel in [
            "Alt+KeyG",
            "Control+Alt+Delete",
            "Control+Shift+ArrowUp",
            "Super+Digit1",
            "Control+F5",
            "ctrl+shift+v",
        ] {
            assert!(parse(accel).is_ok(), "expected {accel} to parse");
        }
    }

    #[test]
    fn rejects_syntactically_invalid() {
        assert!(parse("").is_err());
        assert!(parse("   ").is_err());
        assert!(parse("Control+Nonsense").is_err());
    }

    #[test]
    fn rejects_missing_or_weak_modifiers() {
        // A bare key or Shift-only combo would hijack ordinary typing globally.
        assert!(parse("KeyV").is_err());
        assert!(parse("Shift+KeyV").is_err());
        assert!(parse("F5").is_err());
    }

    /// A `ShortcutRegistrar` backed by the real OS hotkey manager — the very
    /// crate (`global-hotkey`) that the Tauri plugin wraps internally. Using it
    /// directly lets the register/unregister tests hit the actual Win32
    /// `RegisterHotKey`/`UnregisterHotKey` path with no Tauri runtime or WebView.
    struct OsRegistrar(GlobalHotKeyManager);

    impl ShortcutRegistrar for OsRegistrar {
        fn register(&self, shortcut: Shortcut) -> Result<(), String> {
            self.0.register(shortcut).map_err(|e| e.to_string())
        }
        fn unregister(&self, shortcut: Shortcut) -> Result<(), String> {
            self.0.unregister(shortcut).map_err(|e| e.to_string())
        }
    }

    /// The guarantee issue #23 asks for: registration (and deregistration) of a
    /// configurable hotkey actually works. Registering the same combo twice must
    /// fail (proving the OS really holds it), and after unregistering it must be
    /// registrable again (proving it was truly released).
    ///
    /// Uses an obscure Ctrl+Alt+Shift+F-key combo (rather than the default
    /// Ctrl+Shift+V) so the test never collides with a real running Clipster or
    /// with the other hotkey tests running in parallel — these are *global* OS
    /// registrations that share one namespace.
    #[test]
    fn register_and_unregister_roundtrips() {
        let mgr = GlobalHotKeyManager::new().expect("create hotkey manager");
        let sc = parse("Control+Alt+Shift+F13").unwrap();

        mgr.register(sc).expect("first registration succeeds");
        assert!(
            mgr.register(sc).is_err(),
            "re-registering a held hotkey must fail"
        );

        mgr.unregister(sc).expect("unregister succeeds");
        mgr.register(sc)
            .expect("re-registering after release succeeds");
        mgr.unregister(sc).expect("final cleanup unregister");
    }

    #[test]
    fn swap_rebinds_and_releases_previous() {
        let reg = OsRegistrar(GlobalHotKeyManager::new().expect("create hotkey manager"));
        let old = parse("Control+Alt+Shift+F14").unwrap();
        let new = parse("Control+Alt+Shift+F15").unwrap();

        reg.0.register(old).expect("hold the initial binding");
        swap(&reg, old, new).expect("swap should succeed");

        // The new binding is now held...
        assert!(reg.0.register(new).is_err(), "new binding should be held");
        // ...and the old one was released, so it can be taken again.
        reg.0
            .register(old)
            .expect("old binding should have been released");

        reg.0.unregister(old).unwrap();
        reg.0.unregister(new).unwrap();
    }

    #[test]
    fn swap_to_same_shortcut_is_noop() {
        let reg = OsRegistrar(GlobalHotKeyManager::new().expect("create hotkey manager"));
        let sc = parse("Control+Alt+Shift+F16").unwrap();

        reg.0.register(sc).unwrap();
        swap(&reg, sc, sc).expect("no-op swap");
        // Still held exactly once: re-registering fails, one unregister clears it.
        assert!(reg.0.register(sc).is_err());
        reg.0.unregister(sc).unwrap();
    }
}
