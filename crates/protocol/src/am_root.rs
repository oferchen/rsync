//! Upstream's `am_root` tri-state.

/// Upstream's `am_root`, reduced to the three cases its code tests.
///
/// upstream: options.c:671-673 - `--super` stores 2, `--no-super` 0 and
/// `--fake-super` -1 in the same variable, so the last one given wins;
/// main.c:1877 sets the euid default and main.c:315 resets it to the euid
/// after `--copy-as`; clientserver.c:1202-1207 forces -1 for a daemon module
/// with `fake super = yes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmRoot {
    /// `am_root < 0`: `--fake-super`, or a module's `fake super = yes`.
    FakeSuper,
    /// `am_root == 0`: an unprivileged process, or `--no-super`.
    Unprivileged,
    /// `am_root > 0`: euid 0, or `--super`.
    Privileged,
}

impl AmRoot {
    /// Resolves the tri-state from the parsed options.
    ///
    /// `super_mode` is `Some(true)` for `--super` and `Some(false)` for
    /// `--no-super`; `euid_root` decides when neither was given. A fake-super
    /// setting wins: the parsers already clear it when a later `--super` or
    /// `--no-super` overrides it, and a module's `fake super` overrides both.
    #[must_use]
    pub const fn resolve(super_mode: Option<bool>, fake_super: bool, euid_root: bool) -> Self {
        if fake_super {
            return Self::FakeSuper;
        }
        match super_mode {
            Some(true) => Self::Privileged,
            Some(false) => Self::Unprivileged,
            None if euid_root => Self::Privileged,
            None => Self::Unprivileged,
        }
    }

    /// Upstream's `am_root != 0`.
    #[must_use]
    pub const fn is_set(self) -> bool {
        !matches!(self, Self::Unprivileged)
    }

    /// Upstream's `am_root < 0`.
    #[must_use]
    pub const fn is_fake(self) -> bool {
        matches!(self, Self::FakeSuper)
    }

    /// Upstream's `am_root > 0`.
    #[must_use]
    pub const fn is_privileged(self) -> bool {
        matches!(self, Self::Privileged)
    }
}

#[cfg(test)]
mod tests {
    use super::AmRoot;

    /// options.c:671-673 and main.c:1877: the flags pick the value and the
    /// euid only fills in when neither `--super` nor `--no-super` was given;
    /// `--fake-super` is negative whatever the euid.
    #[test]
    fn resolve_follows_the_option_and_euid_rules() {
        for euid_root in [false, true] {
            assert_eq!(AmRoot::resolve(None, true, euid_root), AmRoot::FakeSuper);
            assert_eq!(
                AmRoot::resolve(Some(true), false, euid_root),
                AmRoot::Privileged
            );
            assert_eq!(
                AmRoot::resolve(Some(false), false, euid_root),
                AmRoot::Unprivileged
            );
        }
        assert_eq!(AmRoot::resolve(None, false, true), AmRoot::Privileged);
        assert_eq!(AmRoot::resolve(None, false, false), AmRoot::Unprivileged);
    }

    /// The three comparisons xattrs.c makes (`< 0`, `!= 0`, `> 0`) split the
    /// states differently; a helper answering the wrong one changes which
    /// names a receiver keeps, disguises or drops.
    #[test]
    fn comparisons_match_the_c_signs() {
        let cases = [
            (AmRoot::FakeSuper, true, true, false),
            (AmRoot::Unprivileged, false, false, false),
            (AmRoot::Privileged, true, false, true),
        ];
        for (value, set, fake, privileged) in cases {
            assert_eq!(value.is_set(), set, "{value:?} != 0");
            assert_eq!(value.is_fake(), fake, "{value:?} < 0");
            assert_eq!(value.is_privileged(), privileged, "{value:?} > 0");
        }
    }
}
