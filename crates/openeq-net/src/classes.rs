//! Player classes, including the multiclass bitmask.
//!
//! Two different views of a character's class exist on the wire. The player
//! profile carries a single `class` byte, so a multiclass character looks
//! single-class there. The authority is the bitmask the zone pushes in
//! `OP_ServerAuthStats` (key 1): bit 0 is Warrior through bit 15 Berserker,
//! the same layout as `items.classes`, so one mask can be compared against an
//! item's class restriction directly.
//!
//! A client that answers `OP_CAuth` with `1 << (class - 1)` instead of the
//! pushed mask is rejected for every multiclass character.

use std::fmt;

/// Number of player classes the mask covers (Warrior..Berserker).
pub const CLASS_COUNT: u8 = 16;

const CLASS_NAMES: [&str; CLASS_COUNT as usize] = [
    "Warrior",
    "Cleric",
    "Paladin",
    "Ranger",
    "Shadow Knight",
    "Druid",
    "Monk",
    "Bard",
    "Rogue",
    "Shaman",
    "Necromancer",
    "Wizard",
    "Magician",
    "Enchanter",
    "Beastlord",
    "Berserker",
];

/// Class id (1-based, as stored in the profile) to its display name.
pub fn class_name(class: u8) -> Option<&'static str> {
    CLASS_NAMES.get(usize::from(class).checked_sub(1)?).copied()
}

/// Class id to its bit in a class mask. `None` outside Warrior..Berserker.
pub fn class_bit(class: u8) -> Option<u32> {
    (1..=CLASS_COUNT)
        .contains(&class)
        .then(|| 1u32 << (class - 1))
}

/// A set of player classes, held as the server's bitmask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Classes(u32);

impl Classes {
    /// No class held. Distinguishable from an unknown mask at `Class::Warrior`.
    pub const fn none() -> Self {
        Self(0)
    }

    /// Wrap the mask the zone pushes in `OP_ServerAuthStats`.
    pub const fn from_mask(bits: u32) -> Self {
        Self(bits)
    }

    /// The single class a player profile carries.
    pub fn from_base(class: u8) -> Self {
        Self(class_bit(class).unwrap_or(0))
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether the character holds `class` (1-based).
    pub fn contains(self, class: u8) -> bool {
        class_bit(class).is_some_and(|bit| self.0 & bit != 0)
    }

    /// Held class ids, ascending. Bits outside Warrior..Berserker are ignored.
    pub fn iter(self) -> impl Iterator<Item = u8> {
        (1..=CLASS_COUNT).filter(move |class| self.contains(*class))
    }

    /// Held classes, ignoring bits outside Warrior..Berserker.
    pub fn count(self) -> u32 {
        self.iter().count() as u32
    }

    /// More than one class held: the profile's single class is not the whole
    /// story, so auth, item class checks and any class UI must use the mask.
    pub fn is_multiclass(self) -> bool {
        self.count() > 1
    }

    /// `<name> (<id>)` per held class, ascending, comma separated.
    pub fn describe(self) -> String {
        self.iter()
            .map(|class| match class_name(class) {
                Some(name) => format!("{name} ({class})"),
                None => class.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl fmt::Display for Classes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_reports_every_held_class() {
        // Cleric 2 + Druid 6 + Bard 8: the GestaltClasses shape this server uses.
        let classes = Classes::from_mask(162);
        assert!(classes.is_multiclass());
        assert_eq!(classes.count(), 3);
        assert_eq!(classes.iter().collect::<Vec<_>>(), vec![2, 6, 8]);
        assert_eq!(classes.describe(), "Cleric (2), Druid (6), Bard (8)");
        assert!(classes.contains(2) && classes.contains(6) && classes.contains(8));
        assert!(!classes.contains(1));
    }

    #[test]
    fn single_class_matches_the_profile_encoding() {
        assert_eq!(Classes::from_base(8), Classes::from_mask(128));
        assert!(!Classes::from_base(8).is_multiclass());
        assert_eq!(Classes::from_base(8).describe(), "Bard (8)");
        assert_eq!(Classes::from_base(0), Classes::none());
        assert!(Classes::none().is_empty());
    }

    #[test]
    fn bits_past_berserker_are_not_classes() {
        let classes = Classes::from_mask(1 << 20 | 1);
        assert_eq!(classes.count(), 1);
        assert_eq!(classes.describe(), "Warrior (1)");
        assert_eq!(class_bit(0), None);
        assert_eq!(class_bit(17), None);
        assert_eq!(class_bit(16), Some(1 << 15));
    }
}