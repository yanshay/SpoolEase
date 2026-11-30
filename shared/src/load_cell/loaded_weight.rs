/// The latest reported weight, with stability independent of its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadedWeight {
    Unstable(i32),
    Stable(i32),
}

impl LoadedWeight {
    pub fn grams(self) -> i32 {
        match self {
            Self::Unstable(grams) | Self::Stable(grams) => grams,
        }
    }

    pub fn is_stable(self) -> bool {
        matches!(self, Self::Stable(_))
    }

    pub fn stable_update(self, grams: i32) -> Option<Self> {
        let next = Self::Stable(grams);
        (self != next).then_some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::LoadedWeight::{Stable, Unstable};

    #[test]
    fn returning_to_the_same_weight_still_reports_stability() {
        let mut weight = Unstable(616);
        weight = weight.stable_update(616).unwrap();
        assert!(weight.is_stable());
        for grams in [887, 616] {
            weight = Unstable(grams);
            assert_eq!(weight.grams(), grams);
            assert!(!weight.is_stable());
        }
        weight = weight.stable_update(616).unwrap();
        assert_eq!(weight, Stable(616));
        assert_eq!(weight.stable_update(616), None);
    }

    #[test]
    fn a_different_stable_weight_is_still_reported() {
        assert_eq!(Stable(616).stable_update(625), Some(Stable(625)));
    }
}
