//! The one directory a stdio host reads and writes files in, named by its
//! operator with `--files`: nothing outside it, no symlink at any step, no
//! special file, and never an existing file overwritten. The root is opened
//! once at startup by walking its canonical path from `/`, and every path is
//! walked from that descriptor one name at a time, so a name replaced after
//! a check cannot lead outside. Saves are written in a private scratch
//! directory inside the root and linked into place. Every refusal is the
//! same `file_refused`, so a harness learns nothing else about the filesystem
//! (docs/guidelines/agents.md A11; docs/guidelines/app.md F4).

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flare_core::codec::random;

use crate::out::Out;

#[cfg(unix)]
mod at;

/// Where saves are written before they are linked to their names.
const SCRATCH: &CStr = c".flare-scratch";
/// A scratch file this old at startup was left by a host that stopped.
const STALE_SECONDS: i64 = 60 * 60;

/// The root and its scratch directory, open since startup; every path a
/// tool names resolves inside the root.
pub struct FilesRoot {
    dir: File,
    scratch: File,
    root: PathBuf,
    /// The root as its operator named it, which absolute paths may use.
    named: PathBuf,
}

/// Outside the root, a symlink, not a regular file, missing, or existing.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused;

/// A regular file inside the root, opened once, and its size then.
pub struct Source {
    pub file: File,
    pub size: u64,
    /// The base name, as the default attachment name.
    pub name: String,
}

/// This request's own scratch file, for a target name that did not exist;
/// only that file is ever published or removed.
pub struct Target {
    file: File,
    scratch_dir: File,
    scratch: CString,
    root: File,
    parents: Vec<CString>,
    parent: File,
    name: CString,
    relative: String,
    published: bool,
}

impl FilesRoot {
    /// Refuses a root that is missing, not a directory, writable by group or
    /// others, the same as, inside or around the account directory (by the
    /// directories actually opened), or whose scratch directory is not a
    /// private directory of this user. Only a unix host names files.
    pub fn open(dir: &Path, account: &Path) -> Result<Self, Out> {
        let refuse = |why: &'static str| Out::error("usage", why);
        if cfg!(not(unix)) {
            return Err(refuse("--files needs a unix host"));
        }
        let root =
            fs::canonicalize(dir).map_err(|_| refuse("--files must name an existing directory"))?;
        let (handle, chain) =
            walk_path(&root).map_err(|_| refuse("--files must name a directory"))?;
        let account = fs::canonicalize(account)
            .and_then(|account| walk_path(&account))
            .map_err(|_| refuse("cannot read the account directory"))?
            .1;
        let (Some(root_id), Some(account_id)) = (chain.last(), account.last()) else {
            return Err(refuse("--files cannot be read"));
        };
        if chain.contains(account_id) || account.contains(root_id) {
            return Err(refuse("--files must be apart from the account directory"));
        }
        let stat = at::stat(&handle).map_err(|_| refuse("--files cannot be read"))?;
        if !stat.directory || stat.mode & 0o022 != 0 {
            return Err(refuse("--files must not be writable by group or others"));
        }
        let scratch = scratch_dir(&handle).map_err(|_| {
            refuse("--files must hold .flare-scratch as a directory of yours, mode 0700")
        })?;
        sweep(&scratch);
        let named = std::path::absolute(dir).map_err(|_| refuse("--files cannot be read"))?;
        Ok(Self {
            dir: handle,
            scratch,
            root,
            named,
        })
    }

    /// A relative path, or an absolute one inside the root, with no `..`
    /// and not into the scratch directory: the directory names on the way
    /// and the last name.
    fn names(&self, raw: &str) -> Result<(Vec<CString>, CString), Refused> {
        let path = Path::new(raw);
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .or_else(|_| path.strip_prefix(&self.named))
                .map_err(|_| Refused)?
        } else {
            path
        };
        let mut names = Vec::new();
        for part in relative.components() {
            match part {
                Component::Normal(part) => {
                    names.push(CString::new(part.as_encoded_bytes()).map_err(|_| Refused)?);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(Refused);
                }
            }
        }
        if names
            .first()
            .is_some_and(|first| first.as_c_str() == SCRATCH)
        {
            return Err(Refused);
        }
        let last = names.pop().ok_or(Refused)?;
        Ok((names, last))
    }

    pub fn open_source(&self, raw: &str) -> Result<Source, Refused> {
        let (parents, last) = self.names(raw)?;
        let file = at::read(&walk(&self.dir, &parents)?, &last).map_err(|_| Refused)?;
        let meta = file.metadata().map_err(|_| Refused)?;
        if !meta.file_type().is_file() {
            return Err(Refused);
        }
        Ok(Source {
            file,
            size: meta.len(),
            name: last.into_string().map_err(|_| Refused)?,
        })
    }

    pub fn create_target(&self, raw: &str) -> Result<Target, Refused> {
        let (parents, name) = self.names(raw)?;
        let mut relative = String::new();
        for part in parents.iter().chain([&name]) {
            if !relative.is_empty() {
                relative.push('/');
            }
            relative.push_str(part.to_str().map_err(|_| Refused)?);
        }
        let parent = walk(&self.dir, &parents)?;
        // Refused early when the name is taken; publication checks again.
        if !at::stat_at(&parent, &name).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            return Err(Refused);
        }
        let (scratch, file) = scratch_file(&self.scratch)?;
        Ok(Target {
            file,
            scratch_dir: self.scratch.try_clone().map_err(|_| Refused)?,
            scratch,
            root: self.dir.try_clone().map_err(|_| Refused)?,
            parents,
            parent,
            name,
            relative,
            published: false,
        })
    }
}

/// The directory a canonical path names, opened from `/` one name at a
/// time without following a symlink, and every directory on the way.
fn walk_path(path: &Path) -> io::Result<(File, Vec<at::Id>)> {
    let mut dir = at::top()?;
    let mut chain = vec![at::stat(&dir)?.id];
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(part) => {
                let name = CString::new(part.as_encoded_bytes())
                    .map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
                dir = at::directory(&dir, &name)?;
                chain.push(at::stat(&dir)?.id);
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
    }
    Ok((dir, chain))
}

/// The directory under `root` that `parents` name, opened one name at a
/// time: a symlink or anything but a directory on the way refuses.
fn walk(root: &File, parents: &[CString]) -> Result<File, Refused> {
    let mut dir = root.try_clone().map_err(|_| Refused)?;
    for name in parents {
        dir = at::directory(&dir, name).map_err(|_| Refused)?;
    }
    Ok(dir)
}

/// `.flare-scratch` in the root, made if missing: a real directory of this
/// user that no one else may enter, so no one else can swap its files.
fn scratch_dir(root: &File) -> io::Result<File> {
    match at::make_directory(root, SCRATCH) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let dir = at::directory(root, SCRATCH)?;
    let stat = at::stat(&dir)?;
    if !stat.directory || stat.mode != 0o700 || !stat.mine {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

/// Removes scratch files a stopped host left; a recent one may belong to
/// another host saving into the same root, and stays.
fn sweep(scratch: &File) {
    let Ok(names) = at::names(scratch) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_secs()).unwrap_or(i64::MAX));
    for name in names {
        let ours = name
            .to_str()
            .is_ok_and(|name| name.starts_with(".flare-") && name.ends_with(".part"));
        let stale = at::stat_at(scratch, &name)
            .is_ok_and(|stat| stat.regular && now.saturating_sub(stat.modified) > STALE_SECONDS);
        if ours && stale {
            let _ = at::unlink(scratch, &name);
        }
    }
}

/// An owner-only file under a fresh random name, created only if new.
fn scratch_file(dir: &File) -> Result<(CString, File), Refused> {
    for _ in 0..4 {
        let suffix = u64::from_le_bytes(random());
        let name = CString::new(format!(".flare-{suffix:016x}.part")).map_err(|_| Refused)?;
        match at::create(dir, &name) {
            Ok(file) => return Ok((name, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Refused),
        }
    }
    Err(Refused)
}

impl Target {
    pub fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// The written bytes reach the disk before the name can appear.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    /// Link this request's scratch file to the target name, never over one
    /// that exists by now nor across filesystems, then drop the scratch
    /// name. A destination directory moved since the request began is
    /// refused, and what was linked into it is taken back. Returns the path
    /// relative to the root. Blocking: run it off the async executor.
    pub fn publish(mut self) -> Result<String, Refused> {
        let mine = self.mine().ok_or(Refused)?;
        at::link(&self.scratch_dir, &self.scratch, &self.parent, &self.name)
            .map_err(|_| Refused)?;
        let here =
            walk(&self.root, &self.parents).and_then(|dir| at::stat(&dir).map_err(|_| Refused));
        let held = at::stat(&self.parent).map_err(|_| Refused);
        if !matches!((here, held), (Ok(here), Ok(held)) if here.id == held.id) {
            if at::stat_at(&self.parent, &self.name).is_ok_and(|there| there.id == mine) {
                let _ = at::unlink(&self.parent, &self.name);
            }
            return Err(Refused);
        }
        self.published = true;
        let _ = at::unlink(&self.scratch_dir, &self.scratch);
        // The new name survives a crash; it is published either way.
        let _ = self.parent.sync_all();
        Ok(std::mem::take(&mut self.relative))
    }

    /// This request's file, while the scratch name still holds it.
    fn mine(&self) -> Option<at::Id> {
        let mine = at::stat(&self.file).ok()?.id;
        let there = at::stat_at(&self.scratch_dir, &self.scratch).ok()?.id;
        (mine == there).then_some(mine)
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if !self.published && self.mine().is_some() {
            let _ = at::unlink(&self.scratch_dir, &self.scratch);
        }
    }
}

/// No `*at` calls off unix, where `--files` is refused at startup.
#[cfg(not(unix))]
mod at {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct Id;

    #[allow(dead_code)]
    pub(super) struct Stat {
        pub(super) id: Id,
        pub(super) directory: bool,
        pub(super) regular: bool,
        pub(super) mode: u32,
        pub(super) mine: bool,
        pub(super) modified: i64,
    }

    fn unsupported<T>() -> io::Result<T> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn top() -> io::Result<File> {
        unsupported()
    }

    pub(super) fn directory(_: &File, _: &CStr) -> io::Result<File> {
        unsupported()
    }

    pub(super) fn read(_: &File, _: &CStr) -> io::Result<File> {
        unsupported()
    }

    pub(super) fn create(_: &File, _: &CStr) -> io::Result<File> {
        unsupported()
    }

    pub(super) fn make_directory(_: &File, _: &CStr) -> io::Result<()> {
        unsupported()
    }

    pub(super) fn link(_: &File, _: &CStr, _: &File, _: &CStr) -> io::Result<()> {
        unsupported()
    }

    pub(super) fn unlink(_: &File, _: &CStr) -> io::Result<()> {
        unsupported()
    }

    pub(super) fn stat(_: &File) -> io::Result<Stat> {
        unsupported()
    }

    pub(super) fn stat_at(_: &File, _: &CStr) -> io::Result<Stat> {
        unsupported()
    }

    pub(super) fn names(_: &File) -> io::Result<Vec<CString>> {
        unsupported()
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, not(unix)))]
#[allow(clippy::unwrap_used)]
#[test]
fn a_root_is_refused_off_unix() {
    let account = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    assert!(FilesRoot::open(dir.path(), account.path()).is_err());
}
