#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleSource {
    Local,
    Remote,
}

impl ScaleSource {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Local => 0,
            Self::Remote => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    Unavailable,
    LegacyStartup { assume_empty_at_ms: u64 },
    Empty,
    NewLoad,
    Unstable,
    Stable(i32),
}

impl Reading {
    pub(crate) fn is_empty(self, now_ms: u64) -> bool {
        self == Self::Empty || matches!(self, Self::LegacyStartup { assume_empty_at_ms } if now_ms >= assume_empty_at_ms)
    }
}
