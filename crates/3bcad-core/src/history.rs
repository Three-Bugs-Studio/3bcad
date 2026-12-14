use anyhow::{bail, ensure, Result};
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use petgraph::visit::{Dfs, EdgeRef};
use petgraph::Direction;
use serde::{Deserialize, Serialize};
use threebcad_kernel::Plane;
use threebcad_sketch::Sketch;

use crate::feature::{CurveRef, Extrude, HelixDef, PlaneRef, SplitTool, Sweep, SweepProfile};
use crate::{Equation, FaceRef, Feature, FeatureKind};

pub type FeatureId = NodeIndex;

/// A variant of the part: its own equations (over the part's) and suppressed features.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Configuration {
    pub name: String,
    /// Replace the part's equations of the same name, or add to them.
    pub equations: Vec<Equation>,
    /// Written down when another configuration is activated.
    suppressed: Vec<FeatureId>,
}

/// What an appearance colours.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Paint {
    Face(FaceRef),
    /// The body this face belongs to.
    Body(FaceRef),
    /// The faces a feature made.
    Feature(FeatureId),
}

/// The feature tree: features in build order, a dependency DAG
/// (edge = "is built from") and a rollback bar, plus the equations, configurations and
/// appearances that refer to its features.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct History {
    graph: StableDiGraph<Feature, ()>,
    order: Vec<FeatureId>,
    /// Number of features above the rollback bar (the ones that get built).
    rollback: usize,
    /// Global variables and equations of every configuration.
    #[serde(default)]
    equations: Vec<Equation>,
    /// Empty while the part has only its default configuration.
    #[serde(default)]
    configs: Vec<Configuration>,
    #[serde(default)]
    active: usize,
    /// Dimensions an equation of the active configuration sets, with the value to put back when
    /// it no longer does.
    #[serde(default)]
    pub(crate) held: Vec<(String, f64)>,
    /// sRGB colours; a face takes its own, else its body's, else its feature's, else the material's.
    #[serde(default)]
    appearances: Vec<(Paint, [u8; 3])>,
}

impl History {
    pub fn add_sketch(&mut self, sketch: Sketch, plane: Plane) -> FeatureId {
        self.insert(FeatureKind::Sketch {
            sketch,
            plane,
            on: None,
        })
    }

    /// A sketch that follows a face or reference plane when the model changes.
    pub fn add_sketch_on(&mut self, sketch: Sketch, plane: Plane, on: PlaneRef) -> Result<FeatureId> {
        self.add(FeatureKind::Sketch {
            sketch,
            plane,
            on: Some(on),
        })
    }

    /// Blind Boss-Extrude, merged with what it touches.
    pub fn add_extrude(&mut self, sketch: FeatureId, depth: f64) -> Result<FeatureId> {
        self.add(FeatureKind::Extrude(Extrude::boss(sketch, depth)))
    }

    /// Adds any feature at the rollback bar after checking that what it is built from exists and
    /// is above the bar.
    pub fn add(&mut self, kind: FeatureKind) -> Result<FeatureId> {
        self.check_refs(&kind, self.rollback)?;
        let id = self.insert(kind);
        self.relink();
        Ok(id)
    }

    /// Changes what a feature is, with the checks `add` makes, at the feature's place in the tree.
    pub fn replace(&mut self, id: FeatureId, kind: FeatureKind) -> Result<()> {
        let Some(pos) = self.position(id) else {
            bail!("no such feature")
        };
        self.check_refs(&kind, pos)?;
        self.graph[id].kind = kind;
        self.relink();
        Ok(())
    }

    fn check_refs(&self, kind: &FeatureKind, pos: usize) -> Result<()> {
        for r in kind.references() {
            ensure!(self.get(r).is_some(), "a feature this one uses was deleted");
            let at = self.position(r).unwrap_or(usize::MAX);
            ensure!(
                at < pos,
                "{} is below the rollback bar or after this feature",
                self.graph[r].name
            );
        }
        let needs_sketch: Vec<FeatureId> = match kind {
            FeatureKind::Extrude(e) => vec![e.sketch],
            FeatureKind::Revolve(r) => vec![r.sketch],
            FeatureKind::Hole(h) => vec![h.sketch],
            FeatureKind::Rib { sketch, .. }
            | FeatureKind::Helix(HelixDef { sketch, .. })
            | FeatureKind::SketchPattern { sketch, .. }
            | FeatureKind::Wrap { sketch, .. }
            | FeatureKind::SheetBase { sketch, .. }
            | FeatureKind::Weldment { sketch, .. }
            | FeatureKind::SurfaceExtrude { sketch, .. }
            | FeatureKind::SurfaceRevolve { sketch, .. }
            | FeatureKind::PlanarSurface { sketch }
            | FeatureKind::SketchedBend { sketch, .. } => vec![*sketch],
            FeatureKind::Sweep(w) => match (&w.profile, w.path) {
                (SweepProfile::Sketch(p), CurveRef::Sketch(c)) => vec![*p, c],
                (SweepProfile::Sketch(p), _) => vec![*p],
                (_, CurveRef::Sketch(c)) => vec![c],
                _ => Vec::new(),
            },
            FeatureKind::Loft(l) => l.profiles.iter().chain(&l.guides).copied().collect(),
            FeatureKind::Split {
                tool: SplitTool::Sketch(s),
                ..
            } => vec![*s],
            _ => Vec::new(),
        };
        for s in needs_sketch {
            ensure!(
                self.get(s).is_some_and(|f| f.kind.is_sketch()),
                "{} needs a sketch",
                kind.prefix()
            );
        }
        if let FeatureKind::Sweep(Sweep {
            path: CurveRef::Helix(c),
            ..
        })
        | FeatureKind::CurvePattern {
            curve: CurveRef::Helix(c),
            ..
        } = kind
        {
            ensure!(
                self.get(*c).is_some_and(|f| matches!(f.kind, FeatureKind::Helix(_))),
                "{} needs a helix",
                kind.prefix()
            );
        }
        Ok(())
    }

    /// New features go in at the rollback bar.
    fn insert(&mut self, kind: FeatureKind) -> FeatureId {
        let name = self.next_name(kind.prefix());
        let id = self.graph.add_node(Feature {
            name,
            kind,
            suppressed: false,
        });
        self.order.insert(self.rollback, id);
        self.rollback += 1;
        id
    }

    fn next_name(&self, prefix: &str) -> String {
        let n = self
            .graph
            .node_weights()
            .filter_map(|f| f.name.strip_prefix(prefix)?.parse::<usize>().ok())
            .max();
        format!("{prefix}{}", n.unwrap_or(0) + 1)
    }

    /// Rebuilds the dependency edges from what every feature references.
    pub fn relink(&mut self) {
        self.graph.clear_edges();
        let links: Vec<(FeatureId, FeatureId)> = self
            .order
            .iter()
            .flat_map(|&id| {
                self.graph[id]
                    .kind
                    .references()
                    .into_iter()
                    .filter(|r| self.graph.contains_node(*r))
                    .map(move |r| (r, id))
            })
            .collect();
        for (a, b) in links {
            self.graph.add_edge(a, b, ());
        }
    }

    /// Checks a tree read from a file: every feature is in the build order once, only uses
    /// features above it, and its sketch is intact.
    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for &id in &self.order {
            ensure!(
                self.graph.contains_node(id) && seen.insert(id),
                "the feature list is damaged"
            );
        }
        ensure!(seen.len() == self.graph.node_count(), "the feature list is damaged");
        ensure!(
            self.rollback <= self.order.len(),
            "the rollback bar is past the last feature"
        );
        for (pos, &id) in self.order.iter().enumerate() {
            let f = &self.graph[id];
            self.check_refs(&f.kind, pos)
                .map_err(|e| anyhow::anyhow!("{}: {e}", f.name))?;
            if let FeatureKind::Sketch { sketch, .. } = &f.kind {
                ensure!(sketch.is_consistent(), "{}: the sketch is damaged", f.name);
            }
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Features in build order.
    pub fn iter(&self) -> impl Iterator<Item = (FeatureId, &Feature)> {
        self.order.iter().map(|&id| (id, &self.graph[id]))
    }

    pub fn get(&self, id: FeatureId) -> Option<&Feature> {
        self.graph.node_weight(id)
    }

    pub fn get_mut(&mut self, id: FeatureId) -> Option<&mut Feature> {
        self.graph.node_weight_mut(id)
    }

    pub fn position(&self, id: FeatureId) -> Option<usize> {
        self.order.iter().position(|&o| o == id)
    }

    pub fn rollback(&self) -> usize {
        self.rollback
    }

    pub fn set_rollback(&mut self, n: usize) {
        self.rollback = n.min(self.order.len());
    }

    pub fn is_active(&self, id: FeatureId) -> bool {
        self.order[..self.rollback].contains(&id)
    }

    /// Features this one is built from.
    pub fn parents(&self, id: FeatureId) -> Vec<FeatureId> {
        self.graph
            .edges_directed(id, Direction::Incoming)
            .map(|e| e.source())
            .collect()
    }

    /// Features built from this one (directly).
    pub fn children(&self, id: FeatureId) -> Vec<FeatureId> {
        self.graph
            .edges_directed(id, Direction::Outgoing)
            .map(|e| e.target())
            .collect()
    }

    /// This feature and everything built from it, directly or not.
    pub fn descendants(&self, id: FeatureId) -> Vec<FeatureId> {
        let mut out = Vec::new();
        let mut dfs = Dfs::new(&self.graph, id);
        while let Some(n) = dfs.next(&self.graph) {
            out.push(n);
        }
        out
    }

    /// Deletes a feature and everything built from it. Returns how many went.
    pub fn remove(&mut self, id: FeatureId) -> usize {
        let doomed = self.descendants(id);
        for &n in &doomed {
            if let Some(pos) = self.position(n) {
                if pos < self.rollback {
                    self.rollback -= 1;
                }
                self.order.remove(pos);
            }
            self.graph.remove_node(n);
        }
        // The graph hands deleted ids to new features: forget them.
        for c in &mut self.configs {
            c.suppressed.retain(|f| !doomed.contains(f));
        }
        self.appearances
            .retain(|(p, _)| !matches!(p, Paint::Feature(f) if doomed.contains(f)));
        doomed.len()
    }

    /// Moves a feature to `to` (index in build order), refusing moves that would put it above
    /// something it is built from or below something built from it.
    pub fn move_to(&mut self, id: FeatureId, to: usize) -> Result<()> {
        let Some(from) = self.position(id) else {
            bail!("no such feature")
        };
        let to = to.min(self.order.len() - 1);
        if from == to {
            return Ok(());
        }
        let mut order = self.order.clone();
        order.remove(from);
        order.insert(to, id);
        let pos = |f: FeatureId| order.iter().position(|&o| o == f).unwrap_or(0);
        let name = |f: FeatureId| self.graph[f].name.clone();
        for p in self.parents(id) {
            ensure!(pos(p) < to, "{} must stay below {}, its parent", name(id), name(p));
        }
        for c in self.children(id) {
            ensure!(pos(c) > to, "{} must stay above {}, its child", name(id), name(c));
        }
        // The bar stays between the same features: only the moved one can cross it.
        let was_active = from < self.rollback;
        self.order = order;
        if was_active && to >= self.rollback {
            self.rollback -= 1;
        } else if !was_active && to < self.rollback {
            self.rollback += 1;
        }
        Ok(())
    }

    pub fn rename(&mut self, id: FeatureId, name: &str) -> Result<()> {
        let name = name.trim();
        ensure!(!name.is_empty(), "a name cannot be empty");
        ensure!(
            !self.iter().any(|(o, f)| o != id && f.name == name),
            "another feature is already called {name}"
        );
        if let Some(f) = self.get_mut(id) {
            f.name = name.to_string();
        }
        Ok(())
    }

    pub fn set_suppressed(&mut self, id: FeatureId, suppressed: bool) {
        if let Some(f) = self.get_mut(id) {
            f.suppressed = suppressed;
        }
    }

    /// Suppressed itself or built from something suppressed.
    pub fn is_suppressed(&self, id: FeatureId) -> bool {
        self.order
            .iter()
            .filter(|&&o| self.graph[o].suppressed)
            .any(|&o| self.descendants(o).contains(&id))
    }

    /// The part's global variables and equations (every configuration).
    pub fn equations(&self) -> &[Equation] {
        &self.equations
    }

    pub fn set_equations(&mut self, equations: Vec<Equation>) {
        self.equations = equations;
    }

    /// The part's equations with the active configuration's in place of those of the same name.
    pub fn active_equations(&self) -> Vec<Equation> {
        let mut out = self.equations.clone();
        for e in self.configs.get(self.active).map_or(&[][..], |c| &c.equations) {
            match out.iter_mut().find(|o| o.target() == e.target()) {
                Some(o) => *o = e.clone(),
                None => out.push(e.clone()),
            }
        }
        out
    }

    /// The configurations; empty while there is only the default one.
    pub fn configurations(&self) -> &[Configuration] {
        &self.configs
    }

    pub fn configuration_mut(&mut self, i: usize) -> Option<&mut Configuration> {
        self.configs.get_mut(i)
    }

    pub fn active_configuration(&self) -> usize {
        self.active
    }

    pub fn configuration_name(&self) -> &str {
        self.configs.get(self.active).map_or("Default", |c| &c.name)
    }

    fn suppressed_now(&self) -> Vec<FeatureId> {
        self.order
            .iter()
            .copied()
            .filter(|&id| self.graph[id].suppressed)
            .collect()
    }

    /// Adds a configuration like the active one (its equations and suppressed features) and
    /// returns its index. The first one added also writes down the default configuration.
    pub fn add_configuration(&mut self, name: &str) -> usize {
        let suppressed = self.suppressed_now();
        if self.configs.is_empty() {
            self.configs.push(Configuration {
                name: "Default".into(),
                equations: Vec::new(),
                suppressed: suppressed.clone(),
            });
            self.active = 0;
        }
        let equations = self.configs[self.active].equations.clone();
        self.configs.push(Configuration {
            name: name.into(),
            equations,
            suppressed,
        });
        self.configs.len() - 1
    }

    /// Makes configuration `i` the active one: its features are suppressed, the rest not.
    pub fn activate(&mut self, i: usize) {
        if i >= self.configs.len() {
            return;
        }
        let now = self.suppressed_now();
        if let Some(c) = self.configs.get_mut(self.active) {
            c.suppressed = now;
        }
        self.active = i;
        let suppressed = self.configs[i].suppressed.clone();
        for &id in &self.order {
            self.graph[id].suppressed = suppressed.contains(&id);
        }
    }

    /// Deletes configuration `i`; the last one cannot go.
    pub fn remove_configuration(&mut self, i: usize) {
        if self.configs.len() < 2 || i >= self.configs.len() {
            return;
        }
        if i == self.active {
            self.activate(if i == 0 { 1 } else { 0 });
        }
        self.configs.remove(i);
        if self.active > i {
            self.active -= 1;
        }
    }

    pub fn appearances(&self) -> &[(Paint, [u8; 3])] {
        &self.appearances
    }

    pub fn appearances_mut(&mut self) -> &mut Vec<(Paint, [u8; 3])> {
        &mut self.appearances
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> (History, [FeatureId; 4]) {
        let mut h = History::default();
        let s1 = h.add_sketch(Sketch::rectangle(10.0, 10.0), Plane::TOP);
        let e1 = h.add_extrude(s1, 5.0).unwrap();
        let s2 = h.add_sketch(Sketch::circle([0.0, 0.0], 2.0), Plane::TOP);
        let e2 = h.add_extrude(s2, 5.0).unwrap();
        (h, [s1, e1, s2, e2])
    }

    #[test]
    fn moving_a_feature_leaves_the_others_on_their_side_of_the_bar() {
        // A rolled-back sketch moved up joins the model; the extrude stays in it.
        let (mut h, [s1, e1, s2, e2]) = demo();
        h.set_rollback(2);
        h.move_to(s2, 1).unwrap();
        assert_eq!(h.order, [s1, s2, e1, e2]);
        assert_eq!(h.rollback(), 3);
        // An active extrude moved past the bar leaves it; what is rolled back stays so.
        let (mut h, [s1, e1, s2, e2]) = demo();
        h.set_rollback(2);
        h.move_to(e1, 3).unwrap();
        assert_eq!(h.order, [s1, s2, e2, e1]);
        assert_eq!(h.rollback(), 1);
    }

    #[test]
    fn replacing_a_feature_keeps_its_references_above_it() {
        let (mut h, [s1, e1, s2, e2]) = demo();
        let with_sketch = |h: &History, id: FeatureId, sketch: FeatureId| {
            let mut kind = h.get(id).unwrap().kind.clone();
            if let FeatureKind::Extrude(e) = &mut kind {
                e.sketch = sketch;
            }
            kind
        };
        let later = with_sketch(&h, e1, s2);
        assert!(h.replace(e1, later).is_err());
        let itself = with_sketch(&h, e2, e2);
        assert!(h.replace(e2, itself).is_err());
        let earlier = with_sketch(&h, e2, s1);
        h.replace(e2, earlier).unwrap();
        assert_eq!(h.parents(e2), vec![s1]);
    }

    #[test]
    fn reorder_keeps_parents_above_children() {
        let (mut h, [s1, e1, s2, e2]) = demo();
        // The second sketch can move above the first extrude (it does not use it).
        h.move_to(s2, 1).unwrap();
        assert_eq!(h.iter().map(|(i, _)| i).collect::<Vec<_>>(), [s1, s2, e1, e2]);
        // An extrude cannot go above its sketch; a sketch cannot go below its extrude.
        assert!(h.move_to(e2, 0).is_err());
        assert!(h.move_to(s1, 3).is_err());
        assert_eq!(h.rollback(), 4);
    }

    #[test]
    fn suppression_spreads_to_children_and_rename_checks_names() {
        let (mut h, [s1, e1, s2, e2]) = demo();
        h.set_suppressed(s1, true);
        assert!(h.is_suppressed(e1) && h.is_suppressed(s1));
        assert!(!h.is_suppressed(s2) && !h.is_suppressed(e2));
        assert!(h.rename(e1, "Base").is_ok());
        assert!(h.rename(e2, "Base").is_err());
        assert!(h.rename(e2, "  ").is_err());
    }
}
