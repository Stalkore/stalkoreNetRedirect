use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::frame::Frame;

pub const PREFIX: &[u8] = b"KBSET1\n";
pub const CHUNK: usize = 60_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Context {
    pub slot: u8,
    pub character: u32,
    pub token: String,
}

impl Context {
    pub fn new(slot: u8, character: u32, token: &str) -> io::Result<Self> {
        if slot >= 15
            || character == 0
            || token.is_empty()
            || token.len() > 64
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err(invalid("invalid character context"));
        }
        Ok(Self {
            slot,
            character,
            token: token.into(),
        })
    }

    pub fn folder(&self, root: &Path) -> PathBuf {
        root.join(format!("Slot{}", self.slot + 1))
    }
}

#[derive(Debug)]
pub struct Completed {
    pub name: String,
    pub digest: String,
}

pub struct Sender {
    context: Context,
    name: String,
    file: File,
    digest: String,
    base: String,
    total: u64,
    offset: u64,
    finished: bool,
}

impl Sender {
    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn open(context: Context, name: &str, path: PathBuf) -> io::Result<Self> {
        control_name(name)?;
        let mut file = File::open(path)?;
        let total = file.metadata()?.len();
        let digest = digest_reader(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(Self {
            context,
            name: name.into(),
            file,
            digest,
            base: "*".into(),
            total,
            offset: 0,
            finished: false,
        })
    }

    pub fn against(mut self, revision: &str) -> io::Result<Self> {
        if revision != "-" && !valid_digest(revision) {
            return Err(invalid("invalid base revision"));
        }
        self.base = revision.into();
        Ok(self)
    }

    fn chunk(&mut self) -> io::Result<Frame> {
        let size = (self.total - self.offset).min(CHUNK as u64) as usize;
        let mut payload = format!(
            "KBSET1\nfile\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            self.context.token,
            self.context.slot,
            self.context.character,
            self.name,
            self.offset,
            self.total,
            self.digest,
            self.base
        )
        .into_bytes();
        let start = payload.len();
        payload.resize(start + size, 0);
        self.file.read_exact(&mut payload[start..])?;
        self.offset += size as u64;
        self.finished = self.offset == self.total;
        Ok(Frame {
            kind: b'C',
            payload,
        })
    }
}

impl Iterator for Sender {
    type Item = io::Result<Frame>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let result = self.chunk();
        if result.is_err() {
            self.finished = true;
        }
        Some(result)
    }
}

struct Pending {
    name: String,
    path: PathBuf,
    file: File,
    hasher: Sha256,
    offset: u64,
    total: u64,
    digest: String,
    base: String,
}

pub struct Receiver {
    root: PathBuf,
    context: Option<Context>,
    pending: Option<Pending>,
}

impl Receiver {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            context: None,
            pending: None,
        }
    }

    pub fn is_receiving(&self) -> bool {
        self.pending.is_some()
    }

    pub fn deactivate(&mut self) {
        self.abort();
        self.context = None;
    }

    pub fn remove(&mut self, context: &Context, name: &str, base: &str) -> io::Result<()> {
        if self.context.as_ref() != Some(context) {
            return Err(invalid("stale character context"));
        }
        control_name(name)?;
        let path = context.folder(&self.root).join(name);
        if revision(&path)? != base {
            return Err(invalid("control file changed before removal"));
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn activate(&mut self, context: Context) -> io::Result<()> {
        self.abort();
        self.context = None;
        Context::new(context.slot, context.character, &context.token)?;
        let folder = context.folder(&self.root);
        fs::create_dir_all(&folder)?;
        let binding = folder.join(".korebridge-character-id");
        match fs::read_to_string(&binding) {
            Ok(id) if id.trim() == context.character.to_string() => {}
            Ok(_) => {
                return Err(invalid(
                    "slot belongs to another character; rebind explicitly",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut file = File::options().write(true).create_new(true).open(binding)?;
                writeln!(file, "{}", context.character)?;
                file.sync_all()?;
            }
            Err(error) => return Err(error),
        }
        self.context = Some(context);
        Ok(())
    }

    pub fn receive(&mut self, payload: &[u8]) -> io::Result<Option<Completed>> {
        let rest = payload
            .strip_prefix(PREFIX)
            .ok_or_else(|| invalid("unsupported settings version"))?;
        let newline = rest
            .iter()
            .position(|&c| c == b'\n')
            .ok_or_else(|| invalid("missing file header"))?;
        let header =
            std::str::from_utf8(&rest[..newline]).map_err(|_| invalid("invalid file header"))?;
        let fields: Vec<_> = header.split('\t').collect();
        let ["file", token, slot, character, name, offset, total, digest, base] = fields.as_slice()
        else {
            return Err(invalid("invalid file header"));
        };
        let context = Context::new(number(slot)?, number(character)?, token)?;
        if self.context.as_ref() != Some(&context) {
            return Err(invalid("stale character context"));
        }
        control_name(name)?;
        let offset: u64 = number(offset)?;
        let total: u64 = number(total)?;
        if !valid_digest(digest) || !matches!(*base, "*" | "-") && !valid_digest(base) {
            return Err(invalid("invalid file digest"));
        }
        let bytes = &rest[newline + 1..];
        if bytes.len() > CHUNK
            || offset
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > total)
        {
            return Err(invalid("invalid chunk length"));
        }
        if offset == 0 {
            self.abort();
            let folder = context.folder(&self.root);
            fs::create_dir_all(&folder)?;
            let path = folder.join(format!(".korebridge-{}-{name}.part", context.token));
            let file = File::create(&path)?;
            self.pending = Some(Pending {
                name: name.to_string(),
                path,
                file,
                hasher: Sha256::new(),
                offset: 0,
                total,
                digest: digest.to_string(),
                base: base.to_string(),
            });
        }
        let pending = self
            .pending
            .as_mut()
            .ok_or_else(|| invalid("no file transfer started"))?;
        if pending.name != *name
            || pending.offset != offset
            || pending.total != total
            || pending.digest != *digest
            || pending.base != *base
        {
            return Err(invalid("out-of-order file chunk"));
        }
        pending.file.write_all(bytes)?;
        pending.hasher.update(bytes);
        pending.offset += bytes.len() as u64;
        if pending.offset != pending.total {
            return Ok(None);
        }
        let pending = self.pending.take().expect("a complete transfer is pending");
        if format!("{:x}", pending.hasher.finalize()) != pending.digest {
            drop(pending.file);
            let _ = fs::remove_file(&pending.path);
            return Err(invalid("file digest mismatch"));
        }
        let destination = context.folder(&self.root).join(&pending.name);
        let current = revision(&destination)?;
        if pending.base != "*" && pending.base != current {
            drop(pending.file);
            let _ = fs::remove_file(pending.path);
            return Err(invalid("control file changed during transfer"));
        }
        pending.file.sync_all()?;
        drop(pending.file);
        fs::rename(pending.path, destination)?;
        Ok(Some(Completed {
            name: pending.name,
            digest: pending.digest,
        }))
    }

    fn abort(&mut self) {
        if let Some(pending) = self.pending.take() {
            drop(pending.file);
            let _ = fs::remove_file(pending.path);
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.abort();
    }
}

pub fn digest_file(path: &Path) -> io::Result<String> {
    digest_reader(&mut File::open(path)?)
}

pub fn revision(path: &Path) -> io::Result<String> {
    match digest_file(path) {
        Ok(digest) => Ok(digest),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok("-".into()),
        Err(error) => Err(error),
    }
}

pub fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn digest_reader(reader: &mut impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; CHUNK];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn control_name(name: &str) -> io::Result<()> {
    if super::valid_name(name) && !name.to_ascii_lowercase().starts_with("korebridge-") {
        Ok(())
    } else {
        Err(invalid("invalid control file name"))
    }
}

fn number<T: std::str::FromStr>(text: &str) -> io::Result<T> {
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid("invalid settings number"));
    }
    text.parse().map_err(|_| invalid("invalid settings number"))
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
