//! Which files a USD model may read, and how much of them.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use openusd::ar::{
    is_package_relative_path, join_package_relative_path, split_package_relative_path_outer, Asset,
    AssetBuffer, ResolvedPath, Resolver, SharedBuffer,
};
use openusd::usdc::{self, CrateFile, MAGIC};
use openusd::usdz;
use openusd::vt::Value;

/// Finds layers and textures below the folder of the model and below the
/// resources, nowhere else. Clones share their state.
#[derive(Clone)]
pub(super) struct Files(Rc<Shared>);

struct Shared {
    /// Absolute, without `..`.
    folder: PathBuf,
    resources: Option<PathBuf>,
    /// Where links may lead; anywhere without it.
    root: Option<PathBuf>,
    /// Paths that were asked for and lie outside.
    refused: RefCell<Vec<PathBuf>>,
    /// Files that were read, links resolved.
    read: RefCell<Vec<PathBuf>>,
    /// Bytes that may still be read or unpacked.
    room: Cell<u64>,
    /// Packages stay in memory: each texture is asked for on its own.
    packages: RefCell<HashMap<PathBuf, SharedBuffer>>,
}

/// The most layers may hold together. Scenes of films reach this; models that
/// are to be drawn by a game do not.
const MOST: u64 = 8 << 30;

impl Files {
    pub fn new(folder: &Path, resources: Option<&Path>, root: Option<&Path>) -> io::Result<Self> {
        let full = |path: &Path| match path.as_os_str().is_empty() {
            true => std::env::current_dir(),
            false => std::path::absolute(path).map(|path| tidy(&path)),
        };
        Ok(Self(Rc::new(Shared {
            folder: full(folder)?,
            resources: resources.map(full).transpose()?,
            root: root.map(Path::to_owned),
            refused: RefCell::default(),
            read: RefCell::default(),
            room: Cell::new(MOST),
            packages: RefCell::default(),
        })))
    }

    /// Paths that lie outside of what may be read.
    pub fn refused(&self) -> Vec<PathBuf> {
        self.0.refused.borrow().clone()
    }

    /// The files that were read, links resolved.
    pub fn known(&self) -> Vec<PathBuf> {
        self.0.read.borrow().clone()
    }

    /// How many bytes were read or unpacked.
    pub fn used(&self) -> u64 {
        MOST - self.0.room.get()
    }

    /// Whether the file may be read, once `path` is without `..`.
    fn allows(&self, path: &Path) -> bool {
        let shared = &self.0;
        let tops = [Some(&shared.folder), shared.resources.as_ref()];
        let mut allowed = tops.into_iter().flatten().any(|top| path.starts_with(top));
        if let (true, Some(root)) = (allowed, &shared.root) {
            // Where links lead shows only here. What does not exist is
            // missing, not refused.
            allowed = path.canonicalize().map_or(true, |p| p.starts_with(root));
        }
        if !allowed {
            let mut refused = shared.refused.borrow_mut();
            if !refused.iter().any(|known| known == path) {
                refused.push(path.to_owned());
            }
        }
        allowed
    }

    /// Reads a file or an entry of a package.
    pub fn read(&self, path: &str) -> io::Result<SharedBuffer> {
        let outside = || io::Error::other("it lies outside the folder of the model");
        if let Some((package, inner)) = split_package_relative_path_outer(path) {
            if !self.allows(&tidy(Path::new(&package))) {
                return Err(outside());
            }
            let bytes = usdz::package_entry(self, &package, &inner).map_err(io::Error::other)?;
            return Ok(bytes.into_shared());
        }
        let path = tidy(Path::new(path));
        if !self.allows(&path) {
            return Err(outside());
        }
        if let Some(bytes) = self.0.packages.borrow().get(&path) {
            return Ok(bytes.clone());
        }
        self.spend(std::fs::metadata(&path)?.len())?;
        let bytes = SharedBuffer::new(std::fs::read(&path)?);
        self.0.read.borrow_mut().extend(path.canonicalize());
        if bytes.starts_with(b"PK") {
            self.spend(entries(&bytes, 4))?;
            let mut packages = self.0.packages.borrow_mut();
            packages.insert(path, bytes.clone());
        }
        Ok(bytes)
    }

    fn spend(&self, bytes: u64) -> io::Result<()> {
        let left = self.0.room.get().checked_sub(bytes);
        let left = left.ok_or_else(|| io::Error::other("the file unfolds to too much data"))?;
        self.0.room.set(left);
        Ok(())
    }
}

/// The path without `.` and `..`.
fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

impl Resolver for Files {
    fn create_identifier(&self, asset_path: &str, anchor: Option<&ResolvedPath>) -> String {
        if asset_path.is_empty() {
            return String::new();
        }
        let written = PathBuf::from(asset_path.replace('\\', "/"));
        if written.is_absolute() {
            return tidy(&written).to_string_lossy().into_owned();
        }
        let shared = &self.0;
        let anchor = anchor.map(|anchor| {
            let anchor = anchor.to_string_lossy();
            match split_package_relative_path_outer(&anchor) {
                Some((package, _)) => PathBuf::from(package),
                None => PathBuf::from(&*anchor),
            }
        });
        let folder = anchor
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(&shared.folder);
        let beside = tidy(&folder.join(&written));
        if let Some(resources) = &shared.resources {
            let there = tidy(&resources.join(&written));
            if !beside.is_file() && there.is_file() {
                return there.to_string_lossy().into_owned();
            }
        }
        beside.to_string_lossy().into_owned()
    }

    fn resolve(&self, asset_path: &str) -> Option<ResolvedPath> {
        if asset_path.is_empty() {
            return None;
        }
        if is_package_relative_path(asset_path) {
            let (package, inner) = split_package_relative_path_outer(asset_path)?;
            let package = self.resolve(&package)?;
            let package = package.to_string_lossy();
            return usdz::package_contains(self, &package, &inner)
                .then(|| ResolvedPath::new(join_package_relative_path(&package, &inner)));
        }
        let path = PathBuf::from(self.create_identifier(asset_path, None));
        (self.allows(&path) && path.is_file()).then(|| ResolvedPath::new(path))
    }

    /// Nothing is written.
    fn resolve_for_new_asset(&self, _asset_path: &str) -> Option<ResolvedPath> {
        None
    }

    fn open_asset(&self, resolved_path: &ResolvedPath) -> io::Result<Box<dyn Asset>> {
        let bytes = self.read(&resolved_path.to_string_lossy())?;
        if bytes.starts_with(MAGIC) {
            self.spend(packed(&bytes))?;
        }
        let bytes = match with_zeros(&bytes) {
            Some(text) => SharedBuffer::new(text),
            None => bytes,
        };
        Ok(Box::new(Cursor::new(AssetBuffer::Shared(bytes))))
    }

    fn cache_id(&self) -> Option<u64> {
        // Resolvers of one thread; none outlives another's use of the cache.
        Some(Rc::as_ptr(&self.0) as usize as u64)
    }
}

/// A text layer with `0.5` for numbers written as `.5`, which the format allows
/// and the reader does not know. `None` where there are none.
fn with_zeros(bytes: &[u8]) -> Option<Vec<u8>> {
    let starts = |at: usize| {
        bytes[at] == b'.'
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)
            && at.checked_sub(1).is_some_and(|before| {
                bytes[before].is_ascii_whitespace() || b"([{,=:;+-".contains(&bytes[before])
            })
    };
    if !bytes.starts_with(b"#usda") || !(0..bytes.len()).any(starts) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 8);
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        // Text, the names of files and remarks stay as they are.
        let length = match byte {
            b'"' | b'\'' | b'@' => {
                let three = [*byte; 3];
                let mark = if bytes[at..].starts_with(&three) {
                    &three[..]
                } else {
                    &three[..1]
                };
                let mut end = at + mark.len();
                while end < bytes.len() && !bytes[end..].starts_with(mark) {
                    let escape = bytes[end] == b'\\' && mark != b"@";
                    end += if escape { 2 } else { 1 };
                }
                end + mark.len() - at
            }
            b'#' => bytes[at..].iter().take_while(|b| **b != b'\n').count(),
            _ => 1,
        };
        if starts(at) {
            out.push(b'0');
        }
        let end = (at + length).min(bytes.len());
        out.extend_from_slice(&bytes[at..end]);
        at = end;
    }
    Some(out)
}

/// What the binary layers of a package unpack to, see [`packed`]. They are
/// read without another call of the resolver.
fn entries(package: &SharedBuffer, depth: u32) -> u64 {
    let Ok(mut archive) = usdz::Archive::from_bytes(package.clone()) else {
        return 0;
    };
    let mut total = 0u64;
    for name in archive.entry_names().unwrap_or_default() {
        let Ok(bytes) = archive.entry(&name) else {
            continue;
        };
        let bytes = bytes.into_shared();
        let more = match () {
            _ if bytes.starts_with(MAGIC) => packed(&bytes).saturating_add(bytes.len() as u64),
            _ if bytes.starts_with(b"PK") && depth > 0 => entries(&bytes, depth - 1),
            _ => 0,
        };
        total = total.saturating_add(more);
        if total > MOST {
            break;
        }
    }
    total
}

/// The number at a place of a binary layer.
fn word(bytes: &[u8], place: u64) -> Option<u64> {
    let place = usize::try_from(place).ok()?;
    let bytes = bytes.get(place..)?.first_chunk::<8>()?;
    Some(u64::from_le_bytes(*bytes))
}

/// The bytes from `place` on.
fn part(bytes: &[u8], place: u64, size: u64) -> Option<&[u8]> {
    let end = place.checked_add(size)?;
    bytes.get(usize::try_from(place).ok()?..usize::try_from(end).ok()?)
}

/// A value of a binary layer is a word: what it is above, where it is below.
const ARRAY: u64 = 1 << 63;
const INLINE: u64 = 1 << 62;
const COMPRESSED: u64 = 1 << 61;
const PLACE: u64 = (1 << 48) - 1;

/// The memory the tables of a binary layer take, most of it for the paths of
/// its parts: each repeats the names of all parts above it, so that less than
/// a thousand bytes can hold gigabytes. `None` for a damaged file, which the
/// reader refuses.
fn tables(bytes: &[u8]) -> Option<u64> {
    let list = word(bytes, 16)?;
    let mut sections: HashMap<&[u8], u64> = HashMap::new();
    for index in 0..word(bytes, list)?.min(64) {
        let entry = list.saturating_add(8 + 32 * index);
        let name = part(bytes, entry, 16)?.split(|byte| *byte == 0).next()?;
        let start = word(bytes, entry.saturating_add(16))?;
        sections.entry(name).or_insert(start);
    }
    let after = |start: u64, bytes: u64| start.saturating_add(bytes);
    let mut total = 0u64;
    for name in ["FIELDS", "FIELDSETS", "SPECS"] {
        let start = sections.get(name.as_bytes());
        let count = start.and_then(|start| word(bytes, *start));
        total = total.saturating_add(count.unwrap_or(0).saturating_mul(24));
    }
    let names = *sections.get(&b"TOKENS"[..])?;
    // The text may consist of empty names.
    let text = word(bytes, after(names, 8))?;
    total = total.saturating_add(text.saturating_mul(24));
    let Some(paths) = sections.get(&b"PATHS"[..]).copied() else {
        return Some(total);
    };
    let count = word(bytes, after(paths, 8))?;
    total = total.saturating_add(count.saturating_mul(64));
    if total > MOST {
        return Some(total);
    }

    // Three packed lists follow: the numbers of the paths, their names and
    // where their neighbours are. The reader only unpacks whole files and
    // single values, so the last two become values of a file without paths.
    let names = part(bytes, names, after(word(bytes, after(names, 16))?, 24))?;
    let mut file = [MAGIC, &[0, 8, 0, 0, 0, 0, 0, 0], &[0; 16], names].concat();
    let mut place = after(paths, 16);
    let mut values = Vec::new();
    for _ in 0..3 {
        let size = after(word(bytes, place)?, 8);
        values.push(ARRAY | COMPRESSED | INTEGER << 48 | file.len() as u64);
        file.extend(count.to_le_bytes());
        file.extend(part(bytes, place, size)?);
        place = after(place, size);
    }
    let end = file.len() as u64;
    file[16..24].copy_from_slice(&end.to_le_bytes());
    file.extend(1u64.to_le_bytes());
    file.extend(b"TOKENS\0\0\0\0\0\0\0\0\0\0");
    file.extend([32, names.len() as u64].map(u64::to_le_bytes).concat());
    let file = CrateFile::open(AssetBuffer::Shared(SharedBuffer::new(file))).ok()?;
    let longest = file.tokens.iter().map(String::len).max().unwrap_or(0) as u64;
    if count < 16 {
        // Lists as short as this are not packed when they are values.
        let worst = longest.saturating_mul(count * count);
        return Some(total.saturating_add(worst.saturating_mul(PATH)));
    }
    let unpack = |value: u64| {
        let mut list = file.fields.first().map(|field| field.value_rep);
        let list = list.get_or_insert_default();
        list.0 = value;
        match file.value(*list) {
            Ok(Value::IntVec(list)) => Some(list),
            _ => None,
        }
    };
    let (own, jumps) = (unpack(values[1])?, unpack(values[2])?);

    // As the reader does it: the next entry is a child or a neighbour, and a
    // number above zero tells how far away the neighbour is besides a child.
    let mut steps = 0;
    let mut pending: Vec<(usize, Option<u64>)> = vec![(0, None)];
    while let Some((mut index, mut above)) = pending.pop() {
        while let (Some(own), Some(jump)) = (own.get(index), jumps.get(index)) {
            steps += 1;
            if steps > count || total > MOST {
                // Entries that are reached again and again describe no tree.
                return Some(u64::MAX);
            }
            let name = file.tokens.get(own.unsigned_abs() as usize);
            let name = name.map_or(0, String::len) as u64;
            let length = above.map_or(1, |above| above.saturating_add(name + 1));
            total = total.saturating_add(length.saturating_mul(PATH));
            let child = *jump > 0 || *jump == -1;
            if *jump > 0 {
                pending.push((index + jump.unsigned_abs() as usize, above.or(Some(1))));
            }
            if !child && *jump < 0 {
                break;
            }
            if child || above.is_none() {
                above = Some(length);
            }
            index += 1;
        }
    }
    Some(total)
}

/// What a letter of a path takes in the reader, which keeps several tables.
const PATH: u64 = 8;
/// The number of the type `int`.
const INTEGER: u64 = 3;

/// The memory the lists of a binary layer unpack to. They may take a thousand
/// times what the file stores, and are unpacked without asking.
fn packed(bytes: &SharedBuffer) -> u64 {
    // What is wrong with the file shows when it is read.
    let tables = tables(bytes).unwrap_or(0);
    if tables > MOST {
        return tables;
    }
    let Ok(file) = CrateFile::open(AssetBuffer::Shared(bytes.clone())) else {
        return tables;
    };
    let long = file.version() >= usdc::version(0, 7, 0);
    let ranked = file.version() < usdc::version(0, 5, 0);
    // A list of texts holds their numbers, and each is copied.
    let texts = |place: u64, long: bool, strings: bool| -> Option<(u64, u64)> {
        let (count, start) = match long {
            true => (word(bytes, place)?, place.checked_add(8)?),
            false => (word(bytes, place)? & 0xffff_ffff, place.checked_add(4)?),
        };
        let size = count.checked_mul(4)?;
        let mut total = 0u64;
        for index in part(bytes, start, size)?.as_chunks::<4>().0 {
            let index = u32::from_le_bytes(*index) as usize;
            let index = match strings {
                true => file.strings.get(index).copied(),
                false => Some(index),
            };
            let text = index.and_then(|index| file.tokens.get(index));
            total = total.saturating_add(text.map_or(0, String::len) as u64 + 24);
            if total > MOST {
                break;
            }
        }
        Some((total, start + size))
    };
    let list = |value: u64| -> u64 {
        let place = value & PLACE;
        let kind = value >> 48 & 0xff;
        let list = value & (ARRAY | INLINE) == ARRAY;
        match kind {
            // Texts, names and files. An empty list has no place.
            10..=12 if list && place != 0 => {
                let place = if ranked { place + 4 } else { place };
                texts(place, long, kind != 11).map_or(0, |(total, _)| total)
            }
            41 | 50 => texts(place, true, kind == 50).map_or(0, |(total, _)| total),
            // Changes to a list: up to six lists.
            32 | 33 => {
                let header = part(bytes, place, 1).map_or(0, |byte| byte[0] & 0x7e);
                let (mut total, mut place) = (0u64, place + 1);
                for _ in 0..header.count_ones() {
                    let Some((more, end)) = texts(place, true, kind == 33) else {
                        break;
                    };
                    total = total.saturating_add(more);
                    place = end;
                }
                total
            }
            _ if list && value & COMPRESSED != 0 => {
                let count = word(bytes, place).unwrap_or(0);
                let count = if long { count } else { count & 0xffff_ffff };
                // The largest item that is compressed.
                count.saturating_mul(8)
            }
            _ => 0,
        }
    };
    const TIME_SAMPLES: u64 = 46;
    let mut total = tables;
    let mut seen = HashSet::new();
    for field in &file.fields {
        let value = field.value_rep.0;
        if total > MOST {
            break;
        }
        if !seen.insert(value) {
            continue;
        }
        if value >> 48 & 0xff != TIME_SAMPLES {
            total = total.saturating_add(list(value));
            continue;
        }
        // The jump to the times, the jump to the samples, their count.
        let samples = || -> Option<u64> {
            let start = value & PLACE;
            let next = start.checked_add(word(bytes, start)?)?.checked_add(8)?;
            next.checked_add(word(bytes, next)?)
        };
        let Some(samples) = samples() else {
            continue;
        };
        for index in 0..word(bytes, samples).unwrap_or(0) {
            let place = index.checked_mul(8).and_then(|v| v.checked_add(8));
            let place = place.and_then(|v| v.checked_add(samples));
            let Some(value) = place.and_then(|place| word(bytes, place)) else {
                break;
            };
            total = total.saturating_add(16);
            if seen.insert(value) {
                total = total.saturating_add(list(value));
            }
            if total > MOST {
                break;
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::with_zeros;

    #[test]
    fn numbers_get_their_zero() {
        let text = |body: &str| format!("#usda 1.0\n{body}").into_bytes();
        let written = r#"p = [(.5, -.25,1.5),( .1,.2, 3)] # not .5
s = "a \" .5" t = '''.5 's .5''' f = @C:\ .5\@ { .5: </A.b> }"#;
        let read = r#"p = [(0.5, -0.25,1.5),( 0.1,0.2, 3)] # not .5
s = "a \" .5" t = '''.5 's .5''' f = @C:\ .5\@ { 0.5: </A.b> }"#;
        assert_eq!(with_zeros(&text(written)), Some(text(read)));
        assert_eq!(with_zeros(&text("a = [0.5, 1.5]")), None);
        // A text that breaks off.
        assert_eq!(with_zeros(&text("a = .5 \"")), Some(text("a = 0.5 \"")));
        assert_eq!(with_zeros(&text("a = .5 \"\\")), Some(text("a = 0.5 \"\\")));
    }
}
