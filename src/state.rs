use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::matrix::Event;

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Peer {
    pub chat: u32,
    pub contact: u32,
}

#[derive(Deserialize, Serialize)]
pub struct Owner {
    pub peer: Peer,
    pub key: String,
}

#[derive(Deserialize, Serialize)]
pub struct Route {
    pub shortcut: u32,
    pub room: String,
    pub direct_user: Option<String>,
    pub account: Option<u32>,
    pub peer: Option<Peer>,
    pub profile: Option<Profile>,
    pub closing: Option<Close>,
    pub pending: VecDeque<Event>,
    pub matrix_echoes: VecDeque<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub enum Close {
    Local,
    Leave,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct Profile {
    pub name: String,
    pub avatar: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct State {
    pub instance: Uuid,
    pub matrix_homeserver: String,
    pub matrix_user: String,
    pub chatmail_domain: String,
    pub since: Option<String>,
    pub control: Option<u32>,
    pub owner: Option<Owner>,
    pub next_shortcut: u32,
    pub routes: BTreeMap<u32, Route>,
    pub dm_aliases: BTreeMap<String, String>,
}

pub struct Store {
    path: PathBuf,
    _lock: File,
    write_failed: Cell<bool>,
    pub state: State,
}

impl Store {
    pub fn open(dir: &Path, homeserver: &str, user: &str, relay: &str) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("malta.lock"))?;
        lock.try_lock()
            .context("the Malta data directory is already locked")?;
        let path = dir.join("state.json");
        let state = match File::open(&path) {
            Ok(file) => {
                serde_json::from_reader(BufReader::new(file)).context("read Malta state")?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => State {
                instance: Uuid::new_v4(),
                matrix_homeserver: homeserver.to_owned(),
                matrix_user: user.to_owned(),
                chatmail_domain: relay.to_owned(),
                since: None,
                control: None,
                owner: None,
                next_shortcut: 1,
                routes: BTreeMap::new(),
                dm_aliases: BTreeMap::new(),
            },
            Err(err) => return Err(err.into()),
        };
        ensure!(
            state.matrix_homeserver == homeserver
                && state.matrix_user == user
                && state.chatmail_domain == relay,
            "the data directory belongs to a different Matrix account, homeserver, or relay"
        );
        let store = Self {
            path,
            _lock: lock,
            write_failed: Cell::new(false),
            state,
        };
        store.save()?;
        Ok(store)
    }

    pub fn check(&self) -> Result<()> {
        ensure!(!self.write_failed.get(), "writing bridge state failed");
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        self.check()?;
        let result = self.write();
        if result.is_err() {
            self.write_failed.set(true);
        }
        result
    }

    fn write(&self) -> Result<()> {
        let dir = self.path.parent().context("state path has no parent")?;
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &self.state)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(&self.path).context("save Malta state")?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}
