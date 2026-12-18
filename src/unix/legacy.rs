//! `--legacy` where there is no Windows console: a real conhost is what a
//! legacy session is, so none can start. [`Legacy`] has no values; the
//! server's `Backend::Legacy` arms compile against it and can never run.

use anyhow::{bail, Result};

use crate::keys::Key;
use crate::snapshot::Snapshot;

/// What the server needs to start a legacy console.
pub struct ConsoleStart<'a> {
    pub command: &'a [String],
    pub cols: u16,
    pub rows: u16,
    /// Rows of scrollback above the window.
    pub history: u16,
    /// Where the program starts; empty for the server's own directory.
    pub directory: &'a str,
    /// Variables set for the program on top of the server's environment.
    pub environment: &'a [(String, String)],
}

/// A legacy session, which cannot exist here.
pub enum Legacy {}

impl Legacy {
    pub fn spawn(_start: &ConsoleStart) -> Result<Legacy> {
        bail!("--legacy runs a program in a Windows console, and there is none here")
    }

    pub fn wait(&self) -> i32 {
        match *self {}
    }

    pub fn kill(&self) {
        match *self {}
    }

    pub fn size(&self) -> Result<(u16, u16)> {
        match *self {}
    }

    pub fn resize(&self, _cols: u16, _rows: u16) -> Result<()> {
        match *self {}
    }

    pub fn snapshot(&self, _scrollback: usize) -> Result<Snapshot> {
        match *self {}
    }

    pub fn send_keys(&self, _keys: &[Key]) -> Result<()> {
        match *self {}
    }
}
