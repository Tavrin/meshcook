//! What has to be gone when the program ends early: temporary files, and the
//! programs it started.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::{fail, About as _, Result};

#[derive(Default)]
struct Open {
    places: Vec<PathBuf>,
    children: Vec<(u32, SharedChild)>,
}

type SharedChild = Arc<Mutex<Child>>;

static OPEN: Mutex<Option<Open>> = Mutex::new(None);

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the programs that were started, removes all temporary files and then
/// this program. Nothing new can begin meanwhile.
pub fn leave(code: i32) -> ! {
    let mut open = lock(&OPEN);
    let Open { places, children } = open.take().unwrap_or_default();
    for (_, child) in children {
        let mut child = lock(&child);
        let _ = child.kill();
        let _ = child.wait();
    }
    for place in places {
        remove(&place);
    }
    std::process::exit(code)
}

fn remove(place: &Path) {
    // What was moved to its final name is no longer there.
    if place.is_dir() {
        let _ = std::fs::remove_dir_all(place);
    } else {
        let _ = std::fs::remove_file(place);
    }
}

/// A file or folder that is removed again whatever happens.
pub(crate) struct Temporary(PathBuf);

impl Temporary {
    /// Makes it with a name that nobody else has.
    fn new<T>(
        name: impl Fn(&str) -> PathBuf,
        make: impl Fn(&Path) -> std::io::Result<T>,
    ) -> Result<(Self, T)> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        for _ in 0..100 {
            let count = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = name(&format!("{}-{count}", std::process::id()));
            let mut open = lock(&OPEN);
            // This fails when somebody else made it.
            match make(&path) {
                Ok(made) => {
                    let places = &mut open.get_or_insert_default().places;
                    places.push(path.clone());
                    return Ok((Self(path), made));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error).about(&path),
            }
        }
        Err(fail!("no temporary file could be made"))
    }

    pub fn folder() -> Result<Self> {
        let base = std::env::temp_dir();
        let name = |own: &str| base.join(format!("meshcook-{own}"));
        Ok(Self::new(name, |path| std::fs::create_dir(path))?.0)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let mut open = lock(&OPEN);
        remove(&self.0);
        if let Some(open) = &mut *open {
            open.places.retain(|place| *place != self.0);
        }
    }
}

/// A program that ends with this one.
pub(crate) struct Started(u32, SharedChild);

impl Started {
    pub fn new(start: impl FnOnce() -> Result<Child>) -> Result<Self> {
        let mut open = lock(&OPEN);
        let child = start()?;
        let id = child.id();
        let child = Arc::new(Mutex::new(child));
        let children = &mut open.get_or_insert_default().children;
        children.push((id, child.clone()));
        Ok(Self(id, child))
    }

    pub fn child(&self) -> MutexGuard<'_, Child> {
        lock(&self.1)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let mut open = lock(&OPEN);
        if let Some(open) = &mut *open {
            open.children.retain(|(id, _)| *id != self.0);
        }
        let mut child = self.child();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Writes a file that is either complete or not there: whoever ends the
/// program meanwhile finds what was there before.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    // A link stays, and so do devices such as /dev/stdout.
    let full = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let old = std::fs::metadata(&full).ok();
    let name = full.file_name().map(|name| name.to_string_lossy());
    if let Some(name) = name.filter(|_| old.as_ref().is_none_or(|old| old.is_file())) {
        let beside = |own: &str| full.with_file_name(format!(".{name}.{own}.part"));
        // Where no other file can be made, the old one may still be writable.
        if let Ok((part, mut file)) = Temporary::new(beside, |path| std::fs::File::create_new(path))
        {
            std::io::Write::write_all(&mut file, bytes).about(path)?;
            if let Some(old) = old {
                let _ = file.set_permissions(old.permissions());
            }
            drop(file);
            if std::fs::rename(part.path(), &full).is_ok() {
                return Ok(());
            }
        }
    }
    std::fs::write(path, bytes).about(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_replaced_whole() {
        let folder = Temporary::folder().unwrap();
        let path = folder.path().join("model.glb");
        for text in ["first", "second"] {
            write(&path, text.as_bytes()).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
        }
        // Nothing stays beside it.
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        assert!(write(&folder.path().join("none/model.glb"), b"").is_err());

        #[cfg(unix)]
        {
            let link = folder.path().join("link.glb");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            write(&link, b"third").unwrap();
            assert!(link.is_symlink());
            assert_eq!(std::fs::read(&path).unwrap(), b"third");
        }
    }
}
