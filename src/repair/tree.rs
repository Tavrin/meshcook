//! Boxes in a hierarchy, so that a search looks at few of them.

use glam::DVec3;

const LEAF: usize = 4;

/// A box as its lowest and highest corner.
pub(super) type Bounds = (DVec3, DVec3);

/// The box around some points.
pub(super) fn around(points: impl IntoIterator<Item = DVec3>) -> Bounds {
    let start = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    let points = points.into_iter();
    points.fold(start, |(low, high), p| (low.min(p), high.max(p)))
}

struct Node {
    low: DVec3,
    high: DVec3,
    /// First item of a leaf, else the second child; the first follows its
    /// parent.
    start: u32,
    /// Items of a leaf, 0 for an inner node.
    count: u32,
}

pub(super) struct Tree {
    nodes: Vec<Node>,
    items: Vec<u32>,
}

impl Tree {
    /// Over the boxes, whose places in the list the searches give.
    pub fn new(boxes: &[Bounds]) -> Self {
        let mut items: Vec<u32> = (0..boxes.len() as u32).collect();
        let mut nodes = Vec::with_capacity(boxes.len());
        if !items.is_empty() {
            build(boxes, &mut items, 0, &mut nodes);
        }
        Self { nodes, items }
    }

    /// Whether `found` is true for an item whose box may meet the given one.
    pub fn any(&self, (low, high): Bounds, mut found: impl FnMut(u32) -> bool) -> bool {
        let mut open = Vec::from_iter((!self.nodes.is_empty()).then_some(0));
        while let Some(index) = open.pop() {
            let node: &Node = &self.nodes[index as usize];
            if !(node.low.cmple(high).all() && node.high.cmpge(low).all()) {
                continue;
            }
            if node.count == 0 {
                open.extend([node.start, index + 1]);
            } else if self.items(node).iter().any(|item| found(*item)) {
                return true;
            }
        }
        false
    }

    /// Gives `visit` the items a line from a point may meet.
    pub fn along(&self, point: DVec3, direction: DVec3, mut visit: impl FnMut(u32)) {
        let inverse = direction.recip();
        let mut open = Vec::from_iter((!self.nodes.is_empty()).then_some(0));
        while let Some(index) = open.pop() {
            let node: &Node = &self.nodes[index as usize];
            let (a, b) = ((node.low - point) * inverse, (node.high - point) * inverse);
            let from = a.min(b).max_element().max(0.0);
            let to = a.max(b).min_element();
            if from > to + to.abs() * 1e-12 {
                continue;
            }
            if node.count == 0 {
                open.extend([node.start, index + 1]);
            } else {
                self.items(node).iter().for_each(|item| visit(*item));
            }
        }
    }

    fn items(&self, node: &Node) -> &[u32] {
        &self.items[node.start as usize..(node.start + node.count) as usize]
    }
}

fn build(boxes: &[Bounds], items: &mut [u32], offset: u32, nodes: &mut Vec<Node>) {
    let index = nodes.len();
    let corners = items.iter().map(|item| boxes[*item as usize]);
    let (low, high) = around(corners.flat_map(|(low, high)| [low, high]));
    nodes.push(Node {
        low,
        high,
        start: offset,
        count: items.len() as u32,
    });
    if items.len() <= LEAF {
        return;
    }
    let middle = |item: u32| boxes[item as usize].0 + boxes[item as usize].1;
    let (from, to) = around(items.iter().map(|item| middle(*item)));
    let axis = (to - from).max_position();
    let half = items.len() / 2;
    items.select_nth_unstable_by(half, |a, b| {
        let places = [middle(*a)[axis], middle(*b)[axis]];
        places[0].total_cmp(&places[1]).then(a.cmp(b))
    });
    let (first, second) = items.split_at_mut(half);
    build(boxes, first, offset, nodes);
    nodes[index].start = nodes.len() as u32;
    nodes[index].count = 0;
    build(boxes, second, offset + half as u32, nodes);
}
