// SPDX-License-Identifier: GPL-3.0-or-later
use super::{config::Layout, state::RoomBook};
use std::{fs, path::PathBuf, time::Instant};

pub struct Store {
    path: PathBuf,
}
impl Store {
    pub fn open(path: PathBuf, layout: &Layout) -> Result<(Self, RoomBook), &'static str> {
        let book = match fs::read(&path) {
            Ok(bytes) => RoomBook::parse(&bytes, layout, Instant::now())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RoomBook::empty(layout.clone()),
            Err(_) => return Err("Cannot read voice state file"),
        };
        let store = Self { path };
        store.save(&book)?;
        Ok((store, book))
    }
    pub fn save(&self, book: &RoomBook) -> Result<(), &'static str> {
        let bytes =
            serde_json::to_vec_pretty(&book.document()).map_err(|_| "Cannot encode voice state")?;
        crate::disk::replace(&self.path, &bytes).map_err(|_| "Cannot persist voice state")
    }
}
