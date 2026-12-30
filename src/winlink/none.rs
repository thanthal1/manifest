//! There's nothing to show windows of a VM on here.
use anyhow::{bail, Result};

pub const NO_ANSWER: i32 = 3;

pub enum Ending {
    Closed,
    Failed(String),
    NoAnswer,
}

pub fn dir() -> std::path::PathBuf {
    std::path::PathBuf::new()
}

pub fn serve() -> Result<()> {
    bail!("only on Linux")
}

pub fn open(_path: &str) -> Result<Ending> {
    bail!("only on Linux")
}

pub fn notify(_text: &str) {}

pub fn turn(_name: &str) -> Result<()> {
    Ok(())
}

pub fn run(_script: &str) -> Result<()> {
    bail!("only on Linux")
}
