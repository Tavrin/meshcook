//! How many parts the references of a scene unfold to, told before a stage is
//! opened: thirty levels that each name the next one twice make a billion.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use openusd::sdf::{LayerHandle, LayerRegistry, Path};
use openusd::vt::Value;

use super::values;
use crate::error::{fail, Result};

/// The most parts; reading what they hold needs more memory than is allowed.
const PARTS: u64 = 1 << 20;
/// The most layers that may lie above each other.
const LAYERS: usize = 1000;
/// The most entries of layers that are looked at.
const STEPS: usize = 1 << 25;
/// How deep parts and references may hang below each other together.
const DEEPEST: usize = 2000;

/// Refuses a scene that unfolds to too much. Returns the layers it consists
/// of; their registry forgets those nobody holds.
pub(super) fn check(registry: &LayerRegistry, path: &str) -> Result<Vec<LayerHandle>> {
    let mut unfold = Unfold {
        registry,
        layers: HashMap::new(),
        stacks: HashMap::new(),
        parts: HashMap::new(),
        steps: 0,
    };
    // What cannot be read shows when the stage is opened.
    if let Some(stack) = unfold.stack(path)? {
        unfold.own(&stack, &Path::abs_root(), 0)?;
    }
    Ok(unfold.layers.into_values().flatten().collect())
}

/// A file and a path in it; without them the same file and its main part.
type Arc = (Option<String>, Option<Path>);

/// Layers above each other, seen as one.
struct Stack {
    /// The name of the topmost one.
    name: String,
    /// The part a reference without a path means.
    main: Option<Path>,
    /// What stands directly below each part, choices of variants too.
    below: HashMap<Path, BTreeSet<Path>>,
    /// What each part refers to.
    arcs: HashMap<Path, Vec<Arc>>,
    /// Parts inside of variants by their path without the choice.
    chosen: HashMap<Path, Vec<Path>>,
}

struct Unfold<'a> {
    registry: &'a LayerRegistry,
    layers: HashMap<String, Option<LayerHandle>>,
    stacks: HashMap<String, Option<Rc<Stack>>>,
    /// The size of parts by stack and path, and whether what they get from
    /// those above them counts.
    parts: HashMap<(String, Path, bool), u64>,
    steps: usize,
}

fn too_much() -> crate::error::Error {
    fail!("its references and layers unfold to too many parts")
}

impl Unfold<'_> {
    fn step(&mut self, count: usize) -> Result<()> {
        self.steps = self.steps.saturating_add(count);
        match self.steps > STEPS {
            true => Err(too_much()),
            false => Ok(()),
        }
    }

    fn layer(&mut self, name: &str) -> Option<LayerHandle> {
        if let Some(known) = self.layers.get(name) {
            return known.clone();
        }
        let layer = self.registry.find_or_open(name).ok().flatten();
        self.layers.insert(name.to_owned(), layer.clone());
        layer
    }

    /// The layers at and below one, in the order they are met. One that is
    /// named twice counts twice.
    fn sublayers(
        &mut self,
        name: &str,
        above: &mut Vec<String>,
        out: &mut Vec<LayerHandle>,
    ) -> Result<()> {
        let Some(layer) = self.layer(name) else {
            return Ok(());
        };
        if above.iter().any(|own| own == name) {
            return Ok(());
        }
        out.push(layer.clone());
        if out.len() > LAYERS {
            return Err(too_much());
        }
        above.push(name.to_owned());
        let own = layer.borrow();
        let below = own.data().try_field(&Path::abs_root(), "subLayers");
        let below = below.ok().flatten().map(Cow::into_owned);
        for path in below.and_then(values::words).unwrap_or_default() {
            self.sublayers(&own.absolute_path(&path), above, out)?;
        }
        above.pop();
        Ok(())
    }

    fn stack(&mut self, name: &str) -> Result<Option<Rc<Stack>>> {
        if let Some(known) = self.stacks.get(name) {
            return Ok(known.clone());
        }
        let mut layers = Vec::new();
        self.sublayers(name, &mut Vec::new(), &mut layers)?;
        let stack = match layers.first() {
            Some(first) => {
                let main = first.borrow().default_prim_path();
                let mut stack = Stack {
                    name: name.to_owned(),
                    main,
                    below: HashMap::new(),
                    arcs: HashMap::new(),
                    chosen: HashMap::new(),
                };
                let mut seen = HashSet::new();
                for layer in &layers {
                    if seen.insert(layer.identifier().to_owned()) {
                        self.gather(layer, &mut stack)?;
                    }
                }
                Some(Rc::new(stack))
            }
            None => None,
        };
        self.stacks.insert(name.to_owned(), stack.clone());
        Ok(stack)
    }

    /// Adds the parts of a layer to those of its stack.
    fn gather(&mut self, layer: &LayerHandle, stack: &mut Stack) -> Result<()> {
        let layer = layer.borrow();
        let paths = layer.data().spec_paths();
        self.step(paths.len())?;
        for path in paths {
            if !path.is_prim() && !path.is_variant_selection() {
                continue;
            }
            let Some(above) = path.parent() else {
                continue;
            };
            let mut arcs = Vec::new();
            let file = |name: &str| (!name.is_empty()).then(|| layer.absolute_path(name));
            let part = |path: &Path| (!path.is_empty()).then(|| path.clone());
            for field in ["references", "payload", "inheritPaths", "specializes"] {
                let value = layer.data().try_field(&path, field).ok().flatten();
                match value.as_deref() {
                    Some(Value::ReferenceListOp(list)) => {
                        arcs.extend(
                            list.iter()
                                .map(|arc| (file(&arc.asset_path), part(&arc.prim_path))),
                        );
                    }
                    Some(Value::PayloadListOp(list)) => {
                        arcs.extend(
                            list.iter()
                                .map(|arc| (file(&arc.asset_path), part(&arc.prim_path))),
                        );
                    }
                    Some(Value::Payload(arc)) => {
                        arcs.push((file(&arc.asset_path), part(&arc.prim_path)));
                    }
                    Some(Value::PathListOp(list)) => {
                        arcs.extend(list.iter().map(|path| (None, part(path))));
                    }
                    _ => {}
                }
            }
            self.step(arcs.len())?;
            if !arcs.is_empty() {
                stack.arcs.entry(path.clone()).or_default().extend(arcs);
            }
            if path.is_prim() && path.has_variant_selection() {
                let plain = path.strip_variant_selections();
                stack.chosen.entry(plain).or_default().push(path.clone());
            }
            stack.below.entry(above).or_default().insert(path);
        }
        Ok(())
    }

    /// The number of parts at and below a path, without what the parts above
    /// it bring along.
    fn own(&mut self, stack: &Rc<Stack>, path: &Path, depth: usize) -> Result<u64> {
        let key = (stack.name.clone(), path.clone(), false);
        if let Some(known) = self.parts.get(&key) {
            return Ok(*known);
        }
        self.step(1)?;
        if depth > DEEPEST {
            return Err(too_much());
        }
        // What leads back to itself ends there.
        self.parts.insert(key.clone(), 0);
        let mut total = u64::from(!path.is_variant_selection());
        // Of the variants of a set only one counts.
        let mut sets: BTreeMap<String, u64> = BTreeMap::new();
        for child in stack.below.get(path).into_iter().flatten() {
            let size = self.own(stack, child, depth + 1)?;
            match child.variant_set_name() {
                Some(set) if child.is_variant_selection() => {
                    let largest = sets.entry(set.to_owned()).or_default();
                    *largest = size.max(*largest);
                }
                _ => total = total.saturating_add(size),
            }
        }
        total = sets.into_values().fold(total, u64::saturating_add);
        total = total.saturating_add(self.brought(stack, path, path, depth)?);
        if total > PARTS {
            return Err(too_much());
        }
        self.parts.insert(key, total);
        Ok(total)
    }

    /// The number of parts at and below a path something refers to.
    fn whole(&mut self, stack: &Rc<Stack>, path: &Path, depth: usize) -> Result<u64> {
        let key = (stack.name.clone(), path.clone(), true);
        if let Some(known) = self.parts.get(&key) {
            return Ok(*known);
        }
        self.parts.insert(key.clone(), 0);
        let mut total = self.own(stack, path, depth + 1)?;
        for own in stack.chosen.get(path).into_iter().flatten() {
            total = total.saturating_add(self.own(stack, own, depth + 1)?);
        }
        for above in path.strict_ancestors_below_root() {
            let mut open = vec![above.clone()];
            while let Some(from) = open.pop() {
                total = total.saturating_add(self.brought(stack, &from, path, depth)?);
                let below = stack.below.get(&from).into_iter().flatten();
                open.extend(below.filter(|path| path.is_variant_selection()).cloned());
            }
        }
        if total > PARTS {
            return Err(too_much());
        }
        self.parts.insert(key, total);
        Ok(total)
    }

    /// What the references at `from` add at `path`, which is the same part or
    /// one below.
    fn brought(
        &mut self,
        stack: &Rc<Stack>,
        from: &Path,
        path: &Path,
        depth: usize,
    ) -> Result<u64> {
        let mut total = 0u64;
        for (file, part) in stack.arcs.get(from).into_iter().flatten() {
            let target = match file {
                Some(file) => self.stack(file)?,
                None => Some(stack.clone()),
            };
            let Some(target) = target else { continue };
            let Some(part) = part.as_ref().or(target.main.as_ref()) else {
                continue;
            };
            let part = match from == path {
                true => Some(part.clone()),
                false => path.replace_prefix(&from.strip_variant_selections(), part),
            };
            if let Some(part) = part {
                self.step(1)?;
                total = total.saturating_add(self.whole(&target, &part, depth + 1)?);
            }
        }
        Ok(total)
    }
}
