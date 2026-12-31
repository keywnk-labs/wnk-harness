//! The language of what this crate says to people: errors, and the notes
//! of a turn. The host says which ([`set_lang`]); English until it does.

use std::sync::atomic::{AtomicU8, Ordering};

/// A language this crate has its texts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    #[default]
    En,
    ZhTw,
}

static SPOKEN: AtomicU8 = AtomicU8::new(0);

pub fn set_lang(lang: Lang) {
    SPOKEN.store(lang as u8, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    match SPOKEN.load(Ordering::Relaxed) {
        1 => Lang::ZhTw,
        _ => Lang::En,
    }
}

/// One of two texts, by the language spoken now: English, then Traditional Chinese.
macro_rules! tr {
    ($en:expr, $zh_tw:expr $(,)?) => {
        match $crate::lang::lang() {
            $crate::lang::Lang::En => $en,
            $crate::lang::Lang::ZhTw => $zh_tw,
        }
    };
}

/// [`format!`] in the language spoken now.
macro_rules! trf {
    ($en:literal, $zh_tw:literal $(, $($arg:tt)*)?) => {
        match $crate::lang::lang() {
            $crate::lang::Lang::En => format!($en $(, $($arg)*)?),
            $crate::lang::Lang::ZhTw => format!($zh_tw $(, $($arg)*)?),
        }
    };
}
