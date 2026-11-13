#![deny(warnings, clippy::all, clippy::pedantic)]

use sdd as _;

#[cfg(test)]
mod oom;

#[cfg(test)]
pub(crate) static SERIALIZER: std::sync::Mutex<()> = std::sync::Mutex::new(());
