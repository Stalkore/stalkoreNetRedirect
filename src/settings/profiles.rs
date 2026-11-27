use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use super::transfer::{self, Context, Receiver, Sender, PREFIX};
use crate::frame::Frame;

pub const MODE_FILE: &str = "korebridge-profile-mode.txt";
pub const PROFILE_FILE: &str = "korebridge-profile.txt";
const TRANSFER_IDLE: Duration = Duration::from_secs(30);

// Canceling an async relay does not interrupt its current filesystem operation.
// Publication must finish before the next connection takes ownership of this root.
type Owners = HashMap<PathBuf, Weak<Mutex<u64>>>;
static OWNERS: OnceLock<Mutex<Owners>> = OnceLock::new();

pub fn enabled(root: &Path) -> bool {
    root.join(MODE_FILE).is_file()
}

pub fn active(root: &Path) -> Option<Context> {
    let text = fs::read_to_string(root.join(PROFILE_FILE)).ok()?;
    let field = |key: &str| text.lines().find_map(|line| line.strip_prefix(key));
    if field("status ")? != "ready" {
        return None;
    }
    Context::new(
        field("slot ")?.parse().ok()?,
        field("character ")?.parse().ok()?,
        field("token ")?,
    )
    .ok()
}

pub struct Session {
    root: PathBuf,
    context: Option<Context>,
    receiver: Receiver,
    outgoing: VecDeque<Frame>,
    synced: BTreeMap<String, String>,
    offered: BTreeMap<String, String>,
    pending: BTreeMap<String, String>,
    uploads: VecDeque<(String, String)>,
    sender: Option<Sender>,
    ready: bool,
    negotiate_until: Option<Instant>,
    progress: Instant,
    failed: bool,
    owner: Arc<Mutex<u64>>,
    generation: u64,
}

impl Session {
    pub fn new(root: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let owner = {
            let mut owners = OWNERS
                .get_or_init(Default::default)
                .lock()
                .map_err(poisoned)?;
            owners.retain(|_, owner| owner.strong_count() > 0);
            let owner = owners
                .get(&root)
                .and_then(Weak::upgrade)
                .unwrap_or_default();
            owners.insert(root.clone(), Arc::downgrade(&owner));
            owner
        };
        let mut generation = owner.lock().map_err(poisoned)?;
        *generation = generation.wrapping_add(1);
        let session = Self {
            receiver: Receiver::new(root.clone()),
            root,
            context: None,
            outgoing: VecDeque::from([message(&["hello"])]),
            synced: BTreeMap::new(),
            offered: BTreeMap::new(),
            pending: BTreeMap::new(),
            uploads: VecDeque::new(),
            sender: None,
            ready: false,
            negotiate_until: Some(Instant::now() + Duration::from_secs(10)),
            progress: Instant::now(),
            failed: false,
            owner: owner.clone(),
            generation: *generation,
        };
        session.state("loading", "Negotiating character settings")?;
        Ok(session)
    }

    pub fn has_outgoing(&self) -> bool {
        !self.outgoing.is_empty() || self.sender.is_some() || !self.uploads.is_empty()
    }

    pub fn fail(&mut self, reason: &str) -> io::Result<()> {
        let owner = self.owner.clone();
        let generation = owner.lock().map_err(poisoned)?;
        self.check_owner(*generation)?;
        let reason: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        self.stop();
        if let Some(context) = &self.context {
            self.outgoing
                .push_back(message(&["error", &context.token, &reason]));
        }
        self.state("error", &reason)
    }

    pub fn keep_account_report(&self, payload: &[u8]) -> io::Result<()> {
        let owner = self.owner.lock().map_err(poisoned)?;
        self.check_owner(*owner)?;
        let newline = payload
            .iter()
            .position(|&c| c == b'\n')
            .ok_or_else(invalid)?;
        let name = std::str::from_utf8(&payload[..newline]).map_err(|_| invalid())?;
        let base = name.trim_end_matches(".txt");
        let static_report = [
            "monsters",
            "itemtable",
            "skilltable",
            "statustable",
            "jobtable",
        ]
        .iter()
        .any(|kind| {
            base == format!("korebridge-{kind}")
                || base
                    .strip_prefix(&format!("korebridge-{kind}-"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        });
        if !super::valid_name(name)
            || !static_report
                && !matches!(
                    name,
                    "korebridge-character.txt"
                        | "korebridge-create.txt"
                        | "korebridge-away.txt"
                        | MODE_FILE
                )
        {
            return Err(invalid());
        }
        atomic_write(&self.root.join(name), &payload[newline + 1..])
    }

    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        let owner = self.owner.clone();
        let generation = owner.lock().map_err(poisoned)?;
        self.check_owner(*generation)?;
        if let Some(frame) = self.outgoing.pop_front() {
            self.progress = Instant::now();
            return Ok(Some(frame));
        }
        loop {
            if let Some(sender) = self.sender.as_mut() {
                if let Some(frame) = sender.next() {
                    self.progress = Instant::now();
                    return frame.map(Some);
                }
                self.sender = None;
            }
            let Some((name, base)) = self.uploads.pop_front() else {
                return Ok(None);
            };
            let context = self.context.as_ref().ok_or_else(invalid)?;
            let sender = Sender::open(
                context.clone(),
                &name,
                context.folder(&self.root).join(&name),
            )?
            .against(&base)?;
            self.pending.insert(name, sender.digest().into());
            self.sender = Some(sender);
        }
    }

    pub fn poll(&mut self) -> io::Result<()> {
        let owner = self.owner.clone();
        let generation = owner.lock().map_err(poisoned)?;
        self.check_owner(*generation)?;
        if self.failed {
            return Ok(());
        }
        if self
            .negotiate_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.negotiate_until = None;
            drop(generation);
            return self.fail("OpenKore did not negotiate character settings");
        }
        if self.context.is_some()
            && (!self.ready || !self.pending.is_empty() || !self.offered.is_empty())
            && self.progress.elapsed() >= TRANSFER_IDLE
        {
            drop(generation);
            return self.fail("Character settings transfer timed out; reconnect to retry");
        }
        if !self.ready {
            return Ok(());
        }
        let context = self.context.as_ref().ok_or_else(invalid)?;
        let mut names = self.synced.clone();
        for entry in fs::read_dir(context.folder(&self.root))? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().filter(|name| control_name(name)) {
                names.entry(name.into()).or_insert("-".into());
            }
        }
        for (name, base) in names {
            let current = transfer::revision(&context.folder(&self.root).join(&name))?;
            if current == base
                || self.pending.contains_key(&name)
                || self.offered.get(&name) == Some(&current)
            {
                continue;
            }
            self.outgoing
                .push_back(message(&["offer", &context.token, &name, &current, &base]));
            self.offered.insert(name, current);
            self.progress = Instant::now();
        }
        Ok(())
    }

    pub fn receive(&mut self, payload: &[u8]) -> io::Result<()> {
        let owner = self.owner.clone();
        let generation = owner.lock().map_err(poisoned)?;
        self.check_owner(*generation)?;
        let (fields, body) = header(payload)?;
        self.progress = Instant::now();
        match fields.as_slice() {
            ["welcome"] => {
                self.negotiate_until = None;
                if self.context.is_none() {
                    self.state("selection", "No character selected")?;
                }
                Ok(())
            }
            ["hold"] => {
                self.ready = false;
                self.failed = false;
                self.context = None;
                self.receiver.deactivate();
                self.outgoing.clear();
                self.uploads.clear();
                self.sender = None;
                self.pending.clear();
                self.clear_reports()?;
                self.state("selection", "No character selected")
            }
            ["select", token, slot, character] => {
                let context = Context::new(
                    slot.parse().map_err(|_| invalid())?,
                    character.parse().map_err(|_| invalid())?,
                    token,
                )?;
                self.context = Some(context.clone());
                self.negotiate_until = None;
                self.ready = false;
                self.failed = false;
                self.outgoing.clear();
                self.offered.clear();
                self.pending.clear();
                self.uploads.clear();
                self.sender = None;
                self.state("loading", "Loading character settings")?;
                self.clear_reports()?;
                self.receiver.activate(context.clone())?;
                self.synced = read_revisions(&context.folder(&self.root))?;
                let mut inventory = self.synced.clone();
                for entry in fs::read_dir(context.folder(&self.root))? {
                    let entry = entry?;
                    if let Some(name) = entry.file_name().to_str().filter(|name| control_name(name))
                    {
                        inventory.entry(name.into()).or_insert("-".into());
                    }
                }
                for (name, base) in inventory {
                    let current = transfer::revision(&context.folder(&self.root).join(&name))?;
                    self.outgoing
                        .push_back(message(&["have", token, &name, &current, &base]));
                }
                self.outgoing.push_back(message(&["inventory", token]));
                Ok(())
            }
            ["file", token, ..] => {
                self.check(token)?;
                if let Some(done) = self.receiver.receive(payload)? {
                    self.acknowledge(&done.name, &done.digest)?;
                    self.outgoing
                        .push_back(message(&["ack", token, &done.name, &done.digest]));
                }
                Ok(())
            }
            ["need", token, name, base] => {
                self.check(token)?;
                if !control_name(name) || *base != "-" && !transfer::valid_digest(base) {
                    return Err(invalid());
                }
                let context = self.context.as_ref().ok_or_else(invalid)?;
                if transfer::revision(&context.folder(&self.root).join(name))? == "-" {
                    self.pending.insert(name.to_string(), "-".into());
                    self.outgoing
                        .push_back(message(&["remove", token, name, base]));
                } else {
                    self.uploads.push_back((name.to_string(), base.to_string()));
                }
                Ok(())
            }
            ["remove", token, name, base] => {
                self.check(token)?;
                let context = self.context.as_ref().ok_or_else(invalid)?;
                self.receiver.remove(context, name, base)?;
                self.acknowledge(name, "-")?;
                self.outgoing.push_back(message(&["ack", token, name, "-"]));
                Ok(())
            }
            ["ack", token, name, digest] => {
                self.check(token)?;
                if !control_name(name) || *digest != "-" && !transfer::valid_digest(digest) {
                    return Err(invalid());
                }
                let context = self.context.as_ref().ok_or_else(invalid)?;
                let expected = self
                    .pending
                    .get(*name)
                    .cloned()
                    .unwrap_or(transfer::revision(&context.folder(&self.root).join(name))?);
                if expected != *digest {
                    return Err(invalid());
                }
                self.pending.remove(*name);
                self.offered.remove(*name);
                self.acknowledge(name, digest)
            }
            ["ready", token] => {
                self.check(token)?;
                if self.receiver.is_receiving()
                    || !self.pending.is_empty()
                    || !self.uploads.is_empty()
                {
                    return Err(invalid());
                }
                self.ready = true;
                self.state("ready", "Character settings ready")?;
                self.outgoing.push_back(message(&["readyack", token]));
                Ok(())
            }
            ["report", token, name] => {
                self.check(token)?;
                if !self.ready
                    || !super::valid_name(name)
                    || !name.starts_with("korebridge-")
                    || matches!(*name, MODE_FILE | PROFILE_FILE)
                {
                    return Err(invalid());
                }
                atomic_write(&self.root.join(name), body)
            }
            ["error", token, reason] => {
                self.check(token)?;
                self.stop();
                self.state("error", reason)
            }
            ["unsupported", ..] => {
                self.stop();
                self.state("error", "OpenKore does not support character settings")
            }
            _ => Err(invalid()),
        }
    }

    fn check(&self, token: &str) -> io::Result<()> {
        if !self.failed
            && self
                .context
                .as_ref()
                .is_some_and(|context| context.token == token)
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "stale character context",
            ))
        }
    }

    fn check_owner(&self, generation: u64) -> io::Result<()> {
        if generation == self.generation {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "replaced settings connection",
            ))
        }
    }

    fn stop(&mut self) {
        self.ready = false;
        self.failed = true;
        self.negotiate_until = None;
        self.sender = None;
        self.receiver.deactivate();
        self.uploads.clear();
        self.outgoing.clear();
        self.pending.clear();
        self.offered.clear();
    }

    fn acknowledge(&mut self, name: &str, digest: &str) -> io::Result<()> {
        self.synced.insert(name.into(), digest.into());
        let context = self.context.as_ref().ok_or_else(invalid)?;
        let body: String = self
            .synced
            .iter()
            .map(|(name, hash)| format!("{name}\t{hash}\n"))
            .collect();
        atomic_write(
            &context.folder(&self.root).join(".korebridge-synced"),
            body.as_bytes(),
        )
    }

    fn state(&self, status: &str, reason: &str) -> io::Result<()> {
        let context = self
            .context
            .as_ref()
            .map(|context| {
                format!(
                    "token {}\nslot {}\ncharacter {}\n",
                    context.token, context.slot, context.character
                )
            })
            .unwrap_or_default();
        let text = format!("version 1\n{context}status {status}\nmessage {reason}\n");
        atomic_write(&self.root.join(PROFILE_FILE), text.as_bytes())
    }

    fn clear_reports(&self) -> io::Result<()> {
        for name in ["state", "stats", "inventory", "skills", "party"] {
            match fs::remove_file(self.root.join(format!("korebridge-{name}.txt"))) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub fn message(fields: &[&str]) -> Frame {
    Frame {
        kind: b'C',
        payload: format!("KBSET1\n{}\n", fields.join("\t")).into_bytes(),
    }
}

fn header(payload: &[u8]) -> io::Result<(Vec<&str>, &[u8])> {
    let rest = payload.strip_prefix(PREFIX).ok_or_else(invalid)?;
    let newline = rest.iter().position(|&c| c == b'\n').ok_or_else(invalid)?;
    let text = std::str::from_utf8(&rest[..newline]).map_err(|_| invalid())?;
    Ok((text.split('\t').collect(), &rest[newline + 1..]))
}

fn control_name(name: &str) -> bool {
    super::valid_name(name)
        && !name.to_ascii_lowercase().starts_with("korebridge-")
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "sys.txt" | "consolecolors.txt" | "overallauth.txt"
        )
}

fn read_revisions(folder: &Path) -> io::Result<BTreeMap<String, String>> {
    let text = match fs::read_to_string(folder.join(".korebridge-synced")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    text.lines()
        .map(|line| {
            let (name, hash) = line.split_once('\t').ok_or_else(invalid)?;
            if !control_name(name) || hash != "-" && !transfer::valid_digest(hash) {
                return Err(invalid());
            }
            Ok((name.into(), hash.into()))
        })
        .collect()
}

fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("kb-part");
    fs::write(&temporary, contents)?;
    fs::rename(temporary, path)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid character settings message",
    )
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("character settings owner lock failed")
}
