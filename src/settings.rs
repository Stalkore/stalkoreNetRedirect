//! A game's OpenKore settings, kept beside the game as OpenKore's own text files.
//!
//! The folder is the source of truth: OpenKore receives every file when its link
//! connects and each file again when it changes, and a file OpenKore edits comes
//! back here. A `C` frame carries one whole file: its name, a newline, its bytes.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::frame::Frame;

pub mod profiles;
pub mod transfer;

pub struct Store {
    dir: PathBuf,
    seen: HashMap<String, SystemTime>,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Store {
            dir,
            seen: HashMap::new(),
        }
    }

    /// Every file, for a link that just connected.
    pub fn snapshot(&mut self) -> Vec<Frame> {
        self.seen.clear();
        self.changes()
    }

    /// Files written since the last snapshot or change, in name order.
    pub fn changes(&mut self) -> Vec<Frame> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| valid_name(name))
            // OpenKore's reports for the game window (`korebridge-*`): only OpenKore writes
            // them, so they never go back.
            .filter(|name| !name.starts_with("korebridge-"))
            .collect();
        names.sort();
        let mut frames = Vec::new();
        for name in names {
            let path = self.dir.join(&name);
            let Ok(modified) = fs::metadata(&path).and_then(|meta| meta.modified()) else {
                continue;
            };
            if self.seen.get(&name) == Some(&modified) {
                continue;
            }
            let Ok(content) = fs::read(&path) else {
                continue;
            };
            self.seen.insert(name.clone(), modified);
            frames.push(Frame {
                kind: b'C',
                payload: [name.as_bytes(), b"\n", &content].concat(),
            });
        }
        frames
    }

    /// Writes a file OpenKore changed, and remembers it so it is not sent back.
    /// Returns the file's name.
    pub fn write(&mut self, payload: &[u8]) -> io::Result<String> {
        let split = payload.iter().position(|&byte| byte == b'\n');
        let name = split
            .and_then(|at| std::str::from_utf8(&payload[..at]).ok())
            .filter(|name| valid_name(name))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no valid file name"))?
            .to_owned();
        let path = self.dir.join(&name);
        fs::create_dir_all(&self.dir)?;
        fs::write(&path, &payload[split.unwrap_or(0) + 1..])?;
        self.seen
            .insert(name.clone(), fs::metadata(&path)?.modified()?);
        Ok(name)
    }
}

/// A plain `.txt` name: OpenKore's control files, and nothing that leaves the folder.
pub(crate) fn valid_name(name: &str) -> bool {
    name.strip_suffix(".txt").is_some_and(|stem| {
        !stem.is_empty()
            && stem.len() <= 60
            && stem
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("korebridge-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_snapshot_sends_every_control_file_and_nothing_else() {
        let dir = folder("snapshot");
        fs::write(dir.join("config.txt"), "attackAuto 2\n").unwrap();
        fs::write(dir.join("mon_control.txt"), "Creamy 0 0 0\n").unwrap();
        fs::write(dir.join("notes.md"), "not a control file").unwrap();
        // OpenKore's own reports for the game, which only OpenKore writes.
        fs::write(
            dir.join("korebridge-state.txt"),
            "ai auto
",
        )
        .unwrap();
        let mut store = Store::new(dir.clone());
        let sent: Vec<Vec<u8>> = store
            .snapshot()
            .into_iter()
            .map(|frame| frame.payload)
            .collect();
        assert_eq!(
            sent,
            [
                b"config.txt\nattackAuto 2\n".to_vec(),
                b"mon_control.txt\nCreamy 0 0 0\n".to_vec()
            ]
        );
        assert!(
            store.changes().is_empty(),
            "unchanged files are not sent twice"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_from_openkore_is_written_and_not_sent_back() {
        let dir = folder("write");
        let mut store = Store::new(dir.clone());
        assert_eq!(
            store.write(b"mon_control.txt\nCreamy 0 0 0\n").unwrap(),
            "mon_control.txt"
        );
        assert_eq!(
            fs::read(dir.join("mon_control.txt")).unwrap(),
            b"Creamy 0 0 0\n"
        );
        assert!(store.changes().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn names_that_could_leave_the_folder_are_refused() {
        let dir = folder("names");
        let mut store = Store::new(dir.clone());
        for payload in [
            &b"../escape.txt\nx"[..],
            b"..\\escape.txt\nx",
            b"C:\\Windows\\x.txt\nx",
            b"run.bat\nx",
            b".txt\nx",
            b"no newline",
        ] {
            assert!(
                store.write(payload).is_err(),
                "{:?}",
                String::from_utf8_lossy(payload)
            );
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
