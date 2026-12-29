//! Cleanmaster_1: find and remove what clogs up a Linux PC.

/// println! that does not panic when the terminal has gone away in the middle of a clean-up.
#[macro_export]
macro_rules! say {
    ($($t:tt)*) => {{ use std::io::Write; let _ = writeln!(std::io::stdout(), $($t)*); }};
}

pub mod catalog;
pub mod cli;
pub mod dups;
pub mod engine;
pub mod fsx;
pub mod screen;
pub mod sys;
#[cfg(test)]
mod tests;
pub mod tree;
pub mod treemap;
pub mod tui;
