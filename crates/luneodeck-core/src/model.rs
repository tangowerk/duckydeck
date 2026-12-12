//! Supported Stream Deck models and their layout. Profiles name the model
//! they are made for (`device = "plus_xl"`); everything else derives the
//! number of keys, dials and the strip width from here.
//!
//! A model is a layout family: devices that differ only in revision or
//! image format (Original, Original V2, MK.2, MK.2 Scissor, MK.2 Module)
//! share one, so a profile works on all of them. The daemon maps the USB
//! product to the family.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Model {
    /// Stream Deck Mini (all revisions): 6 keys.
    Mini,
    /// Stream Deck (Original, MK.2, Scissor, Module): 15 keys.
    Mk2,
    /// Stream Deck XL (all revisions): 32 keys.
    Xl,
    /// Stream Deck Neo: 8 keys, two touch keys that change the page.
    Neo,
    /// Stream Deck Pedal: 3 pedals, no display.
    Pedal,
    /// Stream Deck +: 8 keys, 4 dials, 800 px strip.
    #[default]
    Plus,
    /// Stream Deck + XL: 36 keys, 6 dials, 1200 px strip.
    PlusXl,
}

/// One strip segment per dial.
pub const SEGMENT_W: u32 = 200;

impl Model {
    pub const ALL: [Self; 7] = [
        Self::Mini,
        Self::Mk2,
        Self::Xl,
        Self::Neo,
        Self::Pedal,
        Self::Plus,
        Self::PlusXl,
    ];

    pub const fn keys(self) -> usize {
        match self {
            Self::Mini => 6,
            Self::Mk2 => 15,
            Self::Xl => 32,
            Self::Neo | Self::Plus => 8,
            Self::Pedal => 3,
            Self::PlusXl => 36,
        }
    }

    /// Keys per row.
    pub const fn columns(self) -> usize {
        match self {
            Self::Mini | Self::Pedal => 3,
            Self::Mk2 => 5,
            Self::Xl => 8,
            Self::Neo | Self::Plus => 4,
            Self::PlusXl => 9,
        }
    }

    pub const fn rows(self) -> usize {
        self.keys() / self.columns()
    }

    pub const fn dials(self) -> usize {
        match self {
            Self::Plus => 4,
            Self::PlusXl => 6,
            _ => 0,
        }
    }

    /// Touch strip above the dials (one segment per dial).
    pub const fn has_strip(self) -> bool {
        self.dials() > 0
    }

    /// Strip width in pixels; 0 without a strip.
    pub const fn strip_width(self) -> u32 {
        self.dials() as u32 * SEGMENT_W
    }

    /// Whether the keys show images (the pedal has none).
    pub const fn has_display(self) -> bool {
        !matches!(self, Self::Pedal)
    }

    /// Value of `device` in a profile.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Mini => "mini",
            Self::Mk2 => "mk2",
            Self::Xl => "xl",
            Self::Neo => "neo",
            Self::Pedal => "pedal",
            Self::Plus => "plus",
            Self::PlusXl => "plus_xl",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Mini => "Stream Deck Mini",
            Self::Mk2 => "Stream Deck",
            Self::Xl => "Stream Deck XL",
            Self::Neo => "Stream Deck Neo",
            Self::Pedal => "Stream Deck Pedal",
            Self::Plus => "Stream Deck +",
            Self::PlusXl => "Stream Deck + XL",
        }
    }

    /// Id of the built-in default profile for this model.
    pub const fn default_profile(self) -> &'static str {
        match self {
            Self::Mini => "default-mini",
            Self::Mk2 => "default-mk2",
            Self::Xl => "default-xl",
            Self::Neo => "default-neo",
            Self::Pedal => "default-pedal",
            Self::Plus => "default",
            Self::PlusXl => "default-plus-xl",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        assert_eq!(Model::Plus.strip_width(), 800);
        assert_eq!(Model::PlusXl.strip_width(), 1200);
        assert!(!Model::Mk2.has_strip());
        assert_eq!(Model::Mk2.strip_width(), 0);
        assert!(!Model::Pedal.has_display());
        let mut profiles = Vec::new();
        for m in Model::ALL {
            assert_eq!(m.keys() % m.columns(), 0, "{m:?}");
            assert_eq!(Model::from_id(m.id()), Some(m));
            assert!(!profiles.contains(&m.default_profile()));
            profiles.push(m.default_profile());
        }
    }
}
