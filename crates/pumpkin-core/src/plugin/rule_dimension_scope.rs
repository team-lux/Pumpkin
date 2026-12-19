//! Dimension scope shared by declarative item deny and remove-on-interaction rules.

use pumpkin_data::dimension::Dimension;

/// The dimension scope of an item deny or remove-on-interaction rule.
///
/// Rules whose constructors do not name a scope keep the Overworld-only default
/// used by their existing registration paths. [`Self::AllDimensions`] marks a
/// rule that applies in every dimension.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RuleDimensionScope {
    /// Applies only in the vanilla dimension with this generated registry id.
    Dimension(u8),
    /// Applies in every dimension.
    AllDimensions,
}

impl RuleDimensionScope {
    /// The Overworld-only scope used by constructors that do not name a scope.
    pub const OVERWORLD: Self = Self::Dimension(Dimension::OVERWORLD.id);

    /// Creates a scope limited to one generated vanilla dimension.
    #[must_use]
    pub const fn dimension(dimension: &Dimension) -> Self {
        Self::Dimension(dimension.id)
    }

    /// Returns whether this scope applies in `dimension`.
    #[must_use]
    pub const fn matches(self, dimension: &Dimension) -> bool {
        match self {
            Self::Dimension(dimension_id) => dimension_id == dimension.id,
            Self::AllDimensions => true,
        }
    }
}
